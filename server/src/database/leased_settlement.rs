//! Shared protocol for 55P03-safe leased settlement (ADR 0233, #2016).
//!
//! This module owns the infrastructure shared across leased workflows:
//! - Explicit durable attempt state machine and generation-fenced
//!   [`PreDispatchProof`] / [`ReleaseSafety`] invariants (receipt absence alone
//!   can never authorize releasing or re-dispatching an attempt).
//! - Explicit no-lease fast path for strictly local / no-I/O decisions.
//! - Single absolute wall-clock deadline with per-lock `lock_timeout`
//!   recomputation integrated with [`super::retry::Attempts`].
//! - Durable unpaid-release reconciliation and Intervention escalation hooks.
//! - Structured `metrics` and `tracing` telemetry.
//!
//! Workflow callers (`work_queues/judge.rs`, `reference_documents.rs`,
//! `drives/index/staging.rs`, `engine_jobs.rs`, `remote_journal.rs`,
//! `remote_memory_reads.rs`, `capability_objects.rs`) migrate in PRs 8–10.
#![allow(dead_code)] // PRs 8–10 migrate leased workflow callers onto this module (#2016).

use crate::{Error, Result};
use aidash_application::repeats::{Repeats, Report};
use reinhardt::db::backends::TransactionExecutor;
use std::{
	sync::{Arc, LazyLock, Mutex, OnceLock},
	time::Duration,
};
use uuid::Uuid;

/// Default short settlement retry policy (matching `work_queues/judge.rs`).
pub(crate) const DEFAULT_POLICY: SettlementPolicy = SettlementPolicy {
	retry: super::retry::Bounded {
		max_attempts: 4,
		first: Duration::from_millis(25),
		cap: Duration::from_millis(100),
		budget: Duration::from_millis(200),
	},
	lock_reserve: Duration::from_millis(40),
	max_lock_timeout: Duration::from_millis(150),
};

/// Durable state of one paid or side-effecting leased attempt (ADR 0233 §1).
///
/// Separate worker lease ownership from external-effect replay eligibility:
/// never release or re-dispatch solely because a receipt is absent or a lease
/// timestamp elapsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AttemptState {
	/// Durable reservation exists and pre-dispatch state confirms no external
	/// dispatch occurred yet. Release requires atomic fenced revocation.
	ReservedNeverDispatched,
	/// Dispatch authority has been durably committed. Retain and reconcile
	/// against this exact attempt; re-dispatch is forbidden.
	DispatchAuthorized,
	/// External dispatch may have occurred and its outcome is unknown. Retain
	/// and reconcile even after `lease_until` passes; re-dispatch is forbidden.
	DispatchedOutcomeUnknown,
	/// External response was obtained but the durable receipt commit has not
	/// succeeded yet. Retry saving the same result under the same attempt.
	ResponseObtainedReceiptPending,
	/// Durable receipt committed. Replay the receipt; never re-dispatch.
	ReceiptCommitted,
	/// Durable handoff committed (e.g. `card_judge_requests`). The downstream
	/// consumer owns delivery; never re-dispatch.
	HandoffCommitted,
	/// Business state and attempt are settled or obsolete. Only a genuinely
	/// new business attempt may start.
	AppliedOrObsolete,
}

impl AttemptState {
	pub(crate) const ALL: [Self; 7] = [
		Self::ReservedNeverDispatched,
		Self::DispatchAuthorized,
		Self::DispatchedOutcomeUnknown,
		Self::ResponseObtainedReceiptPending,
		Self::ReceiptCommitted,
		Self::HandoffCommitted,
		Self::AppliedOrObsolete,
	];

	pub(crate) const fn as_str(self) -> &'static str {
		match self {
			Self::ReservedNeverDispatched => "reserved_never_dispatched",
			Self::DispatchAuthorized => "dispatch_authorized",
			Self::DispatchedOutcomeUnknown => "dispatched_outcome_unknown",
			Self::ResponseObtainedReceiptPending => "response_obtained_receipt_pending",
			Self::ReceiptCommitted => "receipt_committed",
			Self::HandoffCommitted => "handoff_committed",
			Self::AppliedOrObsolete => "applied_or_obsolete",
		}
	}

	/// Whether this state may be considered for unexecuted release after
	/// obtaining a [`PreDispatchProof`] via atomic fenced revocation.
	pub(crate) const fn allows_release(self) -> bool {
		matches!(self, Self::ReservedNeverDispatched)
	}

	/// In-place re-dispatch of an existing attempt is always forbidden.
	/// A never-dispatched attempt may only run under a new reservation after
	/// fenced revocation; a settled attempt requires a new business attempt.
	pub(crate) const fn allows_redispatch(self) -> bool {
		false
	}

	/// Whether a fresh reservation may be opened once this attempt's dispatch
	/// authority has been atomically revoked with a generation fence.
	pub(crate) const fn allows_new_reservation_after_fenced_revocation(self) -> bool {
		matches!(self, Self::ReservedNeverDispatched)
	}

	/// Whether only a genuinely new business judgment/operation may start.
	pub(crate) const fn allows_new_business_attempt(self) -> bool {
		matches!(self, Self::AppliedOrObsolete)
	}

	/// Whether the lease must stay retained for reconciliation against the
	/// same attempt.
	pub(crate) const fn must_retain_for_reconciliation(self) -> bool {
		matches!(
			self,
			Self::DispatchAuthorized
				| Self::DispatchedOutcomeUnknown
				| Self::ResponseObtainedReceiptPending
		)
	}

	/// Whether natural lease expiry (`lease_until` elapsed) may reopen the
	/// attempt for fenced revocation and replacement. Never true once
	/// dispatch has been authorized or attempted.
	pub(crate) const fn allows_expiry_reopen(self) -> bool {
		matches!(self, Self::ReservedNeverDispatched)
	}

	/// Strict monotonic forward transition check. Dispatched or settled
	/// attempts can never regress to `ReservedNeverDispatched`.
	pub(crate) const fn can_transition_to(self, next: Self) -> bool {
		matches!(
			(self, next),
			(
				Self::ReservedNeverDispatched,
				Self::DispatchAuthorized | Self::AppliedOrObsolete
			) | (
				Self::DispatchAuthorized,
				Self::DispatchedOutcomeUnknown
					| Self::ResponseObtainedReceiptPending
					| Self::ReceiptCommitted
					| Self::HandoffCommitted
					| Self::AppliedOrObsolete
			) | (
				Self::DispatchedOutcomeUnknown,
				Self::ResponseObtainedReceiptPending
					| Self::ReceiptCommitted
					| Self::HandoffCommitted
					| Self::AppliedOrObsolete
			) | (
				Self::ResponseObtainedReceiptPending,
				Self::ReceiptCommitted | Self::HandoffCommitted
			) | (
				Self::ReceiptCommitted,
				Self::HandoffCommitted | Self::AppliedOrObsolete
			) | (Self::HandoffCommitted, Self::AppliedOrObsolete)
		)
	}

	/// Decide what a sweep may do after `lease_until` has passed (closes the
	/// natural-expiry re-dispatch window in ADR 0233 §1).
	pub(crate) const fn evaluate_after_expiry(self, receipt_present: bool) -> ExpiryAction {
		match self {
			Self::AppliedOrObsolete => ExpiryAction::StartNewAttempt,
			Self::HandoffCommitted => ExpiryAction::AwaitConsumer,
			_ if receipt_present => ExpiryAction::ReplayReceipt,
			Self::ReservedNeverDispatched => ExpiryAction::ReconcileOrRevoke,
			Self::DispatchAuthorized
			| Self::DispatchedOutcomeUnknown
			| Self::ResponseObtainedReceiptPending => ExpiryAction::RetainAndReconcile,
			Self::ReceiptCommitted => ExpiryAction::ReplayReceipt,
		}
	}

	/// Decide whether re-entering the same generation may allocate a physical
	/// attempt UUID (closes the generation-reentry window in ADR 0233 §1).
	pub(crate) const fn on_reenter_generation(
		self,
		existing_physical_attempt: Option<Uuid>,
	) -> ReentryAction {
		if let Some(attempt_id) = existing_physical_attempt {
			return ReentryAction::ReuseAttempt(attempt_id);
		}
		if matches!(self, Self::ReservedNeverDispatched) {
			ReentryAction::MayAllocateInitialAttempt
		} else {
			ReentryAction::RetainWithoutNewAttempt
		}
	}
}

