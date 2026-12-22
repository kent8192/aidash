//! Append-only transactional persistence and replay for Deliverable lineage,
//! Taint Disputes, confirmed Deliverable Taints, and scoped Taint Waivers
//! (ADR 0253 Sections 3 & 5.5, #1510).

use crate::{Error, Result, database::native, store::Store};
use aidash_application::{
	ports::lineage::LineageRepository as LineageRepositoryPort, tenancy::TenancyScope,
};
use aidash_domain::{
	deliverable::DriveVersionRef,
	settlement::{
		AttemptId, ConfirmedResult, ConsumedInput, ConsumptionSource, DeliverableBinding,
		DeliverableId, LineageGraph, NonEmptyReason, ProducedDeliverable, SettledDeliverableRef,
		Sha256Digest, TaintDispute, TaintEvaluation, TaintEvent, TaintRecord, TaintTarget,
		TaintTrigger, TaintWaiver, WaiverOperation,
	},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

const LINEAGE_NAMESPACE: Uuid = Uuid::from_u128(0x2075_0003_0000_7000_8000_0000_0000_0003);

const KIND_PRODUCED: &str = "produced";
const KIND_BINDING: &str = "binding";
const KIND_CONFIRMED_RESULT: &str = "confirmed_result";
const KIND_CONSUMED_INPUT: &str = "consumed_input";
const KIND_DERIVATION: &str = "derivation";
const KIND_DISPUTE: &str = "dispute";
const KIND_TAINT: &str = "taint";
const KIND_WAIVER: &str = "waiver";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DerivationPayload {
	derived: DeliverableId,
	inputs: BTreeSet<DeliverableId>,
}

fn deterministic_event_id(label: &str, value: &impl Serialize) -> Result<Uuid> {
	let bytes = serde_json::to_vec(value)?;
	let mut buf = Vec::with_capacity(label.len() + 1 + bytes.len());
	buf.extend_from_slice(label.as_bytes());
	buf.push(b':');
	buf.extend_from_slice(&bytes);
	Ok(Uuid::new_v5(&LINEAGE_NAMESPACE, &buf))
}

fn non_empty_reason(raw: &str, fallback: &str) -> NonEmptyReason {
	NonEmptyReason::parse(raw)
		.unwrap_or_else(|_| NonEmptyReason::parse(fallback).expect("non-empty fallback"))
}

pub(crate) fn work_queue_consumer_key(queue_name: &str, item_id: &str) -> String {
	format!("queue:{queue_name}:item:{item_id}")
}

/// Resolve the Root Task ID of `thread_id` (without modifying the Thread).
pub(crate) async fn root_task_id_of_thread_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	thread_id: Uuid,
) -> Result<Option<Uuid>> {
	native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread_id)))
			.and_where(Expr::col("parent_id").is_null())
			.order_by(Alias::new("created_at"), Order::Asc)
			.order_by(Alias::new("id"), Order::Asc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await
}

