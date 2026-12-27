//! Pilot Gate of a Work Queue: bulk dispatch above a threshold waits until one
//! sample was read by its intended consumer (ADR 0253 Section 4, #1846, #1849).
//!
//! [`PilotGate`] is a pure state machine over journaled events. The queue owns
//! its items, slots and Breaker Hold; it tells the gate what happened together
//! with the items that could start now, and the gate answers with events:
//!
//! 1. [`PilotGate::decide`] checks one [`PilotGateInput`] and returns the events
//!    to journal. It changes nothing.
//! 2. [`PilotGate::apply`] is the only way the state changes, so a replay of the
//!    journal reaches the state the queue had.
//! 3. [`PilotGate::admission`] evaluates one item for every dispatch path.
//!
//! The gate cannot stop by itself. Whenever an item waits for the pilot there is
//! a live sample, or an Intervention somebody owns: a sample that ends without
//! proof is replaced by the next waiting item in the same decision, whether or
//! not the queue counts its failure as final yet.

mod admission;
#[cfg(test)]
mod proptests;
mod receipt;

pub use admission::{
	DispatchRole, PilotClearance, PilotClearanceBasis, QueueAdmissionDecision, QueueConditions,
};
// Only the gate answers for its queue: a waiver names no queue, so a caller that
// could pass one in could open another queue with it.
pub(in crate::settlement) use admission::{
	ActiveGateInput, QueueAdmissionInput, evaluate_queue_admission,
};
pub use receipt::{
	ConsumerReceipt, PilotBinding, PilotDelivery, PilotEndpoints, PilotRoute, QueueId,
	VerificationAuthority,
};

use super::{
	lineage::DeliverableId,
	record::{AttemptId, NonEmptyReason, Sha256Digest},
};
use crate::{Error, Result};
use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum UnverifiableReason {
	PermissionPending,
	SilentNode,
	Undelivered,
	#[serde(alias = "publication_pending")]
	PublicationInProgress,
	ConsumerAbsent,
	PendingDecision,
	DestinationChanged,
	TemporaryStorageUnavailable,
	/// The worker reading the sample was lost before it reported.
	VerifierLost,
}

/// Current verification status of a queue's Pilot Gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PilotVerificationOutcome {
	PendingPilot,
	Verified {
		receipt: Box<ConsumerReceipt>,
	},
	/// `attempts` samples ended without proof and the next one is under way.
	RepairableFailure {
		attempts: u32,
		reason: NonEmptyReason,
	},
	/// The deadline is fixed by the first unverifiable check and does not move.
	Unverifiable {
		first_observed_at: DateTime<Utc>,
		deadline_at: DateTime<Utc>,
		reason: UnverifiableReason,
	},
	ExplicitWaiver {
		config_generation: u64,
		waived_by: String,
		reason: NonEmptyReason,
	},
	InterventionRequired {
		reason: PilotInterventionReason,
	},
}

/// Journaled with the activation and with every change, so a later change of
/// the defaults never changes how an old journal replays.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PilotGateConfig {
	/// Cumulative item count above which bulk dispatch requires pilot verification.
	pub bulk_threshold: u32,
	/// Samples that may end without proof before an explicit Intervention.
	pub max_repair_attempts: u32,
	/// Seconds after the first unverifiable check until an Intervention.
	pub unverifiable_deadline_secs: i64,
}

impl Default for PilotGateConfig {
	fn default() -> Self {
		Self {
			bulk_threshold: 10,
			max_repair_attempts: 3,
			unverifiable_deadline_secs: 900,
		}
	}
}

impl PilotGateConfig {
	/// The largest number of accepted items that needs no pilot.
	pub fn threshold(self) -> usize {
		usize::try_from(self.bulk_threshold).unwrap_or(usize::MAX)
	}

	/// Without one allowed attempt or a deadline ahead, a retry would end in the
	/// same Intervention at once.
	fn is_valid(self) -> bool {
		self.max_repair_attempts > 0 && self.unverifiable_deadline_secs > 0
	}

	fn deadline_from(self, first_observed_at: DateTime<Utc>) -> DateTime<Utc> {
		Duration::try_seconds(self.unverifiable_deadline_secs)
			.and_then(|wait| first_observed_at.checked_add_signed(wait))
			.unwrap_or(DateTime::<Utc>::MAX_UTC)
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PilotInterventionReason {
	RepairBudgetExhausted,
	UnverifiableDeadlineExceeded,
}

/// Where a Pilot Gate stands, for the Card and whoever may take an exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PilotGateStatus {
	Sampling,
	Unverifiable,
	Intervention,
	Verified,
	Waived,
}

/// The Pilot Gate of a queue that needs one, as the Card shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct PilotGateView {
	pub status: PilotGateStatus,
	/// The state a decision about this gate refers to.
	pub epoch: u64,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub sample_item: Option<String>,
	pub repair_attempts_used: u32,
	pub max_repair_attempts: u32,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub deadline_at: Option<DateTime<Utc>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub intervention: Option<PilotInterventionReason>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub reason: Option<String>,
}

