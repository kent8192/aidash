//! Inference Attempts, their per-Run progress sequence and outcome markers.
//!
//! Writers run inside a caller-owned transaction that already holds the Run row
//! lock, so `progress_seq` allocation is serialized per Run without the event
//! journal's global advisory lock. Only the low-rate outcome markers are
//! journal events.
use crate::apps::execution::models::{
	event_records,
	inference::{InferenceAttempt, InferenceProgressRecord},
};
use crate::database::{
	lock_order::{self, LockKey, LockMode, LockResource, NonBlocking},
	native::{Decode, Executor},
};
use crate::{Error, Result};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::provider::progress::{
	InferenceAttemptId, InferenceProgress, InterruptionReason, MAX_PROGRESS_ITEM_BYTES,
	ProgressOutcome, RETENTION, STARTED_EVENT,
};
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Model, execution::convert_values};
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, Func, IntoIden, JoinType, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder, SimpleExpr,
};
use serde_json::{Value, json};
use uuid::Uuid;

pub(crate) const STARTED: &str = "started";
pub(crate) const TEXT: &str = "text";
pub(crate) const TOOL_CALL: &str = "tool_call";
pub(crate) const OUTCOME: &str = "outcome";

/// Attempts pruned per maintenance pass.
const PRUNE_BATCH: u64 = 64;
/// Runs whose orphaned attempts are closed per maintenance pass.
const ORPHAN_BATCH: u64 = 64;
/// How long one append of progress waits for the Run row. It is well inside
/// `APPEND_TIMEOUT`, so an append its attempt no longer wants leaves PostgreSQL
/// before that limit, whoever holds the row.
const PROGRESS_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
/// The database renders stored JSON with separators the compact encoder omits.
const STORAGE_MARGIN: usize = 64;

/// Durable identity of the Run that owns an attempt, read under its row lock.
pub(crate) struct RunTarget {
	pub id: Uuid,
	pub task_id: Uuid,
	pub thread_id: Uuid,
	pub node: String,
	pub home_node: String,
	pub control: String,
}
crate::native_record!(RunTarget {
	id,
	task_id,
	thread_id,
	node,
	home_node,
	control
});

impl RunTarget {
	/// Whether the Run's Home is its own executing Node in `deployment`.
	pub fn is_local(&self, deployment: &str) -> bool {
		aidash_domain::nodes::is_home(&self.home_node, deployment, &self.node)
	}

	/// Interrupted reason for an attempt whose worker no longer owns the Run.
	fn orphan_outcome(&self) -> ProgressOutcome {
		ProgressOutcome::Interrupted(if self.control == "CANCELLED" {
			InterruptionReason::Cancelled
		} else {
			InterruptionReason::LeaseLost
		})
	}
}

/// A stored progress row with its attempt's outcome, as delivered to streams.
pub(crate) struct ProgressRow {
	pub seq: i64,
	pub attempt_id: Uuid,
	pub kind: String,
	pub item: Value,
	pub created_at: DateTime<Utc>,
	pub outcome: Option<String>,
}
crate::native_record!(ProgressRow {
	seq,
	attempt_id,
	kind,
	item,
	created_at,
	outcome
});

struct PendingAttempt {
	id: Uuid,
}
crate::native_record!(PendingAttempt { id });

struct AppendCursor {
	last_seq: i64,
}
crate::native_record!(AppendCursor { last_seq });

struct OrphanedRun {
	id: Uuid,
}
crate::native_record!(OrphanedRun { id });

struct NextSeq {
	next: i64,
}
crate::native_record!(NextSeq { next });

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

async fn execute(
	tx: &mut dyn TransactionExecutor,
	statement: &impl QueryStatementBuilder,
) -> Result<u64> {
	let (sql, values) = statement.build(PostgresQueryBuilder);
	Ok(tx
		.execute(&sql, convert_values(values))
		.await?
		.rows_affected)
}

fn outcome_columns(outcome: ProgressOutcome) -> (&'static str, Option<&'static str>) {
	match outcome {
		ProgressOutcome::Accepted => ("accepted", None),
		ProgressOutcome::Discarded => ("discarded", None),
		ProgressOutcome::Interrupted(reason) => ("interrupted", Some(reason.as_str())),
	}
}

