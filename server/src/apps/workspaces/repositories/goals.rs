//! Task Goals and verdicts, under the Thread's authorization transaction.

use crate::{
	Error, Result,
	apps::execution::repositories::settlement::terminal::attempt_in,
	database::{
		lock_order::{self, LockKey, LockMode, LockResource},
		native,
	},
};
use aidash_domain::{
	Run, RunState, Task, TaskStatus, ThinkingState,
	goal::{Edit, VerdictRecord, scope::GoalRevision, validate_goal},
	run_state::RawRun,
	settlement::ForbiddenReason,
};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

pub(crate) mod resume;

use resume::Resumed;
pub(crate) use resume::{Acknowledge, RemoteResume, Resend, RunAuthority, StoppedAttempt};

#[derive(Debug, Serialize, JsonSchema)]
#[schemars(rename = "TaskGoalDetail")]
pub(crate) struct Detail {
	pub goal: Option<String>,
	pub edits: Vec<Edit>,
	pub verdicts: Vec<VerdictRecord>,
	/// Set while the Task stands failed with an attempt that a person may
	/// continue, for a reader who may control its Run.
	pub stopped: Option<StoppedAttempt>,
}

impl Detail {
	/// Each edit starts a new revision of the Goal.
	pub(crate) fn revision(&self) -> GoalRevision {
		revision_after(self.edits.len() as u64)
	}
}

fn revision_after(edits: u64) -> GoalRevision {
	GoalRevision::new(GoalRevision::INITIAL.get() + edits)
}

/// Read both fields together, without loading the edit and verdict journals
/// into the worker or holding a Task lock across inference.
pub(crate) async fn judgment_target(
	tx: &mut dyn TransactionExecutor,
	id: Uuid,
) -> Result<(Option<String>, GoalRevision)> {
	// orm-query-exception: project the JSON array length beside the Goal text.
	let row = native::query(
		&Query::select()
			.column(Alias::new("goal"))
			.expr_as(
				Expr::cust("COALESCE(jsonb_array_length(goal_history::jsonb), 0)"),
				Alias::new("edits"),
			)
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(tx)
	.await?;
	let edits: i32 = row.try_get("edits")?;
	Ok((row.try_get("goal")?, revision_after(edits as u64)))
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "TaskGoalChange")]
pub(crate) struct Change {
	/// Write commands that must run as inline code spans in backticks.
	pub goal: Option<String>,
	pub expected_revision: i64,
	#[serde(default)]
	pub resume: bool,
	#[serde(default)]
	pub operation_id: Option<Uuid>,
}

pub(crate) async fn locked_task(tx: &mut dyn TransactionExecutor, id: Uuid) -> Result<Task> {
	task(tx, id, true).await
}

/// The Task, locked for update only when the caller will change it.
pub(crate) async fn task(tx: &mut dyn TransactionExecutor, id: Uuid, lock: bool) -> Result<Task> {
	let mut query = Query::select();
	query
		.expr(Expr::col(ColumnRef::Asterisk))
		.from(Alias::new("tasks"))
		.and_where(Expr::col("id").eq(Expr::value(id)));
	if lock {
		// A Run's lease or a remote command holds later locks when it changes a child.
		let keys = vec![LockKey::Uuid(id)];
		let behavior = lock_order::late_in(&mut *tx, LockResource::Tasks, &keys).await?;
		return lock_order::queries::query_optional_record(
			tx,
			LockResource::Tasks,
			keys,
			LockMode::Update,
			behavior,
			query,
		)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		));
	}
	crate::database::query_as(&query.to_string(PostgresQueryBuilder))
		.fetch_optional(tx)
		.await?
		.ok_or(Error::ForbiddenBecause(
			ForbiddenReason::ThreadVisibilityDenied,
		))
}

/// A member's status, outcome and completion belong to the same attempt.
/// Read all three in one statement, including Tasks without a completion.
pub(crate) async fn member_attempts(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	ids: std::collections::BTreeSet<Uuid>,
) -> Result<std::collections::BTreeMap<Uuid, (Task, Option<Uuid>)>> {
	use crate::database::{Record as _, TASK_COLUMNS};
	let mut attempts = std::collections::BTreeMap::new();
	if ids.is_empty() {
		return Ok(attempts);
	}
	let query = Query::select()
		.columns(TASK_COLUMNS.iter().map(|column| ("tasks", *column)))
		.expr_as(Expr::col(("messages", "id")), Alias::new("completion_id"))
		.from("tasks")
		.left_join(
			"messages",
			Expr::col(("messages", "thread_id"))
				.equals(("tasks", "thread_id"))
				.and(Expr::col(("messages", "tenant")).equals(("tasks", "tenant")))
				.and(Expr::col(("messages", "idempotency_key")).equals(("tasks", "completion_key")))
				.and(Expr::col(("messages", "completion")).is_not_null()),
		)
		.and_where(Expr::col(("tasks", "tenant")).eq(Expr::value(tenant)))
		.and_where(Expr::col(("tasks", "id")).is_in(ids.into_iter().map(Expr::value)))
		.to_string(PostgresQueryBuilder);
	for row in native::query(&query).fetch_all(tx).await? {
		let task = Task::decode(&row)?;
		let completion = if task.status.is_terminal() {
			row.try_get("completion_id")?
		} else {
			None
		};
		attempts.insert(task.id, (task, completion));
	}
	Ok(attempts)
}

