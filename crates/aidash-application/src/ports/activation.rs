//! Native scopes retain visibility, row-lock ordering and atomic handoff writes.
use crate::{OutsideTx, Result};
use aidash_domain::{
	Run, RunMetadata, RunState,
	activation::{Envelope, Obligation, QuarantineReason},
	run_state::{PersistedCapability, RawRun},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::sync::Arc;
use uuid::Uuid;

pub type RecoveryCursor = Option<(DateTime<Utc>, Uuid)>;
/// Primary-key cursor for the independent 60-second safety-net `WAITING` audit scan (ADR 0257).
pub type AuditCursor = Option<Uuid>;

/// Earliest future deadline sources observed after an empty recovery pass (ADR 0257).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WakeDeadlines {
	pub next_wake_at: Option<DateTime<Utc>>,
	pub activation_due_at: Option<DateTime<Utc>>,
	pub lease_until: Option<DateTime<Utc>>,
}

impl WakeDeadlines {
	pub fn earliest(self) -> Option<DateTime<Utc>> {
		[self.next_wake_at, self.activation_due_at, self.lease_until]
			.into_iter()
			.flatten()
			.min()
	}

	pub fn merge(&mut self, other: Self) {
		for (slot, candidate) in [
			(&mut self.next_wake_at, other.next_wake_at),
			(&mut self.activation_due_at, other.activation_due_at),
			(&mut self.lease_until, other.lease_until),
		] {
			if let Some(at) = candidate {
				*slot = Some(slot.map_or(at, |existing| existing.min(at)));
			}
		}
	}
}

/// Result of one recovery pass for bounded idle sleeping (ADR 0257).
#[derive(Debug)]
pub enum RecoveryOutcome {
	Claimed(Box<Run>, Uuid),
	Idle {
		now: DateTime<Utc>,
		deadlines: WakeDeadlines,
		/// True when due candidates existed but could not be claimed right now
		/// (contention, capability gap, repair-only progress, or busy discovery).
		unclaimable_due: bool,
	},
}

/// Minimal candidate identity returned by Phase 1 READ ONLY discovery (ADR 0257).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CandidateRef {
	pub id: Uuid,
	pub revision: i64,
	pub updated_at: DateTime<Utc>,
}

/// Output of one Phase 1 READ ONLY discovery pass (ADR 0257).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiscoveryBatch {
	pub candidates: Vec<CandidateRef>,
	/// Database timestamp at which this discovery snapshot was evaluated.
	pub now: DateTime<Utc>,
	/// Earliest future wake instant when no candidate is due immediately.
	pub next_wake_at: Option<DateTime<Utc>>,
	/// Individual future deadline sources for bounded idle sleeping.
	pub deadlines: WakeDeadlines,
	pub next_cursor: RecoveryCursor,
	/// When the walk over the line that offered these candidates began at its front.
	/// A resumed pass keeps it even after a claim rewinds the cursor (#1860).
	pub round: DateTime<Utc>,
	/// The last page read was full, so candidates may follow it.
	pub more: bool,
	/// Rows admitted by Phase 1 SQL pre-filter but skipped as not due by domain `due()`.
	pub false_positives: u64,
}

/// Output of one bounded safety-net `WAITING` audit page (ADR 0257 §2.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WaitingAuditBatch {
	pub candidates: Vec<CandidateRef>,
	pub next_cursor: AuditCursor,
	pub scanned: u64,
	/// Candidates that the Phase 1 pre-filter would not have offered: a wake
	/// producer omitted them.
	pub missed: Vec<Uuid>,
}

/// What one page of the safety-net audit did.
pub struct AuditPass {
	pub claimed: Option<(Run, Uuid)>,
	/// The walk passed the last `WAITING` Run. Until then the next page follows
	/// without waiting for the next audit interval.
	pub complete: bool,
}

/// What one page of the missing-obligation repair did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReconcilePage {
	pub inserted: u64,
	/// Where the next page starts; `None` after the last one. Busy Runs are
	/// skipped, so `inserted` does not say whether more Runs follow.
	pub next: RecoveryCursor,
}