/// What an operator may do about the gate. All three end an Intervention.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "exit", rename_all = "snake_case")]
pub enum PilotExit {
	/// Start over with a fresh sample, repair budget and deadline. The queue
	/// first reopens its failures that are not final.
	Retry,
	/// Accept bulk dispatch without proof for this configuration.
	Waive { reason: NonEmptyReason },
	/// End the queue. A person's decision, as for a Breaker Hold.
	Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateOperatorKind {
	Conductor,
	Person,
	/// Any other Agent of the team. It never decides about the gate.
	Participant,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GateOperator {
	pub kind: GateOperatorKind,
	pub subject: String,
	/// Read again inside the transaction that records the decision.
	pub authority_current: bool,
}

impl GateOperator {
	fn may(&self, exit: &PilotExit) -> bool {
		self.authority_current
			&& !self.subject.trim().is_empty()
			&& match self.kind {
				GateOperatorKind::Person => true,
				GateOperatorKind::Conductor => !matches!(exit, PilotExit::Close),
				GateOperatorKind::Participant => false,
			}
	}
}

/// A started verification. The worker reads outside the transaction and hands
/// it back unchanged, so a result for anything but the current state is refused.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PilotCheck {
	/// Only ever increases, also across configuration generations.
	pub sequence: u64,
	pub route: PilotRoute,
	pub item_id: String,
	pub attempt_id: AttemptId,
	/// `None` when the sample ended and no delivered result is known.
	pub delivery: Option<PilotDelivery>,
}

/// Who vouches for a read, and through which delivery. A clearance ends when
/// this is no longer how the result reaches its consumer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum ProofSource {
	/// This Run of the consumer read the result.
	Run { run: Uuid, delivery: Option<Uuid> },
	/// The recipient accepted a result that no local Run can read for it.
	Accepted { delivery: Uuid },
}

/// Where a consumer found each file of a result. A proof is of these places: a
/// copy that lies elsewhere was not read, whatever it holds.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadPlaces {
	/// The delivered file manifest and digests read back at those destinations.
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub expected: BTreeMap<String, Sha256Digest>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	pub observed: BTreeMap<String, Sha256Digest>,
	/// The digest of the places, one for each file in the order of the result.
	pub files: Sha256Digest,
	/// The Space Base that held those of them that lie in one. It changes in place,
	/// so the proof is of what it was then only.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub space_base: Option<SpaceBaseRead>,
}

/// A Space Base as a consumer read it. The digest alone does not tell: the same
/// files can return after others were published in between.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpaceBaseRead {
	pub version: Sha256Digest,
	/// The last file that was published into the Space, as a position that only
	/// rises. `None` before the first one.
	pub position: Option<i64>,
}

/// What the reader observed. The gate decides what it means.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "finding", rename_all = "snake_case")]
pub enum CheckFinding {
	Read {
		observed: Sha256Digest,
		authority: VerificationAuthority,
		source: ProofSource,
		/// Absent when the recipient accepted the result and no Run read it.
		#[serde(default, skip_serializing_if = "Option::is_none")]
		places: Option<ReadPlaces>,
	},
	/// The expected result is confirmed absent.
	Missing { reason: NonEmptyReason },
	/// Nothing is known yet. Never creates Deliverable Taint.
	Unverifiable { reason: UnverifiableReason },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "end", rename_all = "snake_case")]
pub enum AttemptEnd {
	Succeeded,
	/// Ended for good, even when a Breaker Hold may still retry the item.
	Failed {
		reason: NonEmptyReason,
	},
	/// Back among the waiting items without a verdict: a transient error, a
	/// capacity return, or a wait that gave up its slot.
	Returned,
}

/// Something that happened, or that somebody asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PilotGateInput {
	WaveAccepted {
		wave: String,
		items: u32,
	},
	Activate {
		config: PilotGateConfig,
		endpoints: PilotEndpoints,
	},
	Reconfigure {
		expected_generation: u64,
		config: PilotGateConfig,
		endpoints: PilotEndpoints,
	},
	/// A dispatch, or the readmission of an attempt that had returned.
	AttemptStarted {
		item_id: String,
		attempt_id: AttemptId,
	},
	AttemptEnded {
		item_id: String,
		attempt_id: AttemptId,
		end: AttemptEnd,
	},
	DeliveryRecorded(PilotDelivery),
	DeliverableTainted(DeliverableId),
	/// The queue reopened failed items after a Breaker Hold.
	AttemptsReopened,
	ConsumerAuthorityRevoked,
	/// What the consumer read no longer lies where it read it, or nobody can tell
	/// just now, or the consumer that read it is no longer the one the result
	/// goes to.
	DeliveryChanged,
	/// Name the one queue item whose work reads the current sample.
	DesignateVerifier {
		item_id: String,
	},
	StartCheck,
	ConcludeCheck {
		check: Box<PilotCheck>,
		finding: CheckFinding,
	},
	Operator {
		/// The [`PilotGate::epoch`] the operator saw.
		epoch: u64,
		operator: GateOperator,
		exit: PilotExit,
	},
	/// The waiting items changed for another reason, or a timer fired.
	QueueChanged,
	QueueClosed,
}

/// Journaled facts. Replaying them never evaluates a rule again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
#[allow(clippy::large_enum_variant)]
pub enum PilotGateEvent {
	WaveAccepted {
		wave: String,
		items: u32,
	},
	/// Everything before this event replays without a gate.
	PilotGateActivated {
		config: PilotGateConfig,
		endpoints: PilotEndpoints,
	},
	Reconfigured {
		config: PilotGateConfig,
		endpoints: PilotEndpoints,
	},
	SampleDesignated {
		item_id: String,
	},
	SampleReleased,
	VerifierDesignated {
		item_id: String,
	},
	SampleStarted {
		attempt_id: AttemptId,
	},
	SampleReturned,
	SampleSucceeded,
	/// The sample ended without proof: its attempt failed, its result is
	/// missing, or the consumer read other bytes. Uses one repair attempt.
	SampleFailed {
		reason: NonEmptyReason,
	},
	SampleDelivered(PilotDelivery),
	DeliverableTainted(DeliverableId),
	ConsumerAuthorityRevoked,
	DeliveryChanged,
	CheckStarted(PilotCheck),
	CheckConcluded {
		check: PilotCheck,
		finding: CheckFinding,
	},
	ClearanceGranted(ConsumerReceipt),
	SampleUnverifiable {
		reason: UnverifiableReason,
		window: UnverifiableWindow,
	},
	InterventionRaised {
		reason: PilotInterventionReason,
	},
	WaiverGranted {
		waived_by: String,
		reason: NonEmptyReason,
	},
	WaiverEnded,
	/// Legacy retries lacked an operator identity. Count them conservatively.
	RetryGranted,
	RetryDecided {
		operator: GateOperator,
	},
	QueueClosed,
}