/// Match the Task's current attempt. A reopened Task has no completion key.
pub(crate) async fn completion_message_id(
	tx: &mut dyn TransactionExecutor,
	task: &Task,
) -> Result<Option<Uuid>> {
	if !task.status.is_terminal() {
		return Ok(None);
	}
	native::query_scalar(
		&Query::select()
			.column(("messages", "id"))
			.from("tasks")
			.inner_join(
				"messages",
				Expr::col(("messages", "thread_id"))
					.equals(("tasks", "thread_id"))
					.and(
						Expr::col(("messages", "idempotency_key"))
							.equals(("tasks", "completion_key")),
					),
			)
			.and_where(Expr::col(("tasks", "id")).eq(Expr::value(task.id)))
			.and_where(Expr::col(("messages", "completion")).is_not_null())
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await
}

pub(crate) async fn detail(tx: &mut dyn TransactionExecutor, task: &Task) -> Result<Detail> {
	let row = native::query(
		&Query::select()
			.columns(["goal_history", "goal_verdicts"].map(Alias::new))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(task.id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *tx)
	.await?;
	let read = |column| {
		row.try_get::<Option<Value>>(column)
			.map(|value| value.unwrap_or_else(|| serde_json::json!([])))
	};
	Ok(Detail {
		stopped: None,
		goal: task.goal.clone(),
		edits: serde_json::from_value(read("goal_history")?)?,
		verdicts: serde_json::from_value(read("goal_verdicts")?)?,
	})
}

pub(crate) async fn record(
	tx: &mut dyn TransactionExecutor,
	id: Uuid,
	verdict: &VerdictRecord,
) -> Result<VerdictRecord> {
	record_in(tx, id, verdict, None).await
}

/// Standalone workers must name the revision they saw before judging.
pub(crate) async fn record_at(
	tx: &mut dyn TransactionExecutor,
	id: Uuid,
	verdict: &VerdictRecord,
	revision: GoalRevision,
) -> Result<VerdictRecord> {
	record_in(tx, id, verdict, Some(revision)).await
}

async fn record_in(
	tx: &mut dyn TransactionExecutor,
	id: Uuid,
	verdict: &VerdictRecord,
	expected: Option<GoalRevision>,
) -> Result<VerdictRecord> {
	let task = locked_task(tx, id).await?;
	if task.goal.as_deref() != Some(&verdict.goal) || task.status != TaskStatus::Running {
		return Err(Error::Conflict(
			"Verdict belongs to another Goal or execution".into(),
		));
	}
	let mut detail = detail(tx, &task).await?;
	let revision = detail.revision();
	if expected.is_some_and(|expected| expected != revision) {
		return Err(Error::Conflict("Goal changed during judgment".into()));
	}
	let attempt = attempt_in(&mut *tx, &task, Some(verdict.run_id))
		.await?
		.id()
		.ok_or_else(|| Error::Conflict("Verdict belongs to a Task nobody started".into()))?;
	if let Some(existing) = detail.verdicts.iter().find(|existing| {
		existing.run_id == verdict.run_id
			&& existing.response_epoch == verdict.response_epoch
			&& existing.goal == verdict.goal
			// A resumed Run or an edited Goal is judged again.
			&& existing.identity.as_ref().is_some_and(|identity| {
				identity.attempt_id == attempt && identity.goal_revision == revision
			})
	}) {
		return Ok(existing.clone());
	}
	// The Home names the verdict. An identity its sender put there says nothing.
	let verdict = &verdict.identified(Uuid::now_v7(), attempt, revision)?;
	detail.verdicts.push(verdict.clone());
	lock_order::execute_update_for_mode(
		tx,
		LockResource::Tasks,
		vec![LockKey::Uuid(id)],
		LockMode::Update,
		true,
		|update| {
			update
				.value_expr(
					Alias::new("goal_verdicts"),
					Expr::value(serde_json::to_value(&detail.verdicts).unwrap_or_default()),
				)
				.and_where(Expr::col("id").eq(Expr::value(id)));
		},
	)
	.await?;
	let conducted: bool = native::query_scalar(
		&Query::select()
			.column(Alias::new("conducted"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(task.thread_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await?;
	if conducted && task.parent_id.is_none() {
		crate::apps::execution::models::event_records::append(tx,Some(task.thread_id),"topology.verdict",serde_json::json!({"task_id":id,"run_id":verdict.run_id,"summary":verdict.judgment.reason,"verdict":verdict})).await?;
	}

	Ok(verdict.clone())
}

/// Apply an edit to the locked Task. Only a proven Run authority may resume it.
pub(crate) async fn change_under<'tx>(
	tx: &mut (dyn TransactionExecutor + 'tx),
	task: &Task,
	actor: &str,
	input: Change,
	authority: Option<RunAuthority>,
	guard: &impl aidash_application::ports::federation::RemoteGoalGuard<
		dyn TransactionExecutor + 'tx,
		Error = Error,
	>,
) -> Result<(Detail, Option<Resend>)> {
	validate_goal(input.goal.as_deref())?;
	if input.goal != task.goal {
		let pinned: bool = native::query_scalar(
			&Query::select()
				.expr(Expr::exists(
					Query::select()
						.expr(Expr::value(1))
						.from(Alias::new("tasks"))
						.and_where(Expr::col("id").eq(Expr::value(task.id)))
						.and_where(
							Expr::col("node_handoff")
								.is_not_null()
								.or(Expr::col("parent_id").is_null().and(
									Expr::col("thread_id").in_subquery(
										Query::select()
											.column(Alias::new("id"))
											.from(Alias::new("threads"))
											.and_where(
												Expr::col("incoming_admission").is_not_null(),
											)
											.to_owned(),
									),
								)),
						)
						.to_owned(),
				))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut *tx)
		.await?;
		if pinned {
			return Err(Error::Conflict(
				"The Node handoff keeps its agreed Goal.".into(),
			));
		}
	}
	if task.created_by != actor {
		return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
	}
	let retry = input.resume
		&& task.status == TaskStatus::Running
		&& input.goal == task.goal
		&& task.revision.checked_sub(1) == Some(input.expected_revision);
	if !retry && task.revision != input.expected_revision {
		return Err(Error::Conflict("Task changed".into()));
	}
	let mut detail = detail(tx, task).await?;
	let mut remote = None;
	let mut resumed_task = false;
	if input.resume {
		let tenant: String = native::query_scalar(
			&Query::select()
				.column(Alias::new("tenant"))
				.from(Alias::new("tasks"))
				.and_where(Expr::col("id").eq(Expr::value(task.id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut *tx)
		.await?;
		match resume::resume_task(&mut *tx, &tenant, task, actor, &input, authority, retry).await? {
			Resumed::Replayed(resend) => {
				detail.goal = input.goal;
				return Ok((detail, resend));
			}
			Resumed::Restarted(resume) => {
				remote = resume;
				resumed_task = true;
			}
		}
	} else if task.status.is_terminal() {
		return Err(Error::Conflict("Task is terminal".into()));
	} else if input.goal != task.goal && guard.pinned(&mut *tx, task.id).await? {
		// Only the authorized resume above can carry a new Goal into an existing
		// remote execution. Advancing this Task alone would strand its receiver.
		return Err(Error::ToolRefused(
			aidash_domain::coordination::task::TaskRefusal::RemoteGoalPinned.refused(),
		));
	}
	if input.goal != task.goal || resumed_task {
		let edits = if input.goal != task.goal {
			detail.edits.push(Edit {
				goal: input.goal.clone(),
				edited_by: actor.to_owned(),
				edited_at: chrono::Utc::now(),
			});
			Some(serde_json::to_value(&detail.edits)?)
		} else {
			None
		};
		lock_order::execute_update_for_mode(
			tx,
			LockResource::Tasks,
			vec![LockKey::Uuid(task.id)],
			LockMode::Update,
			true,
			|update| {
				update
					.value_expr(Alias::new("revision"), Expr::col("revision").add(1))
					.and_where(Expr::col("id").eq(Expr::value(task.id)));
				if let Some(edits) = edits {
					update
						.value_expr(Alias::new("goal"), Expr::value(input.goal.clone()))
						.value_expr(Alias::new("goal_history"), Expr::value(edits));
				}
				if resumed_task {
					// Same-Goal and rewritten-Goal resumes both reset Task -> RUNNING atomically (#1621).
					update
						.value_expr(Alias::new("status"), Expr::value("RUNNING"))
						.value_expr(Alias::new("completion_key"), Expr::value(None::<String>))
						.value_expr(Alias::new("outcome"), Expr::value(None::<String>))
						.value_expr(Alias::new("outcome_reason"), Expr::value(None::<String>));
				}
			},
		)
		.await?;
		if input.goal != task.goal {
			crate::apps::execution::repositories::completion_reviews::retire_for_task(
				tx,
				task.id,
				"Goal changed during Completion Review",
			)
			.await?;
		}
	}
	detail.goal = input.goal;
	Ok((detail, remote))
}

pub(crate) async fn locked_execution(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
) -> Result<Option<RawRun>> {
	let mut query = Query::select();
	query
		.expr(Expr::col(ColumnRef::Asterisk))
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("id").eq(Expr::value(run)));
	lock_order::queries::query_optional_record(
		tx,
		LockResource::TaskExecutions,
		vec![LockKey::Uuid(run)],
		LockMode::Update,
		None,
		query,
	)
	.await
}

/// Restart a failed Run back to `Thinking` keyed on its settled attempt and resume operation ID.
async fn restart_settlement(
	tx: &mut dyn TransactionExecutor,
	mut run: Run,
	settlement_id: Uuid,
	operation_id: Uuid,
) -> Result<Run> {
	run.context.goal_resume_settlement = Some(settlement_id);
	run.context.goal_resume_operation = Some(operation_id);
	finish_restart(tx, run).await
}

/// The caller has locked the completed Root Task and accepted this message
/// as a continuation. Keep the transcript and the execution's pinned bindings.
pub(crate) async fn restart(
	tx: &mut dyn TransactionExecutor,
	mut run: Run,
	message_id: Uuid,
) -> Result<Run> {
	run.context.goal_resume_message = Some(message_id);
	finish_restart(tx, run).await
}

async fn finish_restart(tx: &mut dyn TransactionExecutor, mut run: Run) -> Result<Run> {
	if run.recovery.queue_hold_fenced {
		return Err(Error::Conflict(
			"Run is fenced by a Work Queue Judgment Hold; recover the item via topology_apply and queue_resume or migrate_item"
				.into(),
		));
	}
	run.recovery.handoff_task = None;
	// What the ended attempt gave up is in its own settlement.
	run.recovery.early_abandoned_tasks.clear();
	run.context.final_completion = None;
	run.context.final_settlement = None;
	run.context.task_outcome = None;
	crate::apps::execution::repositories::completion_reviews::retire_for_run(
		tx,
		run.id,
		"Card continued with a new completion attempt",
	)
	.await?;
	run.context.completion_attempt = run
		.context
		.completion_attempt
		.checked_add(1)
		.ok_or_else(|| Error::Conflict("Completion attempt limit reached".into()))?;
	run.context.goal_transcript = None;
	run.context.goal_judging = Default::default();
	run.state = RunState::Thinking(ThinkingState::default());
	// The Run goes on with the edited goal: it neither waits nor has ended (#1848).
	run.causes.current_wait = None;
	run.causes.terminal_cause = None;
	let next = run.step.saturating_add(1);
	let pending = run.stored_pending()?;
	let context = serde_json::to_value(&run.context)?;
	let causes = serde_json::to_value(&run.causes)?;
	let changed = crate::database::lock_order::execute_update_for_mode(
		tx,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(run.id)],
		crate::database::lock_order::LockMode::Update,
		true,
		|update| {
			update
				.value_expr(Alias::new("phase"), Expr::value("THINKING"))
				.value_expr(Alias::new("step"), Expr::value(next))
				.value_expr(Alias::new("pending"), Expr::value(pending))
				.value_expr(Alias::new("context"), Expr::value(context))
				.value_expr(Alias::new("control"), Expr::value("ACTIVE"))
				.value_expr(Alias::new("causes"), Expr::value(causes))
				.value_expr(Alias::new("revision"), Expr::col("revision").add(1))
				.and_where(Expr::col("id").eq(Expr::value(run.id)))
				.and_where(Expr::col("revision").eq(run.revision));
		},
	)
	.await?;
	if changed != 1 {
		return Err(Error::Conflict("Execution changed".into()));
	}
	crate::apps::execution::repositories::interventions::transition(
		tx,
		run.id,
		aidash_domain::intervention::Recovery::Automatic,
		"",
	)
	.await?
	.defer_to_sweep();
	run.step = next;
	run.revision += 1;
	run.control = aidash_domain::RunControl::Active;
	Ok(run)
}
