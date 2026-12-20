//! Single transactional persistence path for immutable Task Settlement records
//! and append-only external-effect acknowledgements (ADR 0238, #1195, #1621, #1952).

use crate::{Error, Result, database::native, store::Store};
use aidash_application::{
	ports::settlement::SettlementRepository as SettlementRepositoryPort, tenancy::TenancyScope,
};
use aidash_domain::{
	Run, RunPhase,
	deliverable::Completion,
	goal::{TaskOutcome, Verdict},
	settlement::{
		AbandonedChildRecord, AttemptId, BoundaryFailure, CancelReason,
		ExternalEffectAcknowledgement, NonEmptyReason, PreStartDisposition, PreStartTarget,
		ProviderFailureCode, QueueItemDisposition, RetryClass, RunDisposition, SettlementId,
		SettlementOutcome, SettlementRecord, TerminalTransition, UnrecordedCallRecord,
	},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::Value;
use uuid::Uuid;

const ATTEMPT_ID_NAMESPACE: Uuid = Uuid::from_u128(0x2075_0001_0000_7000_8000_0000_0000_0001);
const SETTLEMENT_ID_NAMESPACE: Uuid = Uuid::from_u128(0x2075_0002_0000_7000_8000_0000_0000_0002);

/// Deterministic immutable attempt ID for `(run_id, completion_attempt)`.
///
/// Resuming a Run increments `completion_attempt`, so successive attempts on
/// the same `run_id` receive distinct IDs while replays of the same attempt
/// converge idempotently.
pub(crate) fn attempt_id_for_run(run_id: Uuid, completion_attempt: u32) -> AttemptId {
	AttemptId::from_uuid(Uuid::new_v5(
		&ATTEMPT_ID_NAMESPACE,
		format!("run:{run_id}:attempt:{completion_attempt}").as_bytes(),
	))
}

/// Deterministic settlement ID for an attempt so duplicate settlement attempts
/// collide cleanly on the idempotent primary/attempt index.
pub(crate) fn settlement_id_for_attempt(attempt_id: AttemptId) -> SettlementId {
	SettlementId::from_uuid(Uuid::new_v5(
		&SETTLEMENT_ID_NAMESPACE,
		format!("attempt:{}", attempt_id.as_uuid()).as_bytes(),
	))
}

/// Deterministic settlement ID for a pre-start termination.
pub(crate) fn settlement_id_for_pre_start(
	task_id: Uuid,
	revision: i64,
	kind: &str,
) -> SettlementId {
	SettlementId::from_uuid(Uuid::new_v5(
		&SETTLEMENT_ID_NAMESPACE,
		format!("prestart:{task_id}:{revision}:{kind}").as_bytes(),
	))
}

fn non_empty_reason(raw: Option<&str>, fallback: &str) -> NonEmptyReason {
	raw.and_then(|value| NonEmptyReason::parse(value).ok())
		.unwrap_or_else(|| NonEmptyReason::parse(fallback).expect("non-empty fallback"))
}

fn outcome_columns(
	outcome: &SettlementOutcome,
) -> (
	&'static str,
	Option<Uuid>,
	Option<Uuid>,
	Option<Uuid>,
	Option<&str>,
	Option<&str>,
	&'static str,
	&'static str,
	Option<&'static str>,
) {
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
			let (kind, code) = match disposition {
				RunDisposition::Completed { .. } => ("completed", None),
				RunDisposition::CouldNot { .. } => ("could_not", None),
				RunDisposition::GoalImpossible { .. } => ("goal_impossible", None),
				RunDisposition::BudgetStop => ("budget_stop", None),
				RunDisposition::Cancelled { .. } => ("cancelled", None),
				RunDisposition::OrphanedWork { .. } => ("orphaned_work", None),
				RunDisposition::Failed { failure } => ("failed", Some(failure.public_code())),
			};
			(
				"run_attempt",
				Some(*task_id),
				Some(*run_id),
				Some(attempt_id.as_uuid()),
				None,
				None,
				kind,
				retry_class,
				code,
			)
		}
		SettlementOutcome::QueueItemAttempt {
			queue,
			item_id,
			attempt_id,
			disposition,
		} => {
			let (kind, code) = match disposition {
				QueueItemDisposition::Completed { .. } => ("completed", None),
				QueueItemDisposition::CouldNot { .. } => ("could_not", None),
				QueueItemDisposition::GoalImpossible { .. } => ("goal_impossible", None),
				QueueItemDisposition::Cancelled { .. } => ("cancelled", None),
				QueueItemDisposition::Failed { failure } => ("failed", Some(failure.public_code())),
			};
			(
				"queue_item_attempt",
				None,
				None,
				Some(attempt_id.as_uuid()),
				Some(queue.as_str()),
				Some(item_id.as_str()),
				kind,
				retry_class,
				code,
			)
		}
		SettlementOutcome::PreStartTermination {
			target,
			disposition,
		} => {
			let (task_id, queue_name, queue_item_id) = match target {
				PreStartTarget::Task { task_id } => (Some(*task_id), None, None),
				PreStartTarget::QueueItem { queue, item_id } => {
					(None, Some(queue.as_str()), Some(item_id.as_str()))
				}
			};
			let (kind, code) = match disposition {
				PreStartDisposition::Failed { failure } => ("failed", Some(failure.public_code())),
				PreStartDisposition::Cancelled { .. } => ("cancelled", None),
				PreStartDisposition::Abandoned { .. } => ("abandoned", None),
			};
			(
				"pre_start_termination",
				task_id,
				None,
				None,
				queue_name,
				queue_item_id,
				kind,
				retry_class,
				code,
			)
		}
	}
}

