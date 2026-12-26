//! What a Work Queue reads from the execution side to scale (#1403): the model
//! responses of its item Task trees, Throttles, Task Pod capacity waits and
//! Runs that wait for a worker, and the marker that says a Task belongs to an
//! item's tree.
//!
//! An item's own Task points at itself in `tasks.work_queue_item_task_id`; a
//! Task a Run in that tree creates inherits the marker in `insert_origin`.
//! Attempt rows are never pruned (only their progress rows are), so counting
//! them is stable for as long as the Run lives.
use crate::Result;
use crate::database::native::{Decode, Executor, Transaction};
use aidash_domain::capabilities::operations::OperationState;
use chrono::{DateTime, Duration, Utc};
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait as _, Func, JoinType, NullOrdering, OnConflict, Order,
	PostgresQueryBuilder, Query, QueryStatementBuilder, TableRef,
};
use uuid::Uuid;

/// How long a Run that could run may go unclaimed before the queue counts it as
/// waiting for a worker (decision 8).
const SCHEDULING_DELAY: Duration = Duration::seconds(10);
/// A Throttle recorded just before `since` may commit after the previous pass
/// read; reading this far back keeps it from falling between two passes. The
/// caller's halving cooldown absorbs a Throttle seen twice.
const THROTTLE_SLACK: Duration = Duration::seconds(10);
/// Names the one row an Operation has per class of ACP observation.
const ACP_SIGNAL_NAMESPACE: Uuid = Uuid::from_u128(0x2076_0238_0003_4000_8000_0000_0000_0001);

/// The newest or longest Throttle the queue's items met.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ThrottleSignal {
	pub status: u16,
	/// Until when the provider asked to wait, when it said how long.
	pub retry_after_until: Option<DateTime<Utc>>,
}

/// The execution signals of a set of item Task trees.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct QueueSignalsRead {
	/// Model responses accepted in `(since, now]`, none of them a Throttle.
	pub responses: u32,
	/// The longest Throttle recorded within the window or still in force.
	pub throttle: Option<ThrottleSignal>,
	/// An item Task waits in `execution_task_capacity_waits`.
	pub capacity_waiting: bool,
	/// An item Run could run and no worker has taken it for over 10 s.
	pub scheduling_delayed: bool,
}

struct Count {
	count: i64,
}
crate::native_record!(Count { count });

struct ThrottleRow {
	throttle_status: i32,
	throttled_at: DateTime<Utc>,
	retry_after_ms: Option<i64>,
}
crate::native_record!(ThrottleRow {
	throttle_status,
	throttled_at,
	retry_after_ms
});

/// Only the row's existence is read.
#[allow(dead_code)]
struct Present {
	present: i64,
}
crate::native_record!(Present { present });

async fn rows<T: Decode>(
	executor: impl Executor,
	statement: &impl QueryStatementBuilder,
) -> Result<Vec<T>> {
	let (sql, values) = statement.build(PostgresQueryBuilder);
	executor
		.rows(&sql, convert_values(values))
		.await?
		.iter()
		.map(|row| T::decode(row, &[]))
		.collect()
}

/// Make `task` the root of a Work Queue item's Task tree. The dispatcher calls
/// this once, right after it creates the item's child Task, in the same
/// transaction; every Task a Run in the tree creates then inherits the marker.
pub(crate) async fn mark_work_queue_item(
	tx: &mut Transaction,
	tenant: &str,
	task: Uuid,
) -> Result<()> {
	crate::database::lock_order::execute_update_for_mode(
		&mut *tx,
		crate::database::lock_order::LockResource::Tasks,
		vec![crate::database::lock_order::LockKey::Uuid(task)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value_expr(Alias::new("work_queue_item_task_id"), Expr::col("id"))
				.and_where(Expr::col("id").eq(Expr::value(task)))
				.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())));
		},
	)
	.await?;
	Ok(())
}