impl std::str::FromStr for AttemptState {
	type Err = Error;

	fn from_str(value: &str) -> Result<Self> {
		match value {
			"reserved_never_dispatched" => Ok(Self::ReservedNeverDispatched),
			"dispatch_authorized" => Ok(Self::DispatchAuthorized),
			"dispatched_outcome_unknown" => Ok(Self::DispatchedOutcomeUnknown),
			"response_obtained_receipt_pending" => Ok(Self::ResponseObtainedReceiptPending),
			"receipt_committed" => Ok(Self::ReceiptCommitted),
			"handoff_committed" => Ok(Self::HandoffCommitted),
			"applied_or_obsolete" => Ok(Self::AppliedOrObsolete),
			other => Err(Error::Invalid(format!("unknown attempt state: {other}"))),
		}
	}
}

/// Permitted action when `lease_until` has elapsed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExpiryAction {
	/// Attempt was never dispatched; still requires durable fenced revocation
	/// before releasing or reserving a replacement generation.
	ReconcileOrRevoke,
	/// Retain lease and reconcile against the same attempt. Do not increment
	/// generation or re-dispatch.
	RetainAndReconcile,
	/// Replay the committed receipt without calling the external provider.
	ReplayReceipt,
	/// Downstream consumer (e.g. Card Writer) owns delivery.
	AwaitConsumer,
	/// Previous business attempt settled; a new business attempt may start.
	StartNewAttempt,
}

/// Permitted action when re-entering an existing generation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReentryAction {
	/// No physical attempt exists and the reservation was never dispatched.
	MayAllocateInitialAttempt,
	/// Reuse the existing physical attempt UUID; never mint a fresh one.
	ReuseAttempt(Uuid),
	/// Existing durable state precludes minting a new physical attempt.
	RetainWithoutNewAttempt,
}

/// Whether the external provider can answer an inquiry about a prior attempt's
/// outcome after a crash between dispatch and durable receipt commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OutcomeInquirySupport {
	Supported,
	Unsupported,
}

/// Distinguishes intentional retries of malformed model output from crash or
/// DB-contention recovery (ADR 0233 §1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetryIntent {
	CrashOrContentionRecovery,
	MalformedOutputRetry,
}

/// Recovery decision after a process crash between dispatch and commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Escalation {
	/// No escalation needed (never dispatched or already durable/settled).
	None,
	/// Provider supports outcome inquiry; reconcile against the same attempt.
	ReconcileViaInquiry,
	/// Provider cannot confirm outcome; automatic re-dispatch is forbidden and
	/// the attempt must escalate to an explicit Intervention (ADR 0226 / 0227).
	Intervention(RetentionReason),
}

/// Pure crash-recovery classification. Never authorizes automatic re-dispatch
/// when outcome is unknown on a provider without outcome inquiry.
pub(crate) const fn evaluate_crash_recovery(
	state: AttemptState,
	inquiry: OutcomeInquirySupport,
) -> Escalation {
	match (state, inquiry) {
		(
			AttemptState::DispatchAuthorized
			| AttemptState::DispatchedOutcomeUnknown
			| AttemptState::ResponseObtainedReceiptPending,
			OutcomeInquirySupport::Supported,
		) => Escalation::ReconcileViaInquiry,
		(
			AttemptState::DispatchAuthorized
			| AttemptState::DispatchedOutcomeUnknown
			| AttemptState::ResponseObtainedReceiptPending,
			OutcomeInquirySupport::Unsupported,
		) => Escalation::Intervention(RetentionReason::OutcomeUnknownAfterCrash),
		(
			AttemptState::ReservedNeverDispatched
			| AttemptState::ReceiptCommitted
			| AttemptState::HandoffCommitted
			| AttemptState::AppliedOrObsolete,
			_,
		) => Escalation::None,
	}
}

/// Reason a lease must stay retained instead of being released as unexecuted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RetentionReason {
	DispatchAuthorized,
	DispatchedOutcomeUnknown,
	ResponseObtainedReceiptPending,
	ReceiptCommitted,
	HandoffCommitted,
	AlreadySettled,
	LeaseActiveWithoutRevocation,
	OutcomeUnknownAfterCrash,
	FenceMismatch,
	FenceUnavailable,
	ReceiptPresent,
}