pub struct Approval {
	pub state: aidash_domain::capabilities::approvals::ApprovalState,
	pub expires_at: Option<DateTime<Utc>>,
}

/// Whether a Run waiting on a shared Outage may take its turn now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutageTurn {
	/// The Outage ended, the Run left it, its probe is due, it holds a release place,
	/// or the representative missed its probe.
	Now,
	/// The Run is the representative and its next probe is due at this time.
	At { due: DateTime<Utc>, kind: String },
	/// Not the Run's turn yet; keep waiting until its own safety-net `wake_at`.
	Wait { kind: String },
}

/// Read-only candidate evaluation scope for Phase 1 discovery (ADR 0257).
/// Intentionally exposes neither row locks, write operations, nor advisory locks.
#[async_trait]
pub trait DiscoveryScope: Send {
	fn capabilities(&self) -> &[PersistedCapability] {
		PersistedCapability::supported()
	}
	fn holds_recoveries(&self) -> bool {
		false
	}
	async fn now(&mut self) -> Result<DateTime<Utc>>;
	async fn lease_until(&mut self, run: Uuid) -> Result<Option<DateTime<Utc>>>;
	/// Unlocked, pre-filtered, deduplicated, fair-ordered page of at most 128 candidates.
	async fn candidates(&mut self, cursor: RecoveryCursor) -> Result<Vec<RawRun>>;
	/// Earliest future wake instant across non-terminal Runs and scheduled obligations.
	async fn earliest_future_wake(&mut self, now: DateTime<Utc>) -> Result<Option<DateTime<Utc>>>;
	/// Individual future deadline sources (`next_wake_at`, `run_activations.due_at`,
	/// `run_leases.until`) for bounded idle sleeping (ADR 0257 §3).
	async fn wake_deadlines(&mut self, now: DateTime<Utc>) -> Result<WakeDeadlines> {
		Ok(WakeDeadlines {
			next_wake_at: self.earliest_future_wake(now).await?,
			activation_due_at: None,
			lease_until: None,
		})
	}
	/// Unlocked PK-ordered page of non-paused `WAITING` Runs bypassing the
	/// candidate union pre-filter for the 60-second safety-net audit (ADR 0257 §2.4).
	async fn waiting_audit_page(&mut self, _after: AuditCursor) -> Result<Vec<RawRun>> {
		Ok(Vec::new())
	}
	/// Which of `runs` the Phase 1 pre-filter admits in this snapshot. The audit
	/// uses it to tell a due Run that recovery will reach from an omitted one.
	async fn offered(&mut self, _runs: &[Uuid]) -> Result<Vec<Uuid>> {
		Err(crate::Error::Invalid(
			"candidate pre-filter unavailable".into(),
		))
	}
	/// Unlocked placement eligibility check (never acquires advisory or row locks).
	async fn placement_eligible(
		&mut self,
		_run: Uuid,
		_space: Uuid,
		_now: DateTime<Utc>,
	) -> Result<bool> {
		Err(crate::Error::Invalid(
			"placement ordering unavailable".into(),
		))
	}
	async fn completion_review_decided(&mut self, id: Uuid) -> Result<bool>;
	async fn human_answered(&mut self, id: Uuid) -> Result<bool>;
	/// See [`SchedulingScope::input_after`].
	async fn input_after(
		&mut self,
		run: Uuid,
		seq: i64,
		filter: aidash_domain::run_input::InputWakeFilter,
	) -> Result<bool>;
	async fn operation_finished(&mut self, run: Uuid, operation: Uuid) -> Result<bool>;
	/// See [`SchedulingScope::profile_hold_resolved`].
	async fn profile_hold_resolved(
		&mut self,
		run: Uuid,
		hold_id: Uuid,
		hold_generation: u64,
	) -> Result<bool>;
	/// See [`SchedulingScope::external_agent_allowance_released`].
	async fn external_agent_allowance_released(
		&mut self,
		run: Uuid,
		operation: Uuid,
	) -> Result<Option<bool>>;
	/// See [`SchedulingScope::next_wait_event`].
	async fn next_wait_event(
		&mut self,
		run: Uuid,
		cursor: i64,
		filter: &aidash_domain::WaitFilter,
	) -> Result<Option<DateTime<Utc>>>;
	async fn approval(&mut self, id: Uuid) -> Result<Option<Approval>>;
	/// See [`SchedulingScope::outage_turn`].
	async fn outage_turn(
		&mut self,
		_run: Uuid,
		_outage_id: &str,
		_now: DateTime<Utc>,
	) -> Result<OutageTurn> {
		Ok(OutageTurn::Now)
	}
	async fn dependencies_ready(&mut self, task: Uuid) -> Result<bool>;
}

