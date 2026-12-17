//! Native transactions retain eligibility locks, DB time, CAS fences and repair events.
use crate::apps::execution::{
	models::{InferenceUsage, Run as RunRecord},
	repositories::store::run_state::run_unblocked,
};
use crate::{Error, Result};
use aidash_application::ports::activation::{Approval, RecoveryCursor, SchedulingScope};
use aidash_domain::{
	Run, RunMetadata, RunState, TaskStatus,
	run_state::{PersistedCapability, RawRun},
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
}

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
		.cond_where(
			Condition::any()
				.add(Expr::col("lease_until").is_null())
				.add(Expr::col("lease_until").lte(Expr::current_timestamp())),
		)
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

/// Rank first, but limit only *after* skipping busy Runs. Otherwise one
/// locked page (even a single skip among 127 future waits) looks like EOF
/// to the recovery cursor. Carry the unlocked head in the same snapshot for
/// monitoring. Only the base Run rows, never the window query, are locked.
fn fair_page(capabilities: &[PersistedCapability], cursor: RecoveryCursor) -> SelectStatement {
	let mut page = Query::select();
	page.expr_as(Expr::col("id"), Alias::new("candidate_id"))
		.expr_as(Expr::col("updated_at"), Alias::new("queued_at"))
		.column("rn")
		.from_subquery(ranked(capabilities), Alias::new("fair"));
	if let Some((at, id)) = cursor {
		let cursor_rank = || {
			let mut rank = Query::select();
			rank.column(Alias::new("rn"))
				.from_subquery(ranked(capabilities), Alias::new("fair"))
				.and_where(Expr::col("id").eq(Expr::value(id)));
			Expr::subquery(rank)
		};
		// The cursor names the last Run `lease` looked at. A Run it just leased has
		// left the queue, so it has no rank: start again from the front rather than
		// answer with an empty page, which a worker would read as "nothing to run".
		page.cond_where(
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
	let head = Query::select()
		.column("candidate_id")
		.from("offered")
		.order_by("rn", Order::Asc)
		.order_by("queued_at", Order::Asc)
		.order_by("candidate_id", Order::Asc)
		.limit(CANDIDATE_LIMIT)
		.to_owned();
	let mut locked = leasable();
	locked
		.column(ColumnRef::table_asterisk("task_executions"))
		.column("rn")
		.inner_join(
			"offered",
			Expr::col("candidate_id").equals(("task_executions", "id")),
		)
		.cond_where(selectable_by(capabilities))
		.order_by("rn", Order::Asc)
		.order_by("queued_at", Order::Asc)
		.order_by("candidate_id", Order::Asc)
		.limit(CANDIDATE_LIMIT)
		.lock(LockType::Update)
		.lock_tables(["task_executions"])
		.lock_behavior(LockBehavior::SkipLocked);
	// The full join retains both skipped head IDs and the replacements
	// acquired beyond the head. Never send a skipped row to lease().
	Query::select()
		.with_cte("offered", page)
		.with_cte("head", head)
		.with_cte("acquired", locked)
		.column(("head", "candidate_id"))
		.column(ColumnRef::table_asterisk("acquired"))
		.from("head")
		.full_outer_join(
			"acquired",
			Expr::col(("head", "candidate_id")).equals(("acquired", "id")),
		)
		.order_by(("acquired", "rn"), Order::Asc)
		.order_by(("acquired", "updated_at"), Order::Asc)
		.order_by(("acquired", "id"), Order::Asc)
		.to_owned()
}

impl<E: Executor> Scope<E> {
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
	async fn deliver_failure(
		&mut self,
		owned: &RunMetadata,
		token: Uuid,
		state: &RunState,
		error: Option<&str>,
	) -> Result<()> {
		let (sql, values) = Query::update()
			.table(Alias::new("task_executions"))
			.value(Alias::new("phase"), "WAITING")
			.value(
				Alias::new("pending"),
				aidash_domain::run_state::encode(state, &Default::default())?,
			)
			.value(Alias::new("error"), error)
			.value_expr(
				Alias::new("revision"),
				Expr::col("revision").add(Expr::value(1_i64)),
			)
			.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
			.value(Alias::new("lease_owner"), None::<Uuid>)
			.value(Alias::new("lease_until"), None::<DateTime<Utc>>)
			.and_where(Expr::col("id").eq(Expr::value(owned.id)))
			.and_where(Expr::col("revision").eq(Expr::value(owned.revision)))
			.and_where(Expr::col("lease_owner").eq(Expr::value(token)))
			.and_where(Expr::col("lease_until").gt(Expr::current_timestamp()))
			.build(PostgresQueryBuilder);
		self.tx
			.executor()
			.execute(&sql, convert_values(values))
			.await?;
		Ok(())
	}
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
		let mut runs = Vec::with_capacity(rows.len());
		for row in rows {
			// A row that moved or changed eligibility concurrently can
			// also disappear. Count the skip, never infer a lock owner.
			if target.is_none() && matches!(row.data.get("id"), Some(QueryValue::Null)) {
				let id = row
					.get::<Uuid>("candidate_id")
					.map_err(FrameworkError::from)
					.map_err(Error::from)?;
				crate::database::sweep::observe("activation_candidates", id, true);
				continue;
			}
			let run = raw(row)?;
			if target.is_none() {
				crate::database::sweep::observe("activation_candidates", run.metadata.id, false);
			}
			runs.push(run);
		}
		Ok(runs)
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
		// Terminal statuses the harness treats as ending a team wait.
		const ENDING: [&str; 5] = ["COMPLETED", "FAILED", "CANCELLED", "ABANDONED", "BLOCKED"];
		let mut reasons = Condition::any().add(Expr::col("reason").like("duty_event:%"));
		for task in tasks {
			for status in ENDING {
				reasons =
					reasons.add(Expr::col("reason").eq(format!("thread_task:{task}:{status}")));
			}
		}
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
					.add(Expr::col("reason").like("thread_task:%"))
					.add(Expr::col("reason").like("duty_event:%")),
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
		let (sql, values) = Query::update()
			.table(Alias::new("task_executions"))
			.value(Alias::new("pending"), run.stored_pending()?)
			.value(Alias::new("lease_owner"), token)
			.value_expr(
				Alias::new("lease_until"),
				crate::database::lease_deadline(seconds),
			)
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
			return Ok(None);
		};
		// A claim proves every earlier lease lost, so its dispatched attempts
		// can no longer complete even if this Run never infers again.
		InferenceUsage::abandon_superseded(self.tx.executor(), run.id, token).await?;
		if run.recovery.lease_recoveries > 0 {
			// Commit claim-time evidence before an Isolated Step can abort the process.
			let (sql, values) = Query::insert()
				.into_table(Alias::new("events"))
				.columns([Alias::new("id"), Alias::new("node"), Alias::new("thread_id"), Alias::new("kind"), Alias::new("data"), Alias::new("tenant")])
				.from_subquery(Query::select()
					.expr(Expr::value(Uuid::new_v4()))
					.expr(Expr::value(run.is_local(node).then(|| run.node.to_string())))
					.expr(Expr::value(run.is_local(node).then_some(run.thread_id)))
					.expr(Expr::value("execution.lease_recovery_claimed"))
					.expr(Expr::value(json!({"run_id": run.id, "task_id": run.task_id, "lease_recoveries": run.recovery.lease_recoveries, "isolated": true})))
					.expr(crate::database::scope::tenant_of("task_executions", "id", run.id))
					.to_owned())
				.build(PostgresQueryBuilder);
			self.tx
				.executor()
				.execute(&sql, convert_values(values))
				.await
				.map_err(Error::from)?;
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
		let (sql, values) = Query::update()
			.table(Alias::new("task_executions"))
			.value(Alias::new("lease_owner"), token)
			.value_expr(
				Alias::new("lease_until"),
				crate::database::lease_deadline(seconds),
			)
			.value_expr(
				Alias::new("revision"),
				Expr::col("revision").add(Expr::value(1_i64)),
			)
			.value(Alias::new("ledger_worker_ready"), true)
			.and_where(Expr::col("id").eq(Expr::value(run.id)))
			.and_where(Expr::col("revision").eq(Expr::value(run.revision)))
			.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
			.and_where(Expr::col("control").ne(Expr::value("PAUSED")))
			.cond_where(
				Condition::any()
					.add(Expr::col("lease_until").is_null())
					.add(Expr::col("lease_until").lte(Expr::current_timestamp())),
			)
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
			return Ok(None);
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
		self.deliver_failure(owned, token, state, Some(reason))
			.await?;
		// Preserve the original trigger/event transaction; damaged Context is never read.
		let (sql, values) = Query::insert()
			.into_table(Alias::new("events"))
			.columns([
				Alias::new("id"),
				Alias::new("node"),
				Alias::new("thread_id"),
				Alias::new("kind"),
				Alias::new("data"),
				Alias::new("tenant"),
			])
			.from_subquery(
				Query::select()
					.expr(Expr::value(Uuid::new_v4()))
					.expr(Expr::value(
						owned.is_local(node).then(|| owned.node.to_string()),
					))
					.expr(Expr::value(owned.is_local(node).then_some(owned.thread_id)))
					.expr(Expr::value("execution.invalid_state"))
					.expr(Expr::value(
						json!({"run_id":owned.id,"task_id":owned.task_id,"category":reason}),
					))
					.expr(crate::database::scope::tenant_of(
						"task_executions",
						"id",
						owned.id,
					))
					.to_owned(),
			)
			.build(PostgresQueryBuilder);
		self.tx
			.executor()
			.execute(&sql, convert_values(values))
			.await
			.map_err(Error::from)?;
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
		self.deliver_failure(owned, token, state, Some(reason))
			.await?;
		// Record the Crash Loop Failure in the same transaction as failure delivery.
		let (sql, values) = Query::insert()
			.into_table(Alias::new("events"))
			.columns([
				Alias::new("id"),
				Alias::new("node"),
				Alias::new("thread_id"),
				Alias::new("kind"),
				Alias::new("data"),
				Alias::new("tenant"),
			])
			.from_subquery(
				Query::select()
					.expr(Expr::value(Uuid::new_v4()))
					.expr(Expr::value(
						owned.is_local(node).then(|| owned.node.to_string()),
					))
					.expr(Expr::value(owned.is_local(node).then_some(owned.thread_id)))
					.expr(Expr::value("execution.crash_loop"))
					.expr(Expr::value(
						json!({"run_id":owned.id,"task_id":owned.task_id,"lease_recoveries":lease_recoveries}),
					))
					.expr(crate::database::scope::tenant_of(
						"task_executions",
						"id",
						owned.id,
					))
					.to_owned(),
			)
			.build(PostgresQueryBuilder);
		self.tx
			.executor()
			.execute(&sql, convert_values(values))
			.await
			.map_err(Error::from)?;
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
