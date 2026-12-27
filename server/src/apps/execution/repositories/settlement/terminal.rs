//! The one place where a Task or a Run becomes terminal (ADR 0253 Section 5.1).
//!
//! A caller brings its own `UPDATE` with its fences and its other columns, but
//! without a table: the lock order names it (ADR 0256). This
//! module works out which attempt ends, recovers the calls whose outcome was
//! never recorded, adds the terminal `status` or `phase`, and stores the
//! settlement, all in the caller's transaction. `scripts/static_checks.py`
//! refuses a terminal `status` or `phase` written anywhere else.
//!
//! One attempt can end in two writes: its Task first and its Run later. The
//! settlement is written by the first, and the second adopts it.

use super::{abandoned_children_in, by_attempt_in, by_id_in, latest_for_task_in, record_in};
use crate::{
	Error, Result,
	apps::execution::models::{
		InferenceUsage, Invocation, RunLease, invocation_records::invocation_id_for_key,
	},
	apps::workspaces::repositories::{
		goals,
		lineage::{self, outputs},
	},
	database::{
		contention,
		lock_order::{self, LockKey, LockMode, LockResource, NonBlocking},
		native,
	},
};
use aidash_domain::{
	RunPhase, Task, TaskStatus,
	deliverable::Completion,
	federation::execution::settlement::{FrozenSettlement, SettlementVersion},
	goal::{JudgingProgress, OutcomeDeclaration, Verdict},
	run_state::{RawRun, RunCauses, TerminalCause, TerminalKind},
	settlement::{
		AbandonedChildRecord, AdoptedVerdictRef, AttemptEvidence, AttemptId, BoundaryFailure,
		CancelReason, NonEmptyReason, PreStartDisposition, PreStartTermination, RunDisposition,
		SettlementId, SettlementOutcome, SettlementRecord, TerminalTargetState, TerminalTransition,
		UnrecordedCallRecord, UnstartedItemDisposition, settlement_failure,
	},
	topology::{journal::UnstartedEnd, work_queue::QueueItemStatus},
};
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, Func, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
	UpdateStatement,
};
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::BTreeSet;
use uuid::Uuid;

/// What the caller knows about an end, beyond what the rows already say.
#[derive(Debug, Clone, Default)]
pub(crate) struct Ending<'a> {
	pub evidence: AttemptEvidence<'a>,
	/// How the attempt ended, when a state machine decided it. [`apply_in`]
	/// proves it against the locked rows; no other caller sets it.
	pub decided: Option<&'a SettlementOutcome>,
	/// The settlement the executing Node froze before it told this Home.
	pub received: Option<&'a SettlementRecord>,
	/// Children this very end abandons. The others were abandoned earlier.
	pub abandoned_now: &'a [Uuid],
	pub message: Option<Uuid>,
	/// The Task's Fold is still to come. A Queue Item's attempt then stays
	/// unsettled until [`settle_folded_item_in`]; any other attempt settles now.
	pub awaits_fold: bool,
}

impl Ending<'_> {
	pub(crate) fn cancelled(reason: CancelReason) -> Self {
		Self {
			evidence: AttemptEvidence {
				cancelled: Some(reason),
				..AttemptEvidence::default()
			},
			..Self::default()
		}
	}
}

/// The parts of a Run's saved state its end is judged by.
#[derive(Debug, Clone, Default)]
struct RunFacts {
	causes: Option<RunCauses>,
	saved: SavedContext,
	/// The Run executes here for a Task that lives on another Node.
	remote_home: bool,
	receiver_outputs: Option<Vec<aidash_domain::deliverable::OutsideVersion>>,
}

#[derive(Debug, Clone, Default)]
struct SavedContext {
	completion_attempt: u32,
	task_outcome: Option<OutcomeDeclaration>,
	/// Even an unreadable terminal intent must not be treated as unsent.
	has_terminal_intent: bool,
	final_completion: Option<Completion>,
	final_settlement: Option<FrozenSettlement>,
	goal_judging: JudgingProgress,
}

impl SavedContext {
	/// A field this version cannot read must not keep a Run or its Task from
	/// ending. Without it the end is unclassified and waits for a person.
	fn read(context: &Value) -> Self {
		fn field<T: DeserializeOwned>(context: &Value, name: &str) -> Option<T> {
			let value = context.get(name).filter(|value| !value.is_null())?;
			T::deserialize(value)
				.inspect_err(|error| {
					tracing::warn!(field = name, %error, "a saved Run field is unreadable");
				})
				.ok()
		}
		Self {
			completion_attempt: field(context, "completion_attempt").unwrap_or_default(),
			task_outcome: field(context, "task_outcome"),
			has_terminal_intent: !context["final_completion"].is_null()
				|| !context["final_settlement"].is_null(),
			final_completion: field(context, "final_completion"),
			final_settlement: field(context, "final_settlement"),
			goal_judging: field(context, "goal_judging").unwrap_or_default(),
		}
	}
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Subject {
	/// `local` is false when another Node executes the Run and only its grant
	/// is known here.
	Run {
		run: Uuid,
		local: bool,
	},
	Item {
		queue: String,
		item: String,
	},
	Task,
	/// Nobody ever started the Task.
	Unstarted,
}

/// The attempt an end is about, resolved under the Task's row lock.
#[derive(Debug, Clone)]
pub(crate) struct Attempt {
	tenant: String,
	task: Uuid,
	subject: Subject,
	id: Option<AttemptId>,
	facts: RunFacts,
}

impl Attempt {
	/// `None` only for a Task nobody started.
	pub(crate) fn id(&self) -> Option<AttemptId> {
		self.id
	}

	/// The attempt's own Run. A Run that acts for another Task is never named.
	pub(crate) fn run(&self) -> Option<Uuid> {
		match self.subject {
			Subject::Run { run, .. } => Some(run),
			Subject::Item { .. } | Subject::Task | Subject::Unstarted => None,
		}
	}

	/// What this Node froze about this attempt, however it was to end.
	fn frozen(&self) -> Option<&FrozenSettlement> {
		self.facts
			.saved
			.final_settlement
			.as_ref()
			.filter(|frozen| frozen.record.outcome().attempt_id() == self.id)
	}

	/// Whether `outcome` is about this very attempt of this very subject.
	fn answers_for(&self, outcome: &SettlementOutcome) -> Result<()> {
		let same = match (&self.subject, outcome) {
			(
				Subject::Run { run, .. },
				SettlementOutcome::RunAttempt {
					task_id, run_id, ..
				},
			) => run_id == run && *task_id == self.task,
			(
				Subject::Item { queue, item },
				SettlementOutcome::QueueItemAttempt {
					queue: named,
					item_id,
					..
				},
			) => named == queue && item_id == item,
			(Subject::Task, SettlementOutcome::TaskAttempt { task_id, .. })
			| (
				Subject::Unstarted,
				SettlementOutcome::PreStartTermination {
					end: PreStartTermination::Task { task_id, .. },
				},
			) => *task_id == self.task,
			_ => false,
		};
		if same && outcome.attempt_id() == self.id {
			Ok(())
		} else {
			Err(Error::Conflict(
				"The settlement belongs to another attempt".into(),
			))
		}
	}