/// Persist a [`TerminalTransition`]'s [`SettlementRecord`] inside `tx`.
///
/// Idempotent on `attempt_id` (when present) or `id`, preserving the first
/// committed record for an attempt (for example, `complete_in`'s record with
/// `completion_message_id` and `abandoned_children`).
pub(crate) async fn record_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	transition: &TerminalTransition,
) -> Result<SettlementRecord> {
	let record = transition.settlement();
	let payload = serde_json::to_value(record)?;
	let (
		subject_kind,
		task_id,
		run_id,
		attempt_id,
		queue_name,
		queue_item_id,
		disposition_kind,
		retry_class,
		failure_public_code,
	) = outcome_columns(record.outcome());
	let conflict_clause = if attempt_id.is_some() {
		"ON CONFLICT (attempt_id) WHERE attempt_id IS NOT NULL DO NOTHING"
	} else {
		"ON CONFLICT (id) DO NOTHING"
	};
	let sql = format!(
		"{} {conflict_clause}",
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
				Expr::value(subject_kind),
				Expr::value(task_id),
				Expr::value(run_id),
				Expr::value(attempt_id),
				Expr::value(queue_name),
				Expr::value(queue_item_id),
				Expr::value(disposition_kind),
				Expr::value(retry_class),
				Expr::value(failure_public_code),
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
	if let Some(attempt_id) = attempt_id {
		if let Some(existing) = by_attempt_in(tx, AttemptId::from_uuid(attempt_id)).await? {
			return Ok(existing);
		}
	}
	by_id_in(tx, record.id())
		.await?
		.ok_or_else(|| Error::Internal("settlement insert conflicted but row missing".into()))
}

pub(crate) async fn by_id_in(
	tx: &mut dyn TransactionExecutor,
	id: SettlementId,
) -> Result<Option<SettlementRecord>> {
	let payload: Option<Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("payload"))
			.from(Alias::new("execution_task_settlements"))
			.and_where(Expr::col("id").eq(Expr::value(id.as_uuid())))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?;
	payload
		.map(|value| serde_json::from_value(value).map_err(Into::into))
		.transpose()
}

