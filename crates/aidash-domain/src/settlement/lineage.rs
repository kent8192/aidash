//! Generation-time Deliverable identity, post-settlement bindings, acyclic
//! consumption/derivation lineage, and two-stage low-noise Taint propagation
//! (ADR 0253, #1510).

use super::{
	pilot::ConsumerReceipt,
	record::{AttemptId, NonEmptyReason, Sha256Digest},
};
use crate::{Error, Result, deliverable::OutsideVersion};
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use uuid::Uuid;

/// Immutable identifier assigned to a Deliverable at generation time.
/// Never embeds future Drive versions or Fold targets.
#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct DeliverableId(Uuid);

impl DeliverableId {
	pub fn new() -> Self {
		Self(Uuid::now_v7())
	}

	/// The Deliverable that `attempt` committed at `locator`. Committing it again
	/// gives the same ID, and another attempt never shares one.
	pub fn of_output(attempt: AttemptId, locator: &str) -> Self {
		Self(Uuid::new_v5(&attempt.as_uuid(), locator.as_bytes()))
	}

	pub fn from_uuid(id: Uuid) -> Self {
		Self(id)
	}

	pub fn as_uuid(self) -> Uuid {
		self.0
	}
}

impl Default for DeliverableId {
	fn default() -> Self {
		Self::new()
	}
}

/// Deterministic identifier for a confirmed Deliverable Taint record,
/// derived from the taint source event so redeliveries remain idempotent.
#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(transparent)]
pub struct TaintId(Uuid);

impl TaintId {
	pub fn from_source_event(source_event_id: Uuid, deliverable_id: DeliverableId) -> Self {
		Self(Uuid::new_v5(
			&source_event_id,
			deliverable_id.as_uuid().as_bytes(),
		))
	}

	pub fn as_uuid(self) -> Uuid {
		self.0
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum DeliverableKind {
	DriveFile,
	TaskLayerOutput,
	ThreadAttachment,
	OutsideReference,
	/// Everything one settled Work Queue item hands over, as one value. It is
	/// derived from the item's files, so a taint on one of them reaches it.
	QueueItemResult,
}

/// Output recorded at settlement / generation time before later stages
/// (Fold, Drive publication, delivery, consumer verification) commit.
///
/// ```compile_fail
/// use aidash_domain::settlement::ProducedDeliverable;
/// let _ = ProducedDeliverable { id: todo!(), ..todo!() };
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "ProducedDeliverableWire")]
pub struct ProducedDeliverable {
	id: DeliverableId,
	producer_attempt: AttemptId,
	producer_task: String,
	kind: DeliverableKind,
	#[serde(skip_serializing_if = "Option::is_none")]
	digest: Option<Sha256Digest>,
	#[serde(skip_serializing_if = "Option::is_none")]
	bytes: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ProducedDeliverableWire {
	id: DeliverableId,
	producer_attempt: AttemptId,
	producer_task: String,
	kind: DeliverableKind,
	#[serde(default)]
	digest: Option<Sha256Digest>,
	#[serde(default)]
	bytes: Option<u64>,
}

impl TryFrom<ProducedDeliverableWire> for ProducedDeliverable {
	type Error = Error;

	fn try_from(wire: ProducedDeliverableWire) -> Result<Self> {
		Self::new(
			wire.id,
			wire.producer_attempt,
			wire.producer_task,
			wire.kind,
			wire.digest,
			wire.bytes,
		)
	}
}

impl ProducedDeliverable {
	pub fn new(
		id: DeliverableId,
		producer_attempt: AttemptId,
		producer_task: impl Into<String>,
		kind: DeliverableKind,
		digest: Option<Sha256Digest>,
		bytes: Option<u64>,
	) -> Result<Self> {
		let producer_task = producer_task.into();
		if producer_task.trim().is_empty() {
			return Err(Error::Invalid(
				"Producer task identifier must not be empty".into(),
			));
		}
		if kind != DeliverableKind::OutsideReference && digest.is_none() {
			return Err(Error::Invalid(
				"Aidash-managed deliverables require a SHA-256 content digest".into(),
			));
		}
		Ok(Self {
			id,
			producer_attempt,
			producer_task,
			kind,
			digest,
			bytes,
		})
	}

	pub fn id(&self) -> DeliverableId {
		self.id
	}

	pub fn producer_attempt(&self) -> AttemptId {
		self.producer_attempt
	}

	pub fn producer_task(&self) -> &str {
		&self.producer_task
	}

	pub fn kind(&self) -> DeliverableKind {
		self.kind
	}

	pub fn digest(&self) -> Option<&Sha256Digest> {
		self.digest.as_ref()
	}