/// The Task that owns this Work Queue item, for it and its descendants.
pub(crate) async fn queue_item_root(tx: &mut Transaction, task: Uuid) -> Result<Option<Uuid>> {
	crate::database::native::query_scalar(
		&Query::select()
			.column("work_queue_item_task_id")
			.from("tasks")
			.and_where(Expr::col("id").eq(Expr::value(task)))
			.and_where(Expr::col("work_queue_item_task_id").is_not_null())
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await
}

/// Whether the Run's Task belongs to a Work Queue item's Task tree.
pub(crate) async fn run_is_queue_item(executor: impl Executor, run: Uuid) -> Result<bool> {
	let found: Vec<Present> = rows(executor, &item_run(run)).await?;
	Ok(!found.is_empty())
}

fn item_run(run: Uuid) -> reinhardt::query::SelectStatement {
	Query::select()
		.expr_as(Expr::value(1_i64), Alias::new("present"))
		.from_as(Alias::new("task_executions"), Alias::new("r"))
		.join(
			JoinType::InnerJoin,
			TableRef::table_alias(Alias::new("tasks"), Alias::new("t")),
			Condition::all()
				.add(Expr::col(("t", "id")).equals(("r", "task_id")))
				.add(Expr::col(("t", "tenant")).equals(("r", "tenant"))),
		)
		.and_where(Expr::col(("r", "id")).eq(Expr::value(run)))
		.and_where(Expr::col(("t", "work_queue_item_task_id")).is_not_null())
		.to_owned()
}

/// Record a Throttle on the Run's pending Inference Attempt. A Run has at most
/// one pending attempt; without one nothing is written.
pub(crate) async fn record_throttle(
	executor: impl Executor,
	run: Uuid,
	status: u16,
	retry_after: Option<std::time::Duration>,
) -> Result<()> {
	let (sql, values) = Query::update()
		.table(Alias::new("inference_attempts"))
		.value_expr(
			Alias::new("throttle_status"),
			Expr::value(i32::from(status)),
		)
		.value_expr(
			Alias::new("retry_after_ms"),
			Expr::value(
				retry_after.map(|delay| i64::try_from(delay.as_millis()).unwrap_or(i64::MAX)),
			),
		)
		.value_expr(Alias::new("throttled_at"), Expr::current_timestamp())
		.and_where(Expr::col("run_id").eq(Expr::value(run)))
		.and_where(Expr::col("outcome").is_null())
		.build(PostgresQueryBuilder);
	executor.execute(&sql, convert_values(values)).await?;
	Ok(())
}

/// ACP execution observation recorded for Work Queue AIMD scaling (ADR 0252).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AcpSignalKind {
	Response,
	Throttle,
	/// The connection broke, or a person has to reconcile what the turn did.
	Disconnect,
}

impl AcpSignalKind {
	/// What an Operation in `state` with `result` says about the harness's load.
	/// A refused sign-in or key says nothing about it.
	pub(crate) fn of(state: &str, result: &serde_json::Value) -> Option<Self> {
		match (state, result["status"].as_str()) {
			// The turn ended, but a person has to settle what became of its files.
			("completed", _) if result["artifacts_error"].is_string() => Some(Self::Disconnect),
			("completed", _) => Some(Self::Response),
			("failed" | "uncertain", Some("rate_limited" | "allowance_exhausted")) => {
				Some(Self::Throttle)
			}
			// History recovery keeps the Operation running after the connection broke.
			("uncertain", _) | ("running", Some("uncertain")) => Some(Self::Disconnect),
			("failed", _) if result["stop_reason"] == "disconnected" => Some(Self::Disconnect),
			_ => None,
		}
	}

	/// A response and a congestion are separate facts of one Operation.
	const fn class(self) -> &'static str {
		match self {
			Self::Response => "response",
			Self::Throttle | Self::Disconnect => "congestion",
		}
	}

	pub(crate) const fn as_str(self) -> &'static str {
		match self {
			Self::Response => "response",
			Self::Throttle => "throttle",
			Self::Disconnect => "disconnect",
		}
	}
}

/// Persist an ACP execution observation so `queue_signals` feeds AIMD scaling
/// alongside `inference_attempts` (ADR 0252). An Operation that passes through
/// several states, such as history recovery, counts once per class.
pub(crate) async fn record_acp_signal(
	executor: impl Executor,
	tenant: &str,
	run_id: Uuid,
	operation: Uuid,
	kind: AcpSignalKind,
	retry_after: Option<std::time::Duration>,
) -> Result<()> {
	let observed_at = Utc::now();
	let retry_after_until = retry_after
		.and_then(|delay| Duration::from_std(delay).ok())
		.and_then(|delay| observed_at.checked_add_signed(delay));
	let (sql, values) = Query::insert()
		.into_table(Alias::new("external_agent_aimd_signals"))
		.columns(
			[
				"id",
				"tenant",
				"run_id",
				"kind",
				"retry_after_until",
				"observed_at",
			]
			.map(Alias::new),
		)
		.values_expr(vec![
			Expr::value(Uuid::new_v5(
				&ACP_SIGNAL_NAMESPACE,
				format!("{operation}:{}", kind.class()).as_bytes(),
			))
			.into(),
			Expr::value(tenant.to_owned()).into(),
			Expr::value(run_id).into(),
			Expr::value(kind.as_str()).into(),
			Expr::value(retry_after_until).into(),
			Expr::value(observed_at).into(),
		])
		.map_err(crate::Error::Internal)?
		.on_conflict(OnConflict::column(Alias::new("id")).do_nothing().to_owned())
		.build(PostgresQueryBuilder);
	executor.execute(&sql, convert_values(values)).await?;
	Ok(())
}

