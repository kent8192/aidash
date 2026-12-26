//! Whether a failed attempt may go on now (#1621, ADR 0253 Section 5.3).
//!
//! Every fact is read in the transaction that resumes. A fact that cannot be
//! read ends that transaction with its error, so nothing resumes on a guess.

use super::{Change, locked_execution, restart_settlement, task};
use crate::database::lock_order::LockMode;
use crate::{
	Error, Result,
	apps::{
		execution::repositories::{settlement as settlement_repo, subnodes},
		identity::repositories::budgets::{self, Charge},
		workspaces::repositories::{duties, lineage},
	},
	database::native,
};
use aidash_domain::{
	Run, RunControl, RunInspection, RunState, Task, TaskStatus,
	budgets::Gate,
	settlement::{
		AttemptId, AuthorizedResume, ExternalEffectAcknowledgement, ForbiddenReason, GoalChange,
		LiveResumeCheck, NonEmptyReason, ResumeDenied, RetryClass, SettlementId, SettlementOutcome,
		SettlementRecord,
	},
};
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use uuid::Uuid;

/// What only the authorization layer can say about the Run a person resumes:
/// they may control it, and `current` when its own delegation chain still holds
/// under the policy this transaction locked.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RunAuthority {
	pub run: Uuid,
	pub current: bool,
}

/// A resume the Home authorized, as the executing Node has to carry it out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RemoteResume {
	pub settlement_id: Uuid,
	pub operation_id: Uuid,
	pub acknowledged: BTreeSet<Uuid>,
	pub goal_rewritten: bool,
}

/// A resume this Home authorized for a Run on another Node, kept beside the
/// Run's binding. A retry sends it again as it is: judging it anew would see
/// the Goal it already wrote and call the resume unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SavedResume {
	settlement_id: Uuid,
	operation_id: Uuid,
	goal_change: GoalChange,
	acknowledged: BTreeSet<Uuid>,
	/// What the resume took off the ended Task, to put back if it is refused.
	completion_key: Option<String>,
	outcome: Option<String>,
	outcome_reason: Option<String>,
	/// The executing Node refused it, so the Task ended again as it was.
	#[serde(default)]
	refused: bool,
	/// It was sent more than once, so a refusal no longer proves that no send
	/// started the attempt.
	#[serde(default)]
	resent: bool,
}

impl SavedResume {
	fn remote(&self) -> RemoteResume {
		RemoteResume {
			settlement_id: self.settlement_id,
			operation_id: self.operation_id,
			acknowledged: self.acknowledged.clone(),
			goal_rewritten: matches!(self.goal_change, GoalChange::Rewritten { .. }),
		}
	}
}

/// The Run's binding at this Home, locked, with what its grant says.
struct Binding {
	grant_id: Uuid,
	activated: bool,
	revoked: bool,
	root_subject: String,
	/// The receiver's executor, the only one whose claim keeps the grant live.
	holder: Option<String>,
	resume: Option<SavedResume>,
}