/// Read the Run that owns attempts. Writers call it under the Run row lock.
pub(crate) async fn target(executor: impl Executor, run: Uuid) -> Result<RunTarget> {
	rows::<RunTarget>(
		executor,
		Query::select()
			.columns(["id", "task_id", "thread_id", "node", "home_node", "control"].map(Alias::new))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run))),
	)
	.await?
	.pop()
	.ok_or_else(|| Error::NotFound("run".into()))
}

async fn next_seq(tx: &mut dyn TransactionExecutor, run: Uuid) -> Result<i64> {
	let next = rows::<NextSeq>(
		&mut *tx,
		Query::select()
			.expr_as(
				Func::coalesce(vec![
					Func::max(Expr::col("last_seq").into()),
					Expr::value(0_i64).into(),
				])
				.add(Expr::value(1_i64)),
				Alias::new("next"),
			)
			.from(Alias::new(InferenceAttempt::table_name()))
			.and_where(Expr::col("run_id").eq(Expr::value(run))),
	)
	.await?;
	Ok(next.first().map_or(1, |row| row.next))
}

async fn insert_row(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	seq: i64,
	attempt: Uuid,
	kind: &str,
	item: Value,
) -> Result<()> {
	execute(
		tx,
		Query::insert()
			.into_table(Alias::new(InferenceProgressRecord::table_name()))
			.columns(
				[
					"run_id",
					"seq",
					"attempt_id",
					"kind",
					"item",
					"created_at",
					"tenant",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value(run))
					.expr(Expr::value(seq))
					.expr(Expr::value(attempt))
					.expr(Expr::value(kind))
					.expr(Expr::value(item).cast_as("jsonb"))
					.expr(Expr::current_timestamp())
					.expr(crate::database::scope::tenant_of(
						"task_executions",
						"id",
						run,
					))
					.to_owned(),
			),
	)
	.await?;
	Ok(())
}

async fn marker(
	tx: &mut dyn TransactionExecutor,
	node: &str,
	run: &RunTarget,
	attempt: Uuid,
	kind: &str,
	reason: Option<&str>,
) -> Result<()> {
	let mut data = json!({
		"run_id": run.id,
		"task_id": run.task_id,
		"thread_id": run.thread_id,
		"attempt_id": attempt,
	});
	if let Some(reason) = reason {
		data["reason"] = json!(reason);
	}
	// The same thread rule as the Run's own events keeps run-scoped visibility.
	event_records::append_run(
		tx,
		run.id,
		run.is_local(node).then_some(run.thread_id),
		kind,
		data,
	)
	.await
}

/// Write the single outcome of a pending attempt. Returns false when the
/// attempt already has one; outcomes never change.
async fn close(
	tx: &mut dyn TransactionExecutor,
	node: &str,
	run: &RunTarget,
	attempt: Uuid,
	outcome: ProgressOutcome,
) -> Result<bool> {
	let seq = next_seq(tx, run.id).await?;
	let (name, reason) = outcome_columns(outcome);
	let closed = execute(
		tx,
		Query::update()
			.table(Alias::new(InferenceAttempt::table_name()))
			.value_expr(Alias::new("outcome"), Expr::value(name))
			.value_expr(Alias::new("reason"), Expr::value(reason.map(str::to_owned)))
			.value_expr(Alias::new("finished_at"), Expr::current_timestamp())
			.value_expr(Alias::new("last_seq"), Expr::value(seq))
			.and_where(Expr::col("id").eq(Expr::value(attempt)))
			.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
			.and_where(Expr::col("outcome").is_null()),
	)
	.await?;
	if closed != 1 {
		return Ok(false);
	}
	insert_row(tx, run.id, seq, attempt, OUTCOME, json!(outcome)).await?;
	marker(tx, node, run, attempt, outcome.event_kind(), reason).await?;
	Ok(true)
}