impl RetentionReason {
	pub(crate) const fn as_str(self) -> &'static str {
		match self {
			Self::DispatchAuthorized => "dispatch_authorized",
			Self::DispatchedOutcomeUnknown => "dispatched_outcome_unknown",
			Self::ResponseObtainedReceiptPending => "response_obtained_receipt_pending",
			Self::ReceiptCommitted => "receipt_committed",
			Self::HandoffCommitted => "handoff_committed",
			Self::AlreadySettled => "already_settled",
			Self::LeaseActiveWithoutRevocation => "lease_active_without_revocation",
			Self::OutcomeUnknownAfterCrash => "outcome_unknown_after_crash",
			Self::FenceMismatch => "fence_mismatch",
			Self::FenceUnavailable => "fence_unavailable",
			Self::ReceiptPresent => "receipt_present",
		}
	}

	/// Explain why `state` cannot be released without a durable revocation proof.
	pub(crate) const fn from_state_without_revocation(state: AttemptState) -> Self {
		match state {
			AttemptState::ReservedNeverDispatched => Self::LeaseActiveWithoutRevocation,
			AttemptState::DispatchAuthorized => Self::DispatchAuthorized,
			AttemptState::DispatchedOutcomeUnknown => Self::DispatchedOutcomeUnknown,
			AttemptState::ResponseObtainedReceiptPending => Self::ResponseObtainedReceiptPending,
			AttemptState::ReceiptCommitted => Self::ReceiptCommitted,
			AttemptState::HandoffCommitted => Self::HandoffCommitted,
			AttemptState::AppliedOrObsolete => Self::AlreadySettled,
		}
	}
}

/// Generation-fenced identity of one leased attempt.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(crate) struct AttemptFence {
	tenant: String,
	subject_id: Uuid,
	attempt_key: String,
	generation: u64,
}

impl AttemptFence {
	pub(crate) fn new(
		tenant: impl Into<String>,
		subject_id: Uuid,
		attempt_key: impl Into<String>,
		generation: u64,
	) -> Self {
		Self {
			tenant: tenant.into(),
			subject_id,
			attempt_key: attempt_key.into(),
			generation,
		}
	}

	pub(crate) fn tenant(&self) -> &str {
		&self.tenant
	}

	pub(crate) fn subject_id(&self) -> Uuid {
		self.subject_id
	}

	pub(crate) fn attempt_key(&self) -> &str {
		&self.attempt_key
	}

	pub(crate) fn generation(&self) -> u64 {
		self.generation
	}
}

/// Unforgeable proof that durable pre-dispatch state confirmed the fenced
/// attempt was never dispatched AND atomically revoked future dispatch
/// authority for that exact fence.
///
/// Fields are private and `Default` / `Deserialize` are intentionally omitted:
/// the only constructor path is [`verify_and_revoke`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreDispatchProof {
	fence: AttemptFence,
	revocation_key: String,
}

impl PreDispatchProof {
	pub(crate) fn fence(&self) -> &AttemptFence {
		&self.fence
	}

	pub(crate) fn revocation_key(&self) -> &str {
		&self.revocation_key
	}

	pub(crate) fn matches(&self, current: &AttemptFence) -> bool {
		self.fence == *current
	}
}

/// Outcome of the workflow's atomic durable pre-dispatch check and revocation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RevocationDecision {
	/// This call proved non-dispatch and atomically persisted revocation for
	/// the exact fence.
	RevokedNeverDispatched,
	/// A prior call already persisted revocation for this exact fence and no
	/// dispatch record or receipt exists.
	AlreadyRevokedNeverDispatched,
	/// Dispatch authority, outcome, receipt, or fence status prevents proving
	/// non-dispatch. Retain the lease.
	Retain(RetentionReason),
}

/// Decision determining whether a lease may be released as unexecuted or must
/// stay retained for reconciliation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ReleaseSafety {
	SafeToRelease(PreDispatchProof),
	RetainLeaseForReconciliation(RetentionReason),
}

impl ReleaseSafety {
	pub(crate) fn is_safe_to_release(&self) -> bool {
		matches!(self, Self::SafeToRelease(_))
	}

	pub(crate) fn proof(&self) -> Option<&PreDispatchProof> {
		match self {
			Self::SafeToRelease(proof) => Some(proof),
			Self::RetainLeaseForReconciliation(_) => None,
		}
	}

	pub(crate) fn retention_reason(&self) -> Option<RetentionReason> {
		match self {
			Self::SafeToRelease(_) => None,
			Self::RetainLeaseForReconciliation(reason) => Some(*reason),
		}
	}
}

/// Confirm under the entity lock that `proof` still matches the current fence.
pub(crate) fn verify_fence(
	proof: &PreDispatchProof,
	current: &AttemptFence,
) -> std::result::Result<(), RetentionReason> {
	if proof.matches(current) {
		Ok(())
	} else {
		Err(RetentionReason::FenceMismatch)
	}
}

/// Confirm both fence equality and releasable state before clearing a lease.
pub(crate) fn release_if_fence_matches(
	proof: &PreDispatchProof,
	current: &AttemptFence,
	current_state: AttemptState,
) -> std::result::Result<(), RetentionReason> {
	verify_fence(proof, current)?;
	if current_state.allows_release() {
		Ok(())
	} else {
		Err(RetentionReason::from_state_without_revocation(
			current_state,
		))
	}
}

/// Mint [`ReleaseSafety::SafeToRelease`] only when `state` is
/// [`AttemptState::ReservedNeverDispatched`] and `atomic_revoke` confirms
/// durable non-dispatch while atomically revoking future dispatch authority.
///
/// Receipt absence alone never enters `SafeToRelease`.
pub(crate) async fn verify_and_revoke<RevokeFn, RevokeFut>(
	stage: &'static str,
	fence: AttemptFence,
	revocation_key: String,
	state: AttemptState,
	atomic_revoke: RevokeFn,
) -> Result<ReleaseSafety>
where
	RevokeFn: FnOnce(AttemptFence) -> RevokeFut,
	RevokeFut: Future<Output = Result<RevocationDecision>>,
{
	if !state.allows_release() {
		let reason = RetentionReason::from_state_without_revocation(state);
		record_release_decision(stage, "retained_for_reconciliation", reason.as_str());
		return Ok(ReleaseSafety::RetainLeaseForReconciliation(reason));
	}
	match atomic_revoke(fence.clone()).await? {
		RevocationDecision::RevokedNeverDispatched => {
			record_release_decision(stage, "safe_to_release", "revoked_never_dispatched");
			Ok(ReleaseSafety::SafeToRelease(PreDispatchProof {
				fence,
				revocation_key,
			}))
		}
		RevocationDecision::AlreadyRevokedNeverDispatched => {
			record_release_decision(stage, "safe_to_release", "already_revoked");
			Ok(ReleaseSafety::SafeToRelease(PreDispatchProof {
				fence,
				revocation_key,
			}))
		}
		RevocationDecision::Retain(reason) => {
			record_release_decision(stage, "retained_for_reconciliation", reason.as_str());
			Ok(ReleaseSafety::RetainLeaseForReconciliation(reason))
		}
	}
}

/// Distinguishes strictly local no-I/O decisions from leased external calls
/// (ADR 0233 §2.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ExecutionPlan<Local, Leased> {
	/// Pure local decision requiring no external provider, Runner, or remote
	/// I/O. Never commits a multi-minute lease.
	LocalFastPath(Local),
	/// Requires lease reservation, durable pre-dispatch authorization, and
	/// external I/O outside any database transaction.
	Leased(Leased),
}

