//! Task Settlement records and append-only external-effect acknowledgements
//! (ADR 0253, #1195, #1621, #1952).
//!
//! Only [`terminal`] stores a settlement, and always beside the terminal state
//! it belongs to. Readers use this module.

pub(crate) mod terminal;

use crate::{Error, Result, database::native, store::Store};
use aidash_application::{
	ports::settlement::{SettlementRepository as SettlementRepositoryPort, TerminalFence},
	tenancy::TenancyScope,
};
use aidash_domain::settlement::{
	AttemptId, ExternalEffectAcknowledgement, NonEmptyReason, PreStartDisposition,
	PreStartTermination, QueueItemDisposition, RetryClass, RunDisposition, SettlementId,
	SettlementOutcome, SettlementRecord, TerminalTransition, UnstartedItemDisposition,
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::Value;
use std::collections::BTreeMap;
use uuid::Uuid;

/// The indexed columns of a stored settlement. `task_id` is the Task the
/// attempt belongs to, so a Queue Item is found by its Item Task as well.
struct OutcomeColumns<'a> {
	subject_kind: &'static str,
	task_id: Option<Uuid>,
	run_id: Option<Uuid>,
	attempt_id: Option<Uuid>,
	queue_name: Option<&'a str>,
	queue_item_id: Option<&'a str>,
	disposition_kind: &'static str,
	retry_class: &'static str,
	failure_public_code: Option<&'static str>,
}

fn run_kind(disposition: &RunDisposition) -> (&'static str, Option<&'static str>) {
	match disposition {
		RunDisposition::Completed { .. } => ("completed", None),
		RunDisposition::CouldNot { .. } => ("could_not", None),
		RunDisposition::GoalImpossible { .. } => ("goal_impossible", None),
		RunDisposition::BudgetStop => ("budget_stop", None),
		RunDisposition::Cancelled { .. } => ("cancelled", None),
		RunDisposition::OrphanedWork { .. } => ("orphaned_work", None),
		RunDisposition::Failed { failure } => ("failed", Some(failure.public_code())),
	}
}

/// The `disposition_kind`s that `is_failed_settlement` calls a failed attempt.
const FAILED_KINDS: [&str; 5] = [
	"could_not",
	"goal_impossible",
	"budget_stop",
	"orphaned_work",
	"failed",
];

