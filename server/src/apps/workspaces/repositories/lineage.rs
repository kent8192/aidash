//! Append-only transactional persistence and replay for Deliverable lineage,
//! Taint Disputes, confirmed Deliverable Taints, and scoped Taint Waivers
//! (ADR 0253 Sections 3 & 5.5, #1510).

pub(crate) mod outputs;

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
		TaintTrigger, TaintWaiver, WaiverOperation, WorkInputs,
	},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, OnConflict, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

const LINEAGE_NAMESPACE: Uuid = Uuid::from_u128(0x2075_0003_0000_7000_8000_0000_0000_0003);

const KIND_PRODUCED: &str = "produced";
const KIND_BINDING: &str = "binding";
const KIND_HANDED_OVER: &str = "handed_over";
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

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HandoverPayload {
	/// What handed it over: a Message, an attempt or the result of an item.
	carrier: Uuid,
	deliverable_id: DeliverableId,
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

/// Names a Work Queue item as a consumer. Two teams of one Root can both have a
/// queue and an item of the same name, so their Thread is part of the key.
pub(crate) fn work_queue_consumer_key(thread: Uuid, queue_name: &str, item_id: &str) -> String {
	format!("thread:{thread}:queue:{queue_name}:item:{item_id}")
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

/// The Root Task whose log holds the lineage of each of `threads`: a Thread's
/// first Root, however many it has had since.
pub(crate) async fn lineage_roots_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	threads: &[Uuid],
) -> Result<BTreeMap<Uuid, Uuid>> {
	if threads.is_empty() {
		return Ok(BTreeMap::new());
	}
	let rows = native::query(
		&Query::select()
			.distinct_on([Alias::new("thread_id")])
			.columns(["thread_id", "id"].map(Alias::new))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("thread_id").is_in(threads.iter().copied().map(Expr::value)))
			.and_where(Expr::col("parent_id").is_null())
			.order_by(Alias::new("thread_id"), Order::Asc)
			.order_by(Alias::new("created_at"), Order::Asc)
			.order_by(Alias::new("id"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(tx)
	.await?;
	let mut roots = BTreeMap::new();
	for row in rows {
		roots.insert(row.try_get("thread_id")?, row.try_get("id")?);
	}
	Ok(roots)
}

/// How many Deliverables each worker made under each of `roots`, without
/// replaying their logs.
pub(crate) async fn produced_counts_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	roots: &[Uuid],
) -> Result<BTreeMap<Uuid, BTreeMap<String, u64>>> {
	if roots.is_empty() {
		return Ok(BTreeMap::new());
	}
	let rows = native::query(
		&Query::select()
			.column(Alias::new("root_task_id"))
			.expr_as(
				Expr::cust("payload->>'producer_task'"),
				Alias::new("producer"),
			)
			.expr_as(
				reinhardt::query::Func::count(Expr::col("id").into()),
				Alias::new("made"),
			)
			.from(Alias::new("workspace_deliverable_lineage_events"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("event_kind").eq(Expr::value(KIND_PRODUCED)))
			.and_where(Expr::col("root_task_id").is_in(roots.iter().copied().map(Expr::value)))
			.group_by_columns(["root_task_id", "producer"].map(Alias::new))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(tx)
	.await?;
	let mut counts = BTreeMap::<Uuid, BTreeMap<String, u64>>::new();
	for row in rows {
		let made: i64 = row.try_get("made")?;
		counts
			.entry(row.try_get("root_task_id")?)
			.or_default()
			.insert(
				row.try_get("producer")?,
				u64::try_from(made).unwrap_or_default(),
			);
	}
	Ok(counts)
}

/// Follow `card_thread_id` links up to the owning Root Card Thread, then return
/// its Root Task ID. Works for both Root Card Threads and Subnode Threads.
pub(crate) async fn owning_root_task_id_of_thread_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	thread_id: Uuid,
) -> Result<Option<Uuid>> {
	let Some(card) = thread_and_parents_in(&mut *tx, tenant, thread_id)
		.await?
		.pop()
	else {
		return Ok(None);
	};
	root_task_id_of_thread_in(tx, tenant, card).await
}

/// `thread_id` and the Threads it is nested in, its Card last. Empty when the
/// Tenant has no such Thread. A team's journal is on the parent of the Thread
/// its members work in.
async fn thread_and_parents_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	mut thread_id: Uuid,
) -> Result<Vec<Uuid>> {
	let mut threads = Vec::new();
	while !threads.contains(&thread_id) {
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
		let Some(parent) = parent else {
			return Ok(Vec::new());
		};
		threads.push(thread_id);
		match parent {
			Some(parent) => thread_id = parent,
			None => break,
		}
	}
	Ok(threads)
}

/// One row of the append-only lineage log. `source` and `deliverable` name the
/// event, so writing it again adds nothing.
pub(crate) struct LineageEvent {
	kind: &'static str,
	source: Uuid,
	deliverable: Option<DeliverableId>,
	payload: Value,
}

impl LineageEvent {
	fn new(
		kind: &'static str,
		source: Uuid,
		deliverable: Option<DeliverableId>,
		payload: &impl Serialize,
	) -> Result<Self> {
		Ok(Self {
			kind,
			source,
			deliverable,
			payload: serde_json::to_value(payload)?,
		})
	}

	/// An event without an identity of its own is named by its content.
	fn of_content(
		kind: &'static str,
		deliverable: Option<DeliverableId>,
		payload: &impl Serialize,
	) -> Result<Self> {
		Self::new(
			kind,
			deterministic_event_id(kind, payload)?,
			deliverable,
			payload,
		)
	}
}

/// Append one event. Returns `true` when newly inserted and `false` on
/// idempotent redelivery.
pub(crate) async fn append_event_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	event: LineageEvent,
) -> Result<bool> {
	Ok(insert_events_in(tx, tenant, root_task_id, vec![event]).await? == 1)
}

/// Append `events` in order.
pub(crate) async fn append_events_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	events: Vec<LineageEvent>,
) -> Result<()> {
	let mut events = events.into_iter().peekable();
	while events.peek().is_some() {
		// Seven parameters a row stay far below the protocol's limit.
		let batch = events.by_ref().take(1_000).collect();
		insert_events_in(&mut *tx, tenant, root_task_id, batch).await?;
	}
	Ok(())
}