	pub fn bytes(&self) -> Option<u64> {
		self.bytes
	}
}

/// Post-settlement pinned location or verification fact bound to an existing
/// generation-time [`DeliverableId`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "stage", rename_all = "snake_case")]
pub enum DeliverableBinding {
	DriveVersion {
		deliverable_id: DeliverableId,
		/// The attempt that committed this version. It may be another one than the
		/// producer of the file.
		published_by: AttemptId,
		drive_id: Uuid,
		version: i64,
		normalized_path: String,
		digest: Sha256Digest,
	},
	Folded {
		deliverable_id: DeliverableId,
		parent_task_id: Uuid,
		thread_id: Uuid,
		path: String,
		digest: Sha256Digest,
	},
	/// A file a Task without a parent folded into the Space Base of its Space.
	SpaceFile {
		deliverable_id: DeliverableId,
		space_id: Uuid,
		path: String,
		digest: Sha256Digest,
	},
	ThreadAttachment {
		deliverable_id: DeliverableId,
		thread_id: Uuid,
		attachment_id: Uuid,
		digest: Sha256Digest,
	},
	WorkQueueDelivery {
		deliverable_id: DeliverableId,
		queue: String,
		item_id: String,
		recipient: String,
		delivery_version: u64,
	},
	ConsumerVerified {
		receipt: Box<ConsumerReceipt>,
	},
	OutsideVersion {
		deliverable_id: DeliverableId,
		version: OutsideVersion,
	},
}

impl DeliverableBinding {
	pub fn deliverable_id(&self) -> DeliverableId {
		match self {
			Self::DriveVersion { deliverable_id, .. }
			| Self::Folded { deliverable_id, .. }
			| Self::SpaceFile { deliverable_id, .. }
			| Self::ThreadAttachment { deliverable_id, .. }
			| Self::WorkQueueDelivery { deliverable_id, .. }
			| Self::OutsideVersion { deliverable_id, .. } => *deliverable_id,
			Self::ConsumerVerified { receipt } => receipt.deliverable_id(),
		}
	}

	pub fn digest(&self) -> Option<&Sha256Digest> {
		match self {
			Self::DriveVersion { digest, .. }
			| Self::Folded { digest, .. }
			| Self::SpaceFile { digest, .. }
			| Self::ThreadAttachment { digest, .. } => Some(digest),
			Self::ConsumerVerified { receipt } => Some(receipt.verified_digest()),
			Self::WorkQueueDelivery { .. } | Self::OutsideVersion { .. } => None,
		}
	}
}

/// Maps a confirmed Thread Message (even while a producer Task is still running)
/// to the exact [`DeliverableId`]s it confirmed, separating Message identity
/// from individual deliverable identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConfirmedResult {
	pub message_id: Uuid,
	pub confirmed_by: String,
	pub deliverables: BTreeSet<DeliverableId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ConsumptionSource {
	TaskPlanDependency,
	WorkQueueCrossPass,
	WorkQueueBackPass,
}

/// Exact set of produced [`DeliverableId`]s pinned as input by a consumer attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ConsumedInput {
	pub consumer_attempt: AttemptId,
	pub consumer_task: String,
	pub source: ConsumptionSource,
	pub deliverables: BTreeSet<DeliverableId>,
}

/// Non-blocking downstream agent objection that wakes the Conductor without
/// halting sibling work until explicitly confirmed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaintDispute {
	pub dispute_id: Uuid,
	pub deliverable_id: DeliverableId,
	pub reported_by_task: String,
	pub reported_by_attempt: AttemptId,
	pub reason: NonEmptyReason,
	pub reported_at: DateTime<Utc>,
}

impl TaintDispute {
	/// Whether `other` repeats this report. A retried call carries a new time.
	fn same_report(&self, other: &Self) -> bool {
		self.deliverable_id == other.deliverable_id
			&& self.reported_by_task == other.reported_by_task
			&& self.reported_by_attempt == other.reported_by_attempt
			&& self.reason == other.reason
	}
}

/// Exclusive authoritative or objective triggers that can create confirmed
/// Deliverable Taint. Transient unverifiability is intentionally unrepresentable:
///
/// ```compile_fail
/// use aidash_domain::settlement::TaintTrigger;
/// let _ = TaintTrigger::Unverifiable;
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TaintTrigger {
	HumanCorrectionRequest {
		correction_task_id: Uuid,
		drive_id: Uuid,
		version: i64,
		normalized_path: String,
	},
	HumanCorrectionDeliverable {
		correction_task_id: Uuid,
	},
	ConductorReplaceInvalidation {
		replaced_task_id: String,
	},
	ConductorConfirmedDispute {
		dispute_id: Uuid,
		confirmed_by: String,
	},
	ConfirmedDigestMismatch {
		expected: Sha256Digest,
		observed: Sha256Digest,
	},
}

/// Event raising a confirmed Deliverable Taint against one [`DeliverableId`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaintEvent {
	pub source_event_id: Uuid,
	pub deliverable_id: DeliverableId,
	pub trigger: TaintTrigger,
	pub reason: NonEmptyReason,
	pub recorded_at: DateTime<Utc>,
}

/// Committed immutable taint record in the lineage graph. A stored record whose
/// `taint_id` does not follow from its event and Deliverable fails to load,
/// because waivers are matched by that ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(try_from = "TaintRecordWire")]
pub struct TaintRecord {
	pub taint_id: TaintId,
	pub source_event_id: Uuid,
	pub deliverable_id: DeliverableId,
	pub trigger: TaintTrigger,
	pub reason: NonEmptyReason,
	pub recorded_at: DateTime<Utc>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TaintRecordWire {
	taint_id: TaintId,
	source_event_id: Uuid,
	deliverable_id: DeliverableId,
	trigger: TaintTrigger,
	reason: NonEmptyReason,
	recorded_at: DateTime<Utc>,
}

impl TryFrom<TaintRecordWire> for TaintRecord {
	type Error = Error;