/// Close every pending attempt of a Run that its worker can no longer finish.
/// `None` derives the reason from Run control. Returns the outcomes written.
pub(crate) async fn close_pending(
	tx: &mut dyn TransactionExecutor,
	node: &str,
	run: Uuid,
	outcome: Option<ProgressOutcome>,
) -> Result<Vec<ProgressOutcome>> {
	// close_pending runs after run_inbox_heads (3500) in save_run_fenced and
	// settle::step; keep this acquire non-blocking.
	let pending = lock_order::queries::query_all_as::<PendingAttempt>(
		&mut *tx,
		LockResource::InferenceAttempts,
		vec![LockKey::All],
		LockMode::Update,
		Some(NonBlocking::Nowait),
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new(InferenceAttempt::table_name()))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("outcome").is_null())
			.order_by(Alias::new("id"), Order::Asc)
			.to_owned(),
		Some("id"),
	)
	.await?;
	if pending.is_empty() {
		return Ok(Vec::new());
	}
	let target = target(&mut *tx, run).await?;
	let outcome = outcome.unwrap_or_else(|| target.orphan_outcome());
	let mut closed = Vec::new();
	for attempt in pending {
		if close(tx, node, &target, attempt.id, outcome).await? {
			closed.push(outcome);
		}
	}
	Ok(closed)
}

/// Close pending attempts only after fencing both the Run and any lease
/// renewal. The next start closes them too, but a paused
/// Run is not scheduled, so its worker's lapse would otherwise leave them open.
pub(crate) async fn close_orphans(
	tx: &mut dyn TransactionExecutor,
	node: &str,
) -> Result<Vec<ProgressOutcome>> {
	let attempts = Alias::new(InferenceAttempt::table_name());
	let runs = lock_order::queries::query_all_as::<OrphanedRun>(
		&mut *tx,
		LockResource::TaskExecutions,
		vec![LockKey::All],
		LockMode::Update,
		Some(NonBlocking::SkipLocked),
		Query::select()
			.column((Alias::new("task_executions"), Alias::new("id")))
			.from(Alias::new("task_executions"))
			.and_where(crate::apps::execution::models::RunLease::open(
				"task_executions",
			))
			.and_where(Expr::exists(
				Query::select()
					.expr(Expr::value(1_i64))
					.from(attempts.clone())
					.and_where(
						Expr::col((attempts.clone(), Alias::new("run_id")))
							.equals((Alias::new("task_executions"), Alias::new("id"))),
					)
					.and_where(Expr::col((attempts, Alias::new("outcome"))).is_null())
					.to_owned(),
			))
			.order_by(
				(Alias::new("task_executions"), Alias::new("id")),
				Order::Asc,
			)
			.limit(ORPHAN_BATCH)
			.to_owned(),
		Some("id"),
	)
	.await?;
	let mut closed = Vec::new();
	for run in runs {
		if crate::apps::execution::models::RunLease::lock_quiescent(tx, run.id).await? {
			closed.extend(close_pending(tx, node, run.id, None).await?);
		}
	}
	Ok(closed)
}

/// Record a pending attempt with its `started` row and marker, after closing any
/// attempt left pending by a lost lease.
pub(crate) async fn start(
	tx: &mut dyn TransactionExecutor,
	node: &str,
	run: Uuid,
	token: Uuid,
	attempt: InferenceAttemptId,
) -> Result<Vec<ProgressOutcome>> {
	let orphans = close_pending(
		tx,
		node,
		run,
		Some(ProgressOutcome::Interrupted(InterruptionReason::LeaseLost)),
	)
	.await?;
	let target = target(&mut *tx, run).await?;
	let seq = next_seq(tx, run).await?;
	execute(
		tx,
		Query::insert()
			.into_table(Alias::new(InferenceAttempt::table_name()))
			.columns(
				[
					"id",
					"run_id",
					"usage_attempt",
					"model_call_id",
					"first_seq",
					"last_seq",
					"started_at",
					"tenant",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::value(attempt.0))
					.expr(Expr::value(run))
					.expr(Expr::value(token))
					.expr(Expr::subquery(
						Query::select()
							.column(Alias::new("model_call_id"))
							.from(Alias::new("inference_usage"))
							.and_where(Expr::col("attempt_id").eq(Expr::value(attempt.0)))
							.and_where(Expr::col("run_id").eq(Expr::value(run)))
							.to_owned(),
					))
					.expr(Expr::value(seq))
					.expr(Expr::value(seq))
					.expr(Expr::current_timestamp())
					.expr(crate::database::scope::tenant_of(
						"task_executions",
						"id",
						run,
					))
					.to_owned(),
			),
	)
	.await?;
	insert_row(
		tx,
		run,
		seq,
		attempt.0,
		STARTED,
		json!({"outcome": "pending"}),
	)
	.await?;
	marker(tx, node, &target, attempt.0, STARTED_EVENT, None).await?;
	Ok(orphans)
}