	fn local_run(&self) -> Option<Uuid> {
		match self.subject {
			Subject::Run { run, local: true } => Some(run),
			_ => None,
		}
	}

	/// The verdict the Run holds as the Home returned it, when it was judged
	/// for this attempt and agrees with the end.
	fn judged(&self, phase: RunPhase) -> Option<AdoptedVerdictRef> {
		let wanted = match phase {
			RunPhase::Completed => Verdict::Met,
			RunPhase::Failed => Verdict::Impossible,
			_ => return None,
		};
		let last = self.facts.saved.goal_judging.last.as_deref()?;
		let revision = last.identity.as_ref()?.goal_revision;
		(last.judgment.verdict == wanted)
			.then(|| last.adopt(self.id?, revision).ok())
			.flatten()
	}

	/// The caller's evidence, completed from what the Run saved.
	fn evidence<'a>(&'a self, given: &AttemptEvidence<'a>, phase: RunPhase) -> AttemptEvidence<'a> {
		AttemptEvidence {
			causes: given.causes.or(self.facts.causes.as_ref()),
			completion: given
				.completion
				.or(self.facts.saved.final_completion.as_ref()),
			declared: given.declared.or(self.facts.saved.task_outcome.as_ref()),
			adopted: given.adopted.clone().or_else(|| self.judged(phase)),
			unidentified_verdict: given.unidentified_verdict || self.facts.remote_home,
			..given.clone()
		}
	}