async fn binding_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: Uuid,
	run: Uuid,
) -> Result<Option<Binding>> {
	// orm-query-exception: the same predicate finds the row and then locks it.
	let mut query = Query::select();
	query
		.from(Alias::new("authorization_remote_execution"))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("task_id").eq(Expr::value(task)))
		.and_where(Expr::col("admission_id").eq(Expr::value(run)));
	// Every other lock of this row names it by its grant.
	let Some(grant) = native::query_scalar::<Uuid>(
		&query
			.clone()
			.column(Alias::new("grant_id"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?
	else {
		return Ok(None);
	};
	let Some(bound) = crate::database::lock_order::late::query_optional(
		&mut *tx,
		crate::database::lock_order::LockResource::AuthorizationRemoteExecution,
		vec![crate::database::lock_order::LockKey::Uuid(grant)],
		crate::database::lock_order::LockMode::Update,
		query
			.columns(["grant_id", "activated_at", "resume"].map(Alias::new))
			.and_where(Expr::col("grant_id").eq(Expr::value(grant)))
			.to_owned(),
	)
	.await?
	else {
		return Ok(None);
	};
	let grant_id: Uuid = bound.try_get("grant_id")?;
	let grant = native::query(
		&Query::select()
			.columns(["revoked", "root_subject", "subject_chain"].map(Alias::new))
			.from(Alias::new("authorization_remote_grants"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").eq(Expr::value(grant_id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(tx)
	.await?;
	Ok(Some(Binding {
		grant_id,
		activated: bound
			.try_get::<Option<DateTime<Utc>>>("activated_at")?
			.is_some(),
		revoked: grant.try_get("revoked")?,
		root_subject: grant.try_get("root_subject")?,
		holder: grant.try_get::<Vec<String>>("subject_chain")?.pop(),
		resume: bound
			.try_get::<Option<Value>>("resume")?
			.map(serde_json::from_value)
			.transpose()?,
	}))
}

/// A Thread that was archived or deleted takes no more work.
async fn thread_takes_work(tx: &mut dyn TransactionExecutor, thread: Uuid) -> Result<bool> {
	native::query_scalar(
		&Query::select()
			.expr(Expr::exists(
				Query::select()
					.expr(Expr::value(1))
					.from(Alias::new("threads"))
					.and_where(Expr::col("id").eq(Expr::value(thread)))
					.and_where(Expr::col("archived_at").is_null())
					.and_where(Expr::col("deleted_at").is_null())
					.to_owned(),
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(tx)
	.await
}

/// Every call of the Run has an answer: a receipt, a refusal, an uncertain
/// result the model was told of, or a place among its unrecorded calls. A call
/// still open could land after the Run went on. A cancelled Run never goes on.
async fn dispatch_settled(tx: &mut dyn TransactionExecutor, run: &Run) -> Result<bool> {
	if run.control == RunControl::Cancelled {
		return Ok(false);
	}
	let open: bool = native::query_scalar(
		&Query::select()
			.expr(Expr::exists(
				Query::select()
					.expr(Expr::value(1))
					.from(Alias::new("invocations"))
					.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
					.and_where(Expr::col("status").eq(Expr::value("STARTED")))
					.to_owned(),
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(tx)
	.await?;
	Ok(!open)
}

async fn budget_open(tx: &mut dyn TransactionExecutor, run: Uuid) -> Result<bool> {
	let (gate, _) = budgets::gate(tx, run, Utc::now()).await?;
	Ok(gate == Gate::Open)
}

/// The Budgets of this Home that cover a Task another Node works on.
async fn home_budget_open(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: &Task,
	root_subject: String,
) -> Result<bool> {
	let duty: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("duty_id"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(task.id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await?;
	let charge = Charge {
		tenant: tenant.to_owned(),
		node: duties::thread_node(&mut *tx, tenant, task.thread_id).await?,
		root_subject,
		duty: duty.unwrap_or_else(Uuid::nil),
	};
	let (gate, _) = budgets::gate_for(tx, &charge, Utc::now()).await?;
	Ok(gate == Gate::Open)
}

fn refused(denied: ResumeDenied) -> Error {
	match denied {
		ResumeDenied::AuthorityNotCurrent => {
			Error::ForbiddenBecause(ForbiddenReason::ReadRecheckFailed)
		}
		denied => Error::Conflict(denied.to_string()),
	}
}

/// The failed attempt a person may continue, and the calls they check first.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[schemars(rename = "TaskStoppedAttempt")]
pub(crate) struct StoppedAttempt {
	pub settlement_id: Uuid,
	/// Judged with the acknowledgements given so far.
	pub retry_class: RetryClass,
	/// Calls that may have partly happened. Each needs an acknowledgement
	/// before the Task can go on.
	pub unrecorded_calls: Vec<StoppedCall>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
#[schemars(rename = "TaskUnrecordedCall")]
pub(crate) struct StoppedCall {
	pub invocation_id: Uuid,
	pub tool: String,
	pub acknowledgement: Option<CallAcknowledgement>,
}

/// What a person found when they checked the outside effect of a call.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[schemars(rename = "TaskCallAcknowledgement")]
pub(crate) struct CallAcknowledgement {
	pub acknowledged_by: String,
	pub acknowledged_at: DateTime<Utc>,
	pub note: String,
}

/// A person checked the outside effect of one unrecorded call.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(rename = "TaskCallAcknowledge")]
pub(crate) struct Acknowledge {
	/// The end the person looked at. A later end of the Task refuses it.
	pub settlement_id: Uuid,
	/// What they found, for whoever resumes the Task.
	pub note: String,
}

const NOTE_MAX_CHARS: usize = 2000;

/// Only for a reader who may control the Run: it names the Run's tool calls.
pub(crate) async fn stopped_in(
	tx: &mut dyn TransactionExecutor,
	task: Uuid,
) -> Result<Option<StoppedAttempt>> {
	let Some(settlement) = settlement_repo::latest_for_task_in(&mut *tx, task).await? else {
		return Ok(None);
	};
	if !matches!(settlement.outcome(), SettlementOutcome::RunAttempt { .. }) {
		return Ok(None);
	}
	let given = settlement_repo::acknowledgements_for_in(tx, settlement.id()).await?;
	Ok(Some(StoppedAttempt {
		settlement_id: settlement.id().as_uuid(),
		retry_class: settlement.effective_retry_class(&given),
		unrecorded_calls: settlement
			.unrecorded_calls()
			.iter()
			.map(|call| StoppedCall {
				invocation_id: call.invocation_id,
				tool: call.tool.clone(),
				acknowledgement: given
					.iter()
					.find(|given| given.invocation_id == call.invocation_id)
					.map(|given| CallAcknowledgement {
						acknowledged_by: given.acknowledged_by.clone(),
						acknowledged_at: given.acknowledged_at,
						note: given.note.as_str().to_owned(),
					}),
			})
			.collect(),
	}))
}

/// Record that `actor` checked `call` of the failed attempt `task` stands on.
/// Only the person who may resume the Task answers for its calls. The recorded
/// call itself never changes (#1195).
pub(crate) async fn acknowledge_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: &Task,
	actor: &str,
	call: Uuid,
	input: &Acknowledge,
) -> Result<()> {
	if task.created_by != actor {
		return Err(Error::ForbiddenBecause(ForbiddenReason::PolicyDenied));
	}
	if input.note.chars().count() > NOTE_MAX_CHARS {
		return Err(Error::Invalid(format!(
			"The note is longer than {NOTE_MAX_CHARS} characters"
		)));
	}
	let settlement = settlement_repo::latest_for_task_in(&mut *tx, task.id)
		.await?
		.filter(|settlement| {
			task.status == TaskStatus::Failed && settlement.id().as_uuid() == input.settlement_id
		})
		.ok_or_else(|| Error::Conflict("The Task no longer stands on that end".into()))?;
	settlement_repo::acknowledge_in(
		tx,
		tenant,
		settlement.id(),
		&ExternalEffectAcknowledgement {
			invocation_id: call,
			acknowledged_by: actor.to_owned(),
			acknowledged_at: Utc::now(),
			note: NonEmptyReason::parse(input.note.trim())?,
		},
	)
	.await?;
	Ok(())
}

/// A resume to send, and the grant that names its Run.
pub(crate) struct Resend {
	pub grant_id: Uuid,
	pub resume: RemoteResume,
}

/// What [`super::change_under`] writes on the Task when it resumes.
pub(super) enum Resumed {
	/// The answer to a repeated request. Nothing changes, but a resume the
	/// executing Node may not have heard is sent again.
	Replayed(Option<Resend>),
	Restarted(Option<Resend>),
}

/// Resume `task` from its latest settlement. `retry` marks a repeated request
/// for the resume that already lifted the Task to `RUNNING`.
pub(super) async fn resume_task(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: &Task,
	actor: &str,
	input: &Change,
	authority: Option<RunAuthority>,
	retry: bool,
) -> Result<Resumed> {
	if !retry && task.status != TaskStatus::Failed {
		return Err(Error::Conflict(
			"Resuming requires a failed Task with a settled attempt".into(),
		));
	}
	let settlement = settlement_repo::latest_for_task_in(&mut *tx, task.id)
		.await?
		.ok_or_else(|| Error::Conflict("Task has no settled attempt to resume".into()))?;
	let SettlementOutcome::RunAttempt { run_id, .. } = settlement.outcome() else {
		return Err(Error::Conflict(
			"Only Run attempts can be resumed through the goal endpoint".into(),
		));
	};
	let run_id = *run_id;
	let acknowledgements =
		settlement_repo::acknowledgements_for_in(&mut *tx, settlement.id()).await?;
	let operation_id = input
		.operation_id
		.unwrap_or_else(|| settlement.id().as_uuid());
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
	let current = authority.is_some_and(|authority| authority.run == run_id && authority.current);
	let has_unresolved_taint =
		lineage::task_has_unresolved_taint_in(&mut *tx, tenant, task).await?;
	let check = |goal_change: GoalChange| LiveResumeCheck {
		requester: actor.to_owned(),
		tenant: tenant.to_owned(),
		task_id: task.id,
		run_id,
		expected_task_revision: task.revision,
		expected_run_revision: 0,
		operation_id,
		goal_change,
		acknowledgements: &acknowledgements,
		pre_dispatch_safe: false,
		authority_current: false,
		budget_available: false,
		resources_ready: false,
		has_unresolved_taint,
	};

	if let Some(raw) = locked_execution(&mut *tx, run_id).await? {
		if raw.metadata.task_id != task.id {
			return Err(Error::ForbiddenBecause(
				ForbiddenReason::ThreadVisibilityDenied,
			));
		}
		let run = raw.decode()?;
		if replays(&run, settlement.id(), operation_id)? {
			return Ok(Resumed::Replayed(None));
		}
		if retry {
			return Err(Error::Conflict("Task changed".into()));
		}
		let authorized = AuthorizedResume::evaluate(
			&settlement,
			LiveResumeCheck {
				expected_run_revision: run.revision,
				pre_dispatch_safe: dispatch_settled(&mut *tx, &run).await?,
				authority_current: current,
				budget_available: budget_open(&mut *tx, run.id).await?,
				resources_ready: thread_takes_work(&mut *tx, run.thread_id).await?
					&& !subnodes::safety_paused(&mut *tx, run.id, LockMode::NoKeyUpdate).await?,
				..check(goal_change)
			},
		)
		.map_err(refused)?;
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
		.await?;
		return Ok(Resumed::Restarted(None));
	}

	let binding = binding_in(&mut *tx, tenant, task.id, run_id)
		.await?
		.ok_or_else(|| Error::Conflict("Execution is unavailable".into()))?;
	let saved = binding
		.resume
		.filter(|saved| saved.settlement_id == settlement.id().as_uuid());
	if retry {
		return match saved {
			Some(mut saved) if saved.operation_id == operation_id && !saved.refused => {
				saved.resent = true;
				save(tx, binding.grant_id, &saved, task.revision).await?;
				Ok(Resumed::Replayed(Some(Resend {
					grant_id: binding.grant_id,
					resume: saved.remote(),
				})))
			}
			_ => Err(Error::Conflict("Task changed".into())),
		};
	}
	// A refused resume already wrote its Goal. Asking again for the same Goal
	// still continues with a rewritten one.
	let goal_change = match (goal_change, saved.map(|saved| saved.goal_change)) {
		(GoalChange::KeepSame { goal }, Some(GoalChange::Rewritten { previous, next }))
			if next == goal =>
		{
			GoalChange::Rewritten { previous, next }
		}
		(goal_change, _) => goal_change,
	};
	let authorized = AuthorizedResume::evaluate(
		&settlement,
		LiveResumeCheck {
			// The Run's calls are the executing Node's to answer for: it froze
			// them in this settlement, and checks them again before it restarts.
			pre_dispatch_safe: binding.activated,
			authority_current: current
				&& !binding.revoked
				&& binding.holder.is_some()
				&& binding.holder == task.owner,
			budget_available: home_budget_open(&mut *tx, tenant, task, binding.root_subject)
				.await?,
			resources_ready: thread_takes_work(&mut *tx, task.thread_id).await?,
			..check(goal_change.clone())
		},
	)
	.map_err(refused)?;
	let ended = native::query(
		&Query::select()
			.columns(["completion_key", "outcome", "outcome_reason"].map(Alias::new))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(task.id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *tx)
	.await?;
	let saved = SavedResume {
		settlement_id: authorized.settlement_id().as_uuid(),
		operation_id: authorized.operation_id(),
		goal_change,
		acknowledged: aidash_domain::settlement::acknowledged_calls(&acknowledgements),
		completion_key: ended.try_get("completion_key")?,
		outcome: ended.try_get("outcome")?,
		outcome_reason: ended.try_get("outcome_reason")?,
		refused: false,
		resent: false,
	};
	save(tx, binding.grant_id, &saved, task.revision + 1).await?;
	Ok(Resumed::Restarted(Some(Resend {
		grant_id: binding.grant_id,
		resume: saved.remote(),
	})))
}

/// Keep `saved` with the binding, which follows the Task to `revision`.
async fn save(
	tx: &mut dyn TransactionExecutor,
	grant: Uuid,
	saved: &SavedResume,
	revision: i64,
) -> Result<()> {
	native::query(
		&Query::update()
			.table(Alias::new("authorization_remote_execution"))
			.value_expr(
				Alias::new("resume"),
				Expr::value(serde_json::to_value(saved)?),
			)
			.value_expr(Alias::new("task_revision"), Expr::value(revision))
			.and_where(Expr::col("grant_id").eq(Expr::value(grant)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}

/// The executing Node refused the only send of `resume`, so no attempt started.
/// The Task ends again with the settlement it has, and a person can ask again.
/// After a second send the first may have started the attempt unheard: the Task
/// then stays with the Run until that ends or a person cancels it.
pub(crate) async fn withdraw_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
	resume: &RemoteResume,
) -> Result<()> {
	let task = task(&mut *tx, id, true).await?;
	let Some(settlement) = settlement_repo::latest_for_task_in(&mut *tx, id).await? else {
		return Ok(());
	};
	let SettlementOutcome::RunAttempt { run_id, .. } = settlement.outcome() else {
		return Ok(());
	};
	let Some(binding) = binding_in(&mut *tx, tenant, id, *run_id).await? else {
		return Ok(());
	};
	let Some(mut saved) = binding.resume.filter(|saved| {
		!saved.refused
			&& !saved.resent
			&& saved.settlement_id == resume.settlement_id
			&& saved.operation_id == resume.operation_id
	}) else {
		return Ok(());
	};
	if task.status != TaskStatus::Running || settlement.id().as_uuid() != resume.settlement_id {
		return Ok(());
	}
	let mut update = Query::update();
	update
		.value_expr(Alias::new("revision"), Expr::col("revision").add(1))
		.value(Alias::new("completion_key"), saved.completion_key.clone())
		.value(Alias::new("outcome"), saved.outcome.clone())
		.value(Alias::new("outcome_reason"), saved.outcome_reason.clone())
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.and_where(Expr::col("revision").eq(Expr::value(task.revision)));
	let Some(ended) =
		settlement_repo::terminal::restore_in(&mut *tx, id, settlement, &mut update).await?
	else {
		return Err(Error::Conflict("Task changed".into()));
	};
	saved.refused = true;
	save(tx, binding.grant_id, &saved, ended.revision).await
}

/// Whether `run` already restarted for exactly this request. Half a match is
/// another request that names a used settlement or a used operation.
fn replays(run: &Run, settlement: SettlementId, operation: Uuid) -> Result<bool> {
	let same_settlement = run.context.goal_resume_settlement == Some(settlement.as_uuid());
	let same_operation = run.context.goal_resume_operation == Some(operation);
	match (same_settlement, same_operation) {
		(true, true) => Ok(true),
		(false, false) => Ok(false),
		(true, false) => Err(Error::Conflict(
			"Another operation already resumed this attempt".into(),
		)),
		(false, true) => Err(Error::Conflict(
			"The operation already resumed another attempt".into(),
		)),
	}
}

/// Restart a Run this Node executes for another Home. The Home authorized it;
/// this Node checks that the record is the Run's own failed attempt, and what
/// only this Node knows: its Safety Stops, its Budgets and the Run's calls. The
/// caller has proven the grant and the Run's lease. A repeated request is
/// answered before any of these, since its attempt already started.
pub(crate) async fn resume_received_in(
	tx: &mut dyn TransactionExecutor,
	run: Run,
	settlement: &SettlementRecord,
	resume: &RemoteResume,
) -> Result<RunInspection> {
	let SettlementOutcome::RunAttempt {
		task_id,
		run_id,
		attempt_id,
		..
	} = settlement.outcome()
	else {
		return Err(Error::Conflict(ResumeDenied::NotARunAttempt.to_string()));
	};
	if *task_id != run.task_id || *run_id != run.id {
		return Err(Error::Conflict(ResumeDenied::TargetMismatch.to_string()));
	}
	if replays(&run, settlement.id(), resume.operation_id)? {
		return Ok(run.into());
	}
	if *attempt_id != AttemptId::for_run(run.id, run.context.completion_attempt) {
		return Err(Error::Conflict(ResumeDenied::TargetMismatch.to_string()));
	}
	if !matches!(run.state, RunState::Failed(_)) {
		return Err(Error::Conflict(
			"Execution has not settled as failed".into(),
		));
	}
	if subnodes::safety_paused(&mut *tx, run.id, LockMode::NoKeyUpdate).await? {
		return Err(refused(ResumeDenied::ResourcesUnavailable));
	}
	if !budget_open(&mut *tx, run.id).await? {
		return Err(refused(ResumeDenied::BudgetUnavailable));
	}
	if !dispatch_settled(&mut *tx, &run).await? {
		return Err(refused(ResumeDenied::UnsafeExternalDispatchState));
	}
	settlement
		.permits_resume(&resume.acknowledged, resume.goal_rewritten)
		.map_err(refused)?;
	restart_settlement(tx, run, resume.settlement_id, resume.operation_id)
		.await
		.map(Into::into)
}