/// Split oversized text so each stored item stays within the row bound. Other
/// items larger than the bound are display-only and are dropped.
fn bounded(batch: &[InferenceProgress]) -> Vec<(&'static str, Value)> {
	let limit = MAX_PROGRESS_ITEM_BYTES - STORAGE_MARGIN;
	let mut items = Vec::with_capacity(batch.len());
	for progress in batch {
		match progress {
			InferenceProgress::Text { text } => {
				// PostgreSQL JSON cannot store NUL; it is never meaningful display text.
				let overhead = r#"{"type":"text","text":""}"#.len();
				let mut chunk = String::new();
				let mut size = overhead;
				for c in text.chars().filter(|c| *c != '\0') {
					let width = match c {
						'"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
						c if (c as u32) < 0x20 => 6,
						c => c.len_utf8(),
					};
					if size + width > limit {
						items.push((
							TEXT,
							json!(InferenceProgress::Text {
								text: std::mem::take(&mut chunk)
							}),
						));
						size = overhead;
					}
					chunk.push(c);
					size += width;
				}
				if !chunk.is_empty() {
					items.push((TEXT, json!(InferenceProgress::Text { text: chunk })));
				}
			}
			InferenceProgress::ToolCall { .. } => {
				let mut item = json!(progress);
				// A provider-supplied id or name is display-only here; `jsonb`
				// cannot store a NUL, so never let one fail the Run (#1373).
				aidash_domain::provider::strip_nul(&mut item);
				if item.to_string().len() <= limit {
					items.push((TOOL_CALL, item));
				} else {
					tracing::debug!("oversized tool-call progress dropped");
				}
			}
		}
	}
	items
}

/// Append progress to a pending attempt at the Run's next `progress_seq` values.
pub(crate) async fn append(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	attempt: InferenceAttemptId,
	batch: &[InferenceProgress],
) -> Result<()> {
	// The caller already fenced the Run. Its sequence cannot advance while
	// we lock the pending attempt, whose presence guarantees a non-null MAX.
	// orm-query-exception: Project the Run-wide maximum under the attempt row lock.
	let last_seq = Query::select()
		.expr(Func::max(Expr::col("last_seq").into()))
		.from(Alias::new(InferenceAttempt::table_name()))
		.and_where(Expr::col("run_id").eq(Expr::value(run)))
		.to_owned();
	let pending = lock_order::queries::query_all_as::<AppendCursor>(
		&mut *tx,
		LockResource::InferenceAttempts,
		vec![LockKey::Uuid(attempt.0)],
		LockMode::Update,
		None,
		// orm-query-exception: Lock the pending attempt and read the sequence in one statement.
		Query::select()
			.expr_as(Expr::subquery(last_seq), Alias::new("last_seq"))
			.from(Alias::new(InferenceAttempt::table_name()))
			.and_where(Expr::col("id").eq(Expr::value(attempt.0)))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("outcome").is_null())
			.to_owned(),
		None,
	)
	.await?;
	let Some(cursor) = pending.first() else {
		return Err(Error::Conflict("inference attempt is not pending".into()));
	};
	let items = bounded(batch);
	if items.is_empty() {
		return Ok(());
	}
	let mut seq = match cursor.last_seq.checked_add(1) {
		Some(next) => next,
		// Preserve PostgreSQL's bigint overflow error only for a nonempty batch.
		None => next_seq(tx, run).await?,
	};
	for (kind, item) in items {
		insert_row(tx, run, seq, attempt.0, kind, item).await?;
		seq += 1;
	}
	execute(
		tx,
		Query::update()
			.table(Alias::new(InferenceAttempt::table_name()))
			.value_expr(Alias::new("last_seq"), Expr::value(seq - 1))
			.and_where(Expr::col("id").eq(Expr::value(attempt.0))),
	)
	.await?;
	Ok(())
}

/// Close one attempt without an Accepted Response. A closed attempt is unchanged.
pub(crate) async fn finish(
	tx: &mut dyn TransactionExecutor,
	node: &str,
	run: Uuid,
	attempt: InferenceAttemptId,
	outcome: ProgressOutcome,
) -> Result<bool> {
	if outcome == ProgressOutcome::Accepted {
		return Err(Error::Invalid(
			"only the saved model response accepts an inference attempt".into(),
		));
	}
	let target = target(&mut *tx, run).await?;
	close(tx, node, &target, attempt.0, outcome).await
}