#[async_trait]
pub trait SchedulingScope: Send {
	/// The persisted-state capabilities this worker advertises when it leases.
	/// Candidate queries never return a Run that needs more unless it is cancelled, and
	/// `lease` never leases one: it hands a cancelled one to `cancel_unloadable`.
	fn capabilities(&self) -> &[PersistedCapability] {
		PersistedCapability::supported()
	}
	/// Whether this process reached the database again within the last lease
	/// period. While it does, a Run whose expired lease still names an owner is
	/// left for that owner to renew (#786).
	fn holds_recoveries(&self) -> bool {
		false
	}
	/// A targeted notification may arrive ahead of an older eligible waiter.
	async fn placement_turn(
		&mut self,
		_run: Uuid,
		_space: Uuid,
		_now: DateTime<Utc>,
	) -> Result<bool> {
		Err(crate::Error::Invalid(
			"placement ordering unavailable".into(),
		))
	}
	async fn now(&mut self) -> Result<DateTime<Utc>>;
	/// The Lease Recovery limit of the Tenant that owns `run` (#1009).
	async fn lease_recovery_limit(&mut self, _run: Uuid) -> Result<u32> {
		Ok(aidash_domain::run_state::LEASE_RECOVERY_LIMIT)
	}
	/// When the lease that holds `run` expires, if a lease holds it. The
	/// clock is kept apart from the Run, so renewing it does not write the
	/// Run (#1847).
	async fn lease_until(&mut self, run: Uuid) -> Result<Option<DateTime<Utc>>>;
	/// Fair-ordered page of at most 128 eligible Runs. Recovery scans
	/// (`target.is_none()`) read without row locks so un-due WAITING Runs never
	/// block concurrent writers across `due()` queries; targeted notifications
	/// (`target.is_some()`) lock the single exact row `FOR UPDATE NOWAIT`.
	async fn candidates(
		&mut self,
		target: Option<Uuid>,
		cursor: RecoveryCursor,
	) -> Result<Vec<RawRun>>;
	/// For a recovery scan, locks one chosen candidate row `FOR UPDATE SKIP LOCKED`
	/// while re-checking eligibility and `revision`. Returns `Ok(None)` when the
	/// row is busy, changed, or no longer eligible.
	async fn lock_candidate(&mut self, candidate: &RawRun) -> Result<Option<RawRun>>;
	async fn completion_review_decided(&mut self, id: Uuid) -> Result<bool>;
	async fn human_answered(&mut self, id: Uuid) -> Result<bool>;
	/// Whether the Run accepted an input after sequence `seq`.
	async fn input_after(
		&mut self,
		run: Uuid,
		seq: i64,
		filter: aidash_domain::run_input::InputWakeFilter,
	) -> Result<bool>;
	/// An operation has reached a terminal state or no longer exists for this Run.
	async fn operation_finished(&mut self, run: Uuid, operation: Uuid) -> Result<bool>;
	/// Whether the Run's subscription to this hold generation is resolved and its
	/// resolution not yet consumed. A subscription that no longer exists counts as
	/// resolved, so the worker can settle a Run whose hold is gone.
	async fn profile_hold_resolved(
		&mut self,
		run: Uuid,
		hold_id: Uuid,
		hold_generation: u64,
	) -> Result<bool>;
	/// Whether the shared outage that the Run joined after its delegated `operation`
	/// used up the allowance is over. `None` when the Run waits for no such outage.
	async fn external_agent_allowance_released(
		&mut self,
		run: Uuid,
		operation: Uuid,
	) -> Result<Option<bool>>;
	/// First undelivered thread event's coalesced wake time.
	async fn next_wait_event(
		&mut self,
		run: Uuid,
		after: i64,
		filter: &aidash_domain::WaitFilter,
	) -> Result<Option<DateTime<Utc>>>;
	async fn approval(&mut self, id: Uuid) -> Result<Option<Approval>>;
	/// Whether a Run in a shared Outage may take its turn now.
	async fn outage_turn(
		&mut self,
		_run: Uuid,
		_outage_id: &str,
		_now: DateTime<Utc>,
	) -> Result<OutageTurn> {
		Ok(OutageTurn::Now)
	}
	async fn dependencies_ready(&mut self, task: Uuid) -> Result<bool>;
	/// Compare revision, install the lease, advance revision and persist recovery state.
	async fn lease(
		&mut self,
		run: &Run,
		token: Uuid,
		seconds: i32,
		node: &str,
	) -> Result<Option<Run>>;
	/// Repair first acquires a fenced lease; a row lock alone does not authorize a write.
	async fn repair_lease(
		&mut self,
		run: &RunMetadata,
		token: Uuid,
		seconds: i32,
	) -> Result<Option<RunMetadata>>;
	async fn invalid_state(
		&mut self,
		owned: &RunMetadata,
		token: Uuid,
		state: &RunState,
		reason: &str,
		node: &str,
	) -> Result<()>;
	/// Hand a Crash Loop Failure to the normal failure delivery path.
	async fn crash_loop(
		&mut self,
		owned: &RunMetadata,
		token: Uuid,
		state: &RunState,
		reason: &str,
		node: &str,
		lease_recoveries: u32,
	) -> Result<()>;
	/// Under a repair lease, replaces the state of a cancelled Run this worker cannot load
	/// with its cancellation delivery (`state`) and releases the lease. The state is intact,
	/// only no longer needed, so unlike `invalid_state` no error or event is recorded.
	async fn cancel_unloadable(
		&mut self,
		owned: &RunMetadata,
		token: Uuid,
		state: &RunState,
	) -> Result<()>;
}