/// Indicates which execution path produced a settlement result.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SettlementPath<T> {
	LocalNoLease(T),
	Leased(T),
}

impl<T> SettlementPath<T> {
	pub(crate) fn is_local_no_lease(&self) -> bool {
		matches!(self, Self::LocalNoLease(_))
	}

	pub(crate) fn into_inner(self) -> T {
		match self {
			Self::LocalNoLease(value) | Self::Leased(value) => value,
		}
	}
}

/// Route strictly local decisions directly through `local` without committing
/// a lease; only external I/O paths enter `leased`.
pub(crate) async fn run_local_or_leased<Local, Leased, T, LocalFn, LocalFut, LeasedFn, LeasedFut>(
	stage: &'static str,
	plan: ExecutionPlan<Local, Leased>,
	local: LocalFn,
	leased: LeasedFn,
) -> Result<SettlementPath<T>>
where
	LocalFn: FnOnce(Local) -> LocalFut,
	LocalFut: Future<Output = Result<T>>,
	LeasedFn: FnOnce(Leased) -> LeasedFut,
	LeasedFut: Future<Output = Result<T>>,
{
	match plan {
		ExecutionPlan::LocalFastPath(input) => {
			metrics::counter!(
				"aidash_leased_settlement_attempts_total",
				"stage" => stage,
				"path" => "local_no_lease",
			)
			.increment(1);
			Ok(SettlementPath::LocalNoLease(local(input).await?))
		}
		ExecutionPlan::Leased(input) => {
			metrics::counter!(
				"aidash_leased_settlement_attempts_total",
				"stage" => stage,
				"path" => "leased",
			)
			.increment(1);
			Ok(SettlementPath::Leased(leased(input).await?))
		}
	}
}

/// Bounds governing one short settlement retry pass (ADR 0233 §2.2).
#[derive(Clone, Copy, Debug)]
pub(crate) struct SettlementPolicy {
	pub retry: super::retry::Bounded,
	/// Time reserved from remaining budget for rollback and durable revocation.
	pub lock_reserve: Duration,
	/// Maximum PostgreSQL `lock_timeout` applied to any single lock acquisition.
	pub max_lock_timeout: Duration,
}

/// Single absolute wall-clock deadline shared across retries and sequential
/// lock acquisitions inside one short settlement pass (ADR 0233 §2.2).
///
/// PostgreSQL applies `lock_timeout` per lock acquisition, so callers must
/// recompute it from [`Self::remaining_lock_timeout`] or [`Self::begin_lock`]
/// immediately before each lock.
#[derive(Clone, Copy, Debug)]
pub(crate) struct SettlementDeadline {
	deadline: tokio::time::Instant,
	lock_reserve: Duration,
	max_lock_timeout: Duration,
}

impl SettlementDeadline {
	pub(crate) fn from_budget(budget: Duration) -> Self {
		Self {
			deadline: tokio::time::Instant::now() + budget,
			lock_reserve: Duration::ZERO,
			max_lock_timeout: budget,
		}
	}

	pub(crate) fn from_policy(policy: SettlementPolicy) -> Self {
		Self::from_instant(
			tokio::time::Instant::now() + policy.retry.budget,
			policy.lock_reserve,
			policy.max_lock_timeout,
		)
	}

	pub(crate) fn from_instant(
		deadline: tokio::time::Instant,
		lock_reserve: Duration,
		max_lock_timeout: Duration,
	) -> Self {
		Self {
			deadline,
			lock_reserve,
			max_lock_timeout,
		}
	}

	pub(crate) fn deadline(&self) -> tokio::time::Instant {
		self.deadline
	}

	/// The stricter of two limits, for a settlement inside another one.
	fn within(self, outer: Option<Self>) -> Self {
		match outer {
			Some(outer) if outer.deadline < self.deadline => Self {
				deadline: outer.deadline,
				..self
			},
			_ => self,
		}
	}

	pub(crate) fn remaining(&self) -> Duration {
		self.remaining_at(tokio::time::Instant::now())
	}

	pub(crate) fn remaining_at(&self, now: tokio::time::Instant) -> Duration {
		self.deadline.saturating_duration_since(now)
	}

	pub(crate) fn is_expired(&self) -> bool {
		self.remaining().is_zero()
	}

	/// Compute the positive millisecond `lock_timeout` for the next lock
	/// acquisition, or `None` once less than 1 ms remains. Never returns
	/// `Duration::ZERO`, because `SET LOCAL lock_timeout = '0ms'` disables the
	/// timeout in PostgreSQL.
	pub(crate) fn remaining_lock_timeout(&self) -> Option<Duration> {
		self.remaining_lock_timeout_at(tokio::time::Instant::now())
	}

	pub(crate) fn remaining_lock_timeout_at(&self, now: tokio::time::Instant) -> Option<Duration> {
		let left = self.remaining_at(now);
		if left.as_millis() == 0 {
			return None;
		}
		let max_ms = self.max_lock_timeout.max(Duration::from_millis(1));
		Some(
			left.saturating_sub(self.lock_reserve)
				.clamp(Duration::from_millis(1), max_ms),
		)
	}

	/// Apply the recomputed `lock_timeout` for the immediately following lock
	/// acquisition on `tx`, failing with `Error::SweepBusy(stage)` when less
	/// than 1 ms remains.
	pub(crate) async fn apply_remaining_lock_timeout(
		&self,
		stage: &'static str,
		tx: &mut dyn TransactionExecutor,
	) -> Result<Duration> {
		let Some(timeout) = self.remaining_lock_timeout() else {
			return Err(Error::SweepBusy(stage));
		};
		super::authority_change::limit_locks(tx, timeout).await?;
		Ok(timeout)
	}

	/// Save `tx`'s previous `lock_timeout` and apply the recomputed timeout
	/// from remaining wall-clock time before acquiring a lock. Call
	/// [`LockTimeoutGuard::settle`] immediately afterward; on error, the
	/// caller must roll back `tx` (discarding `SET LOCAL lock_timeout`).
	pub(crate) async fn begin_lock(
		&self,
		stage: &'static str,
		tx: &mut dyn TransactionExecutor,
	) -> Result<LockTimeoutGuard> {
		if self.remaining_lock_timeout().is_none() {
			return Err(Error::SweepBusy(stage));
		}
		let previous = super::authority_change::current_setting(&mut *tx, "lock_timeout").await?;
		let applied = self.apply_remaining_lock_timeout(stage, &mut *tx).await?;
		Ok(LockTimeoutGuard { previous, applied })
	}
}