pub(crate) async fn accept_sampling(
	tx: &mut dyn TransactionExecutor,
	node: &str,
	run: Uuid,
	attempt: InferenceAttemptId,
) -> Result<()> {
	let target = target(&mut *tx, run).await?;
	close(tx, node, &target, attempt.0, ProgressOutcome::Accepted).await?;
	Ok(())
}

/// Delete text and tool-call rows of attempts finished longer than the retention
/// window ago. `started` and `outcome` rows live as long as the Run.
pub(crate) async fn prune(tx: &mut dyn TransactionExecutor) -> Result<u64> {
	let retention = Expr::value(format!("{} seconds", RETENTION.as_secs())).cast_as("interval");
	let due = lock_order::queries::query_all_as::<PendingAttempt>(
		&mut *tx,
		LockResource::InferenceAttempts,
		vec![LockKey::All],
		LockMode::Update,
		Some(NonBlocking::SkipLocked),
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new(InferenceAttempt::table_name()))
			.and_where(Expr::col("outcome").is_not_null())
			.and_where(Expr::col("pruned_at").is_null())
			.and_where(
				SimpleExpr::from(Expr::col("finished_at"))
					.lt(Expr::current_timestamp().sub(retention)),
			)
			.order_by(Alias::new("finished_at"), Order::Asc)
			.order_by(Alias::new("id"), Order::Asc)
			.limit(PRUNE_BATCH)
			.to_owned(),
		Some("id"),
	)
	.await?;
	if due.is_empty() {
		return Ok(0);
	}
	let ids: Vec<Uuid> = due.into_iter().map(|attempt| attempt.id).collect();
	execute(
		tx,
		Query::delete()
			.from_table(Alias::new(InferenceProgressRecord::table_name()))
			.and_where(Expr::col("attempt_id").is_in(ids.iter().copied().map(Expr::value)))
			.and_where(Expr::col("kind").is_in([TEXT, TOOL_CALL])),
	)
	.await?;
	execute(
		tx,
		Query::update()
			.table(Alias::new(InferenceAttempt::table_name()))
			.value_expr(Alias::new("pruned_at"), Expr::current_timestamp())
			.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value))),
	)
	.await?;
	Ok(ids.len() as u64)
}

/// Rows after `after` in `progress_seq` order, each with its attempt's outcome.
pub(crate) async fn page(
	executor: impl Executor,
	run: Uuid,
	after: i64,
	limit: u64,
) -> Result<Vec<ProgressRow>> {
	rows(
		executor,
		Query::select()
			.column((Alias::new("p"), Alias::new("seq")))
			.column((Alias::new("p"), Alias::new("attempt_id")))
			.column((Alias::new("p"), Alias::new("kind")))
			.column((Alias::new("p"), Alias::new("item")))
			.column((Alias::new("p"), Alias::new("created_at")))
			.column((Alias::new("a"), Alias::new("outcome")))
			.from_as(
				Alias::new(InferenceProgressRecord::table_name()),
				Alias::new("p"),
			)
			.join(
				JoinType::InnerJoin,
				reinhardt::query::TableRef::table_alias(
					Alias::new(InferenceAttempt::table_name()),
					Alias::new("a"),
				),
				Expr::col((Alias::new("a"), Alias::new("id")))
					.equals((Alias::new("p"), Alias::new("attempt_id"))),
			)
			.and_where(Expr::col((Alias::new("p"), Alias::new("run_id"))).eq(Expr::value(run)))
			.and_where(Expr::col((Alias::new("p"), Alias::new("seq"))).gt(Expr::value(after)))
			.order_by((Alias::new("p"), Alias::new("seq")), Order::Asc)
			.limit(limit),
	)
	.await
}

struct Bounds {
	first_seq: Option<i64>,
	pending: bool,
}
crate::native_record!(Bounds { first_seq, pending });