pub(crate) async fn by_attempt_in(
	tx: &mut dyn TransactionExecutor,
	attempt_id: AttemptId,
) -> Result<Option<SettlementRecord>> {
	let payload: Option<Value> = native::query_scalar(
		&Query::select()
			.column(Alias::new("payload"))
			.from(Alias::new("execution_task_settlements"))
			.and_where(Expr::col("attempt_id").eq(Expr::value(attempt_id.as_uuid())))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?;
	payload
		.map(|value| serde_json::from_value(value).map_err(Into::into))
		.transpose()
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
			.order_by(Alias::new("settled_at"), Order::Desc)
			.order_by(Alias::new("created_at"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?;
	payload
		.map(|value| serde_json::from_value(value).map_err(Into::into))
		.transpose()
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
	payload
		.map(|value| serde_json::from_value(value).map_err(Into::into))
		.transpose()
}

pub(crate) async fn acknowledgements_for_in(
	tx: &mut dyn TransactionExecutor,
	settlement_id: SettlementId,
) -> Result<Vec<ExternalEffectAcknowledgement>> {
	let rows = native::query(
		&Query::select()
			.columns([
				Alias::new("invocation_id"),
				Alias::new("acknowledged_by"),
				Alias::new("note"),
				Alias::new("acknowledged_at"),
			])
			.from(Alias::new("execution_external_effect_acknowledgements"))
			.and_where(Expr::col("settlement_id").eq(Expr::value(settlement_id.as_uuid())))
			.order_by(Alias::new("acknowledged_at"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(tx)
	.await?;
	let mut acks = Vec::with_capacity(rows.len());
	for row in rows {
		let invocation_id: Uuid = row.try_get("invocation_id")?;
		let acknowledged_by: String = row.try_get("acknowledged_by")?;
		let note: String = row.try_get("note")?;
		let acknowledged_at: DateTime<Utc> = row.try_get("acknowledged_at")?;
		acks.push(ExternalEffectAcknowledgement {
			invocation_id,
			acknowledged_by,
			acknowledged_at,
			note: NonEmptyReason::parse(note)?,
		});
	}
	Ok(acks)
}

pub(crate) async fn acknowledge_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	settlement_id: SettlementId,
	acknowledgement: &ExternalEffectAcknowledgement,
) -> Result<ExternalEffectAcknowledgement> {
	let settlement = by_id_in(tx, settlement_id)
		.await?
		.ok_or_else(|| Error::NotFound("task settlement".into()))?;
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
		"{} ON CONFLICT (invocation_id) DO NOTHING",
		Query::insert()
			.into_table(Alias::new("execution_external_effect_acknowledgements"))
			.columns([
				Alias::new("invocation_id"),
				Alias::new("tenant"),
				Alias::new("settlement_id"),
				Alias::new("acknowledged_by"),
				Alias::new("note"),
				Alias::new("acknowledged_at"),
			])
			.values_panic([
				Expr::value(acknowledgement.invocation_id),
				Expr::value(tenant),
				Expr::value(settlement_id.as_uuid()),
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

/// Read the authoritative set of child Tasks abandoned by `run_id` under `parent_id` (#1952).
pub(crate) async fn abandoned_children_for_run_in(
	tx: &mut dyn TransactionExecutor,
	parent_id: Uuid,
	run_id: Uuid,
) -> Result<Vec<(Uuid, String)>> {
	let rows = native::query(
		&Query::select()
			.columns([Alias::new("id"), Alias::new("title")])
			.from(Alias::new("tasks"))
			.and_where(Expr::col("parent_id").eq(Expr::value(parent_id)))
			.and_where(Expr::col("abandoned_by_run_id").eq(Expr::value(run_id)))
			.order_by(Alias::new("id"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(tx)
	.await?;
	let mut children = Vec::with_capacity(rows.len());
	for row in rows {
		children.push((row.try_get("id")?, row.try_get("title")?));
	}
	Ok(children)
}

/// Derive a [`RunDisposition`] from a terminal [`Run`] and optional explicit typed failure.
pub(crate) fn classify_run_disposition(
	run: &Run,
	phase: RunPhase,
	explicit_failure: Option<BoundaryFailure>,
) -> RunDisposition {
	match phase {
		RunPhase::Completed => RunDisposition::Completed {
			verdict_ref: run
				.context
				.final_completion
				.as_ref()
				.and_then(|c| c.verdict.as_ref().map(|_| c.message_id)),
		},
		RunPhase::Cancelled => RunDisposition::Cancelled {
			reason: CancelReason::RequesterCancelled,
		},
		RunPhase::Failed => {
			if let Some(completion) = &run.context.final_completion {
				if completion.outcome == Some(TaskOutcome::CouldNot) {
					return RunDisposition::CouldNot {
						reason: non_empty_reason(
							completion.outcome_reason.as_deref(),
							"Task could not be completed",
						),
					};
				}
				if completion
					.verdict
					.as_ref()
					.is_some_and(|v| v.verdict == Verdict::Impossible)
				{
					return RunDisposition::GoalImpossible {
						verdict_ref: completion.message_id,
					};
				}
			}
			if let Some(decl) = &run.context.task_outcome
				&& decl.outcome == TaskOutcome::CouldNot
			{
				return RunDisposition::CouldNot {
					reason: non_empty_reason(decl.reason.as_deref(), "Task could not be completed"),
				};
			}
			RunDisposition::Failed {
				failure: explicit_failure.unwrap_or(BoundaryFailure::Provider(
					ProviderFailureCode::ServiceUnavailable,
				)),
			}
		}
		_ => RunDisposition::Failed {
			failure: explicit_failure.unwrap_or(BoundaryFailure::Provider(
				ProviderFailureCode::ServiceUnavailable,
			)),
		},
	}
}

/// Derive a [`RunDisposition`] from a [`Completion`] inside `complete_in`.
pub(crate) fn classify_completion_disposition(
	completion: &Completion,
	orphaned_reason: Option<&str>,
) -> RunDisposition {
	if let Some(reason) = orphaned_reason {
		return RunDisposition::OrphanedWork {
			reason: non_empty_reason(Some(reason), "Work became orphaned before completion"),
		};
	}
	if completion.outcome == Some(TaskOutcome::CouldNot) {
		return RunDisposition::CouldNot {
			reason: non_empty_reason(
				completion.outcome_reason.as_deref(),
				"Task could not be completed",
			),
		};
	}
	if completion
		.verdict
		.as_ref()
		.is_some_and(|v| v.verdict == Verdict::Impossible)
	{
		return RunDisposition::GoalImpossible {
			verdict_ref: completion.message_id,
		};
	}
	if completion.harness_failure.is_some() {
		return RunDisposition::Failed {
			failure: BoundaryFailure::Provider(ProviderFailureCode::ServiceUnavailable),
		};
	}
	RunDisposition::Completed {
		verdict_ref: completion.verdict.as_ref().map(|_| completion.message_id),
	}
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_run_attempt_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task_id: Uuid,
	run_id: Uuid,
	completion_attempt: u32,
	disposition: RunDisposition,
	abandoned_children: Vec<AbandonedChildRecord>,
	unrecorded_calls: Vec<UnrecordedCallRecord>,
	completion_message_id: Option<Uuid>,
) -> Result<SettlementRecord> {
	let attempt_id = attempt_id_for_run(run_id, completion_attempt);
	let settlement_id = settlement_id_for_attempt(attempt_id);
	let record = SettlementRecord::new(
		settlement_id,
		SettlementOutcome::RunAttempt {
			task_id,
			run_id,
			attempt_id,
			disposition,
		},
		Vec::new(),
		abandoned_children,
		unrecorded_calls,
		completion_message_id,
		Utc::now(),
	)?;
	let transition = TerminalTransition::from_settlement(record)?;
	record_in(tx, tenant, &transition).await
}

pub(crate) async fn record_pre_start_task_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task_id: Uuid,
	revision: i64,
	kind: &str,
	disposition: PreStartDisposition,
) -> Result<SettlementRecord> {
	let settlement_id = settlement_id_for_pre_start(task_id, revision, kind);
	let record = SettlementRecord::new(
		settlement_id,
		SettlementOutcome::PreStartTermination {
			target: PreStartTarget::Task { task_id },
			disposition,
		},
		Vec::new(),
		Vec::new(),
		Vec::new(),
		None,
		Utc::now(),
	)?;
	let transition = TerminalTransition::from_settlement(record)?;
	record_in(tx, tenant, &transition).await
}

pub struct SettlementRepository {
	pub store: Store,
}

#[async_trait]
impl SettlementRepositoryPort for SettlementRepository {
	async fn record_transition(
		&self,
		scope: &TenancyScope,
		transition: &TerminalTransition,
	) -> aidash_application::Result<SettlementRecord> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin(scope).await.map_err(Error::from)?;
		let record = record_in(tx.as_mut(), tenant.as_str(), transition).await?;
		tx.commit().await.map_err(Error::from)?;
		Ok(record)
	}

	async fn by_id(
		&self,
		scope: &TenancyScope,
		id: SettlementId,
	) -> aidash_application::Result<Option<SettlementRecord>> {
		let mut tx = self.store.pool.begin(scope).await.map_err(Error::from)?;
		let record = by_id_in(tx.as_mut(), id).await?;
		tx.commit().await.map_err(Error::from)?;
		Ok(record)
	}

	async fn latest_for_task(
		&self,
		scope: &TenancyScope,
		task_id: Uuid,
	) -> aidash_application::Result<Option<SettlementRecord>> {
		let mut tx = self.store.pool.begin(scope).await.map_err(Error::from)?;
		let record = latest_for_task_in(tx.as_mut(), task_id).await?;
		tx.commit().await.map_err(Error::from)?;
		Ok(record)
	}

	async fn latest_for_run(
		&self,
		scope: &TenancyScope,
		run_id: Uuid,
	) -> aidash_application::Result<Option<SettlementRecord>> {
		let mut tx = self.store.pool.begin(scope).await.map_err(Error::from)?;
		let record = latest_for_run_in(tx.as_mut(), run_id).await?;
		tx.commit().await.map_err(Error::from)?;
		Ok(record)
	}

	async fn acknowledgements_for(
		&self,
		scope: &TenancyScope,
		settlement_id: SettlementId,
	) -> aidash_application::Result<Vec<ExternalEffectAcknowledgement>> {
		let mut tx = self.store.pool.begin(scope).await.map_err(Error::from)?;
		let acks = acknowledgements_for_in(tx.as_mut(), settlement_id).await?;
		tx.commit().await.map_err(Error::from)?;
		Ok(acks)
	}

	async fn acknowledge_external_effect(
		&self,
		scope: &TenancyScope,
		settlement_id: SettlementId,
		acknowledgement: &ExternalEffectAcknowledgement,
	) -> aidash_application::Result<ExternalEffectAcknowledgement> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::Forbidden(
				aidash_domain::settlement::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin(scope).await.map_err(Error::from)?;
		let ack =
			acknowledge_in(tx.as_mut(), tenant.as_str(), settlement_id, acknowledgement).await?;
		tx.commit().await.map_err(Error::from)?;
		Ok(ack)
	}
}