/// Follow `card_thread_id` links up to the owning Root Card Thread, then return
/// its Root Task ID. Works for both Root Card Threads and Subnode Threads.
pub(crate) async fn owning_root_task_id_of_thread_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	mut thread_id: Uuid,
) -> Result<Option<Uuid>> {
	let mut seen = BTreeSet::new();
	while seen.insert(thread_id) {
		let parent: Option<Option<Uuid>> = native::query_scalar(
			&Query::select()
				.column(Alias::new("card_thread_id"))
				.from(Alias::new("threads"))
				.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
				.and_where(Expr::col("id").eq(Expr::value(thread_id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?;
		match parent {
			Some(Some(card)) => thread_id = card,
			Some(None) => break,
			None => return Ok(None),
		}
	}
	root_task_id_of_thread_in(tx, tenant, thread_id).await
}

/// Append one lineage event idempotently using the DB unique expression index.
/// Returns `true` when newly inserted and `false` on idempotent redelivery.
pub(crate) async fn append_event_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	event_kind: &str,
	source_event_id: Uuid,
	deliverable_id: Option<DeliverableId>,
	payload: Value,
) -> Result<bool> {
	let row_id = Uuid::now_v7();
	let sql = format!(
		"{} ON CONFLICT (tenant, root_task_id, event_kind, source_event_id, \
		 COALESCE(deliverable_id, '00000000-0000-0000-0000-000000000000'::uuid)) DO NOTHING",
		Query::insert()
			.into_table(Alias::new("workspace_deliverable_lineage_events"))
			.columns([
				Alias::new("id"),
				Alias::new("tenant"),
				Alias::new("root_task_id"),
				Alias::new("event_kind"),
				Alias::new("source_event_id"),
				Alias::new("deliverable_id"),
				Alias::new("payload"),
			])
			.values_panic([
				Expr::value(row_id),
				Expr::value(tenant),
				Expr::value(root_task_id),
				Expr::value(event_kind),
				Expr::value(source_event_id),
				Expr::value(deliverable_id.map(DeliverableId::as_uuid)),
				Expr::value(payload),
			])
			.to_string(PostgresQueryBuilder)
	);
	let result = native::query(&sql).execute(tx).await?;
	Ok(result.rows_affected() == 1)
}

/// Deterministically replay all committed events for `(tenant, root_task_id)`
/// into an [`aidash_domain::settlement::LineageGraph`].
pub(crate) async fn load_graph_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
) -> Result<LineageGraph> {
	let rows = native::query(
		&Query::select()
			.columns([Alias::new("event_kind"), Alias::new("payload")])
			.from(Alias::new("workspace_deliverable_lineage_events"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("root_task_id").eq(Expr::value(root_task_id)))
			.order_by(Alias::new("seq"), Order::Asc)
			.order_by(Alias::new("id"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(tx)
	.await?;
	let mut graph = LineageGraph::new();
	for row in rows {
		let kind: String = row.try_get("event_kind")?;
		let payload: Value = row.try_get("payload")?;
		match kind.as_str() {
			KIND_PRODUCED => {
				let deliverable: ProducedDeliverable = serde_json::from_value(payload)?;
				graph.record_produced(deliverable)?;
			}
			KIND_BINDING => {
				let binding: DeliverableBinding = serde_json::from_value(payload)?;
				graph.record_binding(binding)?;
			}
			KIND_CONFIRMED_RESULT => {
				let result: ConfirmedResult = serde_json::from_value(payload)?;
				graph.record_confirmed_result(result)?;
			}
			KIND_CONSUMED_INPUT => {
				let input: ConsumedInput = serde_json::from_value(payload)?;
				graph.record_consumption(input)?;
			}
			KIND_DERIVATION => {
				let derivation: DerivationPayload = serde_json::from_value(payload)?;
				graph.record_derivation(derivation.derived, derivation.inputs)?;
			}
			KIND_DISPUTE => {
				let dispute: TaintDispute = serde_json::from_value(payload)?;
				graph.record_dispute(dispute)?;
			}
			KIND_TAINT => {
				let record: TaintRecord = serde_json::from_value(payload)?;
				graph.record_taint(TaintEvent {
					source_event_id: record.source_event_id,
					deliverable_id: record.deliverable_id,
					trigger: record.trigger,
					reason: record.reason,
					recorded_at: record.recorded_at,
				})?;
			}
			KIND_WAIVER => {
				let waiver: TaintWaiver = serde_json::from_value(payload)?;
				graph.record_waiver(waiver)?;
			}
			other => {
				return Err(Error::Internal(format!(
					"Unknown deliverable lineage event_kind: {other}"
				)));
			}
		}
	}
	Ok(graph)
}

pub async fn record_produced_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	deliverable: &ProducedDeliverable,
) -> Result<()> {
	let payload = serde_json::to_value(deliverable)?;
	append_event_in(
		tx,
		tenant,
		root_task_id,
		KIND_PRODUCED,
		deliverable.id().as_uuid(),
		Some(deliverable.id()),
		payload,
	)
	.await?;
	Ok(())
}

pub async fn record_binding_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	binding: &DeliverableBinding,
) -> Result<()> {
	let mut graph = load_graph_in(tx, tenant, root_task_id).await?;
	graph.record_binding(binding.clone())?;
	let source_event_id = deterministic_event_id(KIND_BINDING, binding)?;
	let payload = serde_json::to_value(binding)?;
	append_event_in(
		tx,
		tenant,
		root_task_id,
		KIND_BINDING,
		source_event_id,
		Some(binding.deliverable_id()),
		payload,
	)
	.await?;
	Ok(())
}

pub async fn record_confirmed_result_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	result: &ConfirmedResult,
) -> Result<()> {
	let mut graph = load_graph_in(tx, tenant, root_task_id).await?;
	graph.record_confirmed_result(result.clone())?;
	let source_event_id = deterministic_event_id(KIND_CONFIRMED_RESULT, result)?;
	let payload = serde_json::to_value(result)?;
	append_event_in(
		tx,
		tenant,
		root_task_id,
		KIND_CONFIRMED_RESULT,
		source_event_id,
		None,
		payload,
	)
	.await?;
	Ok(())
}

pub(crate) async fn record_consumed_input_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	input: &ConsumedInput,
) -> Result<()> {
	if input.deliverables.is_empty() {
		return Ok(());
	}
	let mut graph = load_graph_in(tx, tenant, root_task_id).await?;
	graph.record_consumption(input.clone())?;
	let source_event_id = deterministic_event_id(KIND_CONSUMED_INPUT, input)?;
	let payload = serde_json::to_value(input)?;
	append_event_in(
		tx,
		tenant,
		root_task_id,
		KIND_CONSUMED_INPUT,
		source_event_id,
		None,
		payload,
	)
	.await?;
	Ok(())
}

pub async fn record_derivation_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	derived: DeliverableId,
	inputs: &BTreeSet<DeliverableId>,
) -> Result<()> {
	if inputs.is_empty() {
		return Ok(());
	}
	let mut graph = load_graph_in(tx, tenant, root_task_id).await?;
	graph.record_derivation(derived, inputs.clone())?;
	let derivation = DerivationPayload {
		derived,
		inputs: inputs.clone(),
	};
	let source_event_id = deterministic_event_id(KIND_DERIVATION, &derivation)?;
	let payload = serde_json::to_value(&derivation)?;
	append_event_in(
		tx,
		tenant,
		root_task_id,
		KIND_DERIVATION,
		source_event_id,
		Some(derived),
		payload,
	)
	.await?;
	Ok(())
}

pub async fn record_dispute_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	dispute: &TaintDispute,
) -> Result<bool> {
	let mut graph = load_graph_in(tx, tenant, root_task_id).await?;
	graph.record_dispute(dispute.clone())?;
	let payload = serde_json::to_value(dispute)?;
	append_event_in(
		tx,
		tenant,
		root_task_id,
		KIND_DISPUTE,
		dispute.dispute_id,
		Some(dispute.deliverable_id),
		payload,
	)
	.await
}