	fn try_from(wire: TaintRecordWire) -> Result<Self> {
		if wire.taint_id != TaintId::from_source_event(wire.source_event_id, wire.deliverable_id) {
			return Err(Error::Invalid(
				"Taint ID does not follow from its source event and Deliverable".into(),
			));
		}
		Ok(Self {
			taint_id: wire.taint_id,
			source_event_id: wire.source_event_id,
			deliverable_id: wire.deliverable_id,
			trigger: wire.trigger,
			reason: wire.reason,
			recorded_at: wire.recorded_at,
		})
	}
}

#[derive(
	Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TaintTarget {
	Task { task_id: String },
	ParentCompletion { parent_task_id: String },
	DeliverableReuse { consumer_task_id: String },
}

#[derive(
	Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum WaiverOperation {
	Dispatch,
	ReuseDeliverable,
	CompleteParent,
}

/// Scoped Conductor waiver bound to one taint, target, operation and pinned
/// input. One source event can taint several Deliverables, so the waiver names
/// the [`TaintId`] of the one it accepts and never the event. The ID follows
/// from the event and the Deliverable, so a redelivered event stays waived.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TaintWaiver {
	pub taint_id: TaintId,
	pub target: TaintTarget,
	pub operation: WaiverOperation,
	pub pinned_input: DeliverableId,
	pub reason: NonEmptyReason,
	pub waived_by: String,
	pub waived_at: DateTime<Utc>,
}

impl TaintTarget {
	/// The consumer that is held.
	fn consumer(&self) -> &str {
		match self {
			Self::Task { task_id } => task_id,
			Self::ParentCompletion { parent_task_id } => parent_task_id,
			Self::DeliverableReuse { consumer_task_id } => consumer_task_id,
		}
	}

	/// Each kind of target is held at one operation only.
	fn takes(&self, operation: WaiverOperation) -> bool {
		matches!(
			(self, operation),
			(Self::Task { .. }, WaiverOperation::Dispatch)
				| (
					Self::ParentCompletion { .. },
					WaiverOperation::CompleteParent
				) | (
				Self::DeliverableReuse { .. },
				WaiverOperation::ReuseDeliverable
			)
		)
	}
}

impl TaintWaiver {
	/// Whether `other` accepts the same taint for the same use.
	fn covers_same(&self, other: &Self) -> bool {
		self.taint_id == other.taint_id
			&& self.target == other.target
			&& self.operation == other.operation
			&& self.pinned_input == other.pinned_input
	}
}

/// The inputs one piece of work rests on, each with the consumers whose waiver
/// accepts a taint of it. See [`LineageGraph::work_inputs`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WorkInputs(BTreeMap<DeliverableId, BTreeSet<String>>);

impl WorkInputs {
	pub fn ids(&self) -> BTreeSet<DeliverableId> {
		self.0.keys().copied().collect()
	}
}

/// Immutable settled deliverable projection for Conductor final verification,
/// usable without volatile Execution Pod scratch reads (#1344).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SettledDeliverableRef {
	pub deliverable_id: DeliverableId,
	pub kind: DeliverableKind,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub digest: Option<Sha256Digest>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub bytes: Option<u64>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub bindings: Vec<DeliverableBinding>,
	pub tainted: bool,
}

/// Result of evaluating taint propagation inside a short write transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaintEvaluation {
	Clear,
	Blocked { unresolved_taints: Vec<TaintRecord> },
}

impl TaintEvaluation {
	pub fn is_clear(&self) -> bool {
		matches!(self, Self::Clear)
	}
}

/// Pure, append-only lineage and taint propagation graph.
///
/// Inspection for repair is distinct from a content derivation. Any actual
/// reuse must also be recorded through LineageGraph::record_derivation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CorrectiveLink {
	pub original: DeliverableId,
	pub amendment: DeliverableId,
	pub defect: NonEmptyReason,
}

/// Immutable `DeliverableId` vertices + "already-produced input only" derivation
/// edges guarantee an acyclic historical DAG even when Back Passes revisit a
/// logical Task.
#[derive(Debug, Clone, Default)]
pub struct LineageGraph {
	corrections: BTreeMap<DeliverableId, CorrectiveLink>,
	produced: BTreeMap<DeliverableId, ProducedDeliverable>,
	production_order: BTreeMap<DeliverableId, u64>,
	next_order: u64,
	bindings: BTreeMap<DeliverableId, Vec<DeliverableBinding>>,
	/// What was handed over, by the ID of what carried it.
	handed_over: BTreeMap<Uuid, BTreeSet<DeliverableId>>,
	confirmed_results: BTreeMap<Uuid, ConfirmedResult>,
	consumptions: Vec<ConsumedInput>,
	/// Maps a derived deliverable to the already-produced deliverables it was derived from.
	derivations: BTreeMap<DeliverableId, BTreeSet<DeliverableId>>,
	disputes: BTreeMap<Uuid, TaintDispute>,
	taints: BTreeMap<TaintId, TaintRecord>,
	waivers: Vec<TaintWaiver>,
}