/// Starts the time of a settlement attempt that first needs work the short
/// budget cannot cover, such as an authority check that asks another Node.
/// From [`Self::start`] on, the attempt runs under the deadline, up to and
/// including the COMMIT of a transaction that the preparation opened.
#[derive(Clone, Debug)]
pub(crate) struct SettlementClock {
	policy: SettlementPolicy,
	outer: Option<SettlementDeadline>,
	started: Arc<OnceLock<SettlementDeadline>>,
}

impl SettlementClock {
	fn new(policy: SettlementPolicy) -> Self {
		Self {
			policy,
			outer: active(),
			started: Arc::default(),
		}
	}

	fn running(deadline: SettlementDeadline) -> Self {
		Self {
			policy: DEFAULT_POLICY,
			outer: None,
			started: Arc::new(OnceLock::from(deadline)),
		}
	}

	pub(crate) fn start(&self) -> SettlementDeadline {
		*self
			.started
			.get_or_init(|| SettlementDeadline::from_policy(self.policy).within(self.outer))
	}

	fn deadline(&self) -> Option<SettlementDeadline> {
		self.started.get().copied().or(self.outer)
	}

	/// Run one attempt whose database work observes this clock once it runs.
	pub(crate) async fn cover<T>(&self, attempt: impl Future<Output = Result<T>>) -> Result<T> {
		ACTIVE.scope(self.clone(), Box::pin(attempt)).await
	}
}

tokio::task_local! {
	static ACTIVE: SettlementClock;
}

/// The deadline of the settlement attempt this task is running, if any. The
/// database layer applies it to every connection wait and statement of the
/// attempt and to the lock waits of each transaction it opens, so an attempt
/// cannot outlive its budget in a step that was not given the deadline (#2016). A
/// COMMIT is not sent once the time is over. The answer to a COMMIT or ROLLBACK
/// that was sent has a limit of its own, and a COMMIT not answered within that has
/// an unknown outcome (`08007`).
pub(crate) fn active() -> Option<SettlementDeadline> {
	ACTIVE.try_with(SettlementClock::deadline).ok().flatten()
}

/// Run a child's part of a settlement attempt under the attempt's deadline.
pub(super) async fn within<T>(deadline: SettlementDeadline, work: impl Future<Output = T>) -> T {
	ACTIVE.scope(SettlementClock::running(deadline), work).await
}

/// Give a transaction that outlives its settlement attempt the lock waits of an
/// ordinary transaction again. Call it before returning the open transaction.
pub(crate) async fn detach(tx: &mut dyn TransactionExecutor) -> Result<()> {
	super::authority_change::set_local(tx, "lock_timeout", super::scope::lock_timeout()).await
}

/// Restores the enclosing transaction's `lock_timeout` after a successful lock
/// acquisition while leaving failed transactions untouched so the original
/// SQLSTATE (e.g. `55P03`) is never masked by `25P02`.
#[must_use = "call settle() or restore() after the lock acquisition"]
pub(crate) struct LockTimeoutGuard {
	previous: String,
	applied: Duration,
}

impl LockTimeoutGuard {
	pub(crate) fn applied(&self) -> Duration {
		self.applied
	}

	pub(crate) async fn settle<T>(
		self,
		tx: &mut dyn TransactionExecutor,
		held: Result<T>,
	) -> Result<T> {
		let value = held?;
		self.restore(tx).await?;
		Ok(value)
	}

	pub(crate) async fn restore(self, tx: &mut dyn TransactionExecutor) -> Result<()> {
		super::authority_change::set_local(tx, "lock_timeout", self.previous).await
	}
}

/// Distinction between confirmed rollback and lost commit reply (ADR 0220,
/// ADR 0233 §2.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommitOutcome {
	/// PostgreSQL confirmed the transaction rolled back (e.g. `55P03`, `40P01`,
	/// `40001`, or deadline refusal before commit). Safe to retry within budget.
	ConfirmedRollback,
	/// Commit reply was lost (`08007`). Outcome is unknown; never retry blindly
	/// or release/re-dispatch external work before reconciling durable receipts.
	UnknownLostReply,
	/// Rollback could not be confirmed (`event_rollback_unconfirmed`,
	/// `transaction_rollback_unconfirmed`). Locks may still be held.
	RollbackUnconfirmed,
	/// Non-transient failure unrelated to lost commit replies.
	Failed,
}

pub(crate) fn classify_commit_outcome(error: &Error) -> CommitOutcome {
	if error.has_database_code("08007") {
		CommitOutcome::UnknownLostReply
	} else if error.has_database_code("event_rollback_unconfirmed")
		|| error.has_database_code(super::limits::UNCONFIRMED_ROLLBACK_CODE)
	{
		CommitOutcome::RollbackUnconfirmed
	} else if super::retry::is_transient(error) {
		CommitOutcome::ConfirmedRollback
	} else {
		CommitOutcome::Failed
	}
}

/// Typed failure returned by [`retry_settlement`], preserving the original
/// [`Error`] and SQLSTATE while surfacing commit-outcome ambiguity.
#[derive(Debug)]
pub(crate) enum SettlementError {
	RetryExhausted {
		error: Error,
		outcome: CommitOutcome,
		attempts: u32,
	},
	AmbiguousCommit {
		error: Error,
		outcome: CommitOutcome,
		attempts: u32,
	},
	NonRetryable {
		error: Error,
		attempts: u32,
	},
}

impl SettlementError {
	pub(crate) fn error(&self) -> &Error {
		match self {
			Self::RetryExhausted { error, .. }
			| Self::AmbiguousCommit { error, .. }
			| Self::NonRetryable { error, .. } => error,
		}
	}

	pub(crate) fn into_error(self) -> Error {
		match self {
			Self::RetryExhausted { error, .. }
			| Self::AmbiguousCommit { error, .. }
			| Self::NonRetryable { error, .. } => error,
		}
	}

	pub(crate) fn outcome(&self) -> CommitOutcome {
		match self {
			Self::RetryExhausted { outcome, .. } | Self::AmbiguousCommit { outcome, .. } => {
				*outcome
			}
			Self::NonRetryable { .. } => CommitOutcome::Failed,
		}
	}

	pub(crate) fn attempts(&self) -> u32 {
		match self {
			Self::RetryExhausted { attempts, .. }
			| Self::AmbiguousCommit { attempts, .. }
			| Self::NonRetryable { attempts, .. } => *attempts,
		}
	}