/// Returns how many rows are new. An event whose identity is already stored with
/// other content is refused: it would rewrite what a consumer relied on.
async fn insert_events_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	events: Vec<LineageEvent>,
) -> Result<u64> {
	let mut insert = Query::insert();
	insert
		.into_table(Alias::new("workspace_deliverable_lineage_events"))
		.columns(
			[
				"id",
				"tenant",
				"root_task_id",
				"event_kind",
				"source_event_id",
				"deliverable_id",
				"payload",
			]
			.map(Alias::new),
		)
		.on_conflict(
			OnConflict::columns(
				[
					"tenant",
					"root_task_id",
					"event_kind",
					"source_event_id",
					"deliverable_id",
				]
				.map(Alias::new),
			)
			.do_nothing()
			.to_owned(),
		);
	for event in &events {
		insert.values_panic([
			Expr::value(Uuid::now_v7()),
			Expr::value(tenant),
			Expr::value(root_task_id),
			Expr::value(event.kind),
			Expr::value(event.source),
			Expr::value(event.deliverable.map(DeliverableId::as_uuid)),
			Expr::value(event.payload.clone()),
		]);
	}
	let inserted = native::query(&insert.to_string(PostgresQueryBuilder))
		.execute(&mut *tx)
		.await?
		.rows_affected();
	if inserted == events.len() as u64 {
		return Ok(inserted);
	}
	let stored: BTreeMap<(String, Uuid, Option<Uuid>), Value> = native::query(
		&Query::select()
			.columns(["event_kind", "source_event_id", "deliverable_id", "payload"].map(Alias::new))
			.from(Alias::new("workspace_deliverable_lineage_events"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("root_task_id").eq(Expr::value(root_task_id)))
			.and_where(
				Expr::col("source_event_id")
					.is_in(events.iter().map(|event| Expr::value(event.source))),
			)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(tx)
	.await?
	.into_iter()
	.map(|row| {
		Ok((
			(
				row.try_get("event_kind")?,
				row.try_get("source_event_id")?,
				row.try_get("deliverable_id")?,
			),
			row.try_get("payload")?,
		))
	})
	.collect::<Result<_>>()?;
	for event in &events {
		let key = (
			event.kind.to_owned(),
			event.source,
			event.deliverable.map(DeliverableId::as_uuid),
		);
		if stored.get(&key) != Some(&event.payload) {
			return Err(Error::Conflict(format!(
				"A recorded {} event has other content",
				event.kind
			)));
		}
	}
	Ok(inserted)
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
			KIND_HANDED_OVER => {
				let handover: HandoverPayload = serde_json::from_value(payload)?;
				graph.record_handover(handover.carrier, handover.deliverable_id)?;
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
	let id = deliverable.id();
	let event = LineageEvent::new(KIND_PRODUCED, id.as_uuid(), Some(id), deliverable)?;
	append_event_in(tx, tenant, root_task_id, event).await?;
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
	let event = LineageEvent::of_content(KIND_BINDING, Some(binding.deliverable_id()), binding)?;
	append_event_in(tx, tenant, root_task_id, event).await?;
	Ok(())
}

/// The Message names the confirmation, so a second one with other Deliverables
/// is refused.
pub async fn record_confirmed_result_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	result: &ConfirmedResult,
) -> Result<()> {
	let mut graph = load_graph_in(tx, tenant, root_task_id).await?;
	graph.record_confirmed_result(result.clone())?;
	let event = LineageEvent::new(KIND_CONFIRMED_RESULT, result.message_id, None, result)?;
	append_event_in(tx, tenant, root_task_id, event).await?;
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
	let event = LineageEvent::of_content(KIND_CONSUMED_INPUT, None, input)?;
	append_event_in(tx, tenant, root_task_id, event).await?;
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
	let event = LineageEvent::of_content(KIND_DERIVATION, Some(derived), &derivation)?;
	append_event_in(tx, tenant, root_task_id, event).await?;
	Ok(())
}

/// Returns `false` when the same report is already recorded.
pub async fn record_dispute_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	dispute: &TaintDispute,
) -> Result<bool> {
	let mut graph = load_graph_in(tx, tenant, root_task_id).await?;
	let known = graph.disputes().contains_key(&dispute.dispute_id);
	graph.record_dispute(dispute.clone())?;
	if known {
		return Ok(false);
	}
	let event = LineageEvent::new(
		KIND_DISPUTE,
		dispute.dispute_id,
		Some(dispute.deliverable_id),
		dispute,
	)?;
	append_event_in(tx, tenant, root_task_id, event).await
}

async fn append_taint_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	record: &TaintRecord,
) -> Result<()> {
	let event = LineageEvent::new(
		KIND_TAINT,
		record.source_event_id,
		Some(record.deliverable_id),
		record,
	)?;
	append_event_in(tx, tenant, root_task_id, event).await?;
	Ok(())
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
	append_taint_in(&mut *tx, tenant, root_task_id, &record).await?;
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
		append_taint_in(&mut *tx, tenant, root_task_id, record).await?;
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
	append_taint_in(&mut *tx, tenant, root_task_id, &record).await?;
	Ok(record)
}