impl LineageGraph {
	pub fn new() -> Self {
		Self::default()
	}

	pub fn record_corrective_link(&mut self, link: CorrectiveLink) -> Result<()> {
		let (Some(original), Some(amended)) = (
			self.production_order.get(&link.original),
			self.production_order.get(&link.amendment),
		) else {
			return Err(Error::Invalid(
				"Unknown Deliverable in corrective link".into(),
			));
		};
		if original >= amended
			|| self.produced[&link.original].producer_attempt()
				== self.produced[&link.amendment].producer_attempt()
		{
			return Err(Error::Invalid(
				"A correction requires a later independent Deliverable".into(),
			));
		}
		if let Some(existing) = self.corrections.get(&link.amendment) {
			return if existing == &link {
				Ok(())
			} else {
				Err(Error::Conflict("The corrective link is immutable".into()))
			};
		}
		self.corrections.insert(link.amendment, link);
		Ok(())
	}

	pub fn corrective_link(&self, amendment: DeliverableId) -> Option<&CorrectiveLink> {
		self.corrections.get(&amendment)
	}

	pub fn record_produced(&mut self, deliverable: ProducedDeliverable) -> Result<()> {
		let id = deliverable.id();
		if self.produced.contains_key(&id) {
			return Err(Error::Conflict(
				"DeliverableId has already been recorded as produced".into(),
			));
		}
		let seq = self.next_order;
		self.next_order += 1;
		self.produced.insert(id, deliverable);
		self.production_order.insert(id, seq);
		Ok(())
	}

	/// Attach a post-settlement location or verification binding to an existing
	/// generation-time [`DeliverableId`].
	pub fn record_binding(&mut self, binding: DeliverableBinding) -> Result<()> {
		let id = binding.deliverable_id();
		let produced = self
			.produced
			.get(&id)
			.ok_or_else(|| Error::Invalid("Cannot bind unknown DeliverableId".into()))?;
		if let (Some(expected), Some(actual)) = (produced.digest(), binding.digest())
			&& expected != actual
		{
			return Err(Error::Conflict(
				"Binding SHA-256 digest does not match the produced Deliverable digest".into(),
			));
		}
		self.bindings.entry(id).or_default().push(binding);
		Ok(())
	}

	/// Record that `carrier` hands over `deliverable_id`. It is a Message, an
	/// attempt that hands on what another one made, or the result of a Work Queue
	/// item. Its author says so when it is written; nobody works it out later.
	pub fn record_handover(&mut self, carrier: Uuid, deliverable_id: DeliverableId) -> Result<()> {
		if !self.produced.contains_key(&deliverable_id) {
			return Err(Error::Invalid(
				"An unknown DeliverableId was handed over".into(),
			));
		}
		self.handed_over
			.entry(carrier)
			.or_default()
			.insert(deliverable_id);
		Ok(())
	}

	/// What `carrier` handed over. A completion gains the files of its Fold when
	/// that Fold lands after it.
	pub fn handed_over(&self, carrier: Uuid) -> BTreeSet<DeliverableId> {
		self.handed_over.get(&carrier).cloned().unwrap_or_default()
	}

	pub fn record_confirmed_result(&mut self, result: ConfirmedResult) -> Result<()> {
		for id in &result.deliverables {
			if !self.produced.contains_key(id) {
				return Err(Error::Invalid(
					"Confirmed result references an unknown DeliverableId".into(),
				));
			}
		}
		// A confirmation fixes what its Message handed over. A later answer is
		// another Message, so a change here would rewrite what consumers pinned.
		match self.confirmed_results.get(&result.message_id) {
			Some(known) if *known == result => Ok(()),
			Some(_) => Err(Error::Conflict(
				"This Message already confirmed other Deliverables".into(),
			)),
			None => {
				self.confirmed_results.insert(result.message_id, result);
				Ok(())
			}
		}
	}

	pub fn record_consumption(&mut self, input: ConsumedInput) -> Result<()> {
		for id in &input.deliverables {
			if !self.produced.contains_key(id) {
				return Err(Error::Invalid(
					"Consumption references an unknown DeliverableId".into(),
				));
			}
		}
		// One attempt pins its inputs once per source; a redelivery adds nothing.
		if !self.consumptions.contains(&input) {
			self.consumptions.push(input);
		}
		Ok(())
	}

	/// Record that `derived` was derived from already-produced `inputs`.
	///
	/// Enforces strict production-order precedence (`order(input) < order(derived)`),
	/// making cycles mathematically impossible even across same-attempt
	/// intermediate outputs and Work Queue Back Passes.
	pub fn record_derivation(
		&mut self,
		derived: DeliverableId,
		inputs: BTreeSet<DeliverableId>,
	) -> Result<()> {
		let derived_order = *self
			.production_order
			.get(&derived)
			.ok_or_else(|| Error::Invalid("Derived DeliverableId is unknown".into()))?;
		for input in &inputs {
			let Some(&input_order) = self.production_order.get(input) else {
				return Err(Error::Invalid(
					"Derivation input references an unknown DeliverableId".into(),
				));
			};
			if input_order >= derived_order {
				return Err(Error::Invalid(
					"Derivation inputs must strictly precede the derived DeliverableId to keep the DAG acyclic"
						.into(),
				));
			}
		}
		self.derivations.entry(derived).or_default().extend(inputs);
		Ok(())
	}