fn outcome_columns(outcome: &SettlementOutcome) -> OutcomeColumns<'_> {
	let retry_class = match outcome.retry_class() {
		RetryClass::SameGoalEligible => "same_goal_eligible",
		RetryClass::RequiresGoalOrPlanChange => "requires_goal_or_plan_change",
		RetryClass::RequiresHuman => "requires_human",
		RetryClass::Never => "never",
	};
	match outcome {
		SettlementOutcome::RunAttempt {
			task_id,
			run_id,
			attempt_id,
			disposition,
		} => {
			let (disposition_kind, failure_public_code) = run_kind(disposition);
			OutcomeColumns {
				subject_kind: "run_attempt",
				task_id: Some(*task_id),
				run_id: Some(*run_id),
				attempt_id: Some(attempt_id.as_uuid()),
				queue_name: None,
				queue_item_id: None,
				disposition_kind,
				retry_class,
				failure_public_code,
			}
		}
		SettlementOutcome::TaskAttempt {
			task_id,
			attempt_id,
			disposition,
		} => {
			let (disposition_kind, failure_public_code) = run_kind(disposition);
			OutcomeColumns {
				subject_kind: "task_attempt",
				task_id: Some(*task_id),
				run_id: None,
				attempt_id: Some(attempt_id.as_uuid()),
				queue_name: None,
				queue_item_id: None,
				disposition_kind,
				retry_class,
				failure_public_code,
			}
		}
		SettlementOutcome::QueueItemAttempt {
			queue,
			item_id,
			attempt_id,
			disposition,
		} => {
			let (disposition_kind, failure_public_code) = match disposition {
				QueueItemDisposition::Completed { .. } => ("completed", None),
				QueueItemDisposition::CouldNot { .. } => ("could_not", None),
				QueueItemDisposition::GoalImpossible { .. } => ("goal_impossible", None),
				QueueItemDisposition::Cancelled { .. } => ("cancelled", None),
				QueueItemDisposition::Failed { failure } => ("failed", Some(failure.public_code())),
			};
			OutcomeColumns {
				subject_kind: "queue_item_attempt",
				task_id: None,
				run_id: None,
				attempt_id: Some(attempt_id.as_uuid()),
				queue_name: Some(queue),
				queue_item_id: Some(item_id),
				disposition_kind,
				retry_class,
				failure_public_code,
			}
		}
		SettlementOutcome::PreStartTermination { end } => {
			let (task_id, queue_name, queue_item_id, disposition_kind) = match end {
				PreStartTermination::Task {
					task_id,
					disposition,
				} => {
					let kind = match disposition {
						PreStartDisposition::Failed { .. } => "failed",
						PreStartDisposition::Cancelled { .. } => "cancelled",
						PreStartDisposition::Abandoned { .. } => "abandoned",
					};
					(Some(*task_id), None, None, kind)
				}
				PreStartTermination::QueueItem {
					queue,
					item_id,
					disposition,
				} => {
					let kind = match disposition {
						UnstartedItemDisposition::Failed { .. } => "failed",
						UnstartedItemDisposition::Cancelled { .. } => "cancelled",
					};
					(None, Some(queue.as_str()), Some(item_id.as_str()), kind)
				}
			};
			let failure_public_code = end.failure().map(|failure| failure.public_code());
			OutcomeColumns {
				subject_kind: "pre_start_termination",
				task_id,
				run_id: None,
				attempt_id: None,
				queue_name,
				queue_item_id,
				disposition_kind,
				retry_class,
				failure_public_code,
			}
		}
	}
}

/// A stored settlement answers a repeated write of the same content. Any other
/// content for the attempt is a second, contradicting end.
fn same_or_conflict(
	stored: SettlementRecord,
	record: &SettlementRecord,
) -> Result<SettlementRecord> {
	if stored.same_settlement(record) {
		Ok(stored)
	} else {
		Err(Error::Conflict(
			"The attempt is already settled differently".into(),
		))
	}
}

/// Store the settlement of `transition` for the Task `task`. The caller writes
/// the terminal state in the same transaction, so this stays inside the module.
async fn record_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: Uuid,
	transition: &TerminalTransition,
) -> Result<SettlementRecord> {
	let record = transition.settlement();
	let payload = serde_json::to_value(record)?;
	let columns = outcome_columns(record.outcome());
	// Reinhardt Query has no conflict target on a partial index.
	let conflict = if columns.attempt_id.is_some() {
		"ON CONFLICT (tenant, attempt_id) WHERE attempt_id IS NOT NULL DO NOTHING"
	} else {
		"ON CONFLICT (tenant, id) DO NOTHING"
	};
	let sql = format!(
		"{} {conflict}",
		Query::insert()
			.into_table(Alias::new("execution_task_settlements"))
			.columns([
				Alias::new("id"),
				Alias::new("tenant"),
				Alias::new("subject_kind"),
				Alias::new("task_id"),
				Alias::new("run_id"),
				Alias::new("attempt_id"),
				Alias::new("queue_name"),
				Alias::new("queue_item_id"),
				Alias::new("disposition_kind"),
				Alias::new("retry_class"),
				Alias::new("failure_public_code"),
				Alias::new("completion_message_id"),
				Alias::new("payload"),
				Alias::new("settled_at"),
			])
			.values_panic([
				Expr::value(record.id().as_uuid()),
				Expr::value(tenant),
				Expr::value(columns.subject_kind),
				Expr::value(columns.task_id.unwrap_or(task)),
				Expr::value(columns.run_id),
				Expr::value(columns.attempt_id),
				Expr::value(columns.queue_name),
				Expr::value(columns.queue_item_id),
				Expr::value(columns.disposition_kind),
				Expr::value(columns.retry_class),
				Expr::value(columns.failure_public_code),
				Expr::value(record.completion_message_id()),
				Expr::value(payload),
				Expr::value(record.settled_at()),
			])
			.to_string(PostgresQueryBuilder)
	);
	let inserted = native::query(&sql).execute(&mut *tx).await?;
	if inserted.rows_affected() == 1 {
		return Ok(record.clone());
	}
	let stored = match record.outcome().attempt_id() {
		Some(attempt) => by_attempt_in(tx, tenant, attempt).await?,
		None => by_id_in(tx, tenant, record.id()).await?,
	}
	.ok_or_else(|| Error::Internal("settlement insert conflicted but row missing".into()))?;
	same_or_conflict(stored, record)
}