/// The latest attempt's first sequence and whether an attempt is still pending.
pub(crate) async fn bounds(executor: impl Executor, run: Uuid) -> Result<(Option<i64>, bool)> {
	let found = rows::<Bounds>(
		executor,
		Query::select()
			.expr_as(
				Func::max(Expr::col("first_seq").into()),
				Alias::new("first_seq"),
			)
			.expr_as(
				Func::coalesce(vec![
					SimpleExpr::FunctionCall(
						"bool_or".into_iden(),
						vec![Expr::col("outcome").is_null()],
					),
					Expr::value(false).into(),
				]),
				Alias::new("pending"),
			)
			.from(Alias::new(InferenceAttempt::table_name()))
			.and_where(Expr::col("run_id").eq(Expr::value(run))),
	)
	.await?;
	Ok(found
		.into_iter()
		.next()
		.map_or((None, false), |row| (row.first_seq, row.pending)))
}

/// Count interruptions the server writes itself; the harness counts its own.
pub(crate) fn record_interruptions(closed: &[ProgressOutcome]) {
	for outcome in closed {
		if *outcome != ProgressOutcome::Accepted {
			metrics::counter!("aidash_inference_interruptions_total", "reason" => outcome.reason())
				.increment(1);
		}
	}
}

async fn fence(tx: &mut dyn TransactionExecutor, run: Uuid, token: Uuid) -> Result<()> {
	if crate::apps::execution::models::Run::hold_worker_lease(tx, run, token).await? {
		Ok(())
	} else {
		Err(Error::Conflict("worker lease lost".into()))
	}
}

/// Patch only the admission proof and its rolling-upgrade capability. A
/// previous worker may already have persisted the requirement during recovery.
fn main_attempt_marker(attempt: InferenceAttemptId, included: i64) -> SimpleExpr {
	let required = json!([aidash_domain::run_state::PersistedCapability::MainInference]);
	SimpleExpr::CustomWithExpr(
		concat!(
			"jsonb_set(jsonb_set(pending, '{recovery}', ",
			"COALESCE(NULLIF(pending->'recovery', 'null'::jsonb), '{}'::jsonb) ",
			"|| jsonb_build_object('main_inference', ?::jsonb), true), ",
			"'{requires}', CASE WHEN pending->'requires' @> ?::jsonb THEN pending->'requires' ",
			"ELSE COALESCE(NULLIF(pending->'requires', 'null'::jsonb), '[]'::jsonb) || ?::jsonb END, true)"
		)
		.to_owned(),
		vec![
			Expr::value(json!([attempt.0, included])).into(),
			Expr::value(required.clone()).into(),
			Expr::value(required).into(),
		],
	)
}

impl crate::store::Store {
	pub async fn start_inference(
		&self,
		scope: &TenancyScope,
		run: Uuid,
		token: Uuid,
		attempt: InferenceAttemptId,
	) -> Result<()> {
		self.start_inference_with_input(scope, run, token, attempt, None)
			.await
	}
	pub(super) async fn start_inference_with_input(
		&self,
		scope: &TenancyScope,
		run: Uuid,
		token: Uuid,
		attempt: InferenceAttemptId,
		included_input_seq: Option<i64>,
	) -> Result<()> {
		let store = self.clone();
		let scope = scope.clone();
		let orphans = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						fence(tx.as_mut(), run, token).await?;
						// A replacement worker can still identify the attempt after the
						// progress sweeper closes it. Do not copy this field into the live
						// worker's Run: its ordinary response save consumes it atomically.
						if let Some(seq) = included_input_seq {
							let marker = main_attempt_marker(attempt, seq);
							lock_order::execute_update_for_mode(
								tx.as_mut(),
								LockResource::TaskExecutions,
								vec![LockKey::Uuid(run)],
								LockMode::NoKeyUpdate,
								true,
								|update| {
									update
										.value_expr(Alias::new("pending"), marker)
										.and_where(Expr::col("id").eq(Expr::value(run)));
								},
							)
							.await?;
						}
						start(tx.as_mut(), store.deployment.as_str(), run, token, attempt).await
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value?;
		record_interruptions(&orphans);
		Ok(())
	}

	pub async fn append_inference_progress(
		&self,
		scope: &TenancyScope,
		run: Uuid,
		token: Uuid,
		attempt: InferenceAttemptId,
		batch: &[InferenceProgress],
	) -> Result<()> {
		let store = self.clone();
		let scope = scope.clone();
		let batch = batch.to_vec();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						// A closed attempt drops this append. PostgreSQL keeps a
						// backend that waits for a lock until the wait ends, so
						// the wait ends on the server too.
						crate::database::authority_change::limit_locks(
							tx.as_mut(),
							PROGRESS_LOCK_WAIT,
						)
						.await?;
						fence(tx.as_mut(), run, token).await?;
						append(tx.as_mut(), run, attempt, &batch).await
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}