struct AcpThrottleRow {
	kind: String,
	observed_at: DateTime<Utc>,
	retry_after_until: Option<DateTime<Utc>>,
}
crate::native_record!(AcpThrottleRow {
	kind,
	observed_at,
	retry_after_until
});

/// `FROM <table> x JOIN task_executions r JOIN tasks t` restricted to the
/// trees of `items`, for statements that start at an attempt or a Run.
fn in_trees(
	statement: &mut reinhardt::query::SelectStatement,
	tenant: &str,
	items: &[Uuid],
	run_column: (&'static str, &'static str),
) {
	statement
		.join(
			JoinType::InnerJoin,
			TableRef::table_alias(Alias::new("task_executions"), Alias::new("r")),
			Condition::all()
				.add(Expr::col(("r", "id")).equals(run_column))
				.add(Expr::col(("r", "tenant")).equals(("a", "tenant"))),
		)
		.join(
			JoinType::InnerJoin,
			TableRef::table_alias(Alias::new("tasks"), Alias::new("t")),
			Condition::all()
				.add(Expr::col(("t", "id")).equals(("r", "task_id")))
				.add(Expr::col(("t", "tenant")).equals(("r", "tenant"))),
		)
		.and_where(Expr::col(("a", "tenant")).eq(Expr::value(tenant.to_owned())))
		.and_where(
			Expr::col(("t", "work_queue_item_task_id"))
				.is_in(items.iter().copied().map(Expr::value)),
		);
}

/// Recheck real capacity pressure before admitting another item without
/// consuming responses or advancing the scaling round.
pub(crate) async fn capacity_waiting(
	tx: &mut Transaction,
	tenant: &str,
	item_task_ids: &[Uuid],
) -> Result<bool> {
	if item_task_ids.is_empty() {
		return Ok(false);
	}
	let mut waits = Query::select();
	waits.limit(1);
	waits
		.expr_as(Expr::value(1_i64), Alias::new("present"))
		.from_as(Alias::new("execution_task_capacity_waits"), Alias::new("a"))
		.join(
			JoinType::InnerJoin,
			TableRef::table_alias(Alias::new("tasks"), Alias::new("t")),
			Condition::all()
				.add(Expr::col(("t", "id")).equals(("a", "task_id")))
				.add(Expr::col(("t", "tenant")).equals(("a", "tenant"))),
		)
		.and_where(Expr::col(("a", "tenant")).eq(Expr::value(tenant.to_owned())))
		.and_where(Expr::col(("a", "kind")).is_not_in(super::task_pods::waits::NON_PRESSURE_WAITS))
		.and_where(
			Expr::col(("t", "work_queue_item_task_id"))
				.is_in(item_task_ids.iter().copied().map(Expr::value)),
		);
	Ok(!rows::<Present>(&mut *tx, &waits).await?.is_empty())
}