/// Store the settlement of a Task whose rows a test already wrote as ended.
#[cfg(test)]
pub(crate) async fn seed_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: Uuid,
	transition: &TerminalTransition,
) -> Result<SettlementRecord> {
	record_in(tx, tenant, task, transition).await
}

/// [`seed_in`] for one attempt of a Run.
#[cfg(test)]
pub(crate) async fn seed_run_attempt_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: Uuid,
	run: Uuid,
	attempt: u32,
	disposition: RunDisposition,
) -> Result<SettlementRecord> {
	let attempt = AttemptId::for_run(run, attempt);
	let transition = TerminalTransition::from_settlement(SettlementRecord::new(
		SettlementId::for_attempt(attempt),
		SettlementOutcome::RunAttempt {
			task_id: task,
			run_id: run,
			attempt_id: attempt,
			disposition,
		},
		Vec::new(),
		Vec::new(),
		Vec::new(),
		None,
		Utc::now(),
	)?)?;
	seed_in(tx, tenant, task, &transition).await
}

fn decoded(payload: Option<Value>) -> Result<Option<SettlementRecord>> {
	payload
		.map(|value| serde_json::from_value(value).map_err(Into::into))
		.transpose()
}

pub(crate) async fn by_id_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: SettlementId,
) -> Result<Option<SettlementRecord>> {
	let payload: Option<Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("payload"))
			.from(Alias::new("execution_task_settlements"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").eq(Expr::value(id.as_uuid())))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?;
	decoded(payload)
}

pub(crate) async fn by_attempt_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	attempt_id: AttemptId,
) -> Result<Option<SettlementRecord>> {
	let payload: Option<Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("payload"))
			.from(Alias::new("execution_task_settlements"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("attempt_id").eq(Expr::value(attempt_id.as_uuid())))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?;
	decoded(payload)
}

/// Leaves out the Queue Items that ended without a Task of their own: their
/// rows are kept under the Root Task, whose end they are not.
fn ends_the_task() -> reinhardt::query::SimpleExpr {
	Expr::col("attempt_id")
		.is_not_null()
		.or(Expr::col("queue_item_id").is_null())
}

