//! Native transactions retain eligibility locks, DB time, CAS fences and repair events.
use crate::apps::execution::models::RunLease;
use crate::apps::execution::{
	models::{InferenceUsage, Run as RunRecord},
	repositories::store::run_state::run_unblocked,
};
use crate::{Error, Result};
use aidash_application::ports::activation::{Approval, RecoveryCursor, SchedulingScope};
use aidash_domain::{
	Run, RunMetadata, RunState, TaskStatus,
	run_state::{PersistedCapability, RawRun, TerminalCause, TerminalKind, WaitKind},
	settlement::{ApplicationFailureCode, BoundaryFailure},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::backends::{QueryValue, Row, TransactionExecutor};
use reinhardt::db::orm::{QueryRow, execution::convert_values};
use reinhardt::query::{
	Alias, BinOper, ColumnRef, Condition, Expr, ExprTrait, Func, IntoIden, LockBehavior, LockType,
	Order, PostgresQueryBuilder, Query, QueryStatementBuilder, SelectStatement, SimpleExpr,
	types::{OrderExpr, PgBinOper, WindowStatement},
};
use serde_json::json;
use uuid::Uuid;

pub(crate) trait Executor: Send {
	fn executor(&mut self) -> &mut dyn TransactionExecutor;
}
impl Executor for Box<dyn TransactionExecutor> {
	fn executor(&mut self) -> &mut dyn TransactionExecutor {
		self.as_mut()
	}
}
impl Executor for &mut dyn TransactionExecutor {
	fn executor(&mut self) -> &mut dyn TransactionExecutor {
		*self
	}
}
pub(crate) struct Scope<E> {
	pub tx: E,
	/// What the leasing worker advertises; production passes `PersistedCapability::supported()`.
	pub capabilities: &'static [PersistedCapability],
	/// This process reached the database again within the last lease period (#786).
	pub holds_recoveries: bool,
	/// Tracks the savepoint wrapping a single-candidate `FOR UPDATE SKIP LOCKED`
	/// probe so a lost `RunLease::take` releases the lock immediately.
	pub candidate_savepoint: bool,
}

const CANDIDATE_SAVEPOINT: &str = "activation_candidate";

pub(crate) fn raw(row: Row) -> Result<RawRun> {
	let native: RunRecord = serde_json::from_value(QueryRow::from_backend_row(row).data)?;
	let mut data = serde_json::to_value(native)?;
	Ok(RawRun {
		metadata: serde_json::from_value(data.clone())?,
		context: data["context"].take(),
		pending: data["pending"].take(),
	})
}

fn approval(row: Row) -> Result<Approval> {
	Ok(Approval {
		state: row.get("state").map_err(FrameworkError::from)?,
		expires_at: if matches!(row.data.get("expires_at"), Some(QueryValue::Null)) {
			None
		} else {
			Some(row.get("expires_at").map_err(FrameworkError::from)?)
		},
	})
}

/// Keeps Runs whose stored requirement (see `StateRequirements`) the worker's capabilities
/// cover. Reads the envelope's `requires` only, so the state is not decoded. Only a
/// well-formed list of names is filtered: a malformed one stays visible so decoding rejects
/// it and the Run reaches invalid-state repair instead of waiting for a worker forever.
pub(crate) fn requirements_covered(capabilities: &[PersistedCapability]) -> Condition {
	let requires = || {
		Expr::col(Alias::new("pending")).binary(
			BinOper::PgOperator(PgBinOper::JsonGetByIndex),
			Expr::value("requires"),
		)
	};
	let names: Vec<&str> = capabilities.iter().map(|c| c.name()).collect();
	Condition::any()
		.add(requires().is_null())
		.add(
			SimpleExpr::FunctionCall("jsonb_typeof".into_iden(), vec![requires()])
				.ne(Expr::value("array")),
		)
		.add(SimpleExpr::FunctionCall(
			"jsonb_path_exists".into_iden(),
			vec![
				requires(),
				Expr::value(r#"$[*] ? (@.type() != "string")"#).cast_as(Alias::new("jsonpath")),
			],
		))
		.add(requires().binary(
			BinOper::PgOperator(PgBinOper::Contained),
			Expr::value(json!(names)).into(),
		))
}

/// Runs this worker may select: a cancelled Run regardless of its requirement, because
/// `activation::lease` finishes a cancellation without loading the state, and any other
/// Run only when its requirement is covered.
fn selectable_by(capabilities: &[PersistedCapability]) -> Condition {
	Condition::any()
		.add(run_unblocked())
		.add(requirements_covered(capabilities))
}

/// Runs no live lease holds that are runnable now, before the capability filter.
fn leasable() -> SelectStatement {
	Query::select()
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
		.and_where(Expr::col("control").ne(Expr::value("PAUSED")))
		.and_where(Expr::col("revision").lt(Expr::value(i64::MAX - 2)))
		.and_where(RunLease::open("task_executions"))
		// A Run in Settle Wait belongs to its Card Writer, even when cancelled
		// (#1847, ADR 0222).
		.and_where(Expr::cust(
			"task_executions.causes->'current_wait'->>'kind' IS DISTINCT FROM 'settle'",
		))
		.to_owned()
}

/// How many Runs one candidate scan offers `activation::lease`.
const CANDIDATE_LIMIT: u64 = 128;

/// The leasable Runs with their claim rank: the position in their Card's own line, oldest
/// first. A Card is one top-level Thread; a Run in a nested Thread counts for the Card its
/// Thread points to, and every other Run (a Duty's, a Scratch Thread's) is the only member
/// of its own Thread's line. Ordering by `rn` before `updated_at` makes the oldest Run of
/// every Card come before the second-oldest Run of any Card, so one Card with a long line
/// of Runs cannot hold the workers back from the others (#1403). Fair share is claim order,
/// not a cap: when only one Card has Runs, all of them are still claimed in turn.
fn ranked(capabilities: &[PersistedCapability]) -> SelectStatement {
	let card = Expr::cust(
		"COALESCE((SELECT card_thread_id FROM threads WHERE threads.id = task_executions.thread_id), task_executions.thread_id)",
	);
	let line = WindowStatement {
		partition_by: vec![card.into()],
		order_by: vec![
			OrderExpr::new(Alias::new("updated_at")),
			OrderExpr::new(Alias::new("id")),
		],
		frame: None,
	};
	let mut ranked = leasable();
	ranked
		.column(Alias::new("id"))
		.column(Alias::new("updated_at"))
		.expr_as(Expr::row_number().over(line), Alias::new("rn"))
		.cond_where(selectable_by(capabilities));
	ranked
}

/// Unlocked page of the fair claim order (#1403). `activation::lease` checks
/// `due()` without holding row locks so un-due WAITING Runs never block
/// concurrent writers such as Work Queue `lock_for_queue` (#2001). Only the
/// single candidate chosen to be leased or repaired acquires a row lock via
/// `Scope::lock_candidate`.
fn fair_page(capabilities: &[PersistedCapability], cursor: RecoveryCursor) -> SelectStatement {
	let fair = ranked(capabilities);
	let mut offered = Query::select();
	offered
		.column(Alias::new("id"))
		.column(Alias::new("updated_at"))
		.column(Alias::new("rn"))
		.from(Alias::new("fair"))
		.order_by(Alias::new("rn"), Order::Asc)
		.order_by(Alias::new("updated_at"), Order::Asc)
		.order_by(Alias::new("id"), Order::Asc)
		.limit(CANDIDATE_LIMIT);
	if let Some((at, id)) = cursor {
		let cursor_rank = || {
			let mut rank = Query::select();
			rank.column(Alias::new("rn"))
				.from(Alias::new("fair"))
				.and_where(Expr::col("id").eq(Expr::value(id)));
			Expr::subquery(rank)
		};
		// The cursor names the last Run `lease` looked at. A Run it just leased has
		// left the queue, so it has no rank: start again from the front rather than
		// answer with an empty page, which a worker would read as "nothing to run".
		offered.cond_where(
			Condition::any()
				.add(cursor_rank().is_null())
				.add(Expr::col("rn").gt(cursor_rank()))
				.add(
					Condition::all().add(Expr::col("rn").eq(cursor_rank())).add(
						Condition::any()
							.add(Expr::col("updated_at").gt(Expr::value(at)))
							.add(
								Condition::all()
									.add(Expr::col("updated_at").eq(Expr::value(at)))
									.add(Expr::col("id").gt(Expr::value(id))),
							),
					),
				),
		);
	}
	Query::select()
		.with_cte("fair", fair)
		.with_cte("offered", offered)
		.column(ColumnRef::table_asterisk("task_executions"))
		.from(Alias::new("offered"))
		.inner_join(
			Alias::new("task_executions"),
			Expr::col(("offered", "id")).equals(("task_executions", "id")),
		)
		.order_by(("offered", "rn"), Order::Asc)
		.order_by(("offered", "updated_at"), Order::Asc)
		.order_by(("offered", "id"), Order::Asc)
		.to_owned()
}

impl<E: Executor> Scope<E> {
	async fn release_candidate_savepoint(&mut self) -> Result<()> {
		if self.candidate_savepoint {
			self.candidate_savepoint = false;
			self.tx
				.executor()
				.release_savepoint(CANDIDATE_SAVEPOINT)
				.await?;
		}
		Ok(())
	}
	async fn rollback_candidate_savepoint(&mut self) -> Result<()> {
		if self.candidate_savepoint {
			self.candidate_savepoint = false;
			self.tx
				.executor()
				.rollback_to_savepoint(CANDIDATE_SAVEPOINT)
				.await?;
			self.tx
				.executor()
				.release_savepoint(CANDIDATE_SAVEPOINT)
				.await?;
		}
		Ok(())
	}
	/// Runs the candidate query hides from this worker only because their stored
	/// requirement exceeds its capabilities. `lease` never sees them, so a recovery scan
	/// counts them here.
	pub(crate) async fn capability_waits(&mut self) -> Result<u64> {
		let (sql, values) = leasable()
			.expr_as(
				Func::count(Expr::col(ColumnRef::Asterisk).into()),
				Alias::new("waiting"),
			)
			.cond_where(selectable_by(self.capabilities).not())
			.build(PostgresQueryBuilder);
		let waiting: i64 = self
			.tx
			.executor()
			.fetch_one(&sql, convert_values(values))
			.await?
			.get("waiting")
			.map_err(FrameworkError::from)?;
		Ok(waiting.unsigned_abs())
	}
	/// Hands a repair-leased Run to failure delivery and releases the lease.
	/// A `failure` ends the Run as failed and is what it waits to deliver;
	/// without one, the Run was cancelled (#1848).
	async fn deliver_failure(
		&mut self,
		owned: &RunMetadata,
		token: Uuid,
		state: &RunState,
		failure: Option<(&str, BoundaryFailure)>,
	) -> Result<()> {
		let mut causes = owned.causes.clone();
		match failure {
			Some((failure, boundary)) => {
				causes.end(
					TerminalCause::failed(TerminalKind::HarnessFailure, failure)
						.from_boundary(boundary),
				);
				causes.wait(WaitKind::Delivery, failure, None);
			}
			None => causes.end(TerminalCause::new(TerminalKind::Cancelled)),
		}
		let (sql, values) = Query::update()
			.table(Alias::new("task_executions"))
			.value(Alias::new("phase"), "WAITING")
			.value(
				Alias::new("pending"),
				aidash_domain::run_state::encode(state, &Default::default())?,
			)
			.value(Alias::new("causes"), serde_json::to_value(&causes)?)
			.value_expr(
				Alias::new("revision"),
				Expr::col("revision").add(Expr::value(1_i64)),
			)
			.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
			.value(Alias::new("lease_owner"), None::<Uuid>)
			.and_where(Expr::col("id").eq(Expr::value(owned.id)))
			.and_where(Expr::col("revision").eq(Expr::value(owned.revision)))
			.and_where(Expr::col("lease_owner").eq(Expr::value(token)))
			.and_where(RunLease::live("task_executions"))
			.build(PostgresQueryBuilder);
		self.tx
			.executor()
			.execute(&sql, convert_values(values))
			.await?;
		RunLease::release(self.tx.executor(), owned.id, token).await?;
		Ok(())
	}
}

/// Matches `run_activations` rows whose `reason = 'duty_event:<uuid>'` can be
/// returned by `duty_events::event` for the same Run and tenant. The regex
/// guard inside `CASE` keeps `::uuid` from evaluating on malformed text.
pub(crate) fn deliverable_duty_event_condition() -> SimpleExpr {
	let reason = Expr::col((Alias::new("run_activations"), Alias::new("reason")));
	let event_id = SimpleExpr::FunctionCall(
		"substr".into_iden(),
		vec![reason.clone().into(), Expr::value(12_i32).into()],
	)
	.cast_as("uuid");
	let plan_wait = Query::select()
		.expr(Expr::value(1_i32))
		.from(Alias::new("duty_plan_waits"))
		.and_where(
			Expr::col((Alias::new("duty_plan_waits"), Alias::new("tenant")))
				.equals((Alias::new("run_activations"), Alias::new("tenant"))),
		)
		.and_where(
			Expr::col((Alias::new("duty_plan_waits"), Alias::new("run_id")))
				.equals((Alias::new("run_activations"), Alias::new("run_id"))),
		)
		.and_where(
			Expr::col((Alias::new("duty_plan_waits"), Alias::new("event_id")))
				.equals((Alias::new("duty_events"), Alias::new("id"))),
		)
		.to_owned();
	let event = Query::select()
		.expr(Expr::value(1_i32))
		.from(Alias::new("duty_events"))
		.and_where(Expr::col((Alias::new("duty_events"), Alias::new("id"))).eq(event_id))
		.and_where(
			Expr::col((Alias::new("duty_events"), Alias::new("tenant")))
				.equals((Alias::new("run_activations"), Alias::new("tenant"))),
		)
		.cond_where(
			Condition::any()
				.add(
					Expr::col((Alias::new("duty_events"), Alias::new("run_id")))
						.equals((Alias::new("run_activations"), Alias::new("run_id"))),
				)
				.add(Expr::exists(plan_wait)),
		)
		.to_owned();
	Expr::case()
		.when(
			reason.binary(
				BinOper::Matches,
				Expr::value(
					"^duty_event:[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}$",
				),
			),
			Expr::exists(event),
		)
		.else_result(Expr::value(false))
		.into()
}

pub(crate) fn terminal_task_reasons(task: Uuid) -> [String; 5] {
	aidash_application::ports::execution::ThreadEvent::WAIT_ENDING_STATUSES
		.map(|status| format!("thread_task:{task}:{status}"))
}

/// Both the scheduler and the worker use this filter for the watched Tasks.
pub(crate) fn team_wait_event_condition(tasks: &[Uuid]) -> Condition {
	let mut reasons = Condition::any().add(deliverable_duty_event_condition());
	for &task in tasks {
		reasons = reasons
			.add(Expr::col("reason").is_in(terminal_task_reasons(task)))
			.add(Expr::col("reason").eq(format!("context_retry_exhausted:{task}")));
	}
	reasons
}

#[async_trait]
impl<E: Executor> SchedulingScope for Scope<E> {
	fn capabilities(&self) -> &[PersistedCapability] {
		self.capabilities
	}
	fn holds_recoveries(&self) -> bool {
		self.holds_recoveries
	}
	async fn placement_turn(
		&mut self,
		run: Uuid,
		space: Uuid,
		now: DateTime<Utc>,
	) -> aidash_application::Result<bool> {
		Ok(crate::apps::execution::repositories::placement::turn(
			self.tx.executor(),
			run,
			space,
			now,
		)
		.await?)
	}
	async fn lease_until(
		&mut self,
		run: Uuid,
	) -> aidash_application::Result<Option<DateTime<Utc>>> {
		Ok(RunLease::deadline(self.tx.executor(), run).await?)
	}
	async fn now(&mut self) -> aidash_application::Result<DateTime<Utc>> {
		let (sql, values) = Query::select()
			.expr_as(Expr::current_timestamp(), Alias::new("now"))
			.build(PostgresQueryBuilder);
		self.tx
			.executor()
			.fetch_one(&sql, convert_values(values))
			.await
			.map_err(Error::from)?
			.get("now")
			.map_err(FrameworkError::from)
			.map_err(Error::from)
			.map_err(Into::into)
	}
	async fn candidates(
		&mut self,
		target: Option<Uuid>,
		cursor: RecoveryCursor,
	) -> aidash_application::Result<Vec<RawRun>> {
		if target.is_none() && cursor.is_none() {
			let waiting = self.capability_waits().await?;
			metrics::counter!("aidash_activation_capability_skips_total").increment(waiting);
		}
		let query = if let Some(id) = target {
			// A notification's exact Run is required. Propagate contention,
			// never settle or defer the envelope as though the Run vanished.
			let mut exact = leasable();
			exact
				.column(ColumnRef::Asterisk)
				.cond_where(selectable_by(self.capabilities))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.lock(LockType::Update)
				.lock_behavior(LockBehavior::Nowait);
			exact
		} else {
			fair_page(self.capabilities, cursor)
		};
		let (sql, values) = query.build(PostgresQueryBuilder);
		let rows = self
			.tx
			.executor()
			.fetch_all(&sql, convert_values(values))
			.await
			.map_err(Error::from)?;
		rows.into_iter()
			.map(raw)
			.collect::<Result<Vec<_>>>()
			.map_err(Into::into)
	}
	async fn lock_candidate(
		&mut self,
		candidate: &RawRun,
	) -> aidash_application::Result<Option<RawRun>> {
		self.rollback_candidate_savepoint()
			.await
			.map_err(Error::from)?;
		self.tx
			.executor()
			.savepoint(CANDIDATE_SAVEPOINT)
			.await
			.map_err(Error::from)?;
		self.candidate_savepoint = true;
		let mut query = leasable();
		query
			.column(ColumnRef::Asterisk)
			.cond_where(selectable_by(self.capabilities))
			.and_where(Expr::col("id").eq(Expr::value(candidate.metadata.id)))
			.and_where(Expr::col("revision").eq(Expr::value(candidate.metadata.revision)))
			.lock(LockType::Update)
			.lock_behavior(LockBehavior::SkipLocked);
		let (sql, values) = query.build(PostgresQueryBuilder);
		let row = self
			.tx
			.executor()
			.fetch_optional(&sql, convert_values(values))
			.await
			.map_err(Error::from)?;
		let Some(row) = row else {
			// A row that moved or changed eligibility concurrently can
			// also disappear. Count the skip, never infer a lock owner.
			self.rollback_candidate_savepoint()
				.await
				.map_err(Error::from)?;
			crate::database::sweep::observe("activation_candidates", candidate.metadata.id, true);
			return Ok(None);
		};
		let run = raw(row).map_err(Error::from)?;
		crate::database::sweep::observe("activation_candidates", run.metadata.id, false);
		Ok(Some(run))
	}
	async fn lease_recovery_limit(&mut self, run: Uuid) -> aidash_application::Result<u32> {
		// The Tenant's own limit (#1009), else the default.
		let settings = Alias::new("tenant_execution_settings");
		let query = Query::select()
			.column((settings.clone(), Alias::new("lease_recovery_limit")))
			.from(Alias::new("task_executions"))
			.inner_join(
				settings.clone(),
				Expr::col((settings, Alias::new("tenant")))
					.equals((Alias::new("task_executions"), Alias::new("tenant"))),
			)
			.and_where(
				Expr::col((Alias::new("task_executions"), Alias::new("id"))).eq(Expr::value(run)),
			)
			.to_owned();
		let (sql, values) = query.build(PostgresQueryBuilder);
		let row = self
			.tx
			.executor()
			.fetch_optional(&sql, convert_values(values))
			.await
			.map_err(Error::from)?;
		Ok(match row {
			Some(row) => {
				let limit: i32 = row
					.get("lease_recovery_limit")
					.map_err(FrameworkError::from)
					.map_err(Error::from)?;
				u32::try_from(limit).unwrap_or(aidash_domain::run_state::LEASE_RECOVERY_LIMIT)
			}
			None => aidash_domain::run_state::LEASE_RECOVERY_LIMIT,
		})
	}
	async fn human_answered(&mut self, id: Uuid) -> aidash_application::Result<bool> {
		let answered = Query::select()
			.expr(Expr::value(1_i64))
			.from(Alias::new("human_requests"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("response").is_not_null())
			.to_owned();
		exists(self.tx.executor(), answered)
			.await
			.map_err(Into::into)
	}
	async fn profile_hold_resolved(
		&mut self,
		run: Uuid,
		hold_id: Uuid,
		hold_generation: u64,
	) -> aidash_application::Result<bool> {
		let generation = i64::try_from(hold_generation).unwrap_or(i64::MAX);
		let open = Query::select()
			.expr(Expr::value(1_i64))
			.from(Alias::new("external_agent_profile_waits"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("hold_id").eq(Expr::value(hold_id)))
			.and_where(Expr::col("hold_generation").eq(Expr::value(generation)))
			.and_where(Expr::col("status").eq(Expr::value("waiting")))
			.to_owned();
		Ok(!exists(self.tx.executor(), open)
			.await
			.map_err(aidash_application::Error::from)?)
	}
	async fn external_agent_allowance_released(
		&mut self,
		run: Uuid,
		operation: Uuid,
	) -> aidash_application::Result<Option<bool>> {
		for (status, released) in [("waiting", false), ("ready", true)] {
			let found = Query::select()
				.expr(Expr::value(1_i64))
				.from(Alias::new("external_agent_profile_waits"))
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.and_where(Expr::col("operation_id").eq(Expr::value(operation)))
				.and_where(Expr::col("hold_kind").eq(Expr::value("allowance_outage")))
				.and_where(Expr::col("status").eq(Expr::value(status)))
				.to_owned();
			if exists(self.tx.executor(), found)
				.await
				.map_err(aidash_application::Error::from)?
			{
				return Ok(Some(released));
			}
		}
		Ok(None)
	}
	async fn input_after(&mut self, run: Uuid, seq: i64) -> aidash_application::Result<bool> {
		let newer = Query::select()
			.expr(Expr::value(1_i64))
			.from(Alias::new("run_inputs"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("seq").gt(Expr::value(seq)))
			.to_owned();
		exists(self.tx.executor(), newer).await.map_err(Into::into)
	}
	async fn operation_finished(
		&mut self,
		run: Uuid,
		operation: Uuid,
	) -> aidash_application::Result<bool> {
		let active = Query::select()
			.expr(Expr::value(1_i64))
			.from(Alias::new("core_operations"))
			.and_where(Expr::col("id").eq(Expr::value(operation)))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("state").is_in(["prepared", "submitted", "running", "cancelling"]))
			.to_owned();
		Ok(!exists(self.tx.executor(), active)
			.await
			.map_err(aidash_application::Error::from)?)
	}
	async fn team_input_after(&mut self, run: Uuid, seq: i64) -> aidash_application::Result<bool> {
		use aidash_domain::run_input::{SUBNODE_RESULT_PREFIX, TEAM_CONTEXT_PREFIX};
		// Mirrors `RunInput::wakes_team`: these keys are data that never wakes a team.
		let mut wakes = Condition::all();
		for prefix in [
			SUBNODE_RESULT_PREFIX,
			TEAM_CONTEXT_PREFIX,
			crate::apps::execution::models::input_ledger::BACKGROUND_EXIT_PREFIX,
		] {
			wakes = wakes.add(Expr::col("idempotency_key").not_like(format!("{prefix}%")));
		}
		let newer = Query::select()
			.expr(Expr::value(1_i64))
			.from(Alias::new("run_inputs"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("seq").gt(Expr::value(seq)))
			.cond_where(wakes)
			.to_owned();
		exists(self.tx.executor(), newer).await.map_err(Into::into)
	}
	async fn team_event_after(
		&mut self,
		run: Uuid,
		cursor: i64,
		tasks: &[Uuid],
	) -> aidash_application::Result<Option<DateTime<Utc>>> {
		let mut reasons = team_wait_event_condition(tasks);
		// Retry Interventions are already routed to this task's creator or
		// delegator. A Work Queue item need not be in the plan wait set.
		reasons = reasons.add(Expr::col("reason").like("context_retry_exhausted:%"));
		let (sql, values) = Query::select()
			.column(Alias::new("created_at"))
			.from(Alias::new("run_activations"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("generation").gt(Expr::value(cursor)))
			.cond_where(reasons)
			.order_by(Alias::new("generation"), Order::Asc)
			.limit(1)
			.build(PostgresQueryBuilder);
		let row = self
			.tx
			.executor()
			.fetch_optional(&sql, convert_values(values))
			.await
			.map_err(Error::from)?;
		row.map(|row| {
			let value = QueryRow::from_backend_row(row).data;
			let at: DateTime<Utc> =
				serde_json::from_value(value["created_at"].clone()).map_err(Error::from)?;
			Ok::<DateTime<Utc>, Error>(at + chrono::Duration::seconds(2))
		})
		.transpose()
		.map_err(Into::into)
	}
	async fn thread_event_after(
		&mut self,
		run: Uuid,
		cursor: i64,
	) -> aidash_application::Result<Option<DateTime<Utc>>> {
		let (sql, values) = Query::select()
			.column(Alias::new("created_at"))
			.from(Alias::new("run_activations"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("generation").gt(Expr::value(cursor)))
			.cond_where(
				Condition::any()
					.add(
						Expr::col((Alias::new("run_activations"), Alias::new("reason")))
							.like("thread_task:%"),
					)
					.add(
						Expr::col((Alias::new("run_activations"), Alias::new("reason")))
							.like("context_retry_exhausted:%"),
					)
					.add(deliverable_duty_event_condition()),
			)
			.order_by(Alias::new("generation"), Order::Asc)
			.limit(1)
			.build(PostgresQueryBuilder);
		let row = self
			.tx
			.executor()
			.fetch_optional(&sql, convert_values(values))
			.await
			.map_err(Error::from)?;
		row.map(|row| {
			let value = QueryRow::from_backend_row(row).data;
			let at: DateTime<Utc> =
				serde_json::from_value(value["created_at"].clone()).map_err(Error::from)?;
			Ok::<DateTime<Utc>, Error>(at + chrono::Duration::seconds(2))
		})
		.transpose()
		.map_err(Into::into)
	}
	async fn approval(&mut self, id: Uuid) -> aidash_application::Result<Option<Approval>> {
		let (sql, values) = Query::select()
			.columns([Alias::new("state"), Alias::new("expires_at")])
			.from(Alias::new("core_records"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.build(PostgresQueryBuilder);
		self.tx
			.executor()
			.fetch_optional(&sql, convert_values(values))
			.await
			.map_err(Error::from)?
			.map(approval)
			.transpose()
			.map_err(|e: Error| e.into())
	}
	async fn dependencies_ready(&mut self, task: Uuid) -> aidash_application::Result<bool> {
		let mut dependencies = Query::select()
			.expr(Expr::value(1_i64))
			.from(Alias::new("task_dependencies"))
			.inner_join(
				Alias::new("tasks"),
				Expr::col((Alias::new("tasks"), Alias::new("id")))
					.equals((Alias::new("task_dependencies"), Alias::new("dependency_id"))),
			)
			.and_where(
				Expr::col((Alias::new("task_dependencies"), Alias::new("task_id")))
					.eq(Expr::value(task)),
			)
			.to_owned();
		let mut incomplete = dependencies.clone();
		incomplete.and_where(
			Expr::col((Alias::new("tasks"), Alias::new("status")))
				.ne(Expr::value(TaskStatus::Completed.as_str())),
		);
		dependencies.and_where(
			Expr::col((Alias::new("tasks"), Alias::new("status"))).is_in([
				TaskStatus::Failed.as_str(),
				TaskStatus::Cancelled.as_str(),
				TaskStatus::Abandoned.as_str(),
			]),
		);
		let (sql, values) = Query::select()
			.expr_as(
				Expr::exists(incomplete)
					.not()
					.or(Expr::exists(dependencies)),
				Alias::new("ready"),
			)
			.build(PostgresQueryBuilder);
		self.tx
			.executor()
			.fetch_one(&sql, convert_values(values))
			.await
			.map_err(Error::from)?
			.get("ready")
			.map_err(FrameworkError::from)
			.map_err(Error::from)
			.map_err(Into::into)
	}
	async fn lease(
		&mut self,
		run: &Run,
		token: Uuid,
		seconds: i32,
		node: &str,
	) -> aidash_application::Result<Option<Run>> {
		// The lease row first: a renewal that won since the scan keeps the Run,
		// and nothing is written (#1847).
		if !RunLease::take(self.tx.executor(), run.id, token, seconds).await? {
			self.rollback_candidate_savepoint()
				.await
				.map_err(Error::from)?;
			return Ok(None);
		}
		self.release_candidate_savepoint()
			.await
			.map_err(Error::from)?;
		let (sql, values) = Query::update()
			.table(Alias::new("task_executions"))
			.value(Alias::new("pending"), run.stored_pending()?)
			.value(Alias::new("lease_owner"), token)
			.value_expr(
				Alias::new("revision"),
				Expr::col("revision").add(Expr::value(1_i64)),
			)
			.value(Alias::new("ledger_worker_ready"), true)
			.and_where(Expr::col("id").eq(Expr::value(run.id)))
			.and_where(Expr::col("revision").eq(Expr::value(run.revision)))
			.and_where(worker_context())
			.returning_all()
			.build(PostgresQueryBuilder);
		let Some(row) = self
			.tx
			.executor()
			.fetch_optional(&sql, convert_values(values))
			.await
			.map_err(Error::from)?
		else {
			// The candidate scan holds this Run's row lock, so its revision
			// cannot have moved. Roll back rather than delete the lease row just
			// taken: it held the previous worker's expired lease, which that
			// worker may still renew (#786).
			return Err(
				Error::Conflict(format!("Run {} changed under its claim lock", run.id)).into(),
			);
		};
		// A claim proves every earlier lease lost, so its dispatched attempts
		// can no longer complete even if this Run never infers again.
		InferenceUsage::abandon_superseded(self.tx.executor(), run.id, token).await?;
		if run.recovery.lease_recoveries > 0 {
			// Commit claim-time evidence before an Isolated Step can abort the process.
			crate::apps::execution::models::event_records::activation(
				self.tx.executor(),
				run.id,
				run.is_local(node)
					.then(|| (run.thread_id, run.node.to_string())),
				"execution.lease_recovery_claimed",
				json!({
					"run_id": run.id,
					"task_id": run.task_id,
					"lease_recoveries": run.recovery.lease_recoveries,
					"isolated": true,
				}),
			)
			.await?;
			// The previous worker's unsettled Compaction Attempt can never settle.
			let (sql, values) =
				crate::apps::execution::repositories::context_journal::abandon_open(run.id)
					.build(PostgresQueryBuilder);
			self.tx
				.executor()
				.execute(&sql, convert_values(values))
				.await
				.map_err(Error::from)?;
		}
		Ok(Some(raw(row)?.decode().map_err(Error::from)?))
	}
	async fn repair_lease(
		&mut self,
		run: &RunMetadata,
		token: Uuid,
		seconds: i32,
	) -> aidash_application::Result<Option<RunMetadata>> {
		if !RunLease::take(self.tx.executor(), run.id, token, seconds).await? {
			self.rollback_candidate_savepoint()
				.await
				.map_err(Error::from)?;
			return Ok(None);
		}
		self.release_candidate_savepoint()
			.await
			.map_err(Error::from)?;
		let (sql, values) = Query::update()
			.table(Alias::new("task_executions"))
			.value(Alias::new("lease_owner"), token)
			.value_expr(
				Alias::new("revision"),
				Expr::col("revision").add(Expr::value(1_i64)),
			)
			.value(Alias::new("ledger_worker_ready"), true)
			.and_where(Expr::col("id").eq(Expr::value(run.id)))
			.and_where(Expr::col("revision").eq(Expr::value(run.revision)))
			.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
			.and_where(Expr::col("control").ne(Expr::value("PAUSED")))
			.and_where(worker_context())
			.returning_all()
			.build(PostgresQueryBuilder);
		let Some(row) = self
			.tx
			.executor()
			.fetch_optional(&sql, convert_values(values))
			.await
			.map_err(Error::from)?
		else {
			// As in `lease`: the scan holds the row lock, so a miss is a bug.
			return Err(
				Error::Conflict(format!("Run {} changed under its claim lock", run.id)).into(),
			);
		};
		InferenceUsage::abandon_superseded(self.tx.executor(), run.id, token).await?;
		Ok(Some(raw(row)?.metadata))
	}
	async fn invalid_state(
		&mut self,
		owned: &RunMetadata,
		token: Uuid,
		state: &RunState,
		reason: &str,
		node: &str,
	) -> aidash_application::Result<()> {
		let boundary = BoundaryFailure::Application(ApplicationFailureCode::MalformedData);
		self.deliver_failure(owned, token, state, Some((reason, boundary)))
			.await?;
		// Preserve the original trigger/event transaction; damaged Context is never read.
		crate::apps::execution::models::event_records::activation(
			self.tx.executor(),
			owned.id,
			owned
				.is_local(node)
				.then(|| (owned.thread_id, owned.node.to_string())),
			"execution.invalid_state",
			json!({"run_id":owned.id,"task_id":owned.task_id,"category":reason}),
		)
		.await?;
		Ok(())
	}
	async fn crash_loop(
		&mut self,
		owned: &RunMetadata,
		token: Uuid,
		state: &RunState,
		reason: &str,
		node: &str,
		lease_recoveries: u32,
	) -> aidash_application::Result<()> {
		// Nothing says why the worker kept losing the step, so no cause is guessed.
		let boundary = BoundaryFailure::Application(ApplicationFailureCode::Unclassified);
		self.deliver_failure(owned, token, state, Some((reason, boundary)))
			.await?;
		// Record the Crash Loop Failure in the same transaction as failure delivery.
		crate::apps::execution::models::event_records::activation(
			self.tx.executor(),
			owned.id,
			owned
				.is_local(node)
				.then(|| (owned.thread_id, owned.node.to_string())),
			"execution.crash_loop",
			json!({"run_id":owned.id,"task_id":owned.task_id,"lease_recoveries":lease_recoveries}),
		)
		.await?;
		Ok(())
	}
	async fn cancel_unloadable(
		&mut self,
		owned: &RunMetadata,
		token: Uuid,
		state: &RunState,
	) -> aidash_application::Result<()> {
		self.deliver_failure(owned, token, state, None)
			.await
			.map_err(Into::into)
	}
}

async fn exists(
	tx: &mut dyn TransactionExecutor,
	select: reinhardt::query::SelectStatement,
) -> Result<bool> {
	let (sql, values) = Query::select()
		.expr_as(Expr::exists(select), Alias::new("found"))
		.build(PostgresQueryBuilder);
	Ok(tx
		.fetch_one(&sql, convert_values(values))
		.await?
		.get("found")
		.map_err(FrameworkError::from)?)
}

fn worker_context() -> reinhardt::query::SimpleExpr {
	SimpleExpr::FunctionCall(
		"set_config".into_iden(),
		vec![
			Expr::value("aidash.input_ledger_worker").into(),
			Expr::value("true").into(),
			Expr::value(true).into(),
		],
	)
	.eq(Expr::value("true"))
}

#[cfg(test)]
#[path = "scheduling/tests.rs"]
mod tests;