	/// Classify and record the error that ended a pass.
	fn ended(
		stage: &'static str,
		started: tokio::time::Instant,
		attempts: u32,
		expired: bool,
		error: Error,
	) -> Self {
		let elapsed = started.elapsed().as_secs_f64();
		let outcome = classify_commit_outcome(&error);
		match outcome {
			CommitOutcome::UnknownLostReply | CommitOutcome::RollbackUnconfirmed => {
				record_outcome(stage, "ambiguous_commit", elapsed);
				tracing::warn!(
					stage,
					attempts,
					commit_outcome = ?outcome,
					%error,
					"settlement halted on ambiguous commit outcome"
				);
				Self::AmbiguousCommit {
					error,
					outcome,
					attempts,
				}
			}
			CommitOutcome::ConfirmedRollback => {
				let label = if expired {
					"deadline_exceeded"
				} else {
					"retry_exhausted"
				};
				record_outcome(stage, label, elapsed);
				Self::RetryExhausted {
					error,
					outcome,
					attempts,
				}
			}
			CommitOutcome::Failed => {
				record_outcome(stage, "failed", elapsed);
				Self::NonRetryable { error, attempts }
			}
		}
	}

	pub(crate) fn is_retry_exhausted(&self) -> bool {
		matches!(self, Self::RetryExhausted { .. })
	}
}

impl std::fmt::Display for SettlementError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(f, "{}", self.error())
	}
}

impl std::error::Error for SettlementError {
	fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
		Some(self.error())
	}
}

impl From<SettlementError> for Error {
	fn from(error: SettlementError) -> Self {
		error.into_error()
	}
}

/// One short settlement retry pass under one absolute wall-clock deadline. It
/// delegates backoff, jitter, and SQLSTATE preservation to
/// [`super::retry::Attempts`]. [`retry_settlement`] and [`settle!`] drive it.
pub(crate) struct Settling {
	stage: &'static str,
	policy: SettlementPolicy,
	started: tokio::time::Instant,
	passes: Option<super::retry::Attempts>,
	attempts: u32,
	deadline: Option<SettlementDeadline>,
	refused: Option<&'static str>,
}

impl Settling {
	pub(crate) fn new(stage: &'static str, policy: SettlementPolicy) -> Self {
		Self {
			stage,
			policy,
			started: tokio::time::Instant::now(),
			passes: None,
			attempts: 0,
			deadline: None,
			refused: None,
		}
	}

	/// The clock of the next attempt, which already runs.
	pub(crate) fn next(
		&mut self,
	) -> std::result::Result<(SettlementClock, SettlementDeadline), SettlementError> {
		if self.passes.is_none() {
			match super::retry::Attempts::begin(self.stage, self.policy.retry) {
				Ok(passes) => self.passes = Some(passes),
				Err(error) => return Err(self.ended(error)),
			}
		}
		let passes = self.passes.as_mut().expect("the passes have begun");
		self.attempts = self.attempts.saturating_add(1);
		let deadline = SettlementDeadline::from_instant(
			passes.next(),
			self.policy.lock_reserve,
			self.policy.max_lock_timeout,
		)
		.within(active());
		self.deadline = Some(deadline);
		// Only an attempt that follows a refusal is a retry.
		if let Some(reason) = self.refused.take() {
			record_retry(self.stage, reason);
		}
		Ok((SettlementClock::running(deadline), deadline))
	}

	/// Wait for the next attempt, or return the error that ends the pass.
	pub(crate) async fn failed(&mut self, error: Error) -> Option<SettlementError> {
		if super::retry::is_transient(&error) {
			self.refused = Some(super::retry::transient_reason(&error));
		}
		let passes = self.passes.as_mut().expect("an attempt has run");
		match passes.failed(error).await {
			Ok(()) => None,
			Err(error) => Some(self.ended(error)),
		}
	}

	pub(crate) fn settled<T>(self, value: T) -> T {
		record_outcome(self.stage, "settled", self.started.elapsed().as_secs_f64());
		value
	}

	fn ended(&self, error: Error) -> SettlementError {
		let expired = self.attempts == 0
			|| self
				.deadline
				.is_some_and(|deadline| deadline.remaining().as_millis() == 0);
		SettlementError::ended(self.stage, self.started, self.attempts, expired, error)
	}
}

/// [`retry_settlement`] for an attempt that lends a value only one attempt may
/// hold at a time, such as `&mut OutsideTx` (ADR 0234).
macro_rules! settle {
	($stage:expr, $policy:expr, |$deadline:pat_param| $attempt:expr $(,)?) => {{
		let mut settling = $crate::database::leased_settlement::Settling::new($stage, $policy);
		loop {
			let (clock, deadline) = match settling.next() {
				Ok(next) => next,
				Err(error) => break Err(error),
			};
			let attempt = clock.cover(async {
				let $deadline = deadline;
				$attempt.await
			});
			match attempt.await {
				Ok(value) => break Ok(settling.settled(value)),
				Err(error) => {
					if let Some(error) = settling.failed(error).await {
						break Err(error);
					}
				}
			}
		}
	}};
}
pub(crate) use settle;

/// Run a short settlement retry pass ([`Settling`]).
///
/// A lost commit reply (`08007`) and an unconfirmed rollback of the event
/// publication stop immediately as [`SettlementError::AmbiguousCommit`]. A
/// transaction that lost its connection before COMMIT was sent
/// (`transaction_rollback_unconfirmed`) may be tried again within the budget.
pub(crate) async fn retry_settlement<T, Attempt, Fut>(
	stage: &'static str,
	policy: SettlementPolicy,
	mut attempt: Attempt,
) -> std::result::Result<T, SettlementError>
where
	Attempt: FnMut(SettlementDeadline) -> Fut,
	Fut: Future<Output = Result<T>>,
{
	settle!(stage, policy, |deadline| attempt(deadline))
}

/// The attempts of [`settle_prepared!`].
pub(crate) struct SettlingPrepared {
	stage: &'static str,
	policy: SettlementPolicy,
	started: tokio::time::Instant,
	pause: Duration,
	attempts: u32,
}

impl SettlingPrepared {
	pub(crate) fn new(stage: &'static str, policy: SettlementPolicy) -> Self {
		Self {
			stage,
			policy,
			started: tokio::time::Instant::now(),
			pause: policy.retry.first,
			attempts: 0,
		}
	}

	pub(crate) fn next(&mut self) -> SettlementClock {
		self.attempts = self.attempts.saturating_add(1);
		SettlementClock::new(self.policy)
	}

	/// Wait for the next attempt, or return the error that ends the pass.
	/// Only the time since `clock` was started counts against the budget.
	pub(crate) async fn failed(
		&mut self,
		clock: &SettlementClock,
		error: Error,
	) -> Option<SettlementError> {
		let budget = &mut self.policy.retry.budget;
		*budget = match clock.started.get() {
			Some(deadline) => deadline.remaining().min(*budget),
			None => *budget,
		};
		// A preparation settles nothing, so its own outcome is never in doubt.
		let ambiguous = clock.started.get().is_some()
			&& classify_commit_outcome(&error) != CommitOutcome::ConfirmedRollback;
		let last = !super::retry::is_transient(&error)
			|| ambiguous
			|| self.attempts as usize >= self.policy.retry.max_attempts;
		if last || *budget <= self.pause {
			let expired = !last;
			return Some(SettlementError::ended(
				self.stage,
				self.started,
				self.attempts,
				expired,
				error,
			));
		}
		record_retry(self.stage, super::retry::transient_reason(&error));
		tokio::time::sleep(self.pause).await;
		*budget -= self.pause;
		self.pause = self.pause.saturating_mul(2).min(self.policy.retry.cap);
		None
	}