#[allow(clippy::too_many_arguments)]
pub async fn confirm_dispute_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	source_event_id: Uuid,
	dispute_id: Uuid,
	confirmed_by: &str,
	reason: &NonEmptyReason,
	recorded_at: DateTime<Utc>,
) -> Result<TaintRecord> {
	let mut graph = load_graph_in(tx, tenant, root_task_id).await?;
	let record = graph.confirm_dispute(
		source_event_id,
		dispute_id,
		confirmed_by,
		reason.clone(),
		recorded_at,
	)?;
	let payload = serde_json::to_value(&record)?;
	append_event_in(
		tx,
		tenant,
		root_task_id,
		KIND_TAINT,
		record.source_event_id,
		Some(record.deliverable_id),
		payload,
	)
	.await?;
	Ok(record)
}

/// Apply Conductor `Replace`. Passing an empty `invalidate_deliverables` slice
/// records zero taints and returns an empty list.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply_replace_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	replaced_task_id: &str,
	invalidate_deliverables: &[DeliverableId],
	source_event_id: Uuid,
	reason: &NonEmptyReason,
	recorded_at: DateTime<Utc>,
) -> Result<Vec<TaintRecord>> {
	if invalidate_deliverables.is_empty() {
		return Ok(Vec::new());
	}
	let mut graph = load_graph_in(tx, tenant, root_task_id).await?;
	let created = graph.apply_replace(
		replaced_task_id,
		invalidate_deliverables,
		source_event_id,
		reason.clone(),
		recorded_at,
	)?;
	for record in &created {
		let payload = serde_json::to_value(record)?;
		append_event_in(
			tx,
			tenant,
			root_task_id,
			KIND_TAINT,
			record.source_event_id,
			Some(record.deliverable_id),
			payload,
		)
		.await?;
	}
	Ok(created)
}