	fn outcome(&self, phase: RunPhase, given: &AttemptEvidence<'_>) -> Result<SettlementOutcome> {
		let evidence = self.evidence(given, phase);
		let attempt = || {
			self.id
				.ok_or_else(|| Error::Internal("a started Task has no attempt".into()))
		};
		Ok(match &self.subject {
			Subject::Run { run, .. } => SettlementOutcome::RunAttempt {
				task_id: self.task,
				run_id: *run,
				attempt_id: attempt()?,
				disposition: evidence.run(phase)?,
			},
			Subject::Item { queue, item } => SettlementOutcome::QueueItemAttempt {
				queue: queue.clone(),
				item_id: item.clone(),
				attempt_id: attempt()?,
				disposition: evidence.queue_item(phase)?,
			},
			Subject::Task => SettlementOutcome::TaskAttempt {
				task_id: self.task,
				attempt_id: attempt()?,
				disposition: evidence.run(phase)?,
			},
			Subject::Unstarted => SettlementOutcome::PreStartTermination {
				end: PreStartTermination::Task {
					task_id: self.task,
					disposition: match evidence.run(phase)? {
						RunDisposition::Cancelled { reason } => {
							PreStartDisposition::Cancelled { reason }
						}
						RunDisposition::Failed { failure } => {
							PreStartDisposition::Failed { failure }
						}
						RunDisposition::Completed { .. }
						| RunDisposition::CouldNot { .. }
						| RunDisposition::GoalImpossible { .. }
						| RunDisposition::BudgetStop
						| RunDisposition::OrphanedWork { .. } => {
							return Err(Error::Conflict(
								"A Task nobody started has no such outcome".into(),
							));
						}
					},
				},
			},
		})
	}
}

fn run_phase(status: TaskStatus) -> Result<RunPhase> {
	match status {
		TaskStatus::Completed => Ok(RunPhase::Completed),
		TaskStatus::Failed => Ok(RunPhase::Failed),
		TaskStatus::Cancelled => Ok(RunPhase::Cancelled),
		TaskStatus::Open
		| TaskStatus::Claimed
		| TaskStatus::Running
		| TaskStatus::Blocked
		| TaskStatus::Abandoned => Err(Error::Invalid(
			"Only a completed, failed or cancelled Task ends its attempt".into(),
		)),
	}
}

/// The status of the Task row an outcome leads to. An Item Task whose work was
/// done stays completed when only its Fold conflicted: the item, not the Task,
/// waits for somebody to resolve it.
fn task_status(state: TerminalTargetState) -> Result<TaskStatus> {
	match state {
		TerminalTargetState::RunAndTask { task_status, .. }
		| TerminalTargetState::TaskOnly { task_status } => Ok(task_status),
		TerminalTargetState::QueueItem { status } => match status {
			QueueItemStatus::Completed | QueueItemStatus::FoldConflict => Ok(TaskStatus::Completed),
			QueueItemStatus::Failed => Ok(TaskStatus::Failed),
			QueueItemStatus::Cancelled => Ok(TaskStatus::Cancelled),
			QueueItemStatus::Pending
			| QueueItemStatus::Running
			| QueueItemStatus::WaitingSignIn
			| QueueItemStatus::WaitingApiKey
			| QueueItemStatus::WaitingOutage
			| QueueItemStatus::NeedsReconciliation => {
				Err(Error::Internal("a settled Queue Item is still open".into()))
			}
		},
	}
}

fn settled_phase(record: &SettlementRecord) -> Result<Option<RunPhase>> {
	Ok(
		match TerminalTransition::from_settlement(record.clone())?.next_state() {
			TerminalTargetState::RunAndTask { run_phase, .. } => Some(run_phase),
			TerminalTargetState::TaskOnly { .. } | TerminalTargetState::QueueItem { .. } => None,
		},
	)
}

async fn count(
	tx: &mut dyn TransactionExecutor,
	kind: &str,
	column: &str,
	id: Uuid,
) -> Result<u32> {
	let settled: i64 = native::query_scalar(
		&Query::select()
			.expr(Func::count(Expr::col("id").into()))
			.from(Alias::new("execution_task_settlements"))
			.and_where(Expr::col("subject_kind").eq(Expr::value(kind)))
			.and_where(Expr::col(Alias::new(column)).eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(tx)
	.await?;
	u32::try_from(settled).map_err(|_| Error::Internal("too many settled attempts".into()))
}

struct LocalRun {
	id: Uuid,
	created_at: DateTime<Utc>,
	facts: RunFacts,
}

/// The Task's own Run on this Node: `run`, or its newest one. The row is locked
/// so that no worker save overlaps the recovery of its open calls.
async fn local_run(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: Uuid,
	run: Option<Uuid>,
) -> Result<Option<LocalRun>> {
	let mut newest = Query::select();
	newest
		.column(Alias::new("id"))
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("task_id").eq(Expr::value(task)))
		.order_by(Alias::new("created_at"), Order::Desc)
		.order_by(Alias::new("id"), Order::Desc)
		.limit(1);
	if let Some(run) = run {
		newest.and_where(Expr::col("id").eq(Expr::value(run)));
	}
	let id: Option<Uuid> = native::query_scalar(&newest.to_string(PostgresQueryBuilder))
		.scalar_optional(&mut *tx)
		.await?;
	let Some(id) = id else {
		return Ok(None);
	};
	let query = Query::select()
		.columns(
			[
				"created_at",
				"node",
				"home_node",
				"context",
				"causes",
				"task_id",
			]
			.map(Alias::new),
		)
		.from(Alias::new("task_executions"))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.to_owned();
	let row = contention::row(
		"task_executions",
		id,
		lock_order::query_one(
			tx,
			LockResource::TaskExecutions,
			vec![LockKey::Uuid(id)],
			LockMode::NoKeyUpdate,
			Some(NonBlocking::Nowait),
			query,
		),
	)
	.await?;
	Ok(Some(LocalRun {
		id,
		created_at: row.try_get("created_at")?,
		facts: facts(&row)?,
	}))
}

fn facts(row: &native::Row) -> Result<RunFacts> {
	let node: String = row.try_get("node")?;
	let home: String = row.try_get("home_node")?;
	let context: Value = row.try_get("context")?;
	Ok(RunFacts {
		// As `Run::run_causes`: unreadable causes are no causes.
		causes: serde_json::from_value(row.try_get("causes")?).ok(),
		saved: SavedContext::read(&context),
		receiver_outputs: None,
		remote_home: !aidash_domain::nodes::is_home(
			&home,
			aidash_domain::nodes::deployment_of(&home),
			&node,
		),
	})
}

/// The grant under which another Node runs the Task. Without a named Run only
/// an activated one counts: a refused activation started nothing (#772).
async fn remote_run(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: Uuid,
	run: Option<Uuid>,
) -> Result<Option<(Uuid, DateTime<Utc>)>> {
	let mut query = Query::select();
	query
		.columns(["admission_id", "created_at"].map(Alias::new))
		.from(Alias::new("authorization_remote_execution"))
		.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
		.and_where(Expr::col("task_id").eq(Expr::value(task)))
		.order_by(Alias::new("created_at"), Order::Desc)
		.limit(1);
	match run {
		Some(run) => query.and_where(Expr::col("admission_id").eq(Expr::value(run))),
		None => query.and_where(Expr::col("activated_at").is_not_null()),
	};
	native::query(&query.to_string(PostgresQueryBuilder))
		.fetch_optional(tx)
		.await?
		.map(|row| Ok((row.try_get("admission_id")?, row.try_get("created_at")?)))
		.transpose()
}

/// The attempt that `task` is on. `run` is the Run the caller acts for, and it
/// is believed only if it works on this Task: a Conductor's or a judge's Run
/// that ends another Task is not that Task's attempt.
pub(crate) async fn attempt_in(
	tx: &mut dyn TransactionExecutor,
	task: &Task,
	run: Option<Uuid>,
) -> Result<Attempt> {
	let row = native::query(
		&Query::select()
			.columns(["tenant", "work_queue_item_task_id"].map(Alias::new))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(task.id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *tx)
	.await?;
	let tenant: String = row.try_get("tenant")?;
	let item_task: Option<Uuid> = row.try_get("work_queue_item_task_id")?;
	let resolved = |subject, id, facts| Attempt {
		tenant: tenant.clone(),
		task: task.id,
		subject,
		id,
		facts,
	};

	let named = match run {
		Some(run) => own_run(tx, &tenant, task, Some(run)).await?,
		None => None,
	};
	if let Some((subject, id, facts)) = named {
		return Ok(resolved(subject, Some(id), facts));
	}
	// Participants work in child Tasks of the Item Task, so it has no Run.
	if item_task == Some(task.id) {
		let id = AttemptId::for_queue_item(task.id);
		let location =
			crate::authorization::execution::conductor::work_queues::item_of_task_in(tx, task.id)
				.await?;
		let subject = match location {
			Some(found) => Subject::Item {
				queue: found.queue,
				item: found.item,
			},
			// The journal no longer knows the item, so only its Task ends.
			None => {
				tracing::warn!(task = %task.id, "an ended Item Task is not in its Card's journal");
				Subject::Task
			}
		};
		let facts = RunFacts {
			causes: participants_causes(tx, task.id).await?,
			..RunFacts::default()
		};
		return Ok(resolved(subject, Some(id), facts));
	}
	if let Some((subject, id, facts)) = own_run(tx, &tenant, task, None).await? {
		return Ok(resolved(subject, Some(id), facts));
	}
	if task.status == TaskStatus::Open && task.owner.is_none() {
		return Ok(resolved(Subject::Unstarted, None, RunFacts::default()));
	}
	let settled = count(tx, "task_attempt", "task_id", task.id).await?;
	Ok(resolved(
		Subject::Task,
		Some(AttemptId::for_task(task.id, settled)),
		RunFacts::default(),
	))
}

/// Why an Item Task fails: its Participants do the work, so the failure that
/// their latest settlement names is the item's (#1736). `None` when that one
/// did not fail, as after judging errors.
async fn participants_causes(
	tx: &mut dyn TransactionExecutor,
	item: Uuid,
) -> Result<Option<RunCauses>> {
	let payload: Option<Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("payload"))
			.from(Alias::new("execution_task_settlements"))
			.and_where(
				Expr::col("task_id").in_subquery(
					Query::select()
						.column(Alias::new("id"))
						.from(Alias::new("tasks"))
						.and_where(Expr::col("parent_id").eq(Expr::value(item)))
						.to_owned(),
				),
			)
			.and_where(Expr::col("disposition_kind").ne(Expr::value("cancelled")))
			.order_by(Alias::new("settled_at"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?;
	let Some(payload) = payload else {
		return Ok(None);
	};
	let record: SettlementRecord = serde_json::from_value(payload)?;
	let (SettlementOutcome::RunAttempt { disposition, .. }
	| SettlementOutcome::TaskAttempt { disposition, .. }) = record.outcome()
	else {
		return Ok(None);
	};
	let cause = match disposition {
		RunDisposition::Failed { failure } => TerminalCause {
			failure: Some(failure.clone()),
			..TerminalCause::new(TerminalKind::HarnessFailure)
		},
		RunDisposition::CouldNot { reason } => {
			TerminalCause::failed(TerminalKind::CouldNot, reason.as_str())
		}
		RunDisposition::BudgetStop => TerminalCause::new(TerminalKind::BudgetStop),
		RunDisposition::OrphanedWork { reason } => {
			TerminalCause::failed(TerminalKind::OrphanedWork, reason.as_str())
		}
		// A child's verdict is about the child's Goal, not the item's.
		RunDisposition::GoalImpossible { .. }
		| RunDisposition::Completed { .. }
		| RunDisposition::Cancelled { .. } => return Ok(None),
	};
	Ok(Some(RunCauses {
		terminal_cause: Some(cause),
		..RunCauses::default()
	}))
}

async fn own_run(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: &Task,
	run: Option<Uuid>,
) -> Result<Option<(Subject, AttemptId, RunFacts)>> {
	let local = local_run(tx, tenant, task.id, run).await?;
	let remote = remote_run(tx, tenant, task.id, run).await?;
	let newer_remote = remote.filter(|(_, created_at)| {
		local
			.as_ref()
			.is_none_or(|local| local.created_at < *created_at)
	});
	if let Some((run, _)) = newer_remote {
		// Both Nodes count the attempts of the Run alike: each resume starts
		// one, and each end settles one. A Task that already ended is still on
		// the attempt that ended it.
		let settled = count(tx, "run_attempt", "run_id", run).await?;
		let attempt = if task.status.is_terminal() {
			settled.saturating_sub(1)
		} else {
			settled
		};
		return Ok(Some((
			Subject::Run { run, local: false },
			AttemptId::for_run(run, attempt),
			RunFacts::default(),
		)));
	}
	Ok(local.map(|local| {
		(
			Subject::Run {
				run: local.id,
				local: true,
			},
			AttemptId::for_run(local.id, local.facts.saved.completion_attempt),
			local.facts,
		)
	}))
}

/// Calls of `run` that may have partly happened, except those an earlier
/// attempt of the Run already answers for.
async fn unrecorded_keys(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
) -> Result<Vec<(String, String)>> {
	native::query(
		&Query::select()
			.columns(["idempotency_key", "tool"].map(Alias::new))
			.from(Alias::new("invocations"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("status").eq(Expr::value("UNRECORDED")))
			.and_where(Expr::col("replay_safe").eq(Expr::value(false)))
			.order_by(Alias::new("idempotency_key"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(tx)
	.await?
	.into_iter()
	.map(|row| Ok((row.try_get("idempotency_key")?, row.try_get("tool")?)))
	.collect()
}

/// Close the calls the attempt leaves open and list every one of its calls
/// whose outcome nobody recorded (#1195).
async fn recover_calls(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	attempt: AttemptId,
) -> Result<Vec<UnrecordedCallRecord>> {
	let moved_on: BTreeSet<String> = unrecorded_keys(&mut *tx, run)
		.await?
		.into_iter()
		.map(|(key, _)| key)
		.collect();
	Invocation::close_unrecorded(&mut *tx, run, false).await?;
	let earlier: Vec<Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("payload"))
			.from(Alias::new("execution_task_settlements"))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("attempt_id").ne(Expr::value(attempt.as_uuid())))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
	.await?;
	let mut answered = BTreeSet::new();
	for payload in earlier {
		let record: SettlementRecord = serde_json::from_value(payload)?;
		answered.extend(record.unrecorded_calls().iter().map(|c| c.invocation_id));
	}
	Ok(unrecorded_keys(tx, run)
		.await?
		.into_iter()
		.map(|(key, tool)| UnrecordedCallRecord {
			invocation_id: invocation_id_for_key(&key),
			tool,
			moved_on: moved_on.contains(&key),
		})
		.filter(|call| !answered.contains(&call.invocation_id))
		.collect())
}

/// What the executing Node froze for this very attempt. Anything else it names
/// is refused, because the Home could not tell which attempt it settles.
fn received<'a>(attempt: &Attempt, record: &'a SettlementRecord) -> Result<&'a SettlementRecord> {
	let SettlementOutcome::RunAttempt {
		task_id,
		run_id,
		attempt_id,
		..
	} = record.outcome()
	else {
		return Err(Error::Invalid(
			"A received settlement must be a Run attempt".into(),
		));
	};
	if *task_id != attempt.task
		|| Some(*run_id) != attempt.run()
		|| Some(*attempt_id) != attempt.id
		|| record.id() != SettlementId::for_attempt(*attempt_id)
	{
		return Err(Error::Conflict(
			"The received settlement belongs to another attempt".into(),
		));
	}
	Ok(record)
}

/// Whether the Agent said that it could not reach the goal. Work that ended
/// this way needs another Goal, while a technical failure may be tried again,
/// so one is never stored for the other.
fn gave_up(outcome: &SettlementOutcome) -> bool {
	matches!(
		outcome,
		SettlementOutcome::RunAttempt {
			disposition: RunDisposition::CouldNot { .. },
			..
		} | SettlementOutcome::TaskAttempt {
			disposition: RunDisposition::CouldNot { .. },
			..
		}
	)
}

/// Build the settlement of `attempt` ending in `phase`.
async fn settle_attempt(
	tx: &mut dyn TransactionExecutor,
	attempt: &Attempt,
	phase: RunPhase,
	pre_start_revision: i64,
	ending: &Ending<'_>,
) -> Result<TerminalTransition> {
	let frozen = ending
		.received
		.map(|record| received(attempt, record))
		.transpose()?;
	let mut calls = match (attempt.local_run(), attempt.id) {
		(Some(run), Some(id)) => recover_calls(tx, run, id).await?,
		_ => Vec::new(),
	};
	// A call closed when the record was frozen now looks as if the Run had
	// moved on past it, so the frozen entry is the right one.
	for call in frozen.into_iter().flat_map(|r| r.unrecorded_calls()) {
		match calls
			.iter_mut()
			.find(|known| known.invocation_id == call.invocation_id)
		{
			Some(known) => known.clone_from(call),
			None => calls.push(call.clone()),
		}
	}
	let own = match ending.decided {
		Some(outcome) => Ok(outcome.clone()),
		None => attempt.outcome(phase, &ending.evidence),
	};
	let outcome = match frozen {
		// The Node knows why its Run ended. The Home decides whether it did:
		// a cancel or orphaned work here outranks what the Node expected, and
		// a verdict counts only as the Home adopted it.
		Some(record) if settled_phase(record)? == Some(phase) => {
			let own = own?;
			if ending.evidence.orphaned.is_some() {
				own
			} else if record.outcome().verdict_ref() != own.verdict_ref() {
				log_verdict_refusal(
					attempt.run(),
					record.outcome().verdict_ref(),
					own.verdict_ref(),
				);
				return Err(Error::Conflict(
					"The received settlement cites a verdict that was not adopted".into(),
				));
			} else if gave_up(record.outcome()) != gave_up(&own) {
				return Err(Error::Conflict(
					"The received settlement names another end than the completion".into(),
				));
			} else {
				record.outcome().clone()
			}
		}
		_ => own?,
	};
	let id = match attempt.id {
		Some(id) => SettlementId::for_attempt(id),
		None => SettlementId::for_pre_start(attempt.task, pre_start_revision),
	};
	let children = match attempt.id {
		Some(id) => abandoned_children_in(&mut *tx, attempt.task, id).await?,
		None => Vec::new(),
	};
	// The executing Node froze what its Run made; the Home has no rows of its own.
	let produced = match (
		frozen,
		attempt.id,
		attempt.facts.receiver_outputs.as_deref(),
	) {
		(Some(record), _, _) => record.produced_deliverables().to_vec(),
		(None, Some(id), Some(versions)) => outputs::receiver_manifest(attempt.task, id, versions)?,
		(None, Some(id), None) => {
			if let Some(completion) = attempt.evidence(&ending.evidence, phase).completion {
				outputs::record_completion_in(
					&mut *tx,
					&attempt.tenant,
					attempt.task,
					attempt.run(),
					completion,
				)
				.await?;
				// What the item hands over as a whole is what its consumer
				// verifies (Section 4).
				if matches!(attempt.subject, Subject::Item { .. }) && phase == RunPhase::Completed {
					let text = &completion.text;
					outputs::record_item_result_in(
						&mut *tx,
						&attempt.tenant,
						attempt.task,
						id,
						// The queue's row keeps no blank summary.
						if text.trim().is_empty() { "" } else { text },
					)
					.await?;
				}
			}
			outputs::manifest_in(tx, &attempt.tenant, attempt.task, id).await?
		}
		(None, None, _) => Vec::new(),
	};
	TerminalTransition::from_settlement(SettlementRecord::new(
		id,
		outcome,
		produced,
		children
			.into_iter()
			.map(|(task_id, title)| AbandonedChildRecord {
				task_id,
				title,
				early_abandonment: !ending.abandoned_now.contains(&task_id),
			})
			.collect(),
		calls,
		ending.message,
		Utc::now(),
	)?)
	.map_err(Into::into)
}

/// The settlement of a Task that ends before anybody started it. It made nothing
/// and called nothing.
fn settle_unstarted(
	task: &Task,
	outcome: SettlementOutcome,
	message: Option<Uuid>,
) -> Result<TerminalTransition> {
	TerminalTransition::from_settlement(SettlementRecord::new(
		SettlementId::for_pre_start(task.id, task.revision + 1),
		outcome,
		Vec::new(),
		Vec::new(),
		Vec::new(),
		message,
		Utc::now(),
	)?)
	.map_err(Into::into)
}

/// End `task`, whose row the caller has locked, as `status`. `update` carries
/// the caller's fences and other columns and raises the revision by one; the
/// status is added here. `None` means a fence refused it and nothing was
/// written that the caller may commit.
pub(crate) async fn end_task_in(
	tx: &mut dyn TransactionExecutor,
	task: &Task,
	mut attempt: Attempt,
	status: TaskStatus,
	ending: &Ending<'_>,
	update: &mut UpdateStatement,
) -> Result<Option<Task>> {
	let mut stored = match attempt.id {
		Some(id) => by_attempt_in(&mut *tx, &attempt.tenant, id).await?,
		None => None,
	};
	// The attempt already ended another way, as when somebody cancels a Task
	// whose Run failed. That later end is the Task's own.
	if let Some(record) = &stored
		&& task_status(TerminalTransition::from_settlement(record.clone())?.next_state())? != status
	{
		let settled = count(tx, "task_attempt", "task_id", task.id).await?;
		attempt = Attempt {
			subject: Subject::Task,
			id: Some(AttemptId::for_task(task.id, settled)),
			facts: RunFacts::default(),
			..attempt
		};
		stored = None;
	}
	if stored.is_none()
		&& ending.awaits_fold
		&& status == TaskStatus::Completed
		&& matches!(attempt.subject, Subject::Item { .. })
	{
		return write_end_in(tx, task.id, status, update).await;
	}
	let (transition, fresh) = match stored {
		Some(record) => (TerminalTransition::from_settlement(record)?, false),
		None if status == TaskStatus::Abandoned => {
			// No Run ends here, so only the caller can say why.
			let outcome = ending
				.decided
				.filter(|_| attempt.subject == Subject::Unstarted)
				.ok_or_else(|| {
					Error::Invalid("Only a Task nobody started is settled as abandoned".into())
				})?;
			let ended = settle_unstarted(task, outcome.clone(), ending.message)?;
			(ended, true)
		}
		None => {
			let phase = run_phase(status)?;
			let revision = task.revision + 1;
			let ended = settle_attempt(tx, &attempt, phase, revision, ending).await?;
			(ended, true)
		}
	};
	let next = task_status(transition.next_state())?;
	if next != status {
		return Err(Error::Conflict(format!(
			"The attempt settles as {next}, not {status}"
		)));
	}
	let ended = write_end_in(&mut *tx, task.id, next, update).await?;
	if ended.is_some() && fresh {
		if ending.received.is_some() {
			outputs::adopt_in(
				&mut *tx,
				&attempt.tenant,
				task,
				transition.settlement().produced_deliverables(),
			)
			.await?;
		}
		if let (Some(id), Some(completion)) = (attempt.id, ending.evidence.completion) {
			outputs::hand_over_completion_in(&mut *tx, &attempt.tenant, task, id, completion)
				.await?;
		}
		record_in(tx, &attempt.tenant, task.id, &transition).await?;
	}
	Ok(ended)
}

/// Write `status` on the row of `task` with the caller's `update`.
async fn write_end_in(
	tx: &mut dyn TransactionExecutor,
	task: Uuid,
	status: TaskStatus,
	update: &mut UpdateStatement,
) -> Result<Option<Task>> {
	update.value_expr(Alias::new("status"), Expr::value(status.as_str()));
	lock_order::execute_built_row_update(tx, LockResource::Tasks, task, update).await
}

/// Settle the attempt of the Queue Item whose own Task `task` completed before
/// its Fold ended. An item is delivered from the folded state, so it settles
/// in the transaction that ends the Fold (ADR 0253 Section 1). `ending` reads
/// the completion as the Fold left it. An attempt that settled already, as one
/// with nothing to fold does, keeps its settlement.
pub(crate) async fn settle_folded_item_in(
	tx: &mut dyn TransactionExecutor,
	task: &Task,
	ending: &Ending<'_>,
) -> Result<()> {
	let attempt = attempt_in(&mut *tx, task, None).await?;
	let Some(id) = attempt.id else {
		return Ok(());
	};
	if task.status != TaskStatus::Completed
		|| by_attempt_in(&mut *tx, &attempt.tenant, id)
			.await?
			.is_some()
	{
		return Ok(());
	}
	let settled = settle_attempt(
		&mut *tx,
		&attempt,
		RunPhase::Completed,
		task.revision,
		ending,
	)
	.await?;
	let next = task_status(settled.next_state())?;
	if next != task.status {
		return Err(Error::Conflict(format!(
			"The attempt settles as {next}, not {}",
			task.status
		)));
	}
	if let Some(completion) = ending.evidence.completion {
		outputs::hand_over_completion_in(&mut *tx, &attempt.tenant, task, id, completion).await?;
	}
	record_in(tx, &attempt.tenant, task.id, &settled).await?;
	Ok(())
}

/// End a Task again with `record`, the settlement it already has. Only a resume
/// that never started an attempt is undone this way, so nothing new settles.
/// `update` carries the caller's fences and other columns for the row `task`.
pub(crate) async fn restore_in(
	tx: &mut dyn TransactionExecutor,
	task: Uuid,
	record: SettlementRecord,
	update: &mut UpdateStatement,
) -> Result<Option<Task>> {
	let status = task_status(TerminalTransition::from_settlement(record)?.next_state())?;
	write_end_in(tx, task, status, update).await
}

/// Abandon `task`, whose row the caller has locked. Its attempt, if it had
/// one, keeps its own settlement; only a Task with none gets one here.
/// `parent` is the attempt of the parent that gave the child up.
pub(crate) async fn abandon_in(
	tx: &mut dyn TransactionExecutor,
	task: &Task,
	reason: &str,
	parent: Option<&Attempt>,
) -> Result<Task> {
	let attempt = attempt_in(&mut *tx, task, None).await?;
	let record =
		if attempt.run().is_some() || latest_for_task_in(&mut *tx, task.id).await?.is_some() {
			None
		} else {
			let reason = NonEmptyReason::parse(reason)
				.or_else(|_| NonEmptyReason::parse(aidash_domain::unassigned::ABANDON_REASON))?;
			let outcome = SettlementOutcome::PreStartTermination {
				end: PreStartTermination::Task {
					task_id: task.id,
					disposition: PreStartDisposition::Abandoned { reason },
				},
			};
			Some(settle_unstarted(task, outcome, None)?)
		};
	let mut update = Query::update();
	update
		.value_expr(
			Alias::new("status"),
			Expr::value(TaskStatus::Abandoned.as_str()),
		)
		.value_expr(
			Alias::new("revision"),
			Expr::col("revision").add(Expr::value(1_i64)),
		)
		.and_where(Expr::col("id").eq(Expr::value(task.id)));
	if let Some(parent) = parent {
		update
			.value(Alias::new("abandoned_by_run_id"), parent.run())
			.value(
				Alias::new("abandoned_by_attempt_id"),
				parent.id().map(AttemptId::as_uuid),
			);
	}
	let abandoned =
		lock_order::execute_built_row_update(&mut *tx, LockResource::Tasks, task.id, &mut update)
			.await?
			.ok_or_else(|| Error::NotFound("Task".into()))?;
	if let Some(record) = record {
		record_in(tx, &attempt.tenant, task.id, &record).await?;
	}
	Ok(abandoned)
}

/// The end of a Run, after its row was locked and before it was written.
/// [`Self::phase`] is what the Run ends in: an attempt its Task already settled
/// ends its Run the same way.
#[must_use]
pub(crate) struct RunEnd {
	current_phase: RunPhase,
	revision: i64,
	owner: Option<Uuid>,
	attempt: Attempt,
	phase: RunPhase,
	stored: Option<SettlementRecord>,
}

pub(crate) async fn run_end_in(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	phase: RunPhase,
) -> Result<RunEnd> {
	let key = vec![LockKey::Uuid(run)];
	let behavior = lock_order::late_in(&mut *tx, LockResource::TaskExecutions, &key).await?;
	let row = lock_order::query_optional(
		&mut *tx,
		LockResource::TaskExecutions,
		key,
		LockMode::NoKeyUpdate,
		behavior,
		Query::select()
			.columns(
				[
					"phase",
					"revision",
					"lease_owner",
					"tenant",
					"task_id",
					"node",
					"home_node",
					"outside_versions",
					"context",
					"causes",
				]
				.map(Alias::new),
			)
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.to_owned(),
		None,
	)
	.await?
	.ok_or_else(|| Error::Conflict("run unavailable".into()))?;
	let mut facts = facts(&row)?;
	let tenant: String = row.try_get("tenant")?;
	let id = AttemptId::for_run(run, facts.saved.completion_attempt);
	facts.receiver_outputs = super::super::deliverables::receiver_outputs(&row, id)?;
	let stored = by_attempt_in(tx, &tenant, id).await?;
	let phase = match &stored {
		Some(record) => settled_phase(record)?.unwrap_or(phase),
		None => phase,
	};
	Ok(RunEnd {
		current_phase: row.try_get("phase")?,
		revision: row.try_get("revision")?,
		owner: row.try_get("lease_owner")?,
		attempt: Attempt {
			tenant,
			task: row.try_get("task_id")?,
			subject: Subject::Run { run, local: true },
			id: Some(id),
			facts,
		},
		phase,
		stored,
	})
}

impl RunEnd {
	pub(crate) fn phase(&self) -> RunPhase {
		self.phase
	}

	pub(crate) fn can_reconcile_cancellation(&self, attempt: Uuid) -> bool {
		self.attempt.id().is_some_and(|id| id.as_uuid() == attempt)
			&& self.has_unsettled_declaration()
	}

	/// Check under the Run lock. Freezing a request updates its Context
	/// without changing the revision the delivery worker claimed.
	pub(crate) fn has_unsettled_declaration(&self) -> bool {
		let saved = &self.attempt.facts.saved;
		self.stored.is_none()
			&& !saved.has_terminal_intent
			&& TerminalCause::declared(saved.task_outcome.as_ref()).is_some()
	}

	/// Write the Run's end. `update` carries the caller's fences and other
	/// columns, with `pending` encoded for [`Self::phase`]; the phase is added
	/// here. `None` means a fence refused it.
	pub(crate) async fn commit_in(
		self,
		tx: &mut dyn TransactionExecutor,
		ending: &Ending<'_>,
		update: &mut UpdateStatement,
	) -> Result<Option<RawRun>> {
		let run = self
			.attempt
			.local_run()
			.ok_or_else(|| Error::Internal("the ending Run is not here".into()))?;
		let transition = match self.stored {
			Some(_) => {
				// Its Task ended first. A call that was open then is answered
				// for already; one started since still has to be closed.
				Invocation::close_unrecorded(&mut *tx, run, false).await?;
				None
			}
			None => {
				// What this Node froze before it told the Home is its record,
				// unless the Home ended the attempt another way.
				let frozen = self.attempt.frozen().map(|frozen| &frozen.record);
				let same = match frozen {
					Some(record) if settled_phase(record)? == Some(self.phase) => Some(record),
					_ => None,
				};
				Some(match same {
					Some(record) => TerminalTransition::from_settlement(record.clone())?,
					None => {
						let ending = Ending {
							received: frozen,
							..ending.clone()
						};
						settle_attempt(tx, &self.attempt, self.phase, 0, &ending).await?
					}
				})
			}
		};
		update.value_expr(Alias::new("phase"), Expr::value(self.phase.as_str()));
		let saved: Option<RawRun> = lock_order::execute_built_row_update(
			&mut *tx,
			LockResource::TaskExecutions,
			run,
			update,
		)
		.await?;
		if saved.is_some() {
			if let Some(transition) = transition {
				record_in(tx, &self.attempt.tenant, self.attempt.task, &transition).await?;
			}
			// No next lease can recover a dispatch after this write, including
			// when the Task already settled or no worker owns the transition.
			InferenceUsage::abandon_at_end(tx, run).await?;
		}
		Ok(saved)
	}
}

/// The settlement of `run` ending in `phase` that this Node froze earlier.
pub(crate) async fn frozen_in(
	tx: &mut dyn TransactionExecutor,
	run: Uuid,
	phase: RunPhase,
) -> Result<Option<FrozenSettlement>> {
	let end = run_end_in(tx, run, phase).await?;
	Ok(match end.attempt.frozen() {
		Some(frozen) if settled_phase(&frozen.record)? == Some(phase) => Some(frozen.clone()),
		_ => None,
	})
}

/// Freeze the settlement of a Run whose Home is another Node, before the Home
/// hears of the end (ADR 0253 Section 1). Its open calls are recovered first.
/// A later call returns the frozen record and its version, so every resend
/// carries the same.
pub(crate) async fn freeze_in(
	tx: &mut dyn TransactionExecutor,
	writer: &aidash_domain::run_state::RunMetadata,
	phase: RunPhase,
	ending: &Ending<'_>,
	version: SettlementVersion,
) -> Result<FrozenSettlement> {
	let run = writer.id;
	let mut end = run_end_in(&mut *tx, run, phase).await?;
	// Only receivers freeze. Never consult a local Task with the same UUID,
	// even when this attempt has no notes or only legacy unowned notes.
	end.attempt
		.facts
		.receiver_outputs
		.get_or_insert_with(Vec::new);
	let earlier = end.attempt.frozen();
	if let Some(frozen) = earlier
		&& settled_phase(&frozen.record)? == Some(phase)
	{
		return Ok(frozen.clone());
	}
	// Capability negotiation ran outside this transaction. Check the original
	// claim under the Run lock before recovering calls or mutating context.
	// Identical frozen replays above remain read-only after terminal commit.
	if end.stored.is_some()
		|| end.current_phase.is_terminal()
		|| end.revision != writer.revision
		|| end.owner != writer.lease_owner
	{
		return Err(Error::Conflict(
			"settlement writer is no longer current".into(),
		));
	}
	let ending = Ending {
		received: earlier.map(|frozen| &frozen.record),
		..ending.clone()
	};
	let (_, record) = settle_attempt(&mut *tx, &end.attempt, phase, 0, &ending)
		.await?
		.into_parts();
	let frozen = FrozenSettlement { version, record };
	let saved = serde_json::to_value(&frozen)?;
	let changed = lock_order::execute_update_for_mode(
		tx,
		LockResource::TaskExecutions,
		vec![LockKey::Uuid(run)],
		LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value_expr(
					Alias::new("context"),
					Expr::cust_with_values(
						"jsonb_set(context, '{final_settlement}', ?::jsonb, true)",
						[Expr::value(saved)],
					),
				)
				.and_where(Expr::col("id").eq(Expr::value(run)))
				.and_where(Expr::col("revision").eq(Expr::value(writer.revision)));
		},
	)
	.await?;
	if changed != 1 {
		return Err(Error::Conflict("settlement writer lost its claim".into()));
	}
	Ok(frozen)
}

/// Store how Queue Items ended that nobody worked on, in the transaction that
/// journals their end. They have no Task, so the Root Task of their team holds
/// the rows, and the readers of a Task's own end leave them out.
pub(crate) async fn end_unstarted_items_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	team: Uuid,
	ended: &[UnstartedEnd],
	parent_ended: bool,
	at: DateTime<Utc>,
) -> Result<()> {
	let root = lineage::owning_root_task_id_of_thread_in(&mut *tx, tenant, team)
		.await?
		.ok_or_else(|| Error::Internal("the team of a Work Queue has no Root Task".into()))?;
	for end in ended {
		let reason = if parent_ended {
			CancelReason::ParentEnded
		} else {
			CancelReason::ConductorStopped {
				reason: lineage::format_reason_or_default(
					end.reason.as_deref().unwrap_or_default(),
					"The Card no longer needs this work.",
				),
			}
		};
		let transition = TerminalTransition::from_settlement(SettlementRecord::new(
			SettlementId::for_unstarted_item(team, &end.queue, &end.item),
			SettlementOutcome::PreStartTermination {
				end: PreStartTermination::QueueItem {
					queue: end.queue.clone(),
					item_id: end.item.clone(),
					disposition: UnstartedItemDisposition::Cancelled { reason },
				},
			},
			Vec::new(),
			Vec::new(),
			Vec::new(),
			None,
			at,
		)?)?;
		record_in(&mut *tx, tenant, root, &transition).await?;
	}
	Ok(())
}

/// Commit the end that `transition` names, for a state machine that yields the
/// transition itself. The caller says how the attempt ended. Which attempt it is
/// comes from the locked Task, and the end is written by [`end_task_in`] and
/// [`RunEnd::commit_in`] as every other one. A replay returns the stored record;
/// another end of the attempt conflicts.
///
/// Only an end these rows can prove is taken. A Run on another Node ends with
/// the record that Node froze, and a Queue Item with its Fold, so both have
/// their own callers of [`end_task_in`] and are refused here.
pub(crate) async fn apply_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	transition: &TerminalTransition,
	fence: &aidash_application::ports::settlement::TerminalFence,
) -> Result<SettlementRecord> {
	let given = transition.settlement();
	let task = goals::locked_task(&mut *tx, fence.task_id).await?;
	let replayed = match given.outcome().attempt_id() {
		Some(attempt) => by_attempt_in(&mut *tx, tenant, attempt).await?,
		None => by_id_in(&mut *tx, tenant, given.id()).await?,
	};
	if let Some(stored) = replayed {
		return if stored.outcome() == given.outcome()
			&& stored.completion_message_id() == given.completion_message_id()
		{
			Ok(stored)
		} else {
			Err(Error::Conflict(
				"The attempt is already settled differently".into(),
			))
		};
	}
	if task.revision != fence.task_revision || task.status.is_terminal() {
		return Err(Error::Conflict("Task changed".into()));
	}
	let attempt = attempt_in(&mut *tx, &task, None).await?;
	attempt.answers_for(given.outcome())?;
	if attempt.tenant != tenant || attempt.local_run().is_some() != fence.run_revision.is_some() {
		return Err(Error::Conflict(
			"A Run of this Node ends together with its Task".into(),
		));
	}
	require_proof_in(&mut *tx, &task, &attempt, given.outcome()).await?;
	let run = attempt.local_run().zip(fence.run_revision);
	let settled = match attempt.id {
		Some(id) => SettlementId::for_attempt(id),
		None => SettlementId::for_pre_start(task.id, task.revision + 1),
	};
	let ending = Ending {
		decided: Some(given.outcome()),
		message: given.completion_message_id(),
		..Ending::default()
	};
	let status = task_status(transition.next_state())?;
	let mut update = Query::update();
	update
		.value_expr(
			Alias::new("revision"),
			Expr::col("revision").add(Expr::value(1_i64)),
		)
		.and_where(Expr::col("id").eq(Expr::value(task.id)))
		.and_where(Expr::col("revision").eq(Expr::value(fence.task_revision)));
	end_task_in(&mut *tx, &task, attempt, status, &ending, &mut update)
		.await?
		.ok_or_else(|| Error::Conflict("Task changed".into()))?;
	if let Some((run, revision)) = run {
		let end = run_end_in(&mut *tx, run, run_phase(status)?).await?;
		let mut update = Query::update();
		update
			.value_expr(
				Alias::new("pending"),
				Expr::value(aidash_domain::run_state::encode(
					&ended_state(end.phase())?,
					&aidash_domain::RecoveryState::default(),
				)?),
			)
			.value_expr(
				Alias::new("revision"),
				Expr::col("revision").add(Expr::value(1_i64)),
			)
			.value_expr(Alias::new("lease_owner"), Expr::value(None::<Uuid>))
			.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.and_where(Expr::col("revision").eq(Expr::value(revision)));
		end.commit_in(&mut *tx, &ending, &mut update)
			.await?
			.ok_or_else(|| Error::Conflict("Run changed".into()))?;
		RunLease::clear(tx, run).await?;
	}
	by_id_in(tx, tenant, settled)
		.await?
		.ok_or_else(|| Error::Internal("the settlement that was written is missing".into()))
}

/// Refuse an end that rests on something the locked rows do not show. A verdict
/// counts only as the Home adopted it.
async fn require_proof_in(
	tx: &mut dyn TransactionExecutor,
	task: &Task,
	attempt: &Attempt,
	outcome: &SettlementOutcome,
) -> Result<()> {
	match &attempt.subject {
		Subject::Item { .. } => {
			return Err(Error::Conflict(
				"A Queue Item ends with its Fold or its Card's journal".into(),
			));
		}
		Subject::Run { local: false, .. } => {
			return Err(Error::Conflict(
				"A Run of another Node ends with the record that Node froze".into(),
			));
		}
		Subject::Run { local: true, .. } | Subject::Task | Subject::Unstarted => {}
	}
	if matches!(settlement_failure(outcome), Some(BoundaryFailure::Fold(_))) {
		return Err(Error::Conflict(
			"A Fold failure is settled with the Fold that failed".into(),
		));
	}
	// The direct settlement port does not go through Store::complete_in.
	// A terminal failure still needs resolution or explicit abandonment (ADR 0119).
	if outcome.is_completed()
		&& crate::apps::workspaces::models::Task::unfinished_children(tx, task.id).await?
	{
		return Err(Error::Conflict("task has unresolved children".into()));
	}
	let wanted = if outcome.is_completed() {
		Verdict::Met
	} else {
		Verdict::Impossible
	};
	match outcome.verdict_ref() {
		None if outcome.is_completed() && task.goal.is_some() => Err(Error::Conflict(
			"Completion requires a current terminal Goal verdict".into(),
		)),
		None => Ok(()),
		Some(given) => {
			let detail = goals::detail(tx, task).await?;
			let adopted = detail
				.verdicts
				.last()
				.filter(|record| {
					Some(record.run_id) == attempt.run()
						&& Some(&record.goal) == task.goal.as_ref()
						&& record.judgment.verdict == wanted
				})
				.zip(attempt.id)
				.map(|(record, id)| record.adopt(id, detail.revision()))
				.transpose()?;
			if adopted.as_ref() == Some(given) {
				Ok(())
			} else {
				log_verdict_refusal(attempt.run(), Some(given), adopted.as_ref());
				Err(Error::Conflict(
					"The settlement cites a verdict that was not adopted".into(),
				))
			}
		}
	}
}

/// The Run state that belongs to a terminal phase.
pub(crate) fn ended_state(phase: RunPhase) -> Result<aidash_domain::RunState> {
	use aidash_domain::{RunState, TerminalState};
	match phase {
		RunPhase::Completed => Ok(RunState::Completed(TerminalState {})),
		RunPhase::Failed => Ok(RunState::Failed(TerminalState {})),
		RunPhase::Cancelled => Ok(RunState::Cancelled(TerminalState {})),
		RunPhase::Ready | RunPhase::Thinking | RunPhase::ToolCall | RunPhase::Waiting => {
			Err(Error::Invalid("The Run has not ended".into()))
		}
	}
}

/// Report the differing dimensions without disclosing either side's evidence
/// to the peer or copying the Goal, verdict ID or content digest into logs.
fn verdict_differences(
	received: Option<&AdoptedVerdictRef>,
	adopted: Option<&AdoptedVerdictRef>,
) -> Vec<&'static str> {
	let (received, adopted) = match (received, adopted) {
		(Some(left), Some(right)) => (left, right),
		(None, None) => return vec![],
		(None, Some(_)) => return vec!["missing_received"],
		(Some(_), None) => return vec!["missing_adopted"],
	};
	let mut differences = Vec::new();
	if received.verdict_id() != adopted.verdict_id() {
		differences.push("verdict_id");
	}
	if received.attempt_id() != adopted.attempt_id() {
		differences.push("attempt_id");
	}
	if received.goal_revision() != adopted.goal_revision() {
		differences.push("goal_revision");
	}
	if received.evidence_fingerprint() != adopted.evidence_fingerprint() {
		differences.push("evidence_fingerprint");
	}
	differences
}

fn log_verdict_refusal(
	run: Option<Uuid>,
	received: Option<&AdoptedVerdictRef>,
	adopted: Option<&AdoptedVerdictRef>,
) {
	tracing::warn!(
		?run, differences = ?verdict_differences(received, adopted),
		"settlement refused a different Goal verdict"
	);
}