	pub(crate) fn settled<T>(self, value: T) -> T {
		record_outcome(self.stage, "settled", self.started.elapsed().as_secs_f64());
		value
	}
}

/// [`settle!`] for attempts that first need work the short budget cannot cover,
/// such as an authority check that asks another Node. Each attempt prepares
/// anew and then starts its [`SettlementClock`].
macro_rules! settle_prepared {
	($stage:expr, $policy:expr, |$clock:pat_param| $attempt:expr $(,)?) => {{
		let mut settling =
			$crate::database::leased_settlement::SettlingPrepared::new($stage, $policy);
		loop {
			let clock = settling.next();
			let attempt = clock.cover(async {
				let $clock = clock.clone();
				$attempt.await
			});
			match attempt.await {
				Ok(value) => break Ok(settling.settled(value)),
				Err(error) => {
					if let Some(error) = settling.failed(&clock, error).await {
						break Err(error);
					}
				}
			}
		}
	}};
}
pub(crate) use settle_prepared;

/// How long an obtained result waits before it is saved again.
const PERSIST_PAUSE: Duration = Duration::from_millis(250);

/// [`persist_result`] for an attempt that lends a value only one attempt may
/// hold at a time, such as `&mut OutsideTx` (ADR 0234).
macro_rules! persist {
	($stage:expr, $policy:expr, $window:expr, |$deadline:pat_param| $attempt:expr $(,)?) => {{
		let until = tokio::time::Instant::now() + $window;
		loop {
			let saved =
				$crate::database::leased_settlement::settle!($stage, $policy, |$deadline| $attempt);
			match saved {
				Ok(value) => break Ok(value),
				Err(error) => {
					if !$crate::database::leased_settlement::save_again(&error, until).await {
						break Err(error.into_error());
					}
				}
			}
		}
	}};
}
pub(crate) use persist;

/// Save the result of finished external work, trying again until `window` has
/// passed. The work behind the result is paid for and must not run a second
/// time (ADR 0233 §1), so contention, an outage and a lost commit reply all
/// repeat the save. `attempt` must accept that an earlier try already stored it.
pub(crate) async fn persist_result<T, Attempt, Fut>(
	stage: &'static str,
	policy: SettlementPolicy,
	window: Duration,
	mut attempt: Attempt,
) -> Result<T>
where
	Attempt: FnMut(SettlementDeadline) -> Fut,
	Fut: Future<Output = Result<T>>,
{
	persist!(stage, policy, window, |deadline| attempt(deadline))
}

/// Wait before an obtained result is saved again. `false` once `until` is near
/// or the refusal is not one that waiting can fix.
pub(crate) async fn save_again(error: &SettlementError, until: tokio::time::Instant) -> bool {
	let again = !matches!(error, SettlementError::NonRetryable { .. })
		&& tokio::time::Instant::now() + PERSIST_PAUSE < until;
	if again {
		tokio::time::sleep(PERSIST_PAUSE).await;
	}
	again
}

/// How often a holder returns to a release that contention deferred.
const RECONCILE_PAUSE: Duration = Duration::from_millis(500);

/// Repeat a deferred release until it settles or its lease has expired. The
/// holder of an unexecuted attempt is the only one who can tell it from a
/// working one, so it sweeps its own release instead of leaving the lease to
/// expire (ADR 0233 §2.3). After a crash the lease still expires by itself.
pub(crate) async fn reconcile_until_expiry<Pass, Fut>(
	lease: Duration,
	mut pass: Pass,
) -> Result<ReconciliationOutcome>
where
	Pass: FnMut() -> Fut,
	Fut: Future<Output = Result<ReconciliationOutcome>>,
{
	let until = tokio::time::Instant::now() + lease;
	loop {
		let outcome = pass().await?;
		if !matches!(outcome, ReconciliationOutcome::DeferredForNextSweep { .. })
			|| tokio::time::Instant::now() + RECONCILE_PAUSE >= until
		{
			return Ok(outcome);
		}
		tokio::time::sleep(RECONCILE_PAUSE).await;
	}
}

/// Outcome returned by the workflow's fenced release transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReleaseApplyOutcome {
	Released,
	AlreadyReleased,
	Retained(RetentionReason),
}

/// Outcome of reconciling an unpaid lease release (ADR 0233 §2.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ReconciliationOutcome {
	Released {
		fence: AttemptFence,
	},
	AlreadyReleased {
		fence: AttemptFence,
	},
	Retained {
		fence: AttemptFence,
		reason: RetentionReason,
	},
	/// Transient contention used up the short budget. With `revoked` the durable
	/// revocation is persisted and only the release is left; without it dispatch
	/// authority may still stand, so the next sweep starts from the revocation.
	DeferredForNextSweep {
		fence: AttemptFence,
		revocation_key: String,
		revoked: bool,
	},
	/// Automatic re-dispatch is forbidden for an outcome-unknown attempt whose
	/// provider cannot answer inquiries; escalate to an explicit Intervention.
	EscalatedIntervention {
		fence: AttemptFence,
		reason: RetentionReason,
	},
}

/// Attempt a bounded release using an already-minted [`PreDispatchProof`].
/// If the target lock stays busy past `policy`, return
/// [`ReconciliationOutcome::DeferredForNextSweep`] so the next sweep finishes
/// clearing the persistently revoked reservation.
pub(crate) async fn retry_release_with_proof<ReleaseFn, ReleaseFut>(
	stage: &'static str,
	proof: &PreDispatchProof,
	policy: SettlementPolicy,
	mut apply_release: ReleaseFn,
) -> Result<ReconciliationOutcome>
where
	ReleaseFn: FnMut(PreDispatchProof, SettlementDeadline) -> ReleaseFut,
	ReleaseFut: Future<Output = Result<ReleaseApplyOutcome>>,
{
	match retry_settlement(stage, policy, |deadline| {
		apply_release(proof.clone(), deadline)
	})
	.await
	{
		Ok(ReleaseApplyOutcome::Released) => {
			record_reconcile(stage, "released");
			Ok(ReconciliationOutcome::Released {
				fence: proof.fence().clone(),
			})
		}
		Ok(ReleaseApplyOutcome::AlreadyReleased) => {
			record_reconcile(stage, "already_released");
			Ok(ReconciliationOutcome::AlreadyReleased {
				fence: proof.fence().clone(),
			})
		}
		Ok(ReleaseApplyOutcome::Retained(reason)) => {
			record_reconcile(stage, "retained");
			Ok(ReconciliationOutcome::Retained {
				fence: proof.fence().clone(),
				reason,
			})
		}
		Err(SettlementError::RetryExhausted { error, .. }) => {
			record_reconcile(stage, "deferred_busy");
			tracing::debug!(
				stage,
				subject = %proof.fence().subject_id(),
				generation = proof.fence().generation(),
				revocation_key = proof.revocation_key(),
				%error,
				"deferring fenced unpaid lease release to next sweep"
			);
			Ok(ReconciliationOutcome::DeferredForNextSweep {
				fence: proof.fence().clone(),
				revocation_key: proof.revocation_key().to_owned(),
				revoked: true,
			})
		}
		Err(SettlementError::AmbiguousCommit { error, .. })
		| Err(SettlementError::NonRetryable { error, .. }) => {
			record_reconcile(stage, "failed");
			Err(error)
		}
	}
}