/// Record a confirmed SHA-256 digest mismatch taint against one
/// [`DeliverableId`] idempotently by `source_event_id` (ADR 0253 Section 4).
#[allow(clippy::too_many_arguments)]
pub async fn record_digest_mismatch_taint_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	source_event_id: Uuid,
	deliverable_id: DeliverableId,
	expected: Sha256Digest,
	observed: Sha256Digest,
	reason: &NonEmptyReason,
	recorded_at: DateTime<Utc>,
) -> Result<TaintRecord> {
	let mut graph = load_graph_in(tx, tenant, root_task_id).await?;
	let record = graph.record_taint(TaintEvent {
		source_event_id,
		deliverable_id,
		trigger: TaintTrigger::ConfirmedDigestMismatch { expected, observed },
		reason: reason.clone(),
		recorded_at,
	})?;
	let payload = serde_json::to_value(&record)?;
	append_event_in(
		tx,
		tenant,
		root_task_id,
		KIND_TAINT,
		record.source_event_id,
		Some(record.deliverable_id),
		payload,
	)
	.await?;
	Ok(record)
}

/// Resolve immutable settled Deliverable references directly from
/// `workspace_deliverable_lineage_events` without volatile scratch reads (#1344).
pub async fn resolve_settled_deliverable_refs_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	deliverable_ids: &[DeliverableId],
) -> Result<Vec<SettledDeliverableRef>> {
	if deliverable_ids.is_empty() {
		return Ok(Vec::new());
	}
	let graph = load_graph_in(tx, tenant, root_task_id).await?;
	Ok(graph.resolve_settled_deliverable_references(deliverable_ids))
}