pub(crate) async fn latest_for_task_in(
	tx: &mut dyn TransactionExecutor,
	task_id: Uuid,
) -> Result<Option<SettlementRecord>> {
	let payload: Option<Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("payload"))
			.from(Alias::new("execution_task_settlements"))
			.and_where(Expr::col("task_id").eq(Expr::value(task_id)))
			.and_where(ends_the_task())
			.order_by(Alias::new("settled_at"), Order::Desc)
			.order_by(Alias::new("created_at"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?;
	decoded(payload)
}

pub(crate) async fn latest_for_run_in(
	tx: &mut dyn TransactionExecutor,
	run_id: Uuid,
) -> Result<Option<SettlementRecord>> {
	let payload: Option<Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("payload"))
			.from(Alias::new("execution_task_settlements"))
			.and_where(Expr::col("run_id").eq(Expr::value(run_id)))
			.order_by(Alias::new("settled_at"), Order::Desc)
			.order_by(Alias::new("created_at"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?;
	decoded(payload)
}

pub(crate) async fn acknowledgements_for_in(
	tx: &mut dyn TransactionExecutor,
	settlement_id: SettlementId,
) -> Result<Vec<ExternalEffectAcknowledgement>> {
	Ok(acknowledgements_of_in(tx, &[settlement_id])
		.await?
		.remove(&settlement_id)
		.unwrap_or_default())
}

/// The recorded answers to the unrecorded calls of each of `settlements`.
pub(crate) async fn acknowledgements_of_in(
	tx: &mut dyn TransactionExecutor,
	settlements: &[SettlementId],
) -> Result<BTreeMap<SettlementId, Vec<ExternalEffectAcknowledgement>>> {
	let mut answers = BTreeMap::<_, Vec<_>>::new();
	if settlements.is_empty() {
		return Ok(answers);
	}
	let known: BTreeMap<Uuid, SettlementId> =
		settlements.iter().map(|id| (id.as_uuid(), *id)).collect();
	let rows = native::query(
		&Query::select()
			.columns([
				Alias::new("settlement_id"),
				Alias::new("invocation_id"),
				Alias::new("acknowledged_by"),
				Alias::new("note"),
				Alias::new("acknowledged_at"),
			])
			.from(Alias::new("execution_external_effect_acknowledgements"))
			.and_where(Expr::col("settlement_id").is_in(known.keys().copied().map(Expr::value)))
			.order_by(Alias::new("acknowledged_at"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(tx)
	.await?;
	for row in rows {
		let settlement: Uuid = row.try_get("settlement_id")?;
		let note: String = row.try_get("note")?;
		let answer = ExternalEffectAcknowledgement {
			invocation_id: row.try_get("invocation_id")?,
			acknowledged_by: row.try_get("acknowledged_by")?,
			acknowledged_at: row.try_get("acknowledged_at")?,
			note: NonEmptyReason::parse(note)?,
		};
		if let Some(id) = known.get(&settlement) {
			answers.entry(*id).or_default().push(answer);
		}
	}
	Ok(answers)
}

/// A stored settlement with the Run that settled, when a Run did.
pub(crate) struct TaskSettlement {
	pub(crate) run: Option<Uuid>,
	pub(crate) record: SettlementRecord,
}

/// The latest settlement of each of `tasks`. Earlier ones stay in the database.
pub(crate) async fn latest_of_tasks_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	tasks: &[Uuid],
) -> Result<BTreeMap<Uuid, TaskSettlement>> {
	if tasks.is_empty() {
		return Ok(BTreeMap::new());
	}
	native::query(
		&Query::select()
			.distinct_on([Alias::new("task_id")])
			.columns(["task_id", "run_id", "payload"].map(Alias::new))
			.from(Alias::new("execution_task_settlements"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("task_id").is_in(tasks.iter().copied().map(Expr::value)))
			.and_where(ends_the_task())
			.order_by(Alias::new("task_id"), Order::Asc)
			.order_by(Alias::new("settled_at"), Order::Desc)
			.order_by(Alias::new("created_at"), Order::Desc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(tx)
	.await?
	.into_iter()
	.map(|row| -> Result<(Uuid, TaskSettlement)> {
		let payload: Value = row.try_get("payload")?;
		Ok((
			row.try_get("task_id")?,
			TaskSettlement {
				run: row.try_get("run_id")?,
				record: serde_json::from_value(payload)?,
			},
		))
	})
	.collect()
}

/// The settlements among `ids` that exist.
pub(crate) async fn by_ids_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	ids: &[SettlementId],
) -> Result<BTreeMap<SettlementId, SettlementRecord>> {
	if ids.is_empty() {
		return Ok(BTreeMap::new());
	}
	let payloads: Vec<Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("payload"))
			.from(Alias::new("execution_task_settlements"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").is_in(ids.iter().map(|id| Expr::value(id.as_uuid()))))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(tx)
	.await?;
	payloads
		.into_iter()
		.map(|payload| {
			let record: SettlementRecord = serde_json::from_value(payload)?;
			Ok((record.id(), record))
		})
		.collect()
}

/// How many attempts of a Task failed, counted per Run that settled them.
pub(crate) struct FailedAttempts {
	pub(crate) task: Uuid,
	pub(crate) run: Option<Uuid>,
	pub(crate) attempts: u64,
}

pub(crate) async fn failed_attempts_of_tasks_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	tasks: &[Uuid],
) -> Result<Vec<FailedAttempts>> {
	if tasks.is_empty() {
		return Ok(Vec::new());
	}
	native::query(
		&Query::select()
			.columns(["task_id", "run_id"].map(Alias::new))
			.expr_as(
				reinhardt::query::Func::count(Expr::col("id").into()),
				Alias::new("attempts"),
			)
			.from(Alias::new("execution_task_settlements"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("task_id").is_in(tasks.iter().copied().map(Expr::value)))
			.and_where(Expr::col("disposition_kind").is_in(FAILED_KINDS))
			.group_by_columns(["task_id", "run_id"].map(Alias::new))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(tx)
	.await?
	.into_iter()
	.map(|row| -> Result<FailedAttempts> {
		let attempts: i64 = row.try_get("attempts")?;
		Ok(FailedAttempts {
			task: row.try_get("task_id")?,
			run: row.try_get("run_id")?,
			attempts: u64::try_from(attempts).unwrap_or_default(),
		})
	})
	.collect()
}

pub(crate) async fn acknowledge_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	settlement_id: SettlementId,
	acknowledgement: &ExternalEffectAcknowledgement,
) -> Result<ExternalEffectAcknowledgement> {
	let (payload, task, run): (Value, Uuid, Option<Uuid>) = native::query(
		&Query::select()
			.columns(["payload", "task_id", "run_id"].map(Alias::new))
			.from(Alias::new("execution_task_settlements"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").eq(Expr::value(settlement_id.as_uuid())))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?
	.map(|row| {
		Ok::<_, Error>((
			row.try_get("payload")?,
			row.try_get("task_id")?,
			row.try_get("run_id")?,
		))
	})
	.transpose()?
	.ok_or_else(|| Error::NotFound("task settlement".into()))?;
	let settlement: SettlementRecord = serde_json::from_value(payload)?;
	if !settlement
		.unrecorded_calls()
		.iter()
		.any(|call| call.invocation_id == acknowledgement.invocation_id)
	{
		return Err(Error::Invalid(
			"Invocation ID does not belong to this settlement's unrecorded calls".into(),
		));
	}
	if acknowledgement.acknowledged_by.trim().is_empty() {
		return Err(Error::Invalid(
			"Acknowledgement actor must not be empty".into(),
		));
	}
	let sql = format!(
		"{} ON CONFLICT (tenant, invocation_id) DO NOTHING",
		Query::insert()
			.into_table(Alias::new("execution_external_effect_acknowledgements"))
			.columns([
				Alias::new("invocation_id"),
				Alias::new("tenant"),
				Alias::new("settlement_id"),
				Alias::new("task_id"),
				Alias::new("run_id"),
				Alias::new("acknowledged_by"),
				Alias::new("note"),
				Alias::new("acknowledged_at"),
			])
			.values_panic([
				Expr::value(acknowledgement.invocation_id),
				Expr::value(tenant),
				Expr::value(settlement_id.as_uuid()),
				Expr::value(task),
				Expr::value(run),
				Expr::value(acknowledgement.acknowledged_by.as_str()),
				Expr::value(acknowledgement.note.as_str()),
				Expr::value(acknowledgement.acknowledged_at),
			])
			.to_string(PostgresQueryBuilder)
	);
	let result = native::query(&sql).execute(&mut *tx).await?;
	if result.rows_affected() == 1 {
		return Ok(acknowledgement.clone());
	}
	let row = native::query(
		&Query::select()
			.columns([
				Alias::new("settlement_id"),
				Alias::new("acknowledged_by"),
				Alias::new("note"),
				Alias::new("acknowledged_at"),
			])
			.from(Alias::new("execution_external_effect_acknowledgements"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("invocation_id").eq(Expr::value(acknowledgement.invocation_id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(tx)
	.await?;
	let existing_settlement: Uuid = row.try_get("settlement_id")?;
	let existing_actor: String = row.try_get("acknowledged_by")?;
	let existing_note: String = row.try_get("note")?;
	let existing_at: DateTime<Utc> = row.try_get("acknowledged_at")?;
	if existing_settlement != settlement_id.as_uuid()
		|| existing_actor != acknowledgement.acknowledged_by
		|| existing_note != acknowledgement.note.as_str()
	{
		return Err(Error::Conflict(
			"External effect invocation already acknowledged differently".into(),
		));
	}
	Ok(ExternalEffectAcknowledgement {
		invocation_id: acknowledgement.invocation_id,
		acknowledged_by: existing_actor,
		acknowledged_at: existing_at,
		note: NonEmptyReason::parse(existing_note)?,
	})
}

/// The children of `parent` that its attempt gave up, early or at its end, as
/// this Home committed them (#1952).
pub(crate) async fn abandoned_children_in(
	tx: &mut dyn TransactionExecutor,
	parent: Uuid,
	attempt: AttemptId,
) -> Result<Vec<(Uuid, String)>> {
	native::query(
		&Query::select()
			.columns([Alias::new("id"), Alias::new("title")])
			.from(Alias::new("tasks"))
			.and_where(Expr::col("parent_id").eq(Expr::value(parent)))
			.and_where(Expr::col("abandoned_by_attempt_id").eq(Expr::value(attempt.as_uuid())))
			.order_by(Alias::new("id"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(tx)
	.await?
	.into_iter()
	.map(|row| Ok((row.try_get("id")?, row.try_get("title")?)))
	.collect()
}

pub struct SettlementRepository {
	pub store: Store,
}

#[async_trait]
impl SettlementRepositoryPort for SettlementRepository {
	async fn settle(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		transition: &TerminalTransition,
		fence: &TerminalFence,
	) -> aidash_application::Result<SettlementRecord> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin_with(outside, scope).await?;
		let record = terminal::apply_in(tx.as_mut(), tenant.as_str(), transition, fence).await?;
		tx.commit().await?;
		Ok(record)
	}

	async fn by_id(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		id: SettlementId,
	) -> aidash_application::Result<Option<SettlementRecord>> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin_with(outside, scope).await?;
		let record = by_id_in(tx.as_mut(), tenant.as_str(), id).await?;
		tx.commit().await?;
		Ok(record)
	}

	async fn latest_for_task(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		task_id: Uuid,
	) -> aidash_application::Result<Option<SettlementRecord>> {
		let mut tx = self.store.pool.begin_with(outside, scope).await?;
		let record = latest_for_task_in(tx.as_mut(), task_id).await?;
		tx.commit().await?;
		Ok(record)
	}

	async fn latest_for_run(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		run_id: Uuid,
	) -> aidash_application::Result<Option<SettlementRecord>> {
		let mut tx = self.store.pool.begin_with(outside, scope).await?;
		let record = latest_for_run_in(tx.as_mut(), run_id).await?;
		tx.commit().await?;
		Ok(record)
	}

	async fn acknowledgements_for(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		settlement_id: SettlementId,
	) -> aidash_application::Result<Vec<ExternalEffectAcknowledgement>> {
		let mut tx = self.store.pool.begin_with(outside, scope).await?;
		let acks = acknowledgements_for_in(tx.as_mut(), settlement_id).await?;
		tx.commit().await?;
		Ok(acks)
	}

	async fn acknowledge_external_effect(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		settlement_id: SettlementId,
		acknowledgement: &ExternalEffectAcknowledgement,
	) -> aidash_application::Result<ExternalEffectAcknowledgement> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin_with(outside, scope).await?;
		let ack =
			acknowledge_in(tx.as_mut(), tenant.as_str(), settlement_id, acknowledgement).await?;
		tx.commit().await?;
		Ok(ack)
	}
}