	pub async fn finish_inference(
		&self,
		scope: &TenancyScope,
		run: Uuid,
		token: Uuid,
		attempt: InferenceAttemptId,
		outcome: ProgressOutcome,
	) -> Result<()> {
		let store = self.clone();
		let scope = scope.clone();
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| {
						fence(tx.as_mut(), run, token).await?;
						finish(
							tx.as_mut(),
							store.deployment.as_str(),
							run,
							attempt,
							outcome,
						)
						.await
					})
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value?;
		Ok(())
	}

	/// After a stale response rolls back, close its attempt as discarded under
	/// the same lease. A lost lease leaves it to orphan closure.
	pub(crate) async fn discard_stale_inference(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		run: Uuid,
		token: Uuid,
	) {
		// Bookkeeping for a response already found stale: it runs before the
		// step acknowledges the Stale, and must not be refused for it (ADR 0153).
		let result = crate::database::visibility::exempt(async {
			let closed = self
				.pool
				.scoped_with(outside, scope, async |tx| {
					fence(tx.as_mut(), run, token).await?;
					close_pending(
						tx.as_mut(),
						self.deployment.as_str(),
						run,
						Some(ProgressOutcome::Discarded),
					)
					.await
				})
				.await?;
			record_interruptions(&closed);
			Ok::<_, Error>(())
		})
		.await;
		if let Err(error) = result {
			tracing::warn!(run_id = %run, %error, "stale inference attempt left for orphan closure");
		}
	}

	/// One bounded pass closing attempts no worker can finish. Returns the
	/// number of attempts closed.
	pub async fn close_orphaned_inference(&self) -> Result<usize> {
		crate::database::run_owner(crate::database::run_root(async |outside| {
			let store = self.clone();
			let scope = TenancyScope::Deployment(DeploymentScopeReason::Retention);
			let closed = crate::database::provider_io::try_isolated_root_scoped(move |outside| {
				Box::pin(async move {
					store
						.pool
						.scoped_with(outside, &scope, async |tx| {
							close_orphans(tx.as_mut(), store.deployment.as_str()).await
						})
						.await
				})
			})
			.await
			.map_err(|_| Error::Conflict("node is draining".into()))?
			.value?;
			record_interruptions(&closed);
			Ok(closed.len() + super::model_calls::recover_auxiliary(outside, self).await?)
		}))
		.await
	}

	/// One bounded retention pass. Returns the number of attempts pruned.
	pub async fn prune_inference_progress(&self) -> Result<u64> {
		let store = self.clone();
		let scope = TenancyScope::Deployment(DeploymentScopeReason::Retention);
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				store
					.pool
					.scoped_with(outside, &scope, async |tx| prune(tx.as_mut()).await)
					.await
			})
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?
		.value
	}

	pub(crate) async fn inference_page(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		run: Uuid,
		after: i64,
		limit: u64,
	) -> Result<Vec<ProgressRow>> {
		page(self.pool.in_scope_with(outside, scope), run, after, limit).await
	}

	pub(crate) async fn inference_bounds(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		run: Uuid,
	) -> Result<(Option<i64>, bool)> {
		bounds(self.pool.in_scope_with(outside, scope), run).await
	}

	/// Poll only the pending attempt. The opening cursor still needs the latest first sequence.
	pub(crate) async fn inference_pending(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		run: Uuid,
	) -> Result<bool> {
		// orm-query-exception: Project EXISTS on the tenancy-scoped native executor.
		let pending = Query::select()
			.expr(Expr::val(1))
			.from(Alias::new(InferenceAttempt::table_name()))
			.and_where(Expr::col("run_id").eq(Expr::cust("$1")))
			.and_where(Expr::col("outcome").is_null())
			.to_owned();
		crate::database::native::query_scalar(
			&Query::select()
				.expr(Expr::exists(pending))
				.to_string(PostgresQueryBuilder),
		)
		.bind(run)
		.scalar_one(self.pool.in_scope_with(outside, scope))
		.await
	}

	pub(crate) async fn inference_run(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		run: Uuid,
	) -> Result<RunTarget> {
		target(self.pool.in_scope_with(outside, scope), run).await
	}
}