#[async_trait]
pub trait ClaimScope: SchedulingScope {
	/// This lock always precedes the obligation lock; NOWAIT preserves visibility retry.
	async fn lock_run(&mut self, id: Uuid) -> Result<Option<RawRun>>;
	async fn read_run(&mut self, id: Uuid) -> Result<RawRun>;
	async fn lock_obligation(&mut self, id: Uuid) -> Result<Option<Obligation>>;
	async fn newer_transition(&mut self, obligation: &Obligation, run: &RawRun) -> Result<bool>;
	async fn settle(&mut self, id: Uuid, reason: &str) -> Result<()>;
	async fn record_claim(&mut self, id: Uuid, run: &Run, token: Uuid, seconds: i32) -> Result<()>;
	async fn defer(&mut self, id: Uuid, due: Option<DateTime<Utc>>) -> Result<()>;
	async fn defer_with_reason(
		&mut self,
		id: Uuid,
		due: Option<DateTime<Utc>>,
		_reason: aidash_domain::activation::DeferReason,
	) -> Result<()> {
		self.defer(id, due).await
	}
}

#[async_trait]
pub trait VisibilityScope: Send {
	/// Execution takes over the Visibility Epoch and applies normal worker authorization.
	async fn advance(self: Box<Self>, outside: &mut OutsideTx, run: Run, token: Uuid)
	-> Result<()>;
}

/// Held while a worker slot claims and runs one step (Step Admission, ADR
/// 0153). Dropping it admits the next waiting slot.
pub type StepPermit = Box<dyn Send + Sync>;

