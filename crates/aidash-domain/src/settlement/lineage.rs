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
/// Immutable `DeliverableId` vertices + "already-produced input only" derivation
/// edges guarantee an acyclic historical DAG even when Back Passes revisit a
/// logical Task.
#[derive(Debug, Clone, Default)]
pub struct LineageGraph {
	produced: BTreeMap<DeliverableId, ProducedDeliverable>,
	production_order: BTreeMap<DeliverableId, u64>,
	next_order: u64,
	bindings: BTreeMap<DeliverableId, Vec<DeliverableBinding>>,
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

	pub fn record_confirmed_result(&mut self, result: ConfirmedResult) -> Result<()> {
		for id in &result.deliverables {
			if !self.produced.contains_key(id) {
				return Err(Error::Invalid(
					"Confirmed result references an unknown DeliverableId".into(),
				));
			}
		}
		self.confirmed_results.insert(result.message_id, result);
		Ok(())
	}

	pub fn record_consumption(&mut self, input: ConsumedInput) -> Result<()> {
		for id in &input.deliverables {
			if !self.produced.contains_key(id) {
				return Err(Error::Invalid(
					"Consumption references an unknown DeliverableId".into(),
				));
			}
		}
		self.consumptions.push(input);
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
		self.disputes.insert(dispute.dispute_id, dispute);
		Ok(())
	}

	/// Record a confirmed taint idempotently by `(source_event_id, deliverable_id)`.
	pub fn record_taint(&mut self, event: TaintEvent) -> Result<TaintRecord> {
		if !self.produced.contains_key(&event.deliverable_id) {
			return Err(Error::Invalid(
				"Taint event references an unknown DeliverableId".into(),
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
		self.validate_waiver(&waiver)?;
		self.waivers.push(waiver);
		Ok(())
	}

	/// Record bound waivers for multiple affected targets atomically in one
	/// Conductor action.
	pub fn record_batch_waivers(&mut self, waivers: Vec<TaintWaiver>) -> Result<()> {
		for waiver in &waivers {
			self.validate_waiver(waiver)?;
		}
		self.waivers.extend(waivers);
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
			let ancestors = self.upstream_closure(pinned);
			for record in self.taints.values() {
				if ancestors.contains(&record.deliverable_id) {
					let is_waived = self.waivers.iter().any(|waiver| {
						waiver.taint_id == record.taint_id
							&& &waiver.target == target
							&& waiver.operation == operation
							&& waiver.pinned_input == pinned
					});
					if !is_waived {
						unresolved.insert(record.taint_id, record.clone());
					}
				}
			}
		}
		if unresolved.is_empty() {
			TaintEvaluation::Clear
		} else {
			TaintEvaluation::Blocked {
				unresolved_taints: unresolved.into_values().collect(),
			}
		}
	}

	/// Return all consumer tasks whose recorded [`ConsumedInput`] intersects
	/// at least one confirmed upstream taint (and has not been waived for dispatch).
	pub fn affected_consumers(&self) -> BTreeSet<String> {
		let mut affected = BTreeSet::new();
		for consumption in &self.consumptions {
			let eval = self.evaluate_taint(
				&TaintTarget::Task {
					task_id: consumption.consumer_task.clone(),
				},
				WaiverOperation::Dispatch,
				&consumption.deliverables,
			);
			if !eval.is_clear() {
				affected.insert(consumption.consumer_task.clone());
			}
		}
		affected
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

	/// Compute the frontier set of deliverables for parent completion evaluation:
	/// every consumed input plus any confirmed tainted deliverable that is not
	/// already covered as an upstream ancestor of another frontier deliverable.
	pub fn parent_completion_frontier(
		&self,
		extra_consumed: &BTreeSet<DeliverableId>,
	) -> BTreeSet<DeliverableId> {
		let mut frontier: BTreeSet<DeliverableId> = extra_consumed.clone();
		for consumption in &self.consumptions {
			frontier.extend(consumption.deliverables.iter().copied());
		}
		let mut covered = BTreeSet::new();
		for &id in &frontier {
			covered.extend(self.upstream_closure(id));
		}
		for record in self.taints.values() {
			if !covered.contains(&record.deliverable_id) {
				frontier.insert(record.deliverable_id);
			}
		}
		frontier
	}

	pub fn bindings_for(&self, id: DeliverableId) -> &[DeliverableBinding] {
		self.bindings.get(&id).map_or(&[], Vec::as_slice)
	}

	pub fn confirmed_result(&self, message_id: Uuid) -> Option<&ConfirmedResult> {
		self.confirmed_results.get(&message_id)
	}

	/// Resolve immutable settled Deliverable references directly from the lineage
	/// graph so Conductor final verification can inspect durable bindings without
	/// issuing volatile Execution Pod scratch reads (#1344, ADR 0253 Section 6).
	pub fn resolve_settled_deliverable_references(
		&self,
		deliverable_ids: &[DeliverableId],
	) -> Vec<SettledDeliverableRef> {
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
					tainted: self.taints.values().any(|t| t.deliverable_id == *id),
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