/// Find every `root_task_id` in `tenant` that carries a matching Drive version
/// binding or produced deliverable referenced by a Correction Request, and
/// record confirmed `Deliverable Taint` only for those matched deliverables.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn apply_correction_request_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	source_event_id: Uuid,
	correction_task_id: Uuid,
	drive_versions: &[DriveVersionRef],
	deliverable_ids: &[DeliverableId],
	reason: &NonEmptyReason,
	recorded_at: DateTime<Utc>,
) -> Result<Vec<(Uuid, TaintRecord)>> {
	let mut roots_by_deliverable: BTreeMap<Uuid, BTreeSet<DeliverableId>> = BTreeMap::new();
	if !deliverable_ids.is_empty() {
		let rows = native::query(
			&Query::select()
				.columns([Alias::new("root_task_id"), Alias::new("deliverable_id")])
				.from(Alias::new("workspace_deliverable_lineage_events"))
				.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
				.and_where(Expr::col("event_kind").eq(Expr::value(KIND_PRODUCED)))
				.and_where(
					Expr::col("deliverable_id")
						.is_in(deliverable_ids.iter().map(|id| Expr::value(id.as_uuid()))),
				)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut *tx)
		.await?;
		for row in rows {
			let root: Uuid = row.try_get("root_task_id")?;
			let deliv: Option<Uuid> = row.try_get("deliverable_id")?;
			if let Some(deliv) = deliv {
				roots_by_deliverable
					.entry(root)
					.or_default()
					.insert(DeliverableId::from_uuid(deliv));
			}
		}
	}

	let mut roots_for_drives: BTreeSet<Uuid> = BTreeSet::new();
	if !drive_versions.is_empty() {
		let drive_ids: Vec<Uuid> = drive_versions.iter().map(|dv| dv.drive_id).collect();
		let rows = native::query(
			&Query::select()
				.columns([Alias::new("root_task_id"), Alias::new("payload")])
				.from(Alias::new("workspace_deliverable_lineage_events"))
				.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
				.and_where(Expr::col("event_kind").eq(Expr::value(KIND_BINDING)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_all(&mut *tx)
		.await?;
		for row in rows {
			let root: Uuid = row.try_get("root_task_id")?;
			let payload: Value = row.try_get("payload")?;
			if payload["stage"] == "drive_version"
				&& payload["drive_id"]
					.as_str()
					.and_then(|s| Uuid::parse_str(s).ok())
					.is_some_and(|id| drive_ids.contains(&id))
			{
				roots_for_drives.insert(root);
			}
		}
	}

	let all_roots: BTreeSet<Uuid> = roots_by_deliverable
		.keys()
		.copied()
		.chain(roots_for_drives.iter().copied())
		.collect();
	let mut created = Vec::new();
	for root_task_id in all_roots {
		let mut graph = load_graph_in(tx, tenant, root_task_id).await?;
		let mut root_records = Vec::new();
		if roots_for_drives.contains(&root_task_id) {
			for selected in drive_versions {
				for path in &selected.paths {
					let records = graph.apply_correction_request(
						source_event_id,
						correction_task_id,
						selected.drive_id,
						selected.version,
						path,
						reason.clone(),
						recorded_at,
					)?;
					root_records.extend(records);
				}
			}
		}
		if let Some(ids) = roots_by_deliverable.get(&root_task_id) {
			for &deliverable_id in ids {
				let record = graph.apply_correction_deliverable(
					source_event_id,
					correction_task_id,
					deliverable_id,
					reason.clone(),
					recorded_at,
				)?;
				root_records.push(record);
			}
		}
		let mut seen_taints = BTreeSet::new();
		for record in root_records {
			if !seen_taints.insert(record.taint_id) {
				continue;
			}
			let payload = serde_json::to_value(&record)?;
			append_event_in(
				tx,
				tenant,
				root_task_id,
				KIND_TAINT,
				record.source_event_id,
				Some(record.deliverable_id),
				payload,
			)
			.await?;
			created.push((root_task_id, record));
		}
	}
	Ok(created)
}

pub async fn record_waivers_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	waivers: &[TaintWaiver],
) -> Result<()> {
	if waivers.is_empty() {
		return Ok(());
	}
	let mut graph = load_graph_in(tx, tenant, root_task_id).await?;
	graph.record_batch_waivers(waivers.to_vec())?;
	for waiver in waivers {
		let source_event_id = deterministic_event_id(KIND_WAIVER, waiver)?;
		let payload = serde_json::to_value(waiver)?;
		append_event_in(
			tx,
			tenant,
			root_task_id,
			KIND_WAIVER,
			source_event_id,
			Some(waiver.pinned_input),
			payload,
		)
		.await?;
	}
	Ok(())
}

pub async fn verify_unblocked_dispatch_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	task_id: &str,
	pinned_inputs: &BTreeSet<DeliverableId>,
) -> Result<TaintEvaluation> {
	if pinned_inputs.is_empty() {
		return Ok(TaintEvaluation::Clear);
	}
	let graph = load_graph_in(tx, tenant, root_task_id).await?;
	Ok(graph.evaluate_taint(
		&TaintTarget::Task {
			task_id: task_id.to_owned(),
		},
		WaiverOperation::Dispatch,
		pinned_inputs,
	))
}

/// Whether `task` took in a Deliverable that is tainted now and that nobody
/// waived for it. A consumption names the Task itself, its Queue Item, or the
/// Task Plan entry whose Subnode it works in.
pub(crate) async fn task_has_unresolved_taint_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: &aidash_domain::Task,
) -> Result<bool> {
	let Some(root) = owning_root_task_id_of_thread_in(&mut *tx, tenant, task.thread_id).await?
	else {
		return Ok(false);
	};
	let graph = load_graph_in(&mut *tx, tenant, root).await?;
	if graph.taints().is_empty() {
		return Ok(false);
	}
	let affected = graph.affected_consumers();
	if affected.contains(&task.id.to_string()) {
		return Ok(true);
	}
	use crate::authorization::execution::conductor::{plan, work_queues};
	let row = native::query(
		&Query::select()
			.column(Alias::new("work_queue_item_task_id"))
			.expr_as(
				reinhardt::query::SimpleExpr::SubQuery(
					None,
					Box::new(
						Query::select()
							.column(Alias::new("thread_id"))
							.from(Alias::new("tasks"))
							.and_where(Expr::col("id").eq(Expr::value(root)))
							.to_owned(),
					),
				),
				Alias::new("card"),
			)
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(task.id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *tx)
	.await?;
	if let Some(item_task) = row.try_get::<Option<Uuid>>("work_queue_item_task_id")?
		&& let Some((queue, item)) = work_queues::item_of_task_in(&mut *tx, item_task).await?
		&& affected.contains(&work_queue_consumer_key(&queue, &item))
	{
		return Ok(true);
	}
	let (plan, subnodes) = plan::stored_plan_and_subnodes(tx, row.try_get::<Uuid>("card")?).await?;
	Ok(plan
		.taint_affected_tasks(&graph)
		.iter()
		.any(|entry| subnodes.get(entry) == Some(&task.thread_id)))
}

pub async fn verify_deliverable_reuse_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	consumer_task_id: &str,
	pinned_inputs: &BTreeSet<DeliverableId>,
) -> Result<TaintEvaluation> {
	if pinned_inputs.is_empty() {
		return Ok(TaintEvaluation::Clear);
	}
	let graph = load_graph_in(tx, tenant, root_task_id).await?;
	Ok(graph.evaluate_taint(
		&TaintTarget::DeliverableReuse {
			consumer_task_id: consumer_task_id.to_owned(),
		},
		WaiverOperation::ReuseDeliverable,
		pinned_inputs,
	))
}