#[async_trait]
pub trait ActivationRepository: Send + Sync {
	/// Wait until the database can give one step every connection it may hold
	/// at once. A slot waits here before it claims or recovers a Run.
	async fn admit_step(&self) -> Result<StepPermit> {
		Ok(Box::new(()))
	}
	fn publication_pool_size(&self) -> usize;
	fn node_id(&self) -> &str;
	fn lease_seconds(&self) -> i32;
	async fn visibility(&self, outside: &mut crate::OutsideTx) -> Result<Box<dyn VisibilityScope>>;
	async fn claim_envelope(
		&self,
		outside: &mut OutsideTx,
		envelope: &Envelope,
	) -> Result<crate::activation::Handoff>;
	async fn recover(&self, outside: &mut OutsideTx) -> Result<Option<(Run, Uuid)>>;
	/// Runs one recovery pass and returns future wake deadlines when idle so the
	/// worker loop sleeps without polling PostgreSQL (ADR 0257 §3).
	async fn recover_outcome(&self, outside: &mut OutsideTx) -> Result<RecoveryOutcome> {
		match self.recover(outside).await? {
			Some((run, token)) => Ok(RecoveryOutcome::Claimed(Box::new(run), token)),
			None => Ok(RecoveryOutcome::Idle {
				now: Utc::now(),
				deadlines: WakeDeadlines::default(),
				unclaimable_due: false,
			}),
		}
	}
	/// Runs one bounded page of the independent-cursor 60-second safety-net
	/// full `WAITING` audit scan (ADR 0257 §2.4).
	async fn audit_waiting(&self, _outside: &mut OutsideTx) -> Result<AuditPass> {
		Ok(AuditPass {
			claimed: None,
			complete: true,
		})
	}
	/// Reconcile one page under a Visibility Epoch.
	async fn reconcile(
		&self,
		outside: &mut OutsideTx,
		after: RecoveryCursor,
	) -> Result<ReconcilePage>;
	/// Settles due rows that a claim would settle without work, then reserves due
	/// rows that have no live message: never published in their current epoch, or,
	/// when `position` is known, whose message the stream no longer holds (#1203).
	async fn publish_batch(
		&self,
		outside: &mut OutsideTx,
		token: Uuid,
		position: Option<StreamPosition>,
	) -> Result<Vec<Obligation>>;
	/// Records where the row's live message sits; `stream` is the stream's creation time.
	async fn published(
		&self,
		outside: &mut OutsideTx,
		row: &Obligation,
		token: Uuid,
		sequence: u64,
		stream: Option<DateTime<Utc>>,
	) -> Result<()>;
	async fn quarantine(
		&self,
		outside: &mut OutsideTx,
		payload: &[u8],
		reason: QuarantineReason,
		sequence: Option<u64>,
	) -> Result<()>;
	async fn observe(&self, outside: &mut OutsideTx) -> Result<()>;
}

#[async_trait]
pub trait ActivationDelivery: Send + Sync {
	fn payload(&self) -> &[u8];
	fn sequence(&self) -> Option<u64>;
	async fn acknowledge(&self) -> Result<()>;
	async fn defer(&self) -> Result<()>;
	async fn discard(&self) -> Result<()>;
}

/// Identifies which messages the activation stream still holds. A message whose
/// sequence is below `first_sequence`, or that went to a stream created at another
/// time, is gone: consumed, expired, purged or lost with the stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamPosition {
	pub created: DateTime<Utc>,
	pub first_sequence: u64,
}

/// One read of the activation stream for the publisher and operator gauges.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StreamStatus {
	pub position: StreamPosition,
	pub messages: u64,
	pub bytes: u64,
	/// Publication time of the oldest held message, if any.
	pub oldest: Option<DateTime<Utc>>,
	/// Messages the worker consumer has not yet been delivered. Only processes
	/// that consume can read it.
	pub consumer_pending: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Publish {
	/// The broker stored the message (or had already stored it under the same id).
	Stored { sequence: u64 },
	/// The broker refused it for lack of storage.
	Backpressured,
}

#[async_trait]
pub trait ActivationTransport: Send + Sync {
	fn rotation_due(&self) -> bool {
		false
	}
	fn disconnected(&self) -> bool;
	fn connected(&self) -> bool;
	async fn publish(&self, envelope: &Envelope, epoch: i64) -> Result<Publish>;
	/// Reads the stream once; a slow or failed read is an error the caller may skip.
	async fn status(&self) -> Result<StreamStatus>;
	/// Fetch exactly one reference in a finite batch, with no speculative prefetch.
	async fn fetch(&self) -> Result<Option<Box<dyn ActivationDelivery>>>;
}

#[async_trait]
pub trait ActivationConnector: Send + Sync {
	async fn connect(&self) -> Result<Arc<dyn ActivationTransport>>;
}