	/// Record a non-blocking downstream dispute. Disputes wake the Conductor
	/// without causing [`Self::evaluate_taint`] to block.
	pub fn record_dispute(&mut self, dispute: TaintDispute) -> Result<()> {
		if !self.produced.contains_key(&dispute.deliverable_id) {
			return Err(Error::Invalid(
				"Taint dispute references an unknown DeliverableId".into(),
			));
		}
		match self.disputes.get(&dispute.dispute_id) {
			Some(known) if known.same_report(&dispute) => Ok(()),
			Some(_) => Err(Error::Conflict(
				"This dispute ID already names another report".into(),
			)),
			None => {
				self.disputes.insert(dispute.dispute_id, dispute);
				Ok(())
			}
		}
	}

	/// Whether the graph itself shows what `event` says made the Deliverable
	/// invalid. Only an explicit or objective cause confirms a taint.
	fn supports(&self, event: &TaintEvent) -> bool {
		let Some(produced) = self.produced.get(&event.deliverable_id) else {
			return false;
		};
		match &event.trigger {
			TaintTrigger::ConfirmedDigestMismatch { expected, observed } => {
				produced.digest() == Some(expected) && expected != observed
			}
			TaintTrigger::ConductorConfirmedDispute { dispute_id, .. } => self
				.disputes
				.get(dispute_id)
				.is_some_and(|dispute| dispute.deliverable_id == event.deliverable_id),
			TaintTrigger::HumanCorrectionRequest {
				drive_id,
				version,
				normalized_path,
				..
			} => self
				.bindings_for(event.deliverable_id)
				.iter()
				.any(|binding| {
					matches!(
						binding,
						DeliverableBinding::DriveVersion {
							drive_id: drive,
							version: bound,
							normalized_path: path,
							..
						} if drive == drive_id && bound == version && path == normalized_path
					)
				}),
			TaintTrigger::HumanCorrectionDeliverable { .. }
			| TaintTrigger::ConductorReplaceInvalidation { .. } => true,
		}
	}

	/// Record a confirmed taint idempotently by `(source_event_id, deliverable_id)`.
	pub fn record_taint(&mut self, event: TaintEvent) -> Result<TaintRecord> {
		if !self.supports(&event) {
			return Err(Error::Invalid(
				"Nothing recorded about this Deliverable supports the taint".into(),
			));
		}
		let taint_id = TaintId::from_source_event(event.source_event_id, event.deliverable_id);
		if let Some(existing) = self.taints.get(&taint_id) {
			return Ok(existing.clone());
		}
		let record = TaintRecord {
			taint_id,
			source_event_id: event.source_event_id,
			deliverable_id: event.deliverable_id,
			trigger: event.trigger,
			reason: event.reason,
			recorded_at: event.recorded_at,
		};
		self.taints.insert(taint_id, record.clone());
		Ok(record)
	}

	/// Apply Conductor `Replace`. An ordinary plan-improvement `Replace` passes
	/// an empty `invalidate_deliverables` slice and creates zero taints. An
	/// unknown target refuses the whole call and leaves the graph unchanged.
	pub fn apply_replace(
		&mut self,
		replaced_task_id: &str,
		invalidate_deliverables: &[DeliverableId],
		source_event_id: Uuid,
		reason: NonEmptyReason,
		recorded_at: DateTime<Utc>,
	) -> Result<Vec<TaintRecord>> {
		// The graph is append-only, so a target refused halfway could not be
		// undone. Check every target before the first taint.
		if invalidate_deliverables
			.iter()
			.any(|id| !self.produced.contains_key(id))
		{
			return Err(Error::Invalid(
				"Replace invalidates an unknown DeliverableId".into(),
			));
		}
		let mut created = Vec::with_capacity(invalidate_deliverables.len());
		for &deliverable_id in invalidate_deliverables {
			let record = self.record_taint(TaintEvent {
				source_event_id,
				deliverable_id,
				trigger: TaintTrigger::ConductorReplaceInvalidation {
					replaced_task_id: replaced_task_id.to_owned(),
				},
				reason: reason.clone(),
				recorded_at,
			})?;
			created.push(record);
		}
		Ok(created)
	}

	/// Raise confirmed taint only for deliverables bound to the exact
	/// `(drive_id, version, normalized_path)` targeted by a Correction Request.
	#[allow(clippy::too_many_arguments)]
	pub fn apply_correction_request(
		&mut self,
		source_event_id: Uuid,
		correction_task_id: Uuid,
		drive_id: Uuid,
		version: i64,
		normalized_path: &str,
		reason: NonEmptyReason,
		recorded_at: DateTime<Utc>,
	) -> Result<Vec<TaintRecord>> {
		let matched: Vec<DeliverableId> = self
			.bindings
			.iter()
			.filter_map(|(id, bindings)| {
				bindings
					.iter()
					.any(|binding| {
						matches!(
							binding,
							DeliverableBinding::DriveVersion {
								drive_id: b_drive,
								version: b_ver,
								normalized_path: b_path,
								..
							} if *b_drive == drive_id && *b_ver == version && b_path == normalized_path
						)
					})
					.then_some(*id)
			})
			.collect();
		let mut created = Vec::with_capacity(matched.len());
		for deliverable_id in matched {
			let record = self.record_taint(TaintEvent {
				source_event_id,
				deliverable_id,
				trigger: TaintTrigger::HumanCorrectionRequest {
					correction_task_id,
					drive_id,
					version,
					normalized_path: normalized_path.to_owned(),
				},
				reason: reason.clone(),
				recorded_at,
			})?;
			created.push(record);
		}
		Ok(created)
	}

