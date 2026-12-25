//! Pure state machine for durable Activation (`Obligation`) delivery (ADR 0228 §1.1).
//!
//! Enforces single active execution authority per Run (ADR 0123, ADR 0167):
//! - Only a `Pending` obligation may transition to `Claimed`.
//! - `Settled` is absorbing (terminal).
//! - Republication returns a `Deferred` or expired `Claimed` obligation to
//!   `Pending` and increments `publication_epoch` only when replacing a
//!   previously published broker message that vanished from the stream.
//! - Stream-view monotonicity prevents stale publishers from replacing messages
//!   recorded against a newer stream.
use crate::{
	Error, Result,
	run_state::{ActivationTrigger, SchedulingContract},
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Lifecycle state of one row in `run_activations`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObligationState {
	Pending,
	Claimed,
	Deferred,
	Settled,
}

impl ObligationState {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Pending => "pending",
			Self::Claimed => "claimed",
			Self::Deferred => "deferred",
			Self::Settled => "settled",
		}
	}

	pub fn parse(value: &str) -> Result<Self> {
		match value {
			"pending" => Ok(Self::Pending),
			"claimed" => Ok(Self::Claimed),
			"deferred" => Ok(Self::Deferred),
			"settled" => Ok(Self::Settled),
			other => Err(Error::Invalid(format!("unknown obligation state: {other}"))),
		}
	}

	/// A delivery that finds its obligation claimed, settled, or deferred was
	/// already judged (ADR 0167).
	pub const fn is_recorded(self) -> bool {
		matches!(self, Self::Settled | Self::Claimed | Self::Deferred)
	}

	pub const fn is_terminal(self) -> bool {
		matches!(self, Self::Settled)
	}
}

/// How a worker claimed an obligation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimSource {
	Notification,
	Recovery,
}

impl ClaimSource {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::Notification => "notification",
			Self::Recovery => "recovery",
		}
	}

	pub fn parse(value: &str) -> Result<Self> {
		match value {
			"notification" => Ok(Self::Notification),
			"recovery" => Ok(Self::Recovery),
			other => Err(Error::Invalid(format!("unknown claim source: {other}"))),
		}
	}
}

/// Why an obligation settled without launching execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SettleReason {
	RunRemoved,
	Terminal,
	NewerTransition,
}

impl SettleReason {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::RunRemoved => "run_removed",
			Self::Terminal => "terminal",
			Self::NewerTransition => "newer_transition",
		}
	}

	pub const fn disposition(self) -> Disposition {
		match self {
			Self::RunRemoved => Disposition::RunRemoved,
			Self::Terminal => Disposition::Terminal,
			Self::NewerTransition => Disposition::NewerTransition,
		}
	}
}

/// Why an obligation was deferred for a later attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeferReason {
	SchedulingWait,
	CapabilityMismatch,
	OutageHold,
}

impl DeferReason {
	pub const fn disposition(self) -> Disposition {
		match self {
			Self::SchedulingWait => Disposition::OwnerDeadlineOrUnblock,
			Self::CapabilityMismatch => Disposition::CapabilityMismatch,
			Self::OutageHold => Disposition::OutageHold,
		}
	}
}

/// Persisted disposition matching `run_activations.disposition`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
	LeaseCommitted,
	OwnerDeadlineOrUnblock,
	RunRemoved,
	Terminal,
	NewerTransition,
	CapabilityMismatch,
	OutageHold,
}

impl Disposition {
	pub const fn as_str(self) -> &'static str {
		match self {
			Self::LeaseCommitted => "lease_committed",
			Self::OwnerDeadlineOrUnblock => "owner_deadline_or_unblock",
			Self::RunRemoved => "run_removed",
			Self::Terminal => "terminal",
			Self::NewerTransition => "newer_transition",
			Self::CapabilityMismatch => "capability_mismatch",
			Self::OutageHold => "outage_hold",
		}
	}
}

/// Broker stream metadata used to detect missing or purged messages (ADR 0167).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamView {
	pub created: DateTime<Utc>,
	pub first_sequence: u64,
}

/// Publication bookkeeping fields for an obligation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicationState {
	pub epoch: i64,
	pub published_at: Option<DateTime<Utc>>,
	pub published_seq: Option<u64>,
	pub published_stream: Option<DateTime<Utc>>,
	pub publish_token: Option<Uuid>,
	pub publish_until: Option<DateTime<Utc>>,
}

impl PublicationState {
	pub const fn initial(epoch: i64) -> Self {
		Self {
			epoch,
			published_at: None,
			published_seq: None,
			published_stream: None,
			publish_token: None,
			publish_until: None,
		}
	}

	pub fn clear(&mut self, increment_epoch: bool) {
		if increment_epoch {
			self.epoch = self.epoch.saturating_add(1);
		}
		self.published_at = None;
		self.published_seq = None;
		self.published_stream = None;
		self.publish_token = None;
		self.publish_until = None;
	}