impl PilotGateEvent {
	/// The end of a pilot always reaches the Conductor, although ordinary items
	/// complete silently (ADR 0215).
	pub fn wakes_conductor(&self) -> bool {
		matches!(
			self,
			Self::ClearanceGranted(_) | Self::SampleFailed { .. } | Self::InterventionRaised { .. }
		)
	}
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UnverifiableWindow {
	pub first_observed_at: DateTime<Utc>,
	pub deadline_at: DateTime<Utc>,
}

/// Why the gate refused an input. A refusal has no effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum GateRefusal {
	#[error("the Pilot Gate of this Work Queue is not activated")]
	NotActivated,
	#[error("the Pilot Gate of this Work Queue is already activated")]
	AlreadyActivated,
	#[error("the Work Queue is closed")]
	Closed,
	#[error("the request refers to a state that has passed")]
	Stale,
	#[error("the same request was already recorded with other content")]
	Conflict,
	#[error("the caller may not decide this")]
	Unauthorized,
	#[error("no pilot sample is ready for verification")]
	CheckNotReady,
	#[error("the Pilot Gate has no open Intervention")]
	NoIntervention,
	#[error("the item cannot verify the current pilot sample")]
	VerifierRefused,
	#[error("the Pilot Gate configuration or finding is invalid")]
	Invalid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PilotSample {
	item_id: String,
	/// One verifier item per sample, so naming verifiers is no way past the gate.
	verifier: Option<String>,
	phase: SamplePhase,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SamplePhase {
	Waiting,
	Running {
		attempt_id: AttemptId,
	},
	Finished {
		attempt_id: AttemptId,
		delivery: Option<PilotDelivery>,
	},
}

/// How far the current sample is, for the host that observes its queue row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SampleProgress {
	Waiting,
	Running(AttemptId),
	Finished(AttemptId),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Standing {
	Verified(Box<ConsumerReceipt>),
	Waived {
		waived_by: String,
		reason: NonEmptyReason,
	},
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ActiveGate {
	config: PilotGateConfig,
	endpoints: PilotEndpoints,
	config_generation: u64,
	/// Raised whenever a clearance ends, an Intervention opens or an operator
	/// decides, so a decision made before that cannot act on what came after it.
	epoch: u64,
	sample: Option<PilotSample>,
	check_sequence: u64,
	pending_check: Option<PilotCheck>,
	last_conclusion: Option<(PilotCheck, CheckFinding)>,
	/// The finished sample could not be verified yet and is checked again.
	recheck: Option<UnverifiableReason>,
	/// Independent of the Breaker's count and of the latest finding.
	repair_attempts_used: u32,
	last_failure: Option<NonEmptyReason>,
	window: Option<UnverifiableWindow>,
	standing: Option<Standing>,
	intervention: Option<PilotInterventionReason>,
	/// A taint may arrive before the delivery it concerns.
	tainted: BTreeSet<DeliverableId>,
}

impl ActiveGate {
	/// The sample's proof, or the check that would give it, no longer describes
	/// the current state.
	fn void_proof(&mut self) {
		self.pending_check = None;
		self.recheck = None;
		if matches!(self.standing, Some(Standing::Verified(_))) {
			self.standing = None;
			self.epoch += 1;
		}
	}

	fn release_sample(&mut self) {
		self.void_proof();
		self.sample = None;
	}

	/// A route change invalidates the proof while preserving the open round.
	fn invalidate_route(&mut self) {
		self.release_sample();
		self.standing = None;
		self.epoch += 1;
	}

	/// Only an explicit operator decision replenishes the budget and deadline.
	fn begin_round(&mut self) {
		self.invalidate_route();
		self.intervention = None;
		self.repair_attempts_used = 0;
		self.last_failure = None;
		self.window = None;
	}

	fn deadline_passed(&self, now: DateTime<Utc>) -> bool {
		self.window.is_some_and(|window| now >= window.deadline_at)
	}

	fn delivery(&self) -> Option<&PilotDelivery> {
		match &self.sample.as_ref()?.phase {
			SamplePhase::Finished { delivery, .. } => delivery.as_ref(),
			SamplePhase::Waiting | SamplePhase::Running { .. } => None,
		}
	}

	fn verification(&self) -> PilotVerificationOutcome {
		if let Some(reason) = self.intervention {
			return PilotVerificationOutcome::InterventionRequired { reason };
		}
		match &self.standing {
			Some(Standing::Verified(receipt)) => {
				return PilotVerificationOutcome::Verified {
					receipt: receipt.clone(),
				};
			}
			Some(Standing::Waived { waived_by, reason }) => {
				return PilotVerificationOutcome::ExplicitWaiver {
					config_generation: self.config_generation,
					waived_by: waived_by.clone(),
					reason: reason.clone(),
				};
			}
			None => {}
		}
		if let (Some(reason), Some(window)) = (self.recheck, self.window) {
			return PilotVerificationOutcome::Unverifiable {
				first_observed_at: window.first_observed_at,
				deadline_at: window.deadline_at,
				reason,
			};
		}
		match &self.last_failure {
			Some(reason) => PilotVerificationOutcome::RepairableFailure {
				attempts: self.repair_attempts_used,
				reason: reason.clone(),
			},
			None => PilotVerificationOutcome::PendingPilot,
		}
	}
}

/// Durable Pilot Gate of one Work Queue. A new gate is not activated and admits
/// everything the queue itself admits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PilotGate {
	#[serde(default)]
	conductor_retries: u32,
	queue: QueueId,
	/// Accepted waves. The cumulative count is their sum, so neither a repeated
	/// wave nor a retry can change it.
	waves: BTreeMap<String, u32>,
	closed: bool,
	active: Option<ActiveGate>,
}

pub const CONDUCTOR_RETRIES: u32 = 2;

impl PilotGate {
	pub fn conductor_retries(&self) -> u32 {
		self.conductor_retries
	}
	pub fn new(queue: QueueId) -> Self {
		Self {
			queue,
			conductor_retries: 0,
			waves: BTreeMap::new(),
			closed: false,
			active: None,
		}
	}

	/// Rebuild a gate from its journal.
	pub fn replay<'a>(
		queue: QueueId,
		events: impl IntoIterator<Item = &'a PilotGateEvent>,
	) -> Result<Self> {
		let mut gate = Self::new(queue);
		for event in events {
			gate.apply(event)?;
		}
		Ok(gate)
	}

	pub fn queue(&self) -> &QueueId {
		&self.queue
	}

	pub fn is_active(&self) -> bool {
		self.active.is_some()
	}

	pub fn is_closed(&self) -> bool {
		self.closed
	}

	pub fn cumulative_submitted_items(&self) -> u32 {
		self.waves
			.values()
			.fold(0, |total, items| total.saturating_add(*items))
	}

	/// `None` before activation, like the getters below.
	pub fn config_generation(&self) -> Option<u64> {
		self.active.as_ref().map(|active| active.config_generation)
	}

	pub fn config(&self) -> Option<PilotGateConfig> {
		self.active.as_ref().map(|active| active.config)
	}

	pub fn endpoints(&self) -> Option<&PilotEndpoints> {
		self.active.as_ref().map(|active| &active.endpoints)
	}

	/// Whether the items of `wave` are already counted.
	pub fn knows_wave(&self, wave: &str) -> bool {
		self.waves.contains_key(wave)
	}

	/// How the live proof came about, and where its Run read the files.
	pub fn proved_by(&self) -> Option<(ProofSource, Option<&ReadPlaces>)> {
		let active = self.active.as_ref()?;
		match (&active.standing, &active.last_conclusion) {
			(Some(Standing::Verified(_)), Some((_, CheckFinding::Read { source, places, .. }))) => {
				Some((*source, places.as_ref()))
			}
			_ => None,
		}
	}

	pub fn epoch(&self) -> Option<u64> {
		self.active.as_ref().map(|active| active.epoch)
	}

	pub fn check_sequence(&self) -> Option<u64> {
		self.active.as_ref().map(|active| active.check_sequence)
	}

	pub fn repair_attempts_used(&self) -> Option<u32> {
		self.active
			.as_ref()
			.map(|active| active.repair_attempts_used)
	}

	pub fn verification(&self) -> Option<PilotVerificationOutcome> {
		self.active.as_ref().map(ActiveGate::verification)
	}

	/// `None` while the queue is small enough to need no pilot.
	pub fn view(&self) -> Option<PilotGateView> {
		let active = self.active.as_ref()?;
		if self.cumulative_submitted_items() <= active.config.bulk_threshold {
			return None;
		}
		let (status, intervention, reason) = match active.verification() {
			PilotVerificationOutcome::PendingPilot => (PilotGateStatus::Sampling, None, None),
			PilotVerificationOutcome::RepairableFailure { reason, .. } => {
				(PilotGateStatus::Sampling, None, Some(reason))
			}
			PilotVerificationOutcome::Unverifiable { .. } => {
				(PilotGateStatus::Unverifiable, None, None)
			}
			PilotVerificationOutcome::InterventionRequired { reason } => (
				PilotGateStatus::Intervention,
				Some(reason),
				active.last_failure.clone(),
			),
			PilotVerificationOutcome::Verified { .. } => (PilotGateStatus::Verified, None, None),
			PilotVerificationOutcome::ExplicitWaiver { reason, .. } => {
				(PilotGateStatus::Waived, None, Some(reason))
			}
		};
		Some(PilotGateView {
			status,
			epoch: active.epoch,
			sample_item: self.sample_item().map(str::to_owned),
			repair_attempts_used: active.repair_attempts_used,
			max_repair_attempts: active.config.max_repair_attempts,
			deadline_at: active.window.map(|window| window.deadline_at),
			intervention,
			reason: reason.map(|reason| reason.as_str().to_owned()),
		})
	}

	pub fn unverifiable_window(&self) -> Option<UnverifiableWindow> {
		self.active.as_ref()?.window
	}

	pub fn pending_check(&self) -> Option<&PilotCheck> {
		self.active.as_ref()?.pending_check.as_ref()
	}

	pub fn sample_item(&self) -> Option<&str> {
		let sample = self.active.as_ref()?.sample.as_ref()?;
		Some(&sample.item_id)
	}

	pub fn sample_progress(&self) -> Option<SampleProgress> {
		let sample = self.active.as_ref()?.sample.as_ref()?;
		Some(match &sample.phase {
			SamplePhase::Waiting => SampleProgress::Waiting,
			SamplePhase::Running { attempt_id } => SampleProgress::Running(*attempt_id),
			SamplePhase::Finished { attempt_id, .. } => SampleProgress::Finished(*attempt_id),
		})
	}

	/// The delivered result of the current sample, once the host recorded it.
	pub fn sample_delivery(&self) -> Option<&PilotDelivery> {
		self.active.as_ref()?.delivery()
	}

	pub fn verifier_item(&self) -> Option<&str> {
		self.active.as_ref()?.sample.as_ref()?.verifier.as_deref()
	}

	/// When the host sends one [`PilotGateInput::QueueChanged`] even if nothing
	/// else happens. A time that has passed needs no second one.
	pub fn next_deadline(&self) -> Option<DateTime<Utc>> {
		let active = self.active.as_ref()?;
		if self.closed || active.intervention.is_some() {
			return None;
		}
		active.window.map(|window| window.deadline_at)
	}

	pub fn role(&self, item_id: &str) -> DispatchRole {
		if self.sample_item() == Some(item_id) {
			DispatchRole::PilotSample
		} else if self.verifier_item() == Some(item_id) {
			DispatchRole::PilotVerifierConsumer
		} else {
			DispatchRole::BulkItem
		}
	}

	/// Evaluate one item. Dispatch, readmission, Breaker resume and cross-queue
	/// Pass all use this.
	pub fn admission(
		&self,
		item_id: &str,
		conditions: QueueConditions,
		now: DateTime<Utc>,
	) -> QueueAdmissionDecision {
		let verification = self
			.verification()
			.unwrap_or(PilotVerificationOutcome::PendingPilot);
		self.admission_given(&verification, item_id, conditions, now)
	}

	fn admission_given(
		&self,
		verification: &PilotVerificationOutcome,
		item_id: &str,
		mut conditions: QueueConditions,
		now: DateTime<Utc>,
	) -> QueueAdmissionDecision {
		conditions.closed |= self.closed;
		evaluate_queue_admission(
			&QueueAdmissionInput {
				queue: &self.queue,
				item_id,
				role: self.role(item_id),
				conditions,
				cumulative_submitted_items: self.cumulative_submitted_items(),
				gate: self.active.as_ref().map(|active| ActiveGateInput {
					config: active.config,
					endpoints: &active.endpoints,
					config_generation: active.config_generation,
					delivery: active.delivery(),
					verification,
				}),
			},
			now,
		)
	}

	/// The first of `waiting` that may start. The scheduler and the journal both
	/// ask here, so one never picks an item the other refuses.
	pub fn next_admitted<'w>(
		&self,
		waiting: &'w [String],
		breaker_held: bool,
		now: DateTime<Utc>,
	) -> Option<&'w str> {
		let verification = self
			.verification()
			.unwrap_or(PilotVerificationOutcome::PendingPilot);
		let conditions = QueueConditions {
			breaker_held,
			..QueueConditions::default()
		};
		waiting
			.iter()
			.find(|item| {
				matches!(
					self.admission_given(&verification, item, conditions, now),
					QueueAdmissionDecision::Admit(_)
				)
			})
			.map(String::as_str)
	}

	/// Decide one input. `waiting` lists the items that wait for nothing of
	/// their own, such as an unresolved taint, in dispatch order and as they are
	/// *after* the input. A Breaker Hold does not shorten the list: it stops the
	/// whole queue and ends without the gate.
	pub fn decide(
		&self,
		input: &PilotGateInput,
		waiting: &[String],
		now: DateTime<Utc>,
	) -> std::result::Result<Vec<PilotGateEvent>, GateRefusal> {
		if self.closed {
			return match input {
				PilotGateInput::QueueClosed => Ok(Vec::new()),
				_ => Err(GateRefusal::Closed),
			};
		}
		// A late reply cannot win the race against the absolute deadline.
		if self.awaits_proof()
			&& self.active.as_ref().is_some_and(|a| a.deadline_passed(now))
			&& matches!(
				input,
				PilotGateInput::StartCheck
					| PilotGateInput::ConcludeCheck { .. }
					| PilotGateInput::QueueChanged
			) {
			return Ok(vec![PilotGateEvent::InterventionRaised {
				reason: PilotInterventionReason::UnverifiableDeadlineExceeded,
			}]);
		}
		let mut step = Step {
			gate: self.clone(),
			events: Vec::new(),
		};
		for event in self.direct_events(input, waiting, now)? {
			step.emit(event);
		}
		step.keep_moving(waiting, now);
		Ok(step.events)
	}

	/// The events the input itself causes, before the gate looks for the next
	/// sample.
	fn direct_events(
		&self,
		input: &PilotGateInput,
		waiting: &[String],
		now: DateTime<Utc>,
	) -> std::result::Result<Vec<PilotGateEvent>, GateRefusal> {
		let active = self.active.as_ref();
		let sample = active.and_then(|active| active.sample.as_ref());
		let events = match input {
			PilotGateInput::WaveAccepted { wave, items } => match self.waves.get(wave) {
				Some(known) if known == items => vec![],
				Some(_) => return Err(GateRefusal::Conflict),
				None => vec![PilotGateEvent::WaveAccepted {
					wave: wave.clone(),
					items: *items,
				}],
			},
			PilotGateInput::Activate { config, endpoints } => match active {
				Some(active) if active.config == *config && active.endpoints == *endpoints => {
					vec![]
				}
				Some(_) => return Err(GateRefusal::AlreadyActivated),
				None if !config.is_valid() => return Err(GateRefusal::Invalid),
				None => vec![PilotGateEvent::PilotGateActivated {
					config: *config,
					endpoints: endpoints.clone(),
				}],
			},
			PilotGateInput::Reconfigure {
				expected_generation,
				config,
				endpoints,
			} => {
				let active = active.ok_or(GateRefusal::NotActivated)?;
				if active.config_generation != *expected_generation {
					return Err(GateRefusal::Stale);
				}
				if !config.is_valid() {
					return Err(GateRefusal::Invalid);
				}
				if active.config == *config && active.endpoints == *endpoints {
					vec![]
				} else {
					vec![PilotGateEvent::Reconfigured {
						config: *config,
						endpoints: endpoints.clone(),
					}]
				}
			}
			PilotGateInput::AttemptStarted {
				item_id,
				attempt_id,
			} => match sample {
				Some(sample) if sample.item_id == *item_id => match &sample.phase {
					SamplePhase::Running {
						attempt_id: current,
					}
					| SamplePhase::Finished {
						attempt_id: current,
						..
					} if current == attempt_id => vec![],
					_ => vec![PilotGateEvent::SampleStarted {
						attempt_id: *attempt_id,
					}],
				},
				_ => vec![],
			},
			PilotGateInput::AttemptEnded {
				item_id,
				attempt_id,
				end,
			} => match sample {
				Some(sample) if sample.item_id == *item_id => {
					if sample.phase
						!= (SamplePhase::Running {
							attempt_id: *attempt_id,
						}) {
						return Err(GateRefusal::Stale);
					}
					vec![match end {
						AttemptEnd::Succeeded => PilotGateEvent::SampleSucceeded,
						AttemptEnd::Failed { reason } => PilotGateEvent::SampleFailed {
							reason: reason.clone(),
						},
						AttemptEnd::Returned => PilotGateEvent::SampleReturned,
					}]
				}
				_ => vec![],
			},
			PilotGateInput::DeliveryRecorded(delivery) => {
				Self::delivery_events(active, sample, delivery)?
			}
			PilotGateInput::DeliverableTainted(id) => match active {
				Some(active) if !active.tainted.contains(id) => {
					vec![PilotGateEvent::DeliverableTainted(*id)]
				}
				_ => vec![],
			},
			PilotGateInput::AttemptsReopened => {
				let mut events = Vec::new();
				if active
					.is_some_and(|active| matches!(active.standing, Some(Standing::Waived { .. })))
				{
					events.push(PilotGateEvent::WaiverEnded);
				}
				// Reopened items run first, so a sample that has not started
				// gives way to them.
				if sample.is_some_and(|sample| sample.phase == SamplePhase::Waiting) {
					events.push(PilotGateEvent::SampleReleased);
				}
				events
			}
			PilotGateInput::ConsumerAuthorityRevoked => match active {
				Some(_) => vec![PilotGateEvent::ConsumerAuthorityRevoked],
				None => vec![],
			},
			PilotGateInput::DeliveryChanged => match active {
				Some(_) => vec![PilotGateEvent::DeliveryChanged],
				None => vec![],
			},
			PilotGateInput::DesignateVerifier { item_id } => {
				let sample = sample.ok_or(GateRefusal::VerifierRefused)?;
				match &sample.verifier {
					Some(verifier) if verifier == item_id => vec![],
					Some(_) => return Err(GateRefusal::VerifierRefused),
					None if sample.item_id == *item_id || !waiting.contains(item_id) => {
						return Err(GateRefusal::VerifierRefused);
					}
					None => vec![PilotGateEvent::VerifierDesignated {
						item_id: item_id.clone(),
					}],
				}
			}
			PilotGateInput::StartCheck => vec![PilotGateEvent::CheckStarted(self.next_check()?)],
			PilotGateInput::ConcludeCheck { check, finding } => {
				self.conclusion_events(check, finding, now)?
			}
			PilotGateInput::Operator {
				epoch,
				operator,
				exit,
			} => {
				let active = active.ok_or(GateRefusal::NotActivated)?;
				if !operator.may(exit)
					|| (operator.kind == GateOperatorKind::Conductor
						&& self.conductor_retries >= CONDUCTOR_RETRIES)
				{
					return Err(GateRefusal::Unauthorized);
				}
				if active.epoch != *epoch {
					return Err(GateRefusal::Stale);
				}
				vec![match exit {
					PilotExit::Retry | PilotExit::Waive { .. } if active.intervention.is_none() => {
						return Err(GateRefusal::NoIntervention);
					}
					PilotExit::Retry => PilotGateEvent::RetryDecided {
						operator: operator.clone(),
					},
					PilotExit::Waive { reason } => PilotGateEvent::WaiverGranted {
						waived_by: operator.subject.clone(),
						reason: reason.clone(),
					},
					PilotExit::Close => PilotGateEvent::QueueClosed,
				}]
			}
			PilotGateInput::QueueChanged => vec![],
			PilotGateInput::QueueClosed => vec![PilotGateEvent::QueueClosed],
		};
		Ok(events)
	}

	fn delivery_events(
		active: Option<&ActiveGate>,
		sample: Option<&PilotSample>,
		delivery: &PilotDelivery,
	) -> std::result::Result<Vec<PilotGateEvent>, GateRefusal> {
		let (Some(active), Some(sample)) = (active, sample) else {
			return Ok(vec![]);
		};
		if sample.item_id != delivery.item_id {
			return Ok(vec![]);
		}
		let SamplePhase::Finished {
			attempt_id,
			delivery: known,
		} = &sample.phase
		else {
			return Err(GateRefusal::Stale);
		};
		if *attempt_id != delivery.attempt_id {
			return Err(GateRefusal::Stale);
		}
		if let Some(known) = known {
			if known == delivery {
				return Ok(vec![]);
			}
			if delivery.delivery_version < known.delivery_version {
				return Err(GateRefusal::Stale);
			}
			if delivery.delivery_version == known.delivery_version {
				return Err(GateRefusal::Conflict);
			}
		}
		let mut events = vec![PilotGateEvent::SampleDelivered(delivery.clone())];
		if active.tainted.contains(&delivery.deliverable_id) {
			events.push(PilotGateEvent::SampleReleased);
		}
		Ok(events)
	}

	/// The check to start now. Reading does not take an item slot.
	fn next_check(&self) -> std::result::Result<PilotCheck, GateRefusal> {
		let active = self.active.as_ref().ok_or(GateRefusal::NotActivated)?;
		if !self.awaits_proof() || active.pending_check.is_some() {
			return Err(GateRefusal::CheckNotReady);
		}
		let Some(PilotSample {
			item_id,
			phase: SamplePhase::Finished {
				attempt_id,
				delivery,
			},
			..
		}) = &active.sample
		else {
			return Err(GateRefusal::CheckNotReady);
		};
		Ok(PilotCheck {
			sequence: active.check_sequence + 1,
			route: PilotRoute {
				queue: self.queue.clone(),
				endpoints: active.endpoints.clone(),
				config_generation: active.config_generation,
			},
			item_id: item_id.clone(),
			attempt_id: *attempt_id,
			delivery: delivery.clone(),
		})
	}

	fn conclusion_events(
		&self,
		check: &PilotCheck,
		finding: &CheckFinding,
		now: DateTime<Utc>,
	) -> std::result::Result<Vec<PilotGateEvent>, GateRefusal> {
		let active = self.active.as_ref().ok_or(GateRefusal::NotActivated)?;
		if active.pending_check.as_ref() != Some(check) {
			return match &active.last_conclusion {
				Some((last, known)) if last == check && known == finding => Ok(vec![]),
				Some((last, _)) if last == check => Err(GateRefusal::Conflict),
				_ => Err(GateRefusal::Stale),
			};
		}
		let meaning = match finding {
			CheckFinding::Read {
				observed,
				authority,
				source,
				places,
			} => {
				let delivery = check.delivery.as_ref().ok_or(GateRefusal::Invalid)?;
				let receipt = ConsumerReceipt::new(
					PilotBinding {
						route: check.route.clone(),
						delivery: delivery.clone(),
					},
					authority.clone(),
					now,
				)
				.map_err(|_| GateRefusal::Unauthorized)?;
				let verified_files = matches!(source, ProofSource::Run { .. })
					&& places.as_ref().is_some_and(|p| {
						!p.expected.is_empty()
							&& p.expected.keys().all(|path| !path.trim().is_empty())
							&& p.expected == p.observed
					});
				if check.route.endpoints.requires_files() && !verified_files {
					PilotGateEvent::SampleFailed {
						reason: NonEmptyReason::parse(
							"Verify each delivered file at its destination under consumer authority.",
						)
						.map_err(|_| GateRefusal::Invalid)?,
					}
				} else if *observed == delivery.digest {
					PilotGateEvent::ClearanceGranted(receipt)
				} else {
					PilotGateEvent::SampleFailed {
						reason: NonEmptyReason::parse(
							"The consumer read content with another digest.",
						)
						.map_err(|_| GateRefusal::Invalid)?,
					}
				}
			}
			CheckFinding::Missing { reason } => PilotGateEvent::SampleFailed {
				reason: reason.clone(),
			},
			CheckFinding::Unverifiable { reason } => PilotGateEvent::SampleUnverifiable {
				reason: *reason,
				window: active.window.unwrap_or_else(|| UnverifiableWindow {
					first_observed_at: now,
					deadline_at: active.config.deadline_from(now),
				}),
			},
		};
		Ok(vec![
			PilotGateEvent::CheckConcluded {
				check: check.clone(),
				finding: finding.clone(),
			},
			meaning,
		])
	}

	/// The queue itself closed. That is journaled as a change of the queue, so
	/// the gate follows it without an event of its own.
	pub(crate) fn close(&mut self) {
		self.closed = true;
	}

	/// Whether bulk items wait for a sample's proof.
	fn awaits_proof(&self) -> bool {
		!self.closed
			&& self.active.as_ref().is_some_and(|active| {
				active.standing.is_none()
					&& active.intervention.is_none()
					&& self.cumulative_submitted_items() > active.config.bulk_threshold
			})
	}

	fn active_mut(&mut self) -> Result<&mut ActiveGate> {
		self.active
			.as_mut()
			.ok_or_else(|| Error::Invalid("Pilot Gate event before its activation".into()))
	}

	/// Apply one journaled event. An event that cannot follow the current state
	/// is an error, because the journal is then not this gate's.
	pub fn apply(&mut self, event: &PilotGateEvent) -> Result<()> {
		let no_sample = || Error::Invalid("Pilot Gate event without a pilot sample".into());
		match event {
			PilotGateEvent::WaveAccepted { wave, items } => {
				self.waves.insert(wave.clone(), *items);
			}
			PilotGateEvent::PilotGateActivated { config, endpoints } => {
				if self.active.is_some() {
					return Err(Error::Invalid("Pilot Gate activated twice".into()));
				}
				self.active = Some(ActiveGate {
					config: *config,
					endpoints: endpoints.clone(),
					config_generation: 1,
					epoch: 1,
					sample: None,
					check_sequence: 0,
					pending_check: None,
					last_conclusion: None,
					recheck: None,
					repair_attempts_used: 0,
					last_failure: None,
					window: None,
					standing: None,
					intervention: None,
					tainted: BTreeSet::new(),
				});
			}
			PilotGateEvent::Reconfigured { config, endpoints } => {
				let active = self.active_mut()?;
				active.invalidate_route();
				active.config = *config;
				active.endpoints = endpoints.clone();
				active.config_generation += 1;
			}
			PilotGateEvent::SampleDesignated { item_id } => {
				self.active_mut()?.sample = Some(PilotSample {
					item_id: item_id.clone(),
					verifier: None,
					phase: SamplePhase::Waiting,
				});
			}
			PilotGateEvent::SampleReleased => self.active_mut()?.release_sample(),
			PilotGateEvent::VerifierDesignated { item_id } => {
				let sample = self.active_mut()?.sample.as_mut().ok_or_else(no_sample)?;
				sample.verifier = Some(item_id.clone());
			}
			PilotGateEvent::SampleStarted { attempt_id } => {
				let active = self.active_mut()?;
				active.void_proof();
				active.sample.as_mut().ok_or_else(no_sample)?.phase = SamplePhase::Running {
					attempt_id: *attempt_id,
				};
			}
			PilotGateEvent::SampleReturned => {
				let sample = self.active_mut()?.sample.as_mut().ok_or_else(no_sample)?;
				sample.phase = SamplePhase::Waiting;
			}
			PilotGateEvent::SampleSucceeded => {
				let sample = self.active_mut()?.sample.as_mut().ok_or_else(no_sample)?;
				let SamplePhase::Running { attempt_id } = sample.phase else {
					return Err(Error::Invalid(
						"Pilot sample succeeded without running".into(),
					));
				};
				sample.phase = SamplePhase::Finished {
					attempt_id,
					delivery: None,
				};
			}
			PilotGateEvent::SampleFailed { reason } => {
				let active = self.active_mut()?;
				active.release_sample();
				active.repair_attempts_used = active.repair_attempts_used.saturating_add(1);
				active.last_failure = Some(reason.clone());
			}
			PilotGateEvent::SampleDelivered(delivery) => {
				let active = self.active_mut()?;
				active.void_proof();
				active.sample.as_mut().ok_or_else(no_sample)?.phase = SamplePhase::Finished {
					attempt_id: delivery.attempt_id,
					delivery: Some(delivery.clone()),
				};
			}
			PilotGateEvent::DeliverableTainted(id) => {
				let active = self.active_mut()?;
				active.tainted.insert(*id);
				if active
					.delivery()
					.is_some_and(|delivery| delivery.deliverable_id == *id)
				{
					active.release_sample();
				}
			}
			PilotGateEvent::ConsumerAuthorityRevoked | PilotGateEvent::DeliveryChanged => {
				self.active_mut()?.void_proof();
			}
			PilotGateEvent::CheckStarted(check) => {
				let active = self.active_mut()?;
				if check.sequence <= active.check_sequence {
					return Err(Error::Invalid("Pilot check sequence must increase".into()));
				}
				active.check_sequence = check.sequence;
				active.pending_check = Some(check.clone());
			}
			PilotGateEvent::CheckConcluded { check, finding } => {
				let active = self.active_mut()?;
				active.pending_check = None;
				active.recheck = None;
				active.last_conclusion = Some((check.clone(), finding.clone()));
			}
			PilotGateEvent::ClearanceGranted(receipt) => {
				let active = self.active_mut()?;
				active.standing = Some(Standing::Verified(Box::new(receipt.clone())));
				active.window = None;
			}
			PilotGateEvent::SampleUnverifiable { reason, window } => {
				let active = self.active_mut()?;
				active.recheck = Some(*reason);
				active.window = Some(*window);
			}
			PilotGateEvent::InterventionRaised { reason } => {
				let active = self.active_mut()?;
				active.release_sample();
				active.intervention = Some(*reason);
				active.epoch += 1;
			}
			PilotGateEvent::WaiverGranted { waived_by, reason } => {
				let active = self.active_mut()?;
				active.begin_round();
				active.standing = Some(Standing::Waived {
					waived_by: waived_by.clone(),
					reason: reason.clone(),
				});
			}
			PilotGateEvent::WaiverEnded => {
				let active = self.active_mut()?;
				active.standing = None;
				active.epoch += 1;
			}
			PilotGateEvent::RetryGranted | PilotGateEvent::RetryDecided { .. } => {
				self.active_mut()?.begin_round();
				if !matches!(event,PilotGateEvent::RetryDecided {operator} if operator.kind==GateOperatorKind::Person)
				{
					self.conductor_retries = self.conductor_retries.saturating_add(1);
				}
			}
			PilotGateEvent::QueueClosed => self.closed = true,
		}
		Ok(())
	}
}

