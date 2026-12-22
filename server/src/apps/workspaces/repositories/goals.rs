//! Task Goals and verdicts, under the Thread's authorization transaction.

use crate::{Error, Result, database::native};
use aidash_domain::{
	Run, RunControl, RunInspection, RunState, Task, TaskStatus, ThinkingState,
	goal::{Edit, VerdictRecord, validate_goal},
	run_state::RawRun,
	settlement::{
		AuthorizedResume, ForbiddenReason, GoalChange, LiveResumeCheck, SettlementOutcome,
		SettlementRecord,
	},
};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, LockType, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Serialize, JsonSchema)]
#[schemars(rename = "TaskGoalDetail")]
pub(crate) struct Detail {
	pub goal: Option<String>,
	pub edits: Vec<Edit>,
	pub verdicts: Vec<VerdictRecord>,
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
		query.lock(LockType::Update);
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
	.fetch_one(tx)
	.await?;
	let read = |column| {
		row.try_get::<Option<Value>>(column)
			.map(|value| value.unwrap_or_else(|| serde_json::json!([])))
	};
	Ok(Detail {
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
	let task = locked_task(tx, id).await?;
	if task.goal.as_deref() != Some(&verdict.goal) || task.status != TaskStatus::Running {
		return Err(Error::Conflict(
			"Verdict belongs to another Goal or execution".into(),
		));
	}
	let mut detail = detail(tx, &task).await?;
	if let Some(existing) = detail.verdicts.iter().find(|existing| {
		existing.run_id == verdict.run_id
			&& existing.response_epoch == verdict.response_epoch
			&& existing.goal == verdict.goal
	}) {
		return Ok(existing.clone());
	}
	detail.verdicts.push(verdict.clone());
	native::query(
		&Query::update()
			.table(Alias::new("tasks"))
			.value_expr(
				Alias::new("goal_verdicts"),
				Expr::value(serde_json::to_value(detail.verdicts)?),
			)
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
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

pub(crate) struct RemoteResume {
	pub grant_id: Uuid,
	pub settlement_id: Uuid,
	pub operation_id: Uuid,
}

pub(crate) async fn change(
	tx: &mut dyn TransactionExecutor,
	task: &Task,
	actor: &str,
	input: Change,
) -> Result<(Detail, Option<RemoteResume>)> {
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
	let tenant: String = native::query_scalar(
		&Query::select()
			.column(Alias::new("tenant"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(task.id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await?;
	if input.goal != task.goal && input.goal.is_some() {
		use crate::apps::identity::repositories::goal_judge;
		let working = working_model(tx, task).await?;
		goal_judge::validate_window(tx, &tenant, input.goal.as_deref(), working.as_ref()).await?;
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
		if !retry && task.status != TaskStatus::Failed {
			return Err(Error::Conflict(
				"Resuming requires a failed Task with a settled attempt".into(),
			));
		}
		use crate::apps::execution::repositories::settlement as settlement_repo;
		let settlement = settlement_repo::latest_for_task_in(tx, task.id)
			.await?
			.ok_or_else(|| Error::Conflict("Task has no settled attempt to resume".into()))?;
		let SettlementOutcome::RunAttempt { run_id, .. } = settlement.outcome() else {
			return Err(Error::Conflict(
				"Only Run attempts can be resumed through the goal endpoint".into(),
			));
		};
		let run_id = *run_id;
		let acks = settlement_repo::acknowledgements_for_in(tx, settlement.id()).await?;
		let goal_change = if input.goal == task.goal {
			GoalChange::KeepSame {
				goal: task.goal.clone().unwrap_or_default(),
			}
		} else {
			GoalChange::Rewritten {
				previous: task.goal.clone().unwrap_or_default(),
				next: input.goal.clone().unwrap_or_default(),
			}
		};
		let operation_id = input
			.operation_id
			.unwrap_or_else(|| settlement.id().as_uuid());
		if let Some(raw) = locked_execution(tx, run_id).await? {
			if raw.metadata.task_id != task.id {
				return Err(Error::ForbiddenBecause(
					ForbiddenReason::ThreadVisibilityDenied,
				));
			}
			let decoded = raw.decode()?;
			if retry
				&& (decoded.context.goal_resume_settlement == Some(settlement.id().as_uuid())
					|| decoded.context.goal_resume_operation == Some(operation_id))
			{
				detail.goal = input.goal;
				return Ok((detail, None));
			}
			let pre_dispatch_safe = decoded.control != RunControl::Cancelled;
			let authorized = AuthorizedResume::evaluate(
				&settlement,
				LiveResumeCheck {
					requester: actor.to_owned(),
					tenant: tenant.clone(),
					task_id: task.id,
					run_id,
					expected_task_revision: task.revision,
					expected_run_revision: decoded.revision,
					operation_id,
					goal_change,
					acknowledgements: &acks,
					pre_dispatch_safe,
					authority_current: true,
					budget_available: true,
					resources_ready: true,
					has_unresolved_taint: false,
				},
			)
			.map_err(|denied| Error::Conflict(denied.to_string()))?;
			resume_settlement(tx, decoded, &authorized).await?;
			resumed_task = true;
		} else {
			let grant_id = native::query_scalar(
				&Query::select()
					.column(Alias::new("grant_id"))
					.from(Alias::new("authorization_remote_execution"))
					.and_where(Expr::col("task_id").eq(Expr::value(task.id)))
					.and_where(Expr::col("admission_id").eq(Expr::value(run_id)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut *tx)
			.await?
			.ok_or_else(|| Error::Conflict("Execution is unavailable".into()))?;
			let authorized = AuthorizedResume::evaluate(
				&settlement,
				LiveResumeCheck {
					requester: actor.to_owned(),
					tenant: tenant.clone(),
					task_id: task.id,
					run_id,
					expected_task_revision: task.revision,
					expected_run_revision: 0,
					operation_id,
					goal_change,
					acknowledgements: &acks,
					pre_dispatch_safe: true,
					authority_current: true,
					budget_available: true,
					resources_ready: true,
					has_unresolved_taint: false,
				},
			)
			.map_err(|denied| Error::Conflict(denied.to_string()))?;
			resumed_task = !retry;
			remote = Some(RemoteResume {
				grant_id,
				settlement_id: authorized.settlement_id().as_uuid(),
				operation_id: authorized.operation_id(),
			});
		}
	} else if task.status.is_terminal() {
		return Err(Error::Conflict("Task is terminal".into()));
	}
	if input.goal != task.goal || resumed_task {
		let mut update = Query::update();
		update
			.table(Alias::new("tasks"))
			.value_expr(Alias::new("revision"), Expr::col("revision").add(1))
			.and_where(Expr::col("id").eq(Expr::value(task.id)));
		if input.goal != task.goal {
			detail.edits.push(Edit {
				goal: input.goal.clone(),
				edited_by: actor.to_owned(),
				edited_at: chrono::Utc::now(),
			});
			update
				.value_expr(Alias::new("goal"), Expr::value(input.goal.clone()))
				.value_expr(
					Alias::new("goal_history"),
					Expr::value(serde_json::to_value(&detail.edits)?),
				);
		}
		if resumed_task {
			// Same-Goal and rewritten-Goal resumes both reset Task -> RUNNING atomically (#1621).
			update
				.value_expr(Alias::new("status"), Expr::value("RUNNING"))
				.value_expr(Alias::new("completion_key"), Expr::value(None::<String>))
				.value_expr(Alias::new("outcome"), Expr::value(None::<String>))
				.value_expr(Alias::new("outcome_reason"), Expr::value(None::<String>));
		}
		native::query(&update.to_string(PostgresQueryBuilder))
			.execute(tx)
			.await?;
	}
	detail.goal = input.goal;
	Ok((detail, remote))
}

pub(crate) async fn locked_execution(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
) -> Result<Option<RawRun>> {
	crate::database::query_as(
		&Query::select()
			.expr(Expr::col(ColumnRef::Asterisk))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.lock(LockType::Update)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(tx)
	.await
}

pub(crate) async fn resume_settlement(
	tx: &mut dyn TransactionExecutor,
	run: Run,
	authorized: &AuthorizedResume,
) -> Result<RunInspection> {
	if run.context.goal_resume_settlement == Some(authorized.settlement_id().as_uuid())
		|| run.context.goal_resume_operation == Some(authorized.operation_id())
	{
		return Ok(run.into());
	}
	if !matches!(run.state, RunState::Failed(_)) {
		return Err(Error::Conflict(
			"Execution has not settled as failed".into(),
		));
	}
	restart_settlement(
		tx,
		run,
		authorized.settlement_id().as_uuid(),
		authorized.operation_id(),
	)
	.await
	.map(Into::into)
}

pub(crate) async fn resume_remote_settlement(
	tx: &mut dyn TransactionExecutor,
	run: Run,
	settlement: &SettlementRecord,
	operation_id: Uuid,
) -> Result<RunInspection> {
	if run.context.goal_resume_settlement == Some(settlement.id().as_uuid())
		|| run.context.goal_resume_operation == Some(operation_id)
	{
		return Ok(run.into());
	}
	if !matches!(run.state, RunState::Failed(_)) || run.control == RunControl::Cancelled {
		return Err(Error::Conflict(
			"Execution has not settled as resumable".into(),
		));
	}
	let acks = crate::apps::execution::repositories::settlement::acknowledgements_for_in(
		tx,
		settlement.id(),
	)
	.await?;
	if matches!(
		settlement.effective_retry_class(&acks),
		aidash_domain::settlement::RetryClass::Never
			| aidash_domain::settlement::RetryClass::RequiresHuman
	) {
		return Err(Error::Conflict(
			"Settlement is not eligible for resume".into(),
		));
	}
	restart_settlement(tx, run, settlement.id().as_uuid(), operation_id)
		.await
		.map(Into::into)
}

/// Legacy mixed-version resume retained only for `RemoteExecutionControl::ResumeGoal`.
pub(crate) async fn resume(
	tx: &mut dyn TransactionExecutor,
	run: Run,
	message_id: Uuid,
) -> Result<RunInspection> {
	if run.context.goal_resume_message == Some(message_id) {
		return Ok(run.into());
	}
	if !matches!(run.state, RunState::Failed(_))
		|| !run
			.context
			.final_completion
			.as_ref()
			.is_some_and(|completion| completion.message_id == message_id && completion.failed())
	{
		return Err(Error::Conflict("Execution has not settled".into()));
	}
	restart(tx, run, message_id).await.map(Into::into)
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
	run.recovery.handoff_task = None;
	run.context.final_completion = None;
	run.context.final_settlement = None;
	run.context.task_outcome = None;
	run.context.completion_attempt = run
		.context
		.completion_attempt
		.checked_add(1)
		.ok_or_else(|| Error::Conflict("Completion attempt limit reached".into()))?;
	run.context.goal_transcript = None;
	run.context.goal_judging = Default::default();
	run.state = RunState::Thinking(ThinkingState::default());
	let next = run.step.saturating_add(1);
	let changed = native::query(
		&Query::update()
			.table(Alias::new("task_executions"))
			.value_expr(Alias::new("phase"), Expr::value("THINKING"))
			.value_expr(Alias::new("step"), Expr::value(next))
			.value_expr(Alias::new("pending"), Expr::value(run.stored_pending()?))
			.value_expr(
				Alias::new("context"),
				Expr::value(serde_json::to_value(&run.context)?),
			)
			.value_expr(Alias::new("control"), Expr::value("ACTIVE"))
			.value_expr(Alias::new("error"), Expr::value(None::<String>))
			.value_expr(Alias::new("revision"), Expr::col("revision").add(1))
			.and_where(Expr::col("id").eq(Expr::value(run.id)))
			.and_where(Expr::col("revision").eq(run.revision))
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	if changed.rows_affected() != 1 {
		return Err(Error::Conflict("Execution changed".into()));
	}
	run.step = next;
	run.revision += 1;
	run.control = aidash_domain::RunControl::Active;
	run.error = None;
	Ok(run)
}

async fn working_model(
	tx: &mut dyn TransactionExecutor,
	task: &Task,
) -> Result<Option<aidash_domain::registry::EntityRef>> {
	if let Some(selection) = &task.task_model {
		return Ok(Some(selection.model.clone()));
	}
	let context: Option<Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("context"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("task_id").eq(Expr::value(task.id)))
			.order_by(Alias::new("created_at"), reinhardt::query::Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?;
	let Some(context) = context else {
		return Ok(None);
	};
	let selected = context["binding_snapshot"].clone();
	if selected.is_null() {
		return Ok(None);
	}
	let snapshot: aidash_domain::registry::bindings::BindingSnapshot =
		serde_json::from_value(selected)?;
	let config = aidash_domain::registry::AgentConfig::from_snapshot(&snapshot)?;
	Ok(config.model)
}