	/// Raise confirmed taint against one specific `DeliverableId` from a
	/// human Correction Request (including closed-Root corrections that cite
	/// `DeliverableId`s directly without inventing Drive coordinates).
	pub fn apply_correction_deliverable(
		&mut self,
		source_event_id: Uuid,
		correction_task_id: Uuid,
		deliverable_id: DeliverableId,
		reason: NonEmptyReason,
		recorded_at: DateTime<Utc>,
	) -> Result<TaintRecord> {
		let trigger = self
			.bindings
			.get(&deliverable_id)
			.and_then(|bindings| {
				bindings.iter().find_map(|binding| match binding {
					DeliverableBinding::DriveVersion {
						drive_id,
						version,
						normalized_path,
						..
					} => Some(TaintTrigger::HumanCorrectionRequest {
						correction_task_id,
						drive_id: *drive_id,
						version: *version,
						normalized_path: normalized_path.clone(),
					}),
					_ => None,
				})
			})
			.unwrap_or(TaintTrigger::HumanCorrectionDeliverable { correction_task_id });
		self.record_taint(TaintEvent {
			source_event_id,
			deliverable_id,
			trigger,
			reason,
			recorded_at,
		})
	}

	/// Confirm an existing [`TaintDispute`] as a confirmed [`TaintRecord`].
	pub fn confirm_dispute(
		&mut self,
		source_event_id: Uuid,
		dispute_id: Uuid,
		confirmed_by: impl Into<String>,
		reason: NonEmptyReason,
		recorded_at: DateTime<Utc>,
	) -> Result<TaintRecord> {
		let dispute = self
			.disputes
			.get(&dispute_id)
			.ok_or_else(|| Error::Invalid("Unknown TaintDispute ID".into()))?
			.clone();
		self.record_taint(TaintEvent {
			source_event_id,
			deliverable_id: dispute.deliverable_id,
			trigger: TaintTrigger::ConductorConfirmedDispute {
				dispute_id,
				confirmed_by: confirmed_by.into(),
			},
			reason,
			recorded_at,
		})
	}

	pub fn record_waiver(&mut self, waiver: TaintWaiver) -> Result<()> {
		self.record_batch_waivers(vec![waiver])
	}

	/// Record bound waivers for multiple affected targets atomically in one
	/// Conductor action.
	pub fn record_batch_waivers(&mut self, waivers: Vec<TaintWaiver>) -> Result<()> {
		for waiver in &waivers {
			self.validate_waiver(waiver)?;
		}
		for waiver in waivers {
			if !self.waivers.iter().any(|known| known.covers_same(&waiver)) {
				self.waivers.push(waiver);
			}
		}
		Ok(())
	}

	fn validate_waiver(&self, waiver: &TaintWaiver) -> Result<()> {
		if !self.produced.contains_key(&waiver.pinned_input) {
			return Err(Error::Invalid(
				"TaintWaiver references an unknown pinned DeliverableId".into(),
			));
		}
		let Some(taint) = self.taints.get(&waiver.taint_id) else {
			return Err(Error::Invalid(
				"TaintWaiver references an unknown TaintId".into(),
			));
		};
		if !self
			.upstream_closure(waiver.pinned_input)
			.contains(&taint.deliverable_id)
		{
			return Err(Error::Invalid(
				"TaintWaiver names a taint that does not reach its pinned input".into(),
			));
		}
		if !waiver.target.takes(waiver.operation) {
			return Err(Error::Invalid(
				"TaintWaiver operation does not belong to its target".into(),
			));
		}
		if waiver.waived_by.trim().is_empty() {
			return Err(Error::Invalid(
				"TaintWaiver waived_by must not be empty".into(),
			));
		}
		Ok(())
	}

	/// Compute transitive upstream taint closure for `pinned_inputs`, excluding
	/// only those taints explicitly covered by a bound [`TaintWaiver`] matching
	/// `(taint_id, target, operation, pinned_input)`.
	pub fn evaluate_taint(
		&self,
		target: &TaintTarget,
		operation: WaiverOperation,
		pinned_inputs: &BTreeSet<DeliverableId>,
	) -> TaintEvaluation {
		let mut unresolved: BTreeMap<TaintId, TaintRecord> = BTreeMap::new();
		for &pinned in pinned_inputs {
			self.collect_unresolved(pinned, operation, &mut unresolved, |waived| {
				waived == target
			});
		}
		if unresolved.is_empty() {
			TaintEvaluation::Clear
		} else {
			TaintEvaluation::Blocked {
				unresolved_taints: unresolved.into_values().collect(),
			}
		}
	}

