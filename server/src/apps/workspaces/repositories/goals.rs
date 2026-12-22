//! Task Goals and verdicts, under the Thread's authorization transaction.

use crate::{
	Error, Result,
	database::{
		lock_order::{self, LockKey, LockMode, LockResource},
		native,
	},
};
use aidash_domain::{
	Run, RunInspection, RunState, Task, TaskStatus, ThinkingState,
	goal::{Edit, Verdict, VerdictRecord, validate_goal},
	run_state::RawRun,
};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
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
		return lock_order::queries::query_optional_record(
			tx,
			LockResource::Tasks,
			vec![LockKey::Uuid(id)],
			LockMode::Update,
			None,
			query,
		)
		.await?
		.ok_or(Error::Forbidden);
	}
	crate::database::query_as(&query.to_string(PostgresQueryBuilder))
		.fetch_optional(tx)
		.await?
		.ok_or(Error::Forbidden)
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

pub(crate) struct RemoteResume {
	pub grant_id: Uuid,
	pub message_id: Uuid,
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
		return Err(Error::Forbidden);
	}
	if input.goal != task.goal && input.goal.is_some() {
		use crate::apps::identity::repositories::goal_judge;
		let tenant: String = native::query_scalar(
			&Query::select()
				.column(Alias::new("tenant"))
				.from(Alias::new("tasks"))
				.and_where(Expr::col("id").eq(Expr::value(task.id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut *tx)
		.await?;
		let working = working_model(tx, task).await?;
		goal_judge::validate_window(tx, &tenant, input.goal.as_deref(), working.as_ref()).await?;
	}
	let retry = input.resume
		&& task.status == TaskStatus::Running
		&& task.goal.is_some()
		&& input.goal == task.goal
		&& task.revision.checked_sub(1) == Some(input.expected_revision);
	if !retry && task.revision != input.expected_revision {
		return Err(Error::Conflict("Task changed".into()));
	}
	let mut detail = detail(tx, task).await?;
	let mut remote = None;
	if input.resume {
		if !retry
			&& (task.status != TaskStatus::Failed
				|| input.goal.is_none()
				|| input.goal == task.goal)
		{
			return Err(Error::Conflict(
				"Resuming requires a rewritten Goal on a failed Task".into(),
			));
		}
		let (message_id, run_id) = last_completion_message(tx, task.id, task.thread_id).await?;
		if let Some(raw) = locked_execution(tx, run_id).await? {
			if raw.metadata.task_id != task.id {
				return Err(Error::Forbidden);
			}
			resume(tx, raw.decode()?, message_id).await?;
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
			remote = Some(RemoteResume {
				grant_id,
				message_id,
			});
		}
	} else if task.status.is_terminal() {
		return Err(Error::Conflict("Task is terminal".into()));
	}
	if input.goal != task.goal {
		detail.edits.push(Edit {
			goal: input.goal.clone(),
			edited_by: actor.to_owned(),
			edited_at: chrono::Utc::now(),
		});
		let edits = serde_json::to_value(&detail.edits)?;
		lock_order::execute_update_for_mode(
			tx,
			LockResource::Tasks,
			vec![LockKey::Uuid(task.id)],
			LockMode::Update,
			true,
			|update| {
				update
					.value_expr(Alias::new("goal"), Expr::value(input.goal.clone()))
					.value_expr(Alias::new("goal_history"), Expr::value(edits))
					.value_expr(Alias::new("revision"), Expr::col("revision").add(1))
					.and_where(Expr::col("id").eq(Expr::value(task.id)));
				if input.resume {
					update
						.value_expr(Alias::new("status"), Expr::value("RUNNING"))
						.value_expr(Alias::new("completion_key"), Expr::value(None::<String>))
						.value_expr(Alias::new("outcome"), Expr::value(None::<String>))
						.value_expr(Alias::new("outcome_reason"), Expr::value(None::<String>));
				}
			},
		)
		.await?;
	}
	detail.goal = input.goal;
	Ok((detail, remote))
}

pub(crate) async fn last_completion_message(
	tx: &mut dyn TransactionExecutor,
	task: Uuid,
	thread: Uuid,
) -> Result<(Uuid, Uuid)> {
	let row = native::query(
		&Query::select()
			.columns(["id", "idempotency_key", "completion"].map(Alias::new))
			.from(Alias::new("messages"))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.and_where(Expr::cust_with_values(
				"(completion->>'task_id')::uuid = ?",
				[Expr::value(task)],
			))
			.order_by(Alias::new("created_at"), reinhardt::query::Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(tx)
	.await?
	.ok_or_else(|| Error::Conflict("Task has no failed Completion Message".into()))?;
	let completion: aidash_domain::deliverable::CompletionDetails =
		serde_json::from_value(row.try_get("completion")?)?;
	if completion.outcome != Some(aidash_domain::goal::TaskOutcome::CouldNot)
		&& !completion
			.verdict
			.is_some_and(|judgment| judgment.verdict == Verdict::Impossible)
	{
		return Err(Error::Conflict(
			"Task has no resumable Completion Message".into(),
		));
	}
	let key: String = row.try_get("idempotency_key")?;
	let run_id = key
		.split(':')
		.next()
		.and_then(|id| Uuid::parse_str(id).ok())
		.ok_or_else(|| Error::Conflict("Execution is unavailable".into()))?;
	Ok((row.try_get("id")?, run_id))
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

/// The caller has locked the completed Root Task and accepted this message
/// as a continuation. Keep the transcript and the execution's pinned bindings.
pub(crate) async fn restart(
	tx: &mut dyn TransactionExecutor,
	mut run: Run,
	message_id: Uuid,
) -> Result<Run> {
	run.recovery.handoff_task = None;
	run.context.goal_resume_message = Some(message_id);
	run.context.final_completion = None;
	run.context.task_outcome = None;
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
	run.step = next;
	run.revision += 1;
	run.control = aidash_domain::RunControl::Active;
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