	/// True when the previously recorded broker message is gone from `stream`.
	/// Messages recorded against a newer stream than this publisher's view are
	/// left alone so stale views cannot oscillate publications.
	pub fn message_missing(&self, stream: StreamView) -> bool {
		if self.published_at.is_none() {
			return false;
		}
		match (self.published_stream, self.published_seq) {
			(None, _) | (_, None) => true,
			(Some(recorded_stream), Some(recorded_seq)) => {
				recorded_stream < stream.created
					|| (recorded_stream == stream.created && recorded_seq < stream.first_sequence)
			}
		}
	}

	pub fn needs_publication(
		&self,
		state: ObligationState,
		due_at: Option<DateTime<Utc>>,
		now: DateTime<Utc>,
		stream: Option<StreamView>,
	) -> bool {
		if !matches!(state, ObligationState::Pending | ObligationState::Deferred) {
			return false;
		}
		if self.publish_until.is_some_and(|until| until > now) {
			return false;
		}
		if self.published_at.is_none() && due_at.is_some_and(|at| at <= now) {
			return true;
		}
		state == ObligationState::Pending && stream.is_some_and(|view| self.message_missing(view))
	}
}

/// Canonical state of one Activation obligation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObligationSlot {
	pub id: Uuid,
	pub generation: i64,
	pub run_id: Uuid,
	pub run_revision: i64,
	pub state: ObligationState,
	pub due_at: Option<DateTime<Utc>>,
	pub lease_token: Option<Uuid>,
	pub claim_source: Option<ClaimSource>,
	pub disposition: Option<Disposition>,
	pub publication: PublicationState,
}

impl ObligationSlot {
	pub fn new_pending(
		id: Uuid,
		generation: i64,
		run_id: Uuid,
		run_revision: i64,
		now: DateTime<Utc>,
	) -> Self {
		Self {
			id,
			generation,
			run_id,
			run_revision,
			state: ObligationState::Pending,
			due_at: Some(now),
			lease_token: None,
			claim_source: None,
			disposition: None,
			publication: PublicationState::initial(1),
		}
	}

	/// True when this obligation currently grants active execution authority to `token`.
	pub fn holds_authority(&self, token: Uuid) -> bool {
		self.state == ObligationState::Claimed && self.lease_token == Some(token)
	}
}

/// Events handled by [`next`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObligationEvent {
	/// Check whether a Run delivery should settle this obligation before attempting claim.
	EvaluateRun {
		run_exists: bool,
		run_terminal: bool,
		run_revision: i64,
		has_newer_transition: bool,
	},
	/// Grant active execution authority to one worker token.
	Claim {
		token: Uuid,
		run_revision: i64,
		lease_until: DateTime<Utc>,
		source: ClaimSource,
	},
	/// Defer delivery until `due_at` (or indefinitely until an external wake when `None`).
	Defer {
		reason: DeferReason,
		due_at: Option<DateTime<Utc>>,
	},
	/// Permanently settle this obligation.
	Settle { reason: SettleReason },
	/// Reconcile a `Claimed` obligation whose `due_at` (lease deadline) elapsed.
	ReconcileClaim {
		owner_still_matches: bool,
		lease_live: bool,
		lease_until: Option<DateTime<Utc>>,
	},
	/// Reserve a row for broker publication.
	PreparePublication {
		token: Uuid,
		publish_until: DateTime<Utc>,
		stream: Option<StreamView>,
	},
	/// Record broker acknowledgement for the matching token and epoch.
	RecordPublished {
		token: Uuid,
		epoch: i64,
		sequence: u64,
		stream_created: Option<DateTime<Utc>>,
	},
}

/// Explicit typed effects returned alongside the updated [`ObligationSlot`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ObligationEffects {
	pub settled: Option<SettleReason>,
	pub deferred: Option<DeferReason>,
	pub claimed: Option<(Uuid, ClaimSource)>,
	pub publish_to_broker: bool,
	pub clear_publication: bool,
	pub increment_epoch: bool,
	pub ack_recorded: bool,
}

/// Result of one pure Activation transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObligationTransition {
	pub slot: ObligationSlot,
	pub effects: ObligationEffects,
}

/// Result of translating PR 2's [`SchedulingContract`] into an Activation decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SchedulingDecision {
	ClaimableNow,
	DeferUntil(Option<DateTime<Utc>>),
	CheckTrigger(ActivationTrigger),
	CardWriterOwned { request_id: Uuid },
}

/// Connect PR 2's [`SchedulingContract`] to Activation delivery semantics:
/// Run decides *when* it can resume; Activation delivers runnable responsibility
/// without claiming Runs owned by Card Writer or paused without cancellation.
pub fn evaluate_scheduling(
	scheduling: &SchedulingContract,
	now: DateTime<Utc>,
	run_cancelled: bool,
) -> SchedulingDecision {
	match scheduling {
		SchedulingContract::CardWriter { request_id } => SchedulingDecision::CardWriterOwned {
			request_id: *request_id,
		},
		SchedulingContract::None => {
			if run_cancelled {
				SchedulingDecision::ClaimableNow
			} else {
				SchedulingDecision::DeferUntil(None)
			}
		}
		SchedulingContract::WorkerNow => SchedulingDecision::ClaimableNow,
		SchedulingContract::Deadline { wake_at } => {
			if *wake_at <= now || run_cancelled {
				SchedulingDecision::ClaimableNow
			} else {
				SchedulingDecision::DeferUntil(Some(*wake_at))
			}
		}
		SchedulingContract::Activation(trigger) => {
			if run_cancelled {
				SchedulingDecision::ClaimableNow
			} else {
				SchedulingDecision::CheckTrigger(trigger.clone())
			}
		}
	}
}