/// A sweep meets the same escalated attempt on every pass (ADR 0195: a repeated
/// warning is keyed). A new generation is a new attempt and logs in full.
fn repeated_escalation(stage: &'static str, fence: &AttemptFence) -> Report {
	static SEEN: LazyLock<Mutex<Repeats>> = LazyLock::new(Default::default);
	SEEN.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner)
		.failed(
			stage,
			&format!("{}:{}", fence.subject_id(), fence.generation()),
			std::time::Instant::now(),
		)
}

/// Reconcile an unpaid leased attempt safely (ADR 0233 §1 & §2.3):
/// 1. Escalate dispatched/outcome-unknown attempts without outcome inquiry to
///    explicit Intervention without ever calling `atomic_revoke` or `apply_release`.
/// 2. Retain any non-`ReservedNeverDispatched` attempt without releasing.
/// 3. For `ReservedNeverDispatched`, atomically verify and persist revocation
///    to mint a [`PreDispatchProof`], then run a bounded fenced release.
/// 4. If either step hits transient contention (e.g. `55P03`) past the budget,
///    return `DeferredForNextSweep`, which says whether the revocation stands.
///
/// Revocation and release share the one budget of `policy`, so a slow revocation
/// leaves less time for the release and never opens a second budget.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn reconcile_unpaid_release<RevokeFn, RevokeFut, ReleaseFn, ReleaseFut>(
	stage: &'static str,
	fence: AttemptFence,
	revocation_key: String,
	state: AttemptState,
	inquiry: OutcomeInquirySupport,
	policy: SettlementPolicy,
	mut atomic_revoke: RevokeFn,
	apply_release: ReleaseFn,
) -> Result<ReconciliationOutcome>
where
	RevokeFn: FnMut(SettlementDeadline) -> RevokeFut,
	RevokeFut: Future<Output = Result<RevocationDecision>>,
	ReleaseFn: FnMut(PreDispatchProof, SettlementDeadline) -> ReleaseFut,
	ReleaseFut: Future<Output = Result<ReleaseApplyOutcome>>,
{
	if let Escalation::Intervention(reason) = evaluate_crash_recovery(state, inquiry) {
		record_release_decision(stage, "escalated_intervention", reason.as_str());
		record_reconcile(stage, "retained");
		let subject = fence.subject_id();
		let generation = fence.generation();
		match repeated_escalation(stage, &fence) {
			Report::First => tracing::warn!(
				stage,
				%subject,
				generation,
				state = state.as_str(),
				reason = reason.as_str(),
				"escalating outcome-unknown leased attempt to intervention without re-dispatch"
			),
			Report::Summary { repeats, since } => tracing::warn!(
				stage,
				%subject,
				generation,
				repeats,
				seconds = since.as_secs(),
				reason = reason.as_str(),
				"outcome-unknown leased attempt still waits for intervention"
			),
			Report::Quiet => {}
		}
		return Ok(ReconciliationOutcome::EscalatedIntervention { fence, reason });
	}
	let started = tokio::time::Instant::now();
	let mut unconfirmed = false;
	let safety = {
		let (unconfirmed, atomic_revoke) = (&mut unconfirmed, &mut atomic_revoke);
		verify_and_revoke(
			stage,
			fence.clone(),
			revocation_key.clone(),
			state,
			|_| async move {
				retry_settlement(stage, policy, atomic_revoke)
					.await
					.map_err(|error| {
						*unconfirmed = error.is_retry_exhausted();
						error.into_error()
					})
			},
		)
		.await
	};
	let safety = match safety {
		Err(error) if unconfirmed => {
			record_reconcile(stage, "deferred_unrevoked");
			tracing::debug!(
				stage,
				subject = %fence.subject_id(),
				generation = fence.generation(),
				%revocation_key,
				%error,
				"deferring fenced revocation of an unpaid lease to next sweep"
			);
			return Ok(ReconciliationOutcome::DeferredForNextSweep {
				fence,
				revocation_key,
				revoked: false,
			});
		}
		other => other?,
	};
	match safety {
		ReleaseSafety::SafeToRelease(proof) => {
			let mut rest = policy;
			rest.retry.budget = policy.retry.budget.saturating_sub(started.elapsed());
			retry_release_with_proof(stage, &proof, rest, apply_release).await
		}
		ReleaseSafety::RetainLeaseForReconciliation(reason) => {
			record_reconcile(stage, "retained");
			Ok(ReconciliationOutcome::Retained { fence, reason })
		}
	}
}

fn record_retry(stage: &'static str, reason: &'static str) {
	metrics::counter!(
		"aidash_leased_settlement_retries_total",
		"stage" => stage,
		"reason" => reason,
	)
	.increment(1);
}

fn record_outcome(stage: &'static str, outcome: &'static str, elapsed_seconds: f64) {
	metrics::counter!(
		"aidash_leased_settlement_outcomes_total",
		"stage" => stage,
		"outcome" => outcome,
	)
	.increment(1);
	metrics::histogram!(
		"aidash_leased_settlement_duration_seconds",
		"stage" => stage,
		"outcome" => outcome,
	)
	.record(elapsed_seconds);
}

fn record_release_decision(stage: &'static str, decision: &'static str, reason: &'static str) {
	metrics::counter!(
		"aidash_leased_settlement_release_decisions_total",
		"stage" => stage,
		"decision" => decision,
		"reason" => reason,
	)
	.increment(1);
}

fn record_reconcile(stage: &'static str, outcome: &'static str) {
	metrics::counter!(
		"aidash_leased_settlement_reconcile_total",
		"stage" => stage,
		"outcome" => outcome,
	)
	.increment(1);
}

#[cfg(test)]
mod tests;