/// One decision in progress: the state its events so far lead to.
struct Step {
	gate: PilotGate,
	events: Vec<PilotGateEvent>,
}

impl Step {
	fn emit(&mut self, event: PilotGateEvent) {
		self.gate
			.apply(&event)
			.expect("an event decided from this state applies to it");
		self.events.push(event);
	}

	/// Leave no item waiting for a pilot that cannot end. An item waits only
	/// while a sample is live, so replace one that is gone, or hand over to an
	/// operator when the repair budget or the deadline is used up.
	fn keep_moving(&mut self, waiting: &[String], now: DateTime<Utc>) {
		if !self.gate.awaits_proof() {
			return;
		}
		// A sample that has not started and cannot start holds everybody up.
		let blocked = self.active().sample.as_ref().is_some_and(|sample| {
			sample.phase == SamplePhase::Waiting && !waiting.contains(&sample.item_id)
		});
		if blocked {
			self.emit(PilotGateEvent::SampleReleased);
		}
		// Even the last running sample can have an outstanding check.
		if self.active().deadline_passed(now) {
			self.emit(PilotGateEvent::InterventionRaised {
				reason: PilotInterventionReason::UnverifiableDeadlineExceeded,
			});
			return;
		}
		let Some(next) = waiting.first() else {
			return;
		};
		let active = self.active();
		let event = match &active.sample {
			None if active.repair_attempts_used >= active.config.max_repair_attempts => {
				PilotGateEvent::InterventionRaised {
					reason: PilotInterventionReason::RepairBudgetExhausted,
				}
			}
			None => PilotGateEvent::SampleDesignated {
				item_id: next.clone(),
			},
			Some(_) => return,
		};
		self.emit(event);
	}

	fn active(&self) -> &ActiveGate {
		self.gate
			.active
			.as_ref()
			.expect("awaits_proof requires an activated gate")
	}
}