	/// The taints that reach `pinned` and that no waiver for `operation` accepts
	/// for this input and a target that `covers` it.
	fn collect_unresolved(
		&self,
		pinned: DeliverableId,
		operation: WaiverOperation,
		unresolved: &mut BTreeMap<TaintId, TaintRecord>,
		covers: impl Fn(&TaintTarget) -> bool,
	) {
		if self.taints.is_empty() {
			return;
		}
		let ancestors = self.upstream_closure(pinned);
		for record in self.taints.values() {
			let waived = || {
				self.waivers.iter().any(|waiver| {
					waiver.taint_id == record.taint_id
						&& waiver.operation == operation
						&& waiver.pinned_input == pinned
						&& covers(&waiver.target)
				})
			};
			if ancestors.contains(&record.deliverable_id) && !waived() {
				unresolved.insert(record.taint_id, record.clone());
			}
		}
	}

	/// What a piece of work rests on. `consumers` are the names it takes inputs
	/// under, itself first and then the wider work it is part of, such as a Work
	/// Queue item and the Task Plan entry of its team. A waiver for the wider work
	/// covers all of its parts. One for a part covers only that part, also for an
	/// input that came from the wider work.
	pub fn work_inputs(&self, consumers: &[String]) -> WorkInputs {
		let mut inputs = BTreeMap::new();
		for (n, consumer) in consumers.iter().enumerate() {
			for input in self.current_inputs(consumer) {
				inputs
					.entry(input)
					.or_insert_with(|| consumers[..=n].iter().cloned().collect());
			}
		}
		WorkInputs(inputs)
	}

	/// The taints of `inputs` that nobody accepted for `operation`.
	pub fn unresolved_taints(
		&self,
		inputs: &WorkInputs,
		operation: WaiverOperation,
	) -> Vec<TaintRecord> {
		let mut unresolved = BTreeMap::new();
		for (input, consumers) in &inputs.0 {
			self.collect_unresolved(*input, operation, &mut unresolved, |waived| {
				consumers.contains(waived.consumer())
			});
		}
		unresolved.into_values().collect()
	}

	/// Whether the confirmed taint is on `pinned` or on something it was made from.
	pub fn reaches(&self, taint: TaintId, pinned: DeliverableId) -> bool {
		self.taints.get(&taint).is_some_and(|record| {
			self.upstream_closure(pinned)
				.contains(&record.deliverable_id)
		})
	}

	/// What the latest attempt of `consumer_task` pinned. An earlier attempt keeps
	/// its record, but its inputs say nothing about work that took new ones.
	pub fn current_inputs(&self, consumer_task: &str) -> BTreeSet<DeliverableId> {
		let of_task = || {
			self.consumptions
				.iter()
				.filter(|input| input.consumer_task == consumer_task)
		};
		let Some(latest) = of_task().next_back().map(|input| input.consumer_attempt) else {
			return BTreeSet::new();
		};
		of_task()
			.filter(|input| input.consumer_attempt == latest)
			.flat_map(|input| input.deliverables.iter().copied())
			.collect()
	}

	/// Return all consumer tasks whose current inputs reach at least one
	/// confirmed upstream taint (and have not been waived for dispatch).
	pub fn affected_consumers(&self) -> BTreeSet<String> {
		self.consumptions
			.iter()
			.map(|input| input.consumer_task.as_str())
			.collect::<BTreeSet<_>>()
			.into_iter()
			.filter(|task| {
				!self
					.evaluate_taint(
						&TaintTarget::Task {
							task_id: (*task).to_owned(),
						},
						WaiverOperation::Dispatch,
						&self.current_inputs(task),
					)
					.is_clear()
			})
			.map(str::to_owned)
			.collect()
	}

	/// The work a report marks as tainted: whoever took a tainted input without
	/// a waiver, and whoever made an output that is wrong itself. A producer that
	/// recorded no inputs is also marked when its output was made from a tainted
	/// one; with inputs on record, its own waivers decide.
	pub fn tainted_work(&self) -> BTreeSet<String> {
		let mut work = self.affected_consumers();
		if self.taints.is_empty() {
			return work;
		}
		let direct = self.tainted_deliverables();
		let consumers: BTreeSet<&str> = self
			.consumptions
			.iter()
			.map(|input| input.consumer_task.as_str())
			.collect();
		for (id, output) in &self.produced {
			let producer = output.producer_task();
			if direct.contains(id)
				|| (!consumers.contains(producer)
					&& !self.upstream_closure(*id).is_disjoint(&direct))
			{
				work.insert(producer.to_owned());
			}
		}
		work
	}

	/// Whether a confirmed taint is on `id` or on something it was made from.
	pub fn is_tainted(&self, id: DeliverableId) -> bool {
		!self.taints.is_empty()
			&& self
				.taints
				.values()
				.any(|record| self.reaches(record.taint_id, id))
	}