/// The signals of the item Task trees `item_task_ids` of one queue, for the
/// window `(since, now]`.
///
/// - `responses` counts attempts the saved model response accepted in the window.
///   A closed attempt keeps its row and its `finished_at` for as long as its Run
///   lives, so a pass every 5 s counts each response once, except for a
///   response whose closing transaction began before `since` and committed
///   after the previous pass read, which is missed.
/// - `throttle` is the Throttle whose `Retry-After` ends last, else the newest,
///   among those recorded since `since` minus ten seconds and those whose
///   `Retry-After` has not ended.
/// - `capacity_waiting` is true while any item Task has a row in
///   `execution_task_capacity_waits` for a capacity reason. A return, placement backoff or
///   checkpoint retry holds no new queue work (#1503 decisions 11 and 12).
/// - `scheduling_delayed` is true for an item Run in `READY`, `THINKING` or
///   `TOOL_CALL`, not paused, no live lease, last written over 10 s ago, and
///   without a placement wait or a recovery retry still ahead. Waiting Runs are excluded as their
///   due time is decided by application logic, not by a column.
pub(crate) async fn queue_signals(
	tx: &mut Transaction,
	tenant: &str,
	item_task_ids: &[Uuid],
	since: DateTime<Utc>,
	now: DateTime<Utc>,
) -> Result<QueueSignalsRead> {
	if item_task_ids.is_empty() {
		return Ok(QueueSignalsRead::default());
	}
	let attempts = || {
		let mut statement = Query::select();
		statement.from_as(Alias::new("inference_attempts"), Alias::new("a"));
		in_trees(&mut statement, tenant, item_task_ids, ("a", "run_id"));
		statement
	};
	let mut responses = attempts();
	responses
		.expr_as(Expr::cust("COUNT(*)"), Alias::new("count"))
		.and_where(Expr::col(("a", "outcome")).eq(Expr::value("accepted")))
		.and_where(Expr::col(("a", "throttle_status")).is_null())
		.and_where(Expr::col(("a", "finished_at")).gt(Expr::value(since)))
		.and_where(Expr::col(("a", "finished_at")).lte(Expr::value(now)));
	let responses = rows::<Count>(&mut *tx, &responses)
		.await?
		.first()
		.map_or(0, |row| row.count);

	let acp_signals = || {
		let mut statement = Query::select();
		statement.from_as(Alias::new("external_agent_aimd_signals"), Alias::new("a"));
		in_trees(&mut statement, tenant, item_task_ids, ("a", "run_id"));
		statement
	};
	let mut acp_responses = acp_signals();
	acp_responses
		.expr_as(
			Func::count(Expr::col(("a", "id")).into()),
			Alias::new("count"),
		)
		.and_where(Expr::col(("a", "kind")).eq(Expr::value(AcpSignalKind::Response.as_str())))
		.and_where(Expr::col(("a", "observed_at")).gt(Expr::value(since)))
		.and_where(Expr::col(("a", "observed_at")).lte(Expr::value(now)));
	let acp_responses = rows::<Count>(&mut *tx, &acp_responses)
		.await?
		.first()
		.map_or(0, |row| row.count);
	let responses = responses.saturating_add(acp_responses);

	let mut throttles = attempts();
	throttles
		.column(("a", "throttle_status"))
		.column(("a", "throttled_at"))
		.column(("a", "retry_after_ms"))
		.and_where(Expr::col(("a", "throttle_status")).is_not_null())
		.cond_where(
			Condition::any()
				.add(Expr::col(("a", "throttled_at")).gt(Expr::value(since - THROTTLE_SLACK)))
				.add(Expr::cust_with_values(
					"a.throttled_at + a.retry_after_ms * interval '1 millisecond' > ?",
					[Expr::value(now)],
				)),
		)
		// The longest Retry-After decides, however many shorter ones came later.
		.order_by_expr_with_nulls(
			Expr::cust("a.throttled_at + a.retry_after_ms * interval '1 millisecond'"),
			Order::Desc,
			Some(NullOrdering::Last),
		)
		.order_by(("a", "throttled_at"), Order::Desc)
		.limit(1);
	let mut throttle_events: Vec<(DateTime<Utc>, ThrottleSignal)> =
		rows::<ThrottleRow>(&mut *tx, &throttles)
			.await?
			.into_iter()
			.map(|row| {
				(
					row.throttled_at,
					ThrottleSignal {
						status: u16::try_from(row.throttle_status).unwrap_or(429),
						retry_after_until: row
							.retry_after_ms
							.map(|ms| row.throttled_at + Duration::milliseconds(ms)),
					},
				)
			})
			.collect();

	let mut acp_throttles = acp_signals();
	acp_throttles
		.column(("a", "kind"))
		.column(("a", "observed_at"))
		.column(("a", "retry_after_until"))
		.and_where(Expr::col(("a", "kind")).is_in([
			AcpSignalKind::Throttle.as_str(),
			AcpSignalKind::Disconnect.as_str(),
		]))
		.cond_where(
			Condition::any()
				.add(Expr::col(("a", "observed_at")).gt(Expr::value(since - THROTTLE_SLACK)))
				.add(Expr::col(("a", "retry_after_until")).gt(Expr::value(now))),
		)
		.order_by_expr_with_nulls(
			Expr::col(("a", "retry_after_until")),
			Order::Desc,
			Some(NullOrdering::Last),
		)
		.order_by(("a", "observed_at"), Order::Desc)
		.limit(1);
	throttle_events.extend(
		rows::<AcpThrottleRow>(&mut *tx, &acp_throttles)
			.await?
			.into_iter()
			.map(|row| {
				(
					row.observed_at,
					ThrottleSignal {
						status: if row.kind == AcpSignalKind::Disconnect.as_str() {
							503
						} else {
							429
						},
						retry_after_until: row.retry_after_until,
					},
				)
			}),
	);
	// Sort oldest-first so `max_by_key` breaks ties in favor of the newest observation.
	throttle_events.sort_by_key(|(observed_at, _)| *observed_at);
	let throttle = throttle_events
		.into_iter()
		.map(|(_, signal)| signal)
		.max_by_key(|signal| signal.retry_after_until);

	let capacity_waiting = capacity_waiting(tx, tenant, item_task_ids).await?;

	let idle_since = now - SCHEDULING_DELAY;
	let prepared_placement = Query::select()
		.expr(Expr::value(1_i32))
		.from_as("core_operations", "op")
		.and_where(Expr::col(("op", "tenant")).equals(("a", "tenant")))
		.and_where(Expr::col(("op", "run_id")).equals(("a", "id")))
		.and_where(Expr::col(("op", "state")).eq(OperationState::Prepared.as_str()))
		.and_where(Expr::cust("op.result->'placement_wait' IS NOT NULL"))
		.to_owned();
	let mut delayed = Query::select();
	delayed
		.expr_as(Expr::cust("COUNT(*)"), Alias::new("count"))
		.from_as(Alias::new("task_executions"), Alias::new("a"))
		.join(
			JoinType::InnerJoin,
			TableRef::table_alias(Alias::new("tasks"), Alias::new("t")),
			Condition::all()
				.add(Expr::col(("t", "id")).equals(("a", "task_id")))
				.add(Expr::col(("t", "tenant")).equals(("a", "tenant"))),
		)
		.and_where(Expr::col(("a", "tenant")).eq(Expr::value(tenant.to_owned())))
		.and_where(
			Expr::col(("t", "work_queue_item_task_id"))
				.is_in(item_task_ids.iter().copied().map(Expr::value)),
		)
		.and_where(Expr::col(("a", "phase")).is_in(["READY", "THINKING", "TOOL_CALL"]))
		.and_where(Expr::cust("a.pending #> '{recovery,placement}' IS NULL"))
		.and_where(Expr::exists(prepared_placement).not())
		.and_where(Expr::col(("a", "control")).ne(Expr::value("PAUSED")))
		.and_where(
			Expr::exists(
				Query::select()
					.expr(Expr::value(1_i32))
					.from(Alias::new("run_leases"))
					.and_where(Expr::col(("run_leases", "run_id")).equals(("a", "id")))
					.and_where(Expr::col(("run_leases", "until")).gt(Expr::value(now)))
					.to_owned(),
			)
			.not(),
		)
		.and_where(Expr::col(("a", "updated_at")).lte(Expr::value(idle_since)))
		.cond_where(
			Condition::any()
				.add(Expr::cust("a.pending #>> '{recovery,retry,at}' IS NULL"))
				.add(Expr::cust_with_values(
					"(a.pending #>> '{recovery,retry,at}')::timestamptz <= ?",
					[Expr::value(idle_since)],
				)),
		);
	let scheduling_delayed = rows::<Count>(&mut *tx, &delayed)
		.await?
		.first()
		.is_some_and(|row| row.count > 0);

	Ok(QueueSignalsRead {
		responses: u32::try_from(responses).unwrap_or(u32::MAX),
		throttle,
		capacity_waiting,
		scheduling_delayed,
	})
}