/// Pure transition function for an Activation obligation.
pub fn next(
	mut slot: ObligationSlot,
	event: ObligationEvent,
	now: DateTime<Utc>,
) -> Result<ObligationTransition> {
	let mut effects = ObligationEffects::default();
	match event {
		ObligationEvent::EvaluateRun {
			run_exists,
			run_terminal,
			run_revision,
			has_newer_transition,
		} => {
			if slot.state.is_terminal() {
				return Err(Error::Conflict("obligation already settled".into()));
			}
			let settle = if !run_exists {
				Some(SettleReason::RunRemoved)
			} else if run_terminal {
				Some(SettleReason::Terminal)
			} else if run_revision > slot.run_revision && has_newer_transition {
				Some(SettleReason::NewerTransition)
			} else {
				None
			};
			if let Some(reason) = settle {
				settle_slot(&mut slot, &mut effects, reason);
			}
		}
		ObligationEvent::Claim {
			token,
			run_revision,
			lease_until,
			source,
		} => {
			if slot.state != ObligationState::Pending {
				return Err(Error::Conflict(format!(
					"cannot claim obligation in state {}",
					slot.state.as_str()
				)));
			}
			if source == ClaimSource::Notification {
				slot.run_revision = run_revision;
			}
			slot.state = ObligationState::Claimed;
			slot.lease_token = Some(token);
			slot.claim_source = Some(source);
			slot.due_at = Some(lease_until);
			slot.disposition = Some(Disposition::LeaseCommitted);
			effects.claimed = Some((token, source));
		}
		ObligationEvent::Defer { reason, due_at } => {
			if !matches!(
				slot.state,
				ObligationState::Pending | ObligationState::Deferred
			) {
				return Err(Error::Conflict(format!(
					"cannot defer obligation in state {}",
					slot.state.as_str()
				)));
			}
			slot.state = ObligationState::Deferred;
			slot.due_at = due_at;
			slot.lease_token = None;
			slot.disposition = Some(reason.disposition());
			slot.publication.clear(true);
			effects.deferred = Some(reason);
			effects.clear_publication = true;
			effects.increment_epoch = true;
		}
		ObligationEvent::Settle { reason } => {
			if slot.state.is_terminal() {
				return Err(Error::Conflict("obligation already settled".into()));
			}
			settle_slot(&mut slot, &mut effects, reason);
		}
		ObligationEvent::ReconcileClaim {
			owner_still_matches,
			lease_live,
			lease_until,
		} => {
			if slot.state != ObligationState::Claimed {
				return Err(Error::Conflict(format!(
					"cannot reconcile claim in state {}",
					slot.state.as_str()
				)));
			}
			slot.publication.clear(true);
			effects.clear_publication = true;
			effects.increment_epoch = true;
			if !owner_still_matches {
				settle_slot(&mut slot, &mut effects, SettleReason::NewerTransition);
			} else if lease_live {
				slot.due_at = Some(lease_until.map_or(now, |until| until.max(now)));
			} else {
				slot.state = ObligationState::Pending;
				slot.due_at = Some(now);
				slot.lease_token = None;
			}
		}
		ObligationEvent::PreparePublication {
			token,
			publish_until,
			stream,
		} => {
			if !slot
				.publication
				.needs_publication(slot.state, slot.due_at, now, stream)
			{
				return Ok(ObligationTransition { slot, effects });
			}
			let replacing = slot.publication.published_at.is_some();
			slot.state = ObligationState::Pending;
			slot.publication.clear(replacing);
			slot.publication.publish_token = Some(token);
			slot.publication.publish_until = Some(publish_until);
			effects.publish_to_broker = true;
			effects.clear_publication = true;
			effects.increment_epoch = replacing;
		}
		ObligationEvent::RecordPublished {
			token,
			epoch,
			sequence,
			stream_created,
		} => {
			if slot.state != ObligationState::Pending
				|| slot.publication.publish_token != Some(token)
				|| slot.publication.epoch != epoch
			{
				return Err(Error::Conflict(
					"stale or mismatched publication acknowledgement".into(),
				));
			}
			slot.publication.published_at = Some(now);
			slot.publication.published_seq = Some(sequence);
			slot.publication.published_stream = stream_created;
			slot.publication.publish_until = None;
			effects.ack_recorded = true;
		}
	}
	Ok(ObligationTransition { slot, effects })
}

fn settle_slot(slot: &mut ObligationSlot, effects: &mut ObligationEffects, reason: SettleReason) {
	slot.state = ObligationState::Settled;
	slot.due_at = None;
	slot.lease_token = None;
	slot.disposition = Some(reason.disposition());
	slot.publication.clear(false);
	effects.settled = Some(reason);
	effects.clear_publication = true;
}