pub(crate) async fn verify_clean_parent_completion_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	parent_task_id: &str,
	pinned_inputs: &BTreeSet<DeliverableId>,
) -> Result<TaintEvaluation> {
	let graph = load_graph_in(tx, tenant, root_task_id).await?;
	let frontier = graph.parent_completion_frontier(pinned_inputs);
	if frontier.is_empty() {
		return Ok(TaintEvaluation::Clear);
	}
	Ok(graph.evaluate_taint(
		&TaintTarget::ParentCompletion {
			parent_task_id: parent_task_id.to_owned(),
		},
		WaiverOperation::CompleteParent,
		&frontier,
	))
}

/// Record Work Queue cross-queue Pass / Back Pass consumption lineage from any
/// produced deliverables linked to `source_task` or `(from_queue, from_item_id)`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_work_queue_pass_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	queue_name: &str,
	item_id: &str,
	source_task: Uuid,
	from_queue: Option<&str>,
	from_item_id: Option<&str>,
	is_back: bool,
) -> Result<()> {
	let source_task_key = source_task.to_string();
	let from_consumer_key = match (from_queue, from_item_id) {
		(Some(q), Some(id)) => Some(work_queue_consumer_key(q, id)),
		_ => None,
	};
	let rows = native::query(
		&Query::select()
			.columns([Alias::new("deliverable_id"), Alias::new("payload")])
			.from(Alias::new("workspace_deliverable_lineage_events"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("root_task_id").eq(Expr::value(root_task_id)))
			.and_where(Expr::col("event_kind").eq(Expr::value(KIND_PRODUCED)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *tx)
	.await?;
	let mut deliverables = BTreeSet::new();
	for row in rows {
		let deliv: Option<Uuid> = row.try_get("deliverable_id")?;
		let payload: Value = row.try_get("payload")?;
		let producer = payload["producer_task"].as_str();
		if let (Some(deliv), Some(producer)) = (deliv, producer)
			&& (producer == source_task_key || from_consumer_key.as_deref() == Some(producer))
		{
			deliverables.insert(DeliverableId::from_uuid(deliv));
		}
	}
	if deliverables.is_empty() {
		return Ok(());
	}
	let source = if is_back {
		ConsumptionSource::WorkQueueBackPass
	} else {
		ConsumptionSource::WorkQueueCrossPass
	};
	let consumer_task = work_queue_consumer_key(queue_name, item_id);
	let attempt_id = AttemptId::from_uuid(deterministic_event_id(
		"wq_pass_attempt",
		&(root_task_id, &consumer_task, source, &deliverables),
	)?);
	record_consumed_input_in(
		tx,
		tenant,
		root_task_id,
		&ConsumedInput {
			consumer_attempt: attempt_id,
			consumer_task,
			source,
			deliverables,
		},
	)
	.await
}

/// Evaluate unstarted candidate items of `queue_name` against confirmed taints.
/// Returns a map of blocked `item_id -> unresolved TaintRecords`.
pub(crate) async fn tainted_work_queue_items_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	queue_name: &str,
	candidate_item_ids: &[String],
) -> Result<BTreeMap<String, Vec<TaintRecord>>> {
	if candidate_item_ids.is_empty() {
		return Ok(BTreeMap::new());
	}
	let graph = load_graph_in(tx, tenant, root_task_id).await?;
	if graph.taints().is_empty() {
		return Ok(BTreeMap::new());
	}
	let mut blocked = BTreeMap::new();
	for item_id in candidate_item_ids {
		let key = work_queue_consumer_key(queue_name, item_id);
		let pinned: BTreeSet<DeliverableId> = graph
			.consumptions()
			.iter()
			.filter(|c| c.consumer_task == key)
			.flat_map(|c| c.deliverables.iter().copied())
			.collect();
		if pinned.is_empty() {
			continue;
		}
		if let TaintEvaluation::Blocked { unresolved_taints } = graph.evaluate_taint(
			&TaintTarget::Task { task_id: key },
			WaiverOperation::Dispatch,
			&pinned,
		) {
			blocked.insert(item_id.clone(), unresolved_taints);
		}
	}
	Ok(blocked)
}

/// Return the subset of `root_task_ids` that carry at least one confirmed taint
/// event (used by Kanban Cards including already-closed Roots, ADR 0173).
pub(crate) async fn roots_with_confirmed_taints_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_ids: &[Uuid],
) -> Result<BTreeSet<Uuid>> {
	if root_task_ids.is_empty() {
		return Ok(BTreeSet::new());
	}
	let rows: Vec<Uuid> = native::query_scalar(
		&Query::select()
			.distinct()
			.column(Alias::new("root_task_id"))
			.from(Alias::new("workspace_deliverable_lineage_events"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("event_kind").eq(Expr::value(KIND_TAINT)))
			.and_where(
				Expr::col("root_task_id").is_in(root_task_ids.iter().copied().map(Expr::value)),
			)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(tx)
	.await?;
	Ok(rows.into_iter().collect())
}

pub(crate) fn format_reason_or_default(raw: &str, fallback: &str) -> NonEmptyReason {
	non_empty_reason(raw, fallback)
}

pub struct LineageRepository {
	pub store: Store,
}

#[async_trait]
impl LineageRepositoryPort for LineageRepository {
	async fn load_graph(
		&self,
		scope: &TenancyScope,
		root_task_id: Uuid,
	) -> aidash_application::Result<LineageGraph> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin(scope).await.map_err(Error::from)?;
		let graph = load_graph_in(tx.as_mut(), tenant.as_str(), root_task_id).await?;
		tx.commit().await.map_err(Error::from)?;
		Ok(graph)
	}

	async fn record_produced(
		&self,
		scope: &TenancyScope,
		root_task_id: Uuid,
		deliverable: &ProducedDeliverable,
	) -> aidash_application::Result<()> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin(scope).await.map_err(Error::from)?;
		record_produced_in(tx.as_mut(), tenant.as_str(), root_task_id, deliverable).await?;
		tx.commit().await.map_err(Error::from)?;
		Ok(())
	}

	async fn record_binding(
		&self,
		scope: &TenancyScope,
		root_task_id: Uuid,
		binding: &DeliverableBinding,
	) -> aidash_application::Result<()> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin(scope).await.map_err(Error::from)?;
		record_binding_in(tx.as_mut(), tenant.as_str(), root_task_id, binding).await?;
		tx.commit().await.map_err(Error::from)?;
		Ok(())
	}

	async fn record_confirmed_result(
		&self,
		scope: &TenancyScope,
		root_task_id: Uuid,
		result: &ConfirmedResult,
	) -> aidash_application::Result<()> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin(scope).await.map_err(Error::from)?;
		record_confirmed_result_in(tx.as_mut(), tenant.as_str(), root_task_id, result).await?;
		tx.commit().await.map_err(Error::from)?;
		Ok(())
	}

	async fn record_consumed_input(
		&self,
		scope: &TenancyScope,
		root_task_id: Uuid,
		input: &ConsumedInput,
	) -> aidash_application::Result<()> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin(scope).await.map_err(Error::from)?;
		record_consumed_input_in(tx.as_mut(), tenant.as_str(), root_task_id, input).await?;
		tx.commit().await.map_err(Error::from)?;
		Ok(())
	}

	async fn record_derivation(
		&self,
		scope: &TenancyScope,
		root_task_id: Uuid,
		derived: DeliverableId,
		inputs: &BTreeSet<DeliverableId>,
	) -> aidash_application::Result<()> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin(scope).await.map_err(Error::from)?;
		record_derivation_in(tx.as_mut(), tenant.as_str(), root_task_id, derived, inputs).await?;
		tx.commit().await.map_err(Error::from)?;
		Ok(())
	}

	async fn record_dispute(
		&self,
		scope: &TenancyScope,
		root_task_id: Uuid,
		dispute: &TaintDispute,
	) -> aidash_application::Result<()> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin(scope).await.map_err(Error::from)?;
		record_dispute_in(tx.as_mut(), tenant.as_str(), root_task_id, dispute).await?;
		tx.commit().await.map_err(Error::from)?;
		Ok(())
	}

	async fn confirm_dispute(
		&self,
		scope: &TenancyScope,
		root_task_id: Uuid,
		source_event_id: Uuid,
		dispute_id: Uuid,
		confirmed_by: &str,
		reason: &NonEmptyReason,
		recorded_at: DateTime<Utc>,
	) -> aidash_application::Result<TaintRecord> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin(scope).await.map_err(Error::from)?;
		let record = confirm_dispute_in(
			tx.as_mut(),
			tenant.as_str(),
			root_task_id,
			source_event_id,
			dispute_id,
			confirmed_by,
			reason,
			recorded_at,
		)
		.await?;
		tx.commit().await.map_err(Error::from)?;
		Ok(record)
	}

	async fn apply_replace(
		&self,
		scope: &TenancyScope,
		root_task_id: Uuid,
		replaced_task_id: &str,
		invalidate_deliverables: &[DeliverableId],
		source_event_id: Uuid,
		reason: &NonEmptyReason,
		recorded_at: DateTime<Utc>,
	) -> aidash_application::Result<Vec<TaintRecord>> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin(scope).await.map_err(Error::from)?;
		let records = apply_replace_in(
			tx.as_mut(),
			tenant.as_str(),
			root_task_id,
			replaced_task_id,
			invalidate_deliverables,
			source_event_id,
			reason,
			recorded_at,
		)
		.await?;
		tx.commit().await.map_err(Error::from)?;
		Ok(records)
	}

	async fn apply_correction_request(
		&self,
		scope: &TenancyScope,
		source_event_id: Uuid,
		correction_task_id: Uuid,
		drive_versions: &[DriveVersionRef],
		deliverable_ids: &[DeliverableId],
		reason: &NonEmptyReason,
		recorded_at: DateTime<Utc>,
	) -> aidash_application::Result<Vec<(Uuid, TaintRecord)>> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin(scope).await.map_err(Error::from)?;
		let records = apply_correction_request_in(
			tx.as_mut(),
			tenant.as_str(),
			source_event_id,
			correction_task_id,
			drive_versions,
			deliverable_ids,
			reason,
			recorded_at,
		)
		.await?;
		tx.commit().await.map_err(Error::from)?;
		Ok(records)
	}

	async fn record_waivers(
		&self,
		scope: &TenancyScope,
		root_task_id: Uuid,
		waivers: &[TaintWaiver],
	) -> aidash_application::Result<()> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin(scope).await.map_err(Error::from)?;
		record_waivers_in(tx.as_mut(), tenant.as_str(), root_task_id, waivers).await?;
		tx.commit().await.map_err(Error::from)?;
		Ok(())
	}

	async fn verify_unblocked_dispatch(
		&self,
		scope: &TenancyScope,
		root_task_id: Uuid,
		task_id: &str,
		pinned_inputs: &BTreeSet<DeliverableId>,
	) -> aidash_application::Result<TaintEvaluation> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin(scope).await.map_err(Error::from)?;
		let eval = verify_unblocked_dispatch_in(
			tx.as_mut(),
			tenant.as_str(),
			root_task_id,
			task_id,
			pinned_inputs,
		)
		.await?;
		tx.commit().await.map_err(Error::from)?;
		Ok(eval)
	}

	async fn verify_deliverable_reuse(
		&self,
		scope: &TenancyScope,
		root_task_id: Uuid,
		consumer_task_id: &str,
		pinned_inputs: &BTreeSet<DeliverableId>,
	) -> aidash_application::Result<TaintEvaluation> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin(scope).await.map_err(Error::from)?;
		let eval = verify_deliverable_reuse_in(
			tx.as_mut(),
			tenant.as_str(),
			root_task_id,
			consumer_task_id,
			pinned_inputs,
		)
		.await?;
		tx.commit().await.map_err(Error::from)?;
		Ok(eval)
	}

	async fn verify_clean_parent_completion(
		&self,
		scope: &TenancyScope,
		root_task_id: Uuid,
		parent_task_id: &str,
		pinned_inputs: &BTreeSet<DeliverableId>,
	) -> aidash_application::Result<TaintEvaluation> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin(scope).await.map_err(Error::from)?;
		let eval = verify_clean_parent_completion_in(
			tx.as_mut(),
			tenant.as_str(),
			root_task_id,
			parent_task_id,
			pinned_inputs,
		)
		.await?;
		tx.commit().await.map_err(Error::from)?;
		Ok(eval)
	}

	async fn roots_with_confirmed_taints(
		&self,
		scope: &TenancyScope,
		root_task_ids: &[Uuid],
	) -> aidash_application::Result<BTreeSet<Uuid>> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin(scope).await.map_err(Error::from)?;
		let tainted =
			roots_with_confirmed_taints_in(tx.as_mut(), tenant.as_str(), root_task_ids).await?;
		tx.commit().await.map_err(Error::from)?;
		Ok(tainted)
	}
}

#[cfg(test)]
mod tests;