#[cfg(test)]
mod tests {
	use super::AcpSignalKind::{self, Disconnect, Response, Throttle};
	use serde_json::{Value, json};

	#[rstest::rstest]
	#[case::finished("completed", json!({"status":"completed"}), Some(Response))]
	#[case::lost_files(
		"completed", json!({"status":"completed","artifacts_error":"digest"}), Some(Disconnect))]
	#[case::rate_limited("failed", json!({"status":"rate_limited"}), Some(Throttle))]
	#[case::allowance_after_the_prompt(
		"uncertain", json!({"status":"allowance_exhausted"}), Some(Throttle))]
	#[case::lost_connection("uncertain", json!({"status":"uncertain"}), Some(Disconnect))]
	#[case::history_recovery("running", json!({"status":"uncertain"}), Some(Disconnect))]
	#[case::lost_before_the_prompt(
		"failed", json!({"status":"failed","stop_reason":"disconnected"}), Some(Disconnect))]
	#[case::in_progress("running", json!({}), None)]
	#[case::signed_out("failed", json!({"status":"authentication_required"}), None)]
	#[case::missing_key("failed", json!({"status":"anthropic_api_key_required"}), None)]
	#[case::cancelled("cancelled", json!({"status":"cancelled"}), None)]
	fn an_operation_says_what_it_met(
		#[case] state: &str,
		#[case] result: Value,
		#[case] expected: Option<AcpSignalKind>,
	) {
		assert_eq!(AcpSignalKind::of(state, &result), expected);
	}
}