/// Resolve immutable settled Deliverable references directly from
/// `workspace_deliverable_lineage_events` without volatile scratch reads (#1344).
pub async fn resolve_settled_deliverable_refs_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	deliverable_ids: &[DeliverableId],
	consumer: Option<&str>,
) -> Result<Vec<SettledDeliverableRef>> {
	if deliverable_ids.is_empty() {
		return Ok(Vec::new());
	}
	let graph = load_graph_in(tx, tenant, root_task_id).await?;
	Ok(graph.resolve_settled_deliverable_references(deliverable_ids, consumer))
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
			append_taint_in(&mut *tx, tenant, root_task_id, &record).await?;
			created.push((root_task_id, record));
		}
	}
	Ok(created)
}

/// Record waivers for taints that are live now. Naming a waiver that already
/// stands adds nothing.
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
	let standing = graph.waivers().len();
	graph.record_batch_waivers(waivers.to_vec())?;
	let events = graph.waivers()[standing..]
		.iter()
		.map(|waiver| LineageEvent::of_content(KIND_WAIVER, Some(waiver.pinned_input), waiver))
		.collect::<Result<Vec<_>>>()?;
	append_events_in(tx, tenant, root_task_id, events).await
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

/// The names under which `task` is a consumer: the Task itself, then the Work
/// Queue item it works for, then the Task Plan entry whose team it works in. An
/// item is named by the Thread its team's journal is on, not by the nested one
/// its Item Task is in.
pub(crate) async fn consumer_keys_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root: Uuid,
	task: &aidash_domain::Task,
) -> Result<Vec<String>> {
	use crate::authorization::execution::conductor::work_queues;
	let mut keys = vec![task.id.to_string()];
	let row = native::query(
		&Query::select()
			.column(Alias::new("work_queue_item_task_id"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").eq(Expr::value(task.id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *tx)
	.await?;
	let mut threads = thread_and_parents_in(&mut *tx, tenant, task.thread_id).await?;
	if let Some(item_task) = row.try_get::<Option<Uuid>>("work_queue_item_task_id")?
		&& let Some(found) = work_queues::item_of_task_in(&mut *tx, item_task).await?
	{
		keys.push(work_queue_consumer_key(
			found.team,
			&found.queue,
			&found.item,
		));
		threads.push(found.team);
	}
	keys.extend(plan_entries_in(tx, tenant, root, &threads).await?);
	Ok(keys)
}

/// The Task Plan entries whose teams have their journal on one of `threads`.
async fn plan_entries_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root: Uuid,
	threads: &[Uuid],
) -> Result<Vec<String>> {
	use crate::authorization::execution::conductor::plan;
	let Some(card) = thread_of_task_in(&mut *tx, tenant, root).await? else {
		return Ok(Vec::new());
	};
	let (_, subnodes) = plan::stored_plan_and_subnodes(tx, card).await?;
	Ok(subnodes
		.into_iter()
		.filter(|(_, thread)| threads.contains(thread))
		.map(|(entry, _)| entry)
		.collect())
}

pub(crate) async fn thread_of_task_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	task: Uuid,
) -> Result<Option<Uuid>> {
	native::query_scalar(
		&Query::select()
			.column(Alias::new("thread_id"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await
}

/// Whether `task` would reuse an input that is tainted now and that nobody
/// waived for its reuse. Only the inputs of its latest attempt count.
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
	let inputs = graph.work_inputs(&consumer_keys_in(tx, tenant, root, task).await?);
	Ok(!graph
		.unresolved_taints(&inputs, WaiverOperation::ReuseDeliverable)
		.is_empty())
}

/// What each of `items` rests on: what was passed to it, and what the Task Plan
/// entry of its team took in, as its outputs do. The dispatcher, `taint_waive`
/// and the Pilot Gate all decide about these inputs.
pub(crate) async fn work_queue_inputs_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	graph: &LineageGraph,
	thread: Uuid,
	queue_name: &str,
	items: &[String],
) -> Result<BTreeMap<String, WorkInputs>> {
	let entries = plan_entries_in(tx, tenant, root_task_id, &[thread]).await?;
	Ok(items
		.iter()
		.map(|item| {
			let mut consumers = vec![work_queue_consumer_key(thread, queue_name, item)];
			consumers.extend(entries.iter().cloned());
			(item.clone(), graph.work_inputs(&consumers))
		})
		.collect())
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

/// Whether the parent may complete on `current`: its answer and the work that is
/// still part of it. What those were derived from counts too; replaced work and
/// earlier attempts do not.
pub(crate) async fn verify_clean_parent_completion_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	parent_task_id: &str,
	current: &BTreeSet<DeliverableId>,
) -> Result<TaintEvaluation> {
	if current.is_empty() {
		return Ok(TaintEvaluation::Clear);
	}
	let graph = load_graph_in(tx, tenant, root_task_id).await?;
	Ok(graph.evaluate_taint(
		&TaintTarget::ParentCompletion {
			parent_task_id: parent_task_id.to_owned(),
		},
		WaiverOperation::CompleteParent,
		current,
	))
}

/// A Pass that hands work to a Work Queue item.
pub(crate) struct QueuePass<'a> {
	/// The Thread of the team that owns the receiving queue.
	pub thread: Uuid,
	pub queue: &'a str,
	pub item: &'a str,
	/// The Task whose current attempt hands its output over.
	pub source_task: Uuid,
	/// Thread Attachments the Pass names.
	pub attachments: &'a [Uuid],
	/// Messages that travel with the Pass.
	pub messages: &'a [Uuid],
	pub is_back: bool,
}

/// Pin what a Pass handed to an item: what the Messages and files it names hand
/// over, or the output so far of the attempt that passed it when it names none.
/// Each Pass starts a new set of pins, so a corrected reply replaces the input it
/// corrects while the earlier pins stay in the history.
pub(crate) async fn record_work_queue_pass_in(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	root_task_id: Uuid,
	pass: &QueuePass<'_>,
) -> Result<()> {
	let graph = load_graph_in(&mut *tx, tenant, root_task_id).await?;
	let deliverables = if pass.messages.is_empty() && pass.attachments.is_empty() {
		outputs::handed_over_in(&mut *tx, &graph, pass.source_task).await?
	} else {
		let mut named =
			outputs::carried_in(&mut *tx, tenant, &graph, pass.source_task, pass.attachments)
				.await?;
		for message in pass.messages {
			named.extend(graph.handed_over(*message));
		}
		named
	};
	if deliverables.is_empty() {
		return Ok(());
	}
	let source = if pass.is_back {
		ConsumptionSource::WorkQueueBackPass
	} else {
		ConsumptionSource::WorkQueueCrossPass
	};
	let consumer_task = work_queue_consumer_key(pass.thread, pass.queue, pass.item);
	record_consumed_input_in(
		tx,
		tenant,
		root_task_id,
		&ConsumedInput {
			consumer_attempt: AttemptId::for_item_inputs(&consumer_task, &deliverables),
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
	thread: Uuid,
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
	let inputs = work_queue_inputs_in(
		tx,
		tenant,
		root_task_id,
		&graph,
		thread,
		queue_name,
		candidate_item_ids,
	)
	.await?;
	Ok(inputs
		.into_iter()
		.map(|(item, inputs)| {
			let taints = graph.unresolved_taints(&inputs, WaiverOperation::Dispatch);
			(item, taints)
		})
		.filter(|(_, taints)| !taints.is_empty())
		.collect())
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
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		root_task_id: Uuid,
	) -> aidash_application::Result<LineageGraph> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin_with(outside, scope).await?;
		let graph = load_graph_in(tx.as_mut(), tenant.as_str(), root_task_id).await?;
		tx.commit().await?;
		Ok(graph)
	}

	async fn record_produced(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		root_task_id: Uuid,
		deliverable: &ProducedDeliverable,
	) -> aidash_application::Result<()> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin_with(outside, scope).await?;
		record_produced_in(tx.as_mut(), tenant.as_str(), root_task_id, deliverable).await?;
		tx.commit().await?;
		Ok(())
	}

	async fn record_binding(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		root_task_id: Uuid,
		binding: &DeliverableBinding,
	) -> aidash_application::Result<()> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin_with(outside, scope).await?;
		record_binding_in(tx.as_mut(), tenant.as_str(), root_task_id, binding).await?;
		tx.commit().await?;
		Ok(())
	}

	async fn record_confirmed_result(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		root_task_id: Uuid,
		result: &ConfirmedResult,
	) -> aidash_application::Result<()> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin_with(outside, scope).await?;
		record_confirmed_result_in(tx.as_mut(), tenant.as_str(), root_task_id, result).await?;
		tx.commit().await?;
		Ok(())
	}

	async fn record_consumed_input(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		root_task_id: Uuid,
		input: &ConsumedInput,
	) -> aidash_application::Result<()> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin_with(outside, scope).await?;
		record_consumed_input_in(tx.as_mut(), tenant.as_str(), root_task_id, input).await?;
		tx.commit().await?;
		Ok(())
	}

	async fn record_derivation(
		&self,
		outside: &mut aidash_application::OutsideTx,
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
		let mut tx = self.store.pool.begin_with(outside, scope).await?;
		record_derivation_in(tx.as_mut(), tenant.as_str(), root_task_id, derived, inputs).await?;
		tx.commit().await?;
		Ok(())
	}

	async fn record_dispute(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		root_task_id: Uuid,
		dispute: &TaintDispute,
	) -> aidash_application::Result<()> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin_with(outside, scope).await?;
		record_dispute_in(tx.as_mut(), tenant.as_str(), root_task_id, dispute).await?;
		tx.commit().await?;
		Ok(())
	}

	async fn confirm_dispute(
		&self,
		outside: &mut aidash_application::OutsideTx,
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
		let mut tx = self.store.pool.begin_with(outside, scope).await?;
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
		tx.commit().await?;
		Ok(record)
	}

	async fn apply_replace(
		&self,
		outside: &mut aidash_application::OutsideTx,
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
		let mut tx = self.store.pool.begin_with(outside, scope).await?;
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
		tx.commit().await?;
		Ok(records)
	}

	async fn apply_correction_request(
		&self,
		outside: &mut aidash_application::OutsideTx,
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
		let mut tx = self.store.pool.begin_with(outside, scope).await?;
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
		tx.commit().await?;
		Ok(records)
	}

	async fn record_waivers(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		root_task_id: Uuid,
		waivers: &[TaintWaiver],
	) -> aidash_application::Result<()> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin_with(outside, scope).await?;
		record_waivers_in(tx.as_mut(), tenant.as_str(), root_task_id, waivers).await?;
		tx.commit().await?;
		Ok(())
	}

	async fn verify_unblocked_dispatch(
		&self,
		outside: &mut aidash_application::OutsideTx,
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
		let mut tx = self.store.pool.begin_with(outside, scope).await?;
		let eval = verify_unblocked_dispatch_in(
			tx.as_mut(),
			tenant.as_str(),
			root_task_id,
			task_id,
			pinned_inputs,
		)
		.await?;
		tx.commit().await?;
		Ok(eval)
	}

	async fn verify_deliverable_reuse(
		&self,
		outside: &mut aidash_application::OutsideTx,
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
		let mut tx = self.store.pool.begin_with(outside, scope).await?;
		let eval = verify_deliverable_reuse_in(
			tx.as_mut(),
			tenant.as_str(),
			root_task_id,
			consumer_task_id,
			pinned_inputs,
		)
		.await?;
		tx.commit().await?;
		Ok(eval)
	}

	async fn verify_clean_parent_completion(
		&self,
		outside: &mut aidash_application::OutsideTx,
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
		let mut tx = self.store.pool.begin_with(outside, scope).await?;
		let eval = verify_clean_parent_completion_in(
			tx.as_mut(),
			tenant.as_str(),
			root_task_id,
			parent_task_id,
			pinned_inputs,
		)
		.await?;
		tx.commit().await?;
		Ok(eval)
	}

	async fn roots_with_confirmed_taints(
		&self,
		outside: &mut aidash_application::OutsideTx,
		scope: &TenancyScope,
		root_task_ids: &[Uuid],
	) -> aidash_application::Result<BTreeSet<Uuid>> {
		let tenant = scope
			.tenant_name()
			.ok_or(aidash_application::Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))?;
		let mut tx = self.store.pool.begin_with(outside, scope).await?;
		let tainted =
			roots_with_confirmed_taints_in(tx.as_mut(), tenant.as_str(), root_task_ids).await?;
		tx.commit().await?;
		Ok(tainted)
	}
}

#[cfg(test)]
mod tests;