	/// Whether a confirmed taint reaches `result` that nobody accepted when its
	/// work started on `inputs`. A taint that comes in through several inputs has
	/// to be accepted for each. One on the result itself, or on what the work made
	/// on the way, was never part of that decision.
	pub fn has_unaccepted_taint(&self, result: DeliverableId, inputs: &WorkInputs) -> bool {
		if self.taints.is_empty() {
			return false;
		}
		let wrong = self.tainted_deliverables();
		let mut used = WorkInputs::default();
		let mut seen = BTreeSet::from([result]);
		let mut open = vec![result];
		while let Some(id) = open.pop() {
			if let Some(consumers) = inputs.0.get(&id) {
				used.0.insert(id, consumers.clone());
				continue;
			}
			if wrong.contains(&id) {
				return true;
			}
			open.extend(
				self.derived_from(id)
					.filter(|made_from| seen.insert(*made_from)),
			);
		}
		!self
			.unresolved_taints(&used, WaiverOperation::Dispatch)
			.is_empty()
	}

	/// What `attempt` produced, in generation order.
	pub fn produced_by(&self, attempt: AttemptId) -> Vec<&ProducedDeliverable> {
		let mut made: Vec<_> = self
			.produced
			.values()
			.filter(|deliverable| deliverable.producer_attempt() == attempt)
			.collect();
		made.sort_by_key(|deliverable| self.production_order.get(&deliverable.id()));
		made
	}

	pub fn disputes(&self) -> &BTreeMap<Uuid, TaintDispute> {
		&self.disputes
	}

	/// Disputes that have not yet been promoted to a confirmed [`TaintRecord`].
	pub fn open_disputes(&self) -> Vec<&TaintDispute> {
		let confirmed: BTreeSet<Uuid> = self
			.taints
			.values()
			.filter_map(|record| match record.trigger {
				TaintTrigger::ConductorConfirmedDispute { dispute_id, .. } => Some(dispute_id),
				_ => None,
			})
			.collect();
		self.disputes
			.values()
			.filter(|dispute| !confirmed.contains(&dispute.dispute_id))
			.collect()
	}

	pub fn taints(&self) -> &BTreeMap<TaintId, TaintRecord> {
		&self.taints
	}

	pub fn tainted_deliverables(&self) -> BTreeSet<DeliverableId> {
		self.taints
			.values()
			.map(|record| record.deliverable_id)
			.collect()
	}

	pub fn waivers(&self) -> &[TaintWaiver] {
		&self.waivers
	}

	pub fn consumptions(&self) -> &[ConsumedInput] {
		&self.consumptions
	}

	pub fn produced(&self) -> &BTreeMap<DeliverableId, ProducedDeliverable> {
		&self.produced
	}

	pub fn confirmed_results(&self) -> &BTreeMap<Uuid, ConfirmedResult> {
		&self.confirmed_results
	}

	/// What `id` was made from directly.
	pub fn derived_from(&self, id: DeliverableId) -> impl Iterator<Item = DeliverableId> + '_ {
		self.derivations.get(&id).into_iter().flatten().copied()
	}

	pub fn bindings_for(&self, id: DeliverableId) -> &[DeliverableBinding] {
		self.bindings.get(&id).map_or(&[], Vec::as_slice)
	}

	pub fn confirmed_result(&self, message_id: Uuid) -> Option<&ConfirmedResult> {
		self.confirmed_results.get(&message_id)
	}

	/// The Deliverables of a confirmed Message, with the files of a Fold that
	/// landed after the confirmation. `None` when nobody confirmed it.
	pub fn confirmed_deliverables(&self, message_id: Uuid) -> Option<BTreeSet<DeliverableId>> {
		let confirmed = self.confirmed_results.get(&message_id)?;
		let mut deliverables = self.handed_over(message_id);
		deliverables.extend(&confirmed.deliverables);
		Some(deliverables)
	}

	/// Resolve immutable settled Deliverable references directly from the lineage
	/// graph so Conductor final verification can inspect durable bindings without
	/// issuing volatile Execution Pod scratch reads (#1344, ADR 0253 Section 6).
	///
	/// `tainted` covers everything the Deliverable was derived from, less what
	/// `consumer` may reuse under a waiver.
	pub fn resolve_settled_deliverable_references(
		&self,
		deliverable_ids: &[DeliverableId],
		consumer: Option<&str>,
	) -> Vec<SettledDeliverableRef> {
		let target = TaintTarget::DeliverableReuse {
			consumer_task_id: consumer.unwrap_or_default().to_owned(),
		};
		deliverable_ids
			.iter()
			.filter_map(|id| {
				let produced = self.produced.get(id)?;
				let bindings = self.bindings_for(*id).to_vec();
				Some(SettledDeliverableRef {
					deliverable_id: *id,
					kind: produced.kind(),
					digest: produced.digest().cloned(),
					bytes: produced.bytes(),
					bindings,
					tainted: !self
						.evaluate_taint(
							&target,
							WaiverOperation::ReuseDeliverable,
							&BTreeSet::from([*id]),
						)
						.is_clear(),
				})
			})
			.collect()
	}

	fn upstream_closure(&self, start: DeliverableId) -> BTreeSet<DeliverableId> {
		let mut visited = BTreeSet::new();
		let mut queue = VecDeque::new();
		visited.insert(start);
		queue.push_back(start);
		while let Some(current) = queue.pop_front() {
			if let Some(parents) = self.derivations.get(&current) {
				for &parent in parents {
					if visited.insert(parent) {
						queue.push_back(parent);
					}
				}
			}
		}
		visited
	}
}
