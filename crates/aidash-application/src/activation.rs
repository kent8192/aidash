//! Database-owned execution responsibility is independent of transport delivery.
use crate::{OutsideTx, Result, TaskGroup, ports::activation::*};
use aidash_domain::capabilities::approvals::ApprovalState;
use aidash_domain::{
	FailureTarget, Run, RunControl, RunMetadata, RunState, WaitingState,
	activation::{Envelope, QuarantineReason},
	run_state::{
		LEASE_RECOVERY_LIMIT, OUTAGE_BOUND, PersistedCapability, RawRun, StateRequirements,
	},
};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use std::{sync::Arc, time::Duration};
use tokio::sync::Semaphore;
use uuid::Uuid;

pub const RECONCILE_BATCH_SIZE: u64 = 128;
/// Extra full nonproductive pages a single Phase 1 discovery pass probes before yielding its cursor.
pub const DISCOVERY_LOOKAHEAD_PAGES: usize = 1;
/// Safety-net cap between idle recovery scans in `event_driven` mode (ADR 0257 §3).
pub const EVENT_DRIVEN_RECOVERY_CAP: Duration = Duration::from_secs(60);
/// Interval between independent-cursor safety-net full `WAITING` audit scans (ADR 0257 §2.4).
pub const SAFETY_NET_AUDIT_INTERVAL: Duration = Duration::from_secs(60);
/// Pause between two pages of one audit walk, so that a long walk leaves room for
/// deliveries and recovery on the same slot.
pub const AUDIT_PAGE_PAUSE: Duration = Duration::from_millis(50);
/// Anti-spin floor applied when a due row is past due or currently unclaimable (ADR 0257 §3).
pub const MIN_RETRY_FLOOR: Duration = Duration::from_millis(250);
/// A worker that cannot load a Run's state leaves it for a capable one and looks again later.
pub const CAPABILITY_RETRY_SECONDS: i64 = 5;

/// Computes the bounded idle sleep duration from all wake deadline sources (ADR 0257 §3).
/// Past-due or unclaimable rows never yield a zero-duration sleep; the floor is clamped
/// to `cap` so short test cadences remain honored.
pub fn bounded_recovery_sleep(
	now: DateTime<Utc>,
	deadlines: WakeDeadlines,
	unclaimable_due: bool,
	cap: Duration,
) -> Duration {
	let floor = MIN_RETRY_FLOOR.min(cap);
	if unclaimable_due {
		return floor;
	}
	let Some(earliest) = deadlines.earliest() else {
		return cap;
	};
	let delta = earliest.signed_duration_since(now);
	let wait = if delta <= chrono::Duration::zero() {
		floor
	} else {
		delta.to_std().unwrap_or(cap)
	};
	wait.clamp(floor, cap)
}

struct ReadAdapter<'a>(&'a mut dyn SchedulingScope);

#[async_trait]
impl DiscoveryScope for ReadAdapter<'_> {
	fn capabilities(&self) -> &[PersistedCapability] {
		self.0.capabilities()
	}
	fn holds_recoveries(&self) -> bool {
		self.0.holds_recoveries()
	}
	async fn now(&mut self) -> Result<DateTime<Utc>> {
		self.0.now().await
	}
	async fn lease_until(&mut self, run: Uuid) -> Result<Option<DateTime<Utc>>> {
		self.0.lease_until(run).await
	}
	async fn candidates(&mut self, cursor: RecoveryCursor) -> Result<Vec<RawRun>> {
		self.0.candidates(None, cursor).await
	}
	async fn earliest_future_wake(&mut self, _now: DateTime<Utc>) -> Result<Option<DateTime<Utc>>> {
		Ok(None)
	}
	async fn placement_eligible(
		&mut self,
		run: Uuid,
		space: Uuid,
		now: DateTime<Utc>,
	) -> Result<bool> {
		self.0.placement_turn(run, space, now).await
	}
	async fn completion_review_decided(&mut self, id: Uuid) -> Result<bool> {
		self.0.completion_review_decided(id).await
	}
	async fn human_answered(&mut self, id: Uuid) -> Result<bool> {
		self.0.human_answered(id).await
	}
	async fn input_after(
		&mut self,
		run: Uuid,
		seq: i64,
		filter: aidash_domain::run_input::InputWakeFilter,
	) -> Result<bool> {
		self.0.input_after(run, seq, filter).await
	}
	async fn operation_finished(&mut self, run: Uuid, operation: Uuid) -> Result<bool> {
		self.0.operation_finished(run, operation).await
	}
	async fn profile_hold_resolved(
		&mut self,
		run: Uuid,
		hold_id: Uuid,
		hold_generation: u64,
	) -> Result<bool> {
		self.0
			.profile_hold_resolved(run, hold_id, hold_generation)
			.await
	}
	async fn external_agent_allowance_released(
		&mut self,
		run: Uuid,
		operation: Uuid,
	) -> Result<Option<bool>> {
		self.0
			.external_agent_allowance_released(run, operation)
			.await
	}
	async fn next_wait_event(
		&mut self,
		run: Uuid,
		cursor: i64,
		filter: &aidash_domain::WaitFilter,
	) -> Result<Option<DateTime<Utc>>> {
		self.0.next_wait_event(run, cursor, filter).await
	}
	async fn approval(&mut self, id: Uuid) -> Result<Option<Approval>> {
		self.0.approval(id).await
	}
	async fn outage_turn(
		&mut self,
		run: Uuid,
		outage_id: &str,
		now: DateTime<Utc>,
	) -> Result<OutageTurn> {
		self.0.outage_turn(run, outage_id, now).await
	}
	async fn dependencies_ready(&mut self, task: Uuid) -> Result<bool> {
		self.0.dependencies_ready(task).await
	}
}

/// Capabilities the Run's stored requirement needs beyond what the worker advertises.
/// Only the envelope's requirement is read, so a state the worker cannot decode is still judged.
fn unmet_capabilities(raw: &RawRun, supported: &[PersistedCapability]) -> Vec<String> {
	StateRequirements::from_pending(&raw.pending)
		.map(|requires| requires.unmet(supported))
		.unwrap_or_default()
}
/// Why this worker cannot load the Run: the stored requirement it does not meet, or,
/// for state a newer build wrote without declaring one, the decoding mismatch. A cancelled
/// Run is never gated, because `lease` finishes its cancellation without loading the state.
fn capability_gap(raw: &RawRun, supported: &[PersistedCapability]) -> Vec<String> {
	if raw.control == RunControl::Cancelled {
		return Vec::new();
	}
	let unmet = unmet_capabilities(raw, supported);
	if !unmet.is_empty() {
		return unmet;
	}
	match raw.decode() {
		Err(aidash_domain::Error::UnsupportedState(reason)) => vec![reason],
		_ => Vec::new(),
	}
}
fn skipped_for_capability(run: Uuid, unmet: &[String]) {
	metrics::counter!("aidash_activation_capability_skips_total").increment(1);
	tracing::debug!(run_id=%run, missing=%unmet.join(","), "run waits for a worker with the capabilities its state needs");
}

/// Whether the Run's end already belongs to failure delivery or to its Card Writer
/// (Settle Wait), so no worker claims it.
fn ends_elsewhere(raw: &RawRun) -> bool {
	aidash_domain::run_state::decode(raw.metadata.phase, raw.pending.clone()).is_ok_and(
		|(state, _)| {
			matches!(
				aidash_domain::run_state::contracts::derive_lifecycle(&state, raw.metadata.control),
				aidash_domain::run_state::ExecutionLifecycle::Ending(
					aidash_domain::run_state::EndingState::FailureDelivery { .. }
						| aidash_domain::run_state::EndingState::SettleWait { .. }
				)
			)
		},
	)
}

/// Database time and locked records govern readiness, including malformed state.
pub async fn due(
	scope: &mut dyn SchedulingScope,
	raw: &RawRun,
	now: DateTime<Utc>,
	node: &str,
) -> Result<Option<DateTime<Utc>>> {
	due_read_only(&mut ReadAdapter(scope), raw, now, node).await
}

/// Read-only readiness predicate shared by Phase 1 discovery and Phase 2 claim verification.
pub async fn due_read_only(
	scope: &mut dyn DiscoveryScope,
	raw: &RawRun,
	now: DateTime<Utc>,
	node: &str,
) -> Result<Option<DateTime<Utc>>> {
	let m = &raw.metadata;
	if m.phase.is_terminal() || m.control == RunControl::Paused {
		return Ok(None);
	}
	if m.lease_owner.is_some()
		&& let Some(until) = scope.lease_until(m.id).await?.filter(|d| *d > now)
	{
		return Ok(Some(until));
	}
	let Ok((state, recovery, tenant_deletion)) =
		aidash_domain::run_state::decode_with_deletion(m.phase, raw.pending.clone())
	else {
		return Ok(Some(now));
	};
	let slot = aidash_domain::run_state::RunSlot {
		state,
		recovery,
		control: m.control,
		control_revision: m.control_revision,
		control_source: m.control_source,
		causes: m.causes.clone(),
		tenant_deletion,
		active_intervention: None,
		step: m.step,
		observed_input_seq: m.observed_input_seq,
		lease_owner: m.lease_owner,
	};
	let scheduling = slot.scheduling();
	if m.control == RunControl::Cancelled
		&& matches!(
			scheduling,
			aidash_domain::run_state::SchedulingContract::WorkerNow
		) {
		return Ok(Some(now));
	}
	let due = match aidash_domain::activation::evaluate_scheduling(&scheduling, now) {
		aidash_domain::activation::SchedulingDecision::CardWriterOwned { .. } => return Ok(None),
		aidash_domain::activation::SchedulingDecision::DeferUntil(None) => return Ok(None),
		aidash_domain::activation::SchedulingDecision::DeferUntil(Some(wake_at)) => Some(wake_at),
		aidash_domain::activation::SchedulingDecision::ClaimableNow { due_at } => Some(due_at),
		aidash_domain::activation::SchedulingDecision::CheckTrigger(trigger) => match trigger {
			aidash_domain::run_state::ActivationTrigger::TaskWait {
				wake_at,
				cursor,
				team_wait,
			} => {
				let observed = match &slot.state {
					RunState::Waiting(wait) => match wait.as_ref() {
						WaitingState::TaskWait { resume, .. } => {
							resume.wait_input_cursor(m.observed_input_seq, team_wait)
						}
						_ => m.observed_input_seq,
					},
					_ => m.observed_input_seq,
				};
				// A team wait ends only for what can end it (#1418 decision 4): moving the
				// read cursor past other events never schedules the Run again.
				let filter = aidash_domain::WaitFilter::from_recovery(&slot.recovery);
				if slot.recovery.wait_continuation.is_some()
					|| scope.input_after(m.id, observed, filter.inputs()).await?
				{
					Some(now)
				} else if !m.is_local(node) {
					Some(wake_at.min(m.updated_at + slot.recovery.home_poll.delay()))
				} else {
					let event = scope.next_wait_event(m.id, cursor, &filter).await?;
					Some(event.unwrap_or(wake_at).min(wake_at))
				}
			}
			aidash_domain::run_state::ActivationTrigger::Operation {
				operation_id,
				wake_at,
			} => {
				let included = match &slot.state {
					RunState::Waiting(wait) => match wait.as_ref() {
						WaitingState::Operation { resume, .. } => resume.included_input_seq,
						_ => m.observed_input_seq,
					},
					_ => m.observed_input_seq,
				};
				if scope
					.input_after(
						m.id,
						included,
						aidash_domain::run_input::InputWakeFilter::Any,
					)
					.await? || scope.operation_finished(m.id, operation_id).await?
				{
					Some(now)
				} else {
					Some(wake_at)
				}
			}
			aidash_domain::run_state::ActivationTrigger::ExternalAgentAllowance { resets_at } => {
				let (included, operation) = match &slot.state {
					RunState::Waiting(wait) => match wait.as_ref() {
						WaitingState::ExternalAgentAllowance { resume, .. } => (
							resume.included_input_seq,
							crate::external_agent::allowance_operation(resume),
						),
						_ => (m.observed_input_seq, None),
					},
					_ => (m.observed_input_seq, None),
				};
				if scope
					.input_after(
						m.id,
						included,
						aidash_domain::run_input::InputWakeFilter::Any,
					)
					.await?
				{
					Some(now)
				} else {
					let released = match operation {
						Some(operation) => {
							scope
								.external_agent_allowance_released(m.id, operation)
								.await?
						}
						None => None,
					};
					match released {
						// The shared outage of the account decides, and it can know a
						// later reset than this Run's own refusal did.
						Some(released) => released.then_some(now),
						None => resets_at,
					}
				}
			}
			aidash_domain::run_state::ActivationTrigger::ProfileHold {
				hold_id,
				hold_generation,
			} => {
				// The Run's own subscription decides, never a clock: polling would
				// send the turn again while the hold is still open.
				scope
					.profile_hold_resolved(m.id, hold_id, hold_generation)
					.await?
					.then_some(now)
			}
			aidash_domain::run_state::ActivationTrigger::Outage {
				outage_id,
				started_at,
				wake_at,
			} => Some(match scope.outage_turn(m.id, &outage_id, now).await? {
				OutageTurn::Now => now,
				// A provider may name a retry after the Run's own Outage Bound; the Run
				// still pauses for a person when the bound passes (ADR 0184).
				OutageTurn::At { due, .. } => due.min(started_at + OUTAGE_BOUND),
				OutageTurn::Wait { .. } => wake_at,
			}),
			aidash_domain::run_state::ActivationTrigger::CompletionReview { review_id } => scope
				.completion_review_decided(review_id)
				.await?
				.then_some(now),
			aidash_domain::run_state::ActivationTrigger::HumanRequest {
				request_id,
				answer_by,
			} => {
				if raw.context["binding_snapshot"]["remote"] == true {
					Some(m.updated_at + slot.recovery.home_poll.delay())
				} else if scope.human_answered(request_id).await? {
					Some(now)
				} else {
					answer_by
				}
			}
			aidash_domain::run_state::ActivationTrigger::Reconciliation { request_id } => {
				if raw.context["binding_snapshot"]["remote"] == true {
					Some(m.updated_at + slot.recovery.home_poll.delay())
				} else if scope.human_answered(request_id).await? {
					Some(now)
				} else {
					None
				}
			}
			aidash_domain::run_state::ActivationTrigger::Approval {
				request_id: Some(request_id),
				expires_at,
				..
			} => {
				if raw.context["binding_snapshot"]["remote"] == true {
					Some(m.updated_at + slot.recovery.home_poll.delay())
				} else if scope.human_answered(request_id).await? {
					Some(now)
				} else {
					expires_at
				}
			}
			aidash_domain::run_state::ActivationTrigger::Approval {
				approval_id: Some(approval_id),
				..
			} => match scope.approval(approval_id).await? {
				Some(Approval {
					state: ApprovalState::Pending,
					expires_at,
				}) => expires_at,
				Some(Approval {
					state: ApprovalState::AwaitingHome,
					..
				}) => Some(m.updated_at + slot.recovery.home_poll.delay()),
				_ => Some(now),
			},
			aidash_domain::run_state::ActivationTrigger::Approval { .. } => Some(now),
			aidash_domain::run_state::ActivationTrigger::Dependencies { wake_at } => {
				if m.is_local(node) {
					if scope.dependencies_ready(m.task_id).await? {
						Some(now)
					} else {
						Some(wake_at)
					}
				} else {
					Some(wake_at)
				}
			}
		},
	};
	let due = if raw.decode().is_err() && !slot.state.failure_delivery() {
		Some(now)
	} else {
		due
	};
	let retry_at = slot
		.recovery
		.retry
		.as_ref()
		.map(|r| r.at)
		.filter(|d| *d > now);
	let mut due = due.map(|d| retry_at.map_or(d, |r| d.max(r)));
	if let (Some(at), Some(wait)) = (due, slot.recovery.placement) {
		let at = at.max(wait.due());
		due = Some(
			if at <= now && !scope.placement_eligible(m.id, wait.space, now).await? {
				// Revisit a skipped candidate without resetting its original age.
				now + chrono::Duration::seconds(1)
			} else {
				at
			},
		);
	}
	Ok(due)
}

/// The kind of the shared Outage whose wake reached a Run before its turn.
async fn futile_outage_wake(
	scope: &mut dyn SchedulingScope,
	raw: &RawRun,
	now: DateTime<Utc>,
) -> Result<Option<String>> {
	let Ok((RunState::Waiting(wait), _)) =
		aidash_domain::run_state::decode(raw.metadata.phase, raw.pending.clone())
	else {
		return Ok(None);
	};
	let WaitingState::Outage {
		outage_id: Some(id),
		..
	} = wait.as_ref()
	else {
		return Ok(None);
	};
	Ok(match scope.outage_turn(raw.metadata.id, id, now).await? {
		OutageTurn::Now => None,
		OutageTurn::At { kind, .. } | OutageTurn::Wait { kind } => Some(kind),
	})
}

fn earliest(current: &mut Option<DateTime<Utc>>, candidate: Option<DateTime<Utc>>) {
	if let Some(at) = candidate {
		*current = Some(current.map_or(at, |existing| existing.min(at)));
	}
}

/// Phase 1 READ ONLY discovery (ADR 0257): scans unlocked fair-ordered candidate
/// pages with bounded lookahead on a full nonproductive page, returning either
/// due `(id, revision)` refs or the earliest future wake deadlines.
pub async fn discover(
	scope: &mut dyn DiscoveryScope,
	node: &str,
	mut cursor: RecoveryCursor,
	mut round: Option<DateTime<Utc>>,
) -> Result<DiscoveryBatch> {
	let now = scope.now().await?;
	// Claiming the first of several candidates rewinds the cursor to the
	// front. Keep this round until the other candidates get their turn.
	let resumed = cursor.is_some() || round.is_some();
	let mut seen = std::collections::HashSet::new();
	let mut candidates = Vec::new();
	let mut next_wake_at = None;
	let mut false_positives = 0_u64;
	let mut more = discover_pass(
		scope,
		node,
		now,
		&mut cursor,
		round,
		&mut seen,
		&mut candidates,
		&mut next_wake_at,
		&mut false_positives,
	)
	.await?;
	if candidates.is_empty() && resumed && cursor.is_none() {
		round = None;
		more = discover_pass(
			scope,
			node,
			now,
			&mut cursor,
			round,
			&mut seen,
			&mut candidates,
			&mut next_wake_at,
			&mut false_positives,
		)
		.await?;
	}
	let mut deadlines = WakeDeadlines {
		next_wake_at,
		activation_due_at: None,
		lease_until: None,
	};
	if candidates.is_empty() {
		deadlines.merge(scope.wake_deadlines(now).await?);
	}
	let earliest_wake = deadlines.earliest();
	Ok(DiscoveryBatch {
		candidates,
		now,
		next_wake_at: earliest_wake,
		deadlines,
		next_cursor: cursor,
		round: round.unwrap_or(now),
		more,
		false_positives,
	})
}

/// Independent-cursor safety-net audit over one bounded page of non-paused
/// `WAITING` Runs in a `READ ONLY` snapshot (ADR 0257 §2.4). Bypasses the
/// Phase 1 candidate union pre-filter so unforeseen producer wake omissions are
/// still discovered and handed to Phase 2 single-candidate claim.
pub async fn audit_waiting(
	scope: &mut dyn DiscoveryScope,
	node: &str,
	mut after: AuditCursor,
) -> Result<WaitingAuditBatch> {
	let now = scope.now().await?;
	let rows = scope.waiting_audit_page(after).await?;
	if rows.is_empty() {
		return Ok(WaitingAuditBatch {
			candidates: Vec::new(),
			next_cursor: None,
			scanned: 0,
			missed: Vec::new(),
		});
	}
	let scanned = rows.len() as u64;
	let more = rows.len() == RECONCILE_BATCH_SIZE as usize;
	let mut candidates = Vec::new();
	for raw in rows {
		let m = &raw.metadata;
		after = Some(m.id);
		let cancelled = m.control == RunControl::Cancelled;
		let unmet = unmet_capabilities(&raw, scope.capabilities());
		if !unmet.is_empty() && !cancelled {
			skipped_for_capability(m.id, &unmet);
			continue;
		}
		let Some(eligible_at) = due_read_only(scope, &raw, now, node).await? else {
			continue;
		};
		if eligible_at > now {
			continue;
		}
		if ends_elsewhere(&raw) {
			continue;
		}
		if m.lease_owner.is_some() && !cancelled && scope.holds_recoveries() {
			continue;
		}
		candidates.push(CandidateRef {
			id: m.id,
			revision: m.revision,
			updated_at: m.updated_at,
		});
	}
	let next_cursor = more.then_some(after).flatten();
	let mut missed: Vec<Uuid> = candidates.iter().map(|candidate| candidate.id).collect();
	if !missed.is_empty() {
		let offered = scope.offered(&missed).await?;
		missed.retain(|id| !offered.contains(id));
	}
	Ok(WaitingAuditBatch {
		missed,
		candidates,
		next_cursor,
		scanned,
	})
}

/// Returns whether the last page it read was full, so candidates may follow it.
#[allow(clippy::too_many_arguments)]
async fn discover_pass(
	scope: &mut dyn DiscoveryScope,
	node: &str,
	now: DateTime<Utc>,
	cursor: &mut RecoveryCursor,
	round: Option<DateTime<Utc>>,
	seen: &mut std::collections::HashSet<Uuid>,
	candidates: &mut Vec<CandidateRef>,
	next_wake_at: &mut Option<DateTime<Utc>>,
	false_positives: &mut u64,
) -> Result<bool> {
	let mut lookahead_pages = 0usize;
	let mut had_a_turn = false;
	loop {
		let rows = scope.candidates(*cursor).await?;
		if rows.is_empty() {
			*cursor = None;
			return Ok(false);
		}
		let more = rows.len() == RECONCILE_BATCH_SIZE as usize;
		let mut fresh = false;
		for raw in rows {
			let m = &raw.metadata;
			// This Run changed after the round began, so it had its turn in it or came
			// due meanwhile. A Run that is due again after every step would otherwise
			// come up behind the cursor each time, and the scan would never return to
			// the older Runs in front of it. The next round offers it (#1860).
			if round.is_some_and(|round| m.updated_at > round) {
				(fresh, had_a_turn) = (true, true);
				*cursor = Some((m.updated_at, m.id));
				continue;
			}
			if !seen.insert(m.id) {
				continue;
			}
			fresh = true;
			*cursor = Some((m.updated_at, m.id));
			let cancelled = m.control == RunControl::Cancelled;
			let unmet = unmet_capabilities(&raw, scope.capabilities());
			if !unmet.is_empty() && !cancelled {
				skipped_for_capability(m.id, &unmet);
				continue;
			}
			let Some(eligible_at) = due_read_only(scope, &raw, now, node).await? else {
				*false_positives += 1;
				continue;
			};
			if eligible_at > now {
				*false_positives += 1;
				earliest(next_wake_at, Some(eligible_at));
				continue;
			}
			if ends_elsewhere(&raw) {
				continue;
			}
			if m.lease_owner.is_some() && !cancelled && scope.holds_recoveries() {
				continue;
			}
			candidates.push(CandidateRef {
				id: m.id,
				revision: m.revision,
				updated_at: m.updated_at,
			});
		}
		if !candidates.is_empty() {
			return Ok(more);
		}
		if !fresh || !more {
			*cursor = None;
			return Ok(false);
		}
		if lookahead_pages >= DISCOVERY_LOOKAHEAD_PAGES {
			if had_a_turn {
				// Due Runs were passed over, so begin the next round now.
				*cursor = None;
				return Ok(false);
			}
			return Ok(true);
		}
		lookahead_pages += 1;
	}
}

async fn exceeded_recovery_limit(
	scope: &mut dyn SchedulingScope,
	metadata: &RunMetadata,
	recoveries: u32,
) -> Result<Option<u32>> {
	if metadata.control == RunControl::Cancelled {
		return Ok(None);
	}
	// The count includes the recovery a lost Isolated Step charged when it
	// started, so a count above the bound means this claim would be one
	// recovery too many (#604).
	// Only a count above the smallest limit a Tenant may set needs its own.
	let limit = if recoveries > *aidash_domain::run_state::LEASE_RECOVERY_LIMITS.start() {
		scope.lease_recovery_limit(metadata.id).await?
	} else {
		LEASE_RECOVERY_LIMIT
	};
	Ok((recoveries > limit).then_some(limit))
}

async fn fail_crash_loop(
	scope: &mut dyn SchedulingScope,
	owned: &RunMetadata,
	token: Uuid,
	now: DateTime<Utc>,
	node: &str,
	limit: u32,
	recoveries: u32,
) -> Result<()> {
	let state = RunState::Waiting(Box::new(WaitingState::FailureDelivery {
		target: FailureTarget::Failed,
		wake_at: now,
		last_delivery_error: None,
	}));
	let reason = format!(
		"This step was taken over from its worker {limit} times in a row because the worker stopped, stalled or was cut off from the database, so Aidash stopped retrying it."
	);
	scope
		.crash_loop(owned, token, &state, &reason, node, recoveries - 1)
		.await?;
	metrics::counter!("aidash_worker_crash_loop_failures_total").increment(1);
	Ok(())
}

/// Phase 2 outcome for a single locked candidate row.
pub enum ClaimAttempt {
	Claimed(Box<Run>),
	/// Candidate state was handed off to repair/cancellation delivery and committed.
	Repaired,
	/// Row changed, contended, or is no longer due; caller should roll back and move on.
	Skipped,
}

/// Phase 2 single-candidate claim transaction (ADR 0257): locks only `candidate.id`
/// at `candidate.revision`, re-verifies domain `due()` (including the Tenant + Space
/// placement admission boundary), and claims or repairs it without locking any other row.
pub async fn claim_discovered(
	scope: &mut dyn SchedulingScope,
	candidate: CandidateRef,
	token: Uuid,
	seconds: i32,
	node: &str,
) -> Result<ClaimAttempt> {
	let now = scope.now().await?;
	let probe = RawRun {
		metadata: aidash_domain::RunMetadata {
			id: candidate.id,
			task_id: Uuid::nil(),
			thread_id: Uuid::nil(),
			node: aidash_domain::nodes::NodeName::derived("candidate"),
			home_node: String::new(),
			agent_id: String::new(),
			agent_version: String::new(),
			phase: aidash_domain::RunPhase::Ready,
			control: RunControl::Active,
			control_revision: 0,
			control_source: Default::default(),
			step: 0,
			revision: candidate.revision,
			observed_input_seq: 0,
			ledger_worker_ready: false,
			causes: Default::default(),
			lease_owner: None,
			updated_at: candidate.updated_at,
		},
		context: serde_json::Value::Null,
		pending: serde_json::Value::Null,
	};
	let Some(raw) = scope.lock_candidate(&probe).await? else {
		return Ok(ClaimAttempt::Skipped);
	};
	let m = &raw.metadata;
	let cancelled = m.control == RunControl::Cancelled;
	let unmet = unmet_capabilities(&raw, scope.capabilities());
	if !unmet.is_empty() && !cancelled {
		skipped_for_capability(m.id, &unmet);
		return Ok(ClaimAttempt::Skipped);
	}
	let Some(eligible_at) = due(scope, &raw, now, node).await? else {
		return Ok(ClaimAttempt::Skipped);
	};
	if eligible_at > now {
		return Ok(ClaimAttempt::Skipped);
	}
	if ends_elsewhere(&raw) {
		return Ok(ClaimAttempt::Skipped);
	}
	let decoded = if unmet.is_empty() {
		raw.decode()
	} else {
		Err(aidash_domain::Error::UnsupportedState(unmet.join(", ")))
	};
	let mut run = match decoded {
		Ok(run) => run,
		Err(aidash_domain::Error::UnsupportedState(reason)) if !cancelled => {
			skipped_for_capability(m.id, &[reason]);
			return Ok(ClaimAttempt::Skipped);
		}
		Err(aidash_domain::Error::UnsupportedState(reason)) => {
			let state = RunState::Waiting(Box::new(WaitingState::FailureDelivery {
				target: FailureTarget::Cancelled,
				wake_at: now,
				last_delivery_error: None,
			}));
			return if let Some(owned) = scope.repair_lease(&raw.metadata, token, seconds).await? {
				scope.cancel_unloadable(&owned, token, &state).await?;
				tracing::info!(run_id=%m.id, missing=%reason, "cancelled run handed to cancellation delivery without loading its state");
				Ok(ClaimAttempt::Repaired)
			} else {
				Ok(ClaimAttempt::Skipped)
			};
		}
		Err(error) => {
			let repair_now = scope.now().await?;
			let state = RunState::Waiting(Box::new(WaitingState::FailureDelivery {
				target: if cancelled {
					FailureTarget::Cancelled
				} else {
					FailureTarget::Failed
				},
				wake_at: repair_now,
				last_delivery_error: None,
			}));
			return if let Some(owned) = scope.repair_lease(&raw.metadata, token, seconds).await? {
				scope
					.invalid_state(&owned, token, &state, &error.to_string(), node)
					.await?;
				Ok(ClaimAttempt::Repaired)
			} else {
				Ok(ClaimAttempt::Skipped)
			};
		}
	};
	if m.lease_owner.is_some() && !cancelled && scope.holds_recoveries() {
		tracing::info!(run_id = %m.id, "left an expired lease for its owner after a database outage");
		return Ok(ClaimAttempt::Skipped);
	}
	if m.lease_owner.is_some() {
		let recoveries = run.recovery.lease_recoveries;
		if let Some(limit) = exceeded_recovery_limit(scope, m, recoveries).await? {
			return if let Some(owned) = scope.repair_lease(&raw.metadata, token, seconds).await? {
				fail_crash_loop(scope, &owned, token, now, node, limit, recoveries).await?;
				Ok(ClaimAttempt::Repaired)
			} else {
				Ok(ClaimAttempt::Skipped)
			};
		}
		run.recovery.lease_recoveries = recoveries.max(1);
	}
	if let Some(claimed) = scope.lease(&run, token, seconds, node).await? {
		if claimed.recovery.lease_recoveries > 0 {
			tracing::warn!(run_id = %claimed.id, lease_recoveries = claimed.recovery.lease_recoveries, isolated = true, worker_pid = std::process::id(), "lease recovered; next step will run isolated");
		}
		return Ok(ClaimAttempt::Claimed(Box::new(claimed)));
	}
	Ok(ClaimAttempt::Skipped)
}

/// Targeted notification and keyset recovery share exactly the same eligibility path.
pub async fn lease(
	scope: &mut dyn SchedulingScope,
	token: Uuid,
	seconds: i32,
	target: Option<Uuid>,
	node: &str,
	cursor: &mut RecoveryCursor,
) -> Result<Option<Run>> {
	let resumed = target.is_none() && cursor.is_some();
	let mut seen = std::collections::HashSet::new();
	if let Some(run) = lease_pass(scope, token, seconds, target, node, cursor, &mut seen).await? {
		return Ok(Some(run));
	}
	// The claim order ranks each Run within its Card (#1403), so a Run that became
	// due after the cursor passed its place can sort before the cursor. A scan that
	// resumed mid-way and reached the end starts once more from the front, so a
	// worker never reports nothing to run while a due Run waits.
	if resumed && cursor.is_none() {
		return lease_pass(scope, token, seconds, target, node, cursor, &mut seen).await;
	}
	Ok(None)
}

async fn lock_for_claim(
	scope: &mut dyn SchedulingScope,
	target: Option<Uuid>,
	raw: &RawRun,
) -> Result<Option<RawRun>> {
	if target.is_some() {
		Ok(Some(raw.clone()))
	} else {
		scope.lock_candidate(raw).await
	}
}

async fn lease_pass(
	scope: &mut dyn SchedulingScope,
	token: Uuid,
	seconds: i32,
	target: Option<Uuid>,
	node: &str,
	cursor: &mut RecoveryCursor,
	seen: &mut std::collections::HashSet<Uuid>,
) -> Result<Option<Run>> {
	let now = scope.now().await?;
	let mut looked_ahead = false;
	loop {
		let rows = scope.candidates(target, *cursor).await?;
		if rows.is_empty() {
			*cursor = None;
			return Ok(None);
		}
		let more = rows.len() == 128 && target.is_none();
		let mut fresh = false;
		let mut contended_skips = 0usize;
		let mut future_wait = false;
		for raw in rows {
			let m = &raw.metadata;
			if target.is_none() && !seen.insert(m.id) {
				continue;
			}
			fresh = true;
			*cursor = Some((m.updated_at, m.id));
			// Cancellation needs no state, so a cancelled Run never waits for a capable worker.
			let cancelled = m.control == RunControl::Cancelled;
			let unmet = unmet_capabilities(&raw, scope.capabilities());
			if !unmet.is_empty() && !cancelled {
				skipped_for_capability(m.id, &unmet);
				continue;
			}
			let Some(eligible_at) = due(scope, &raw, now, node).await? else {
				continue;
			};
			if eligible_at > now {
				future_wait = true;
				continue;
			}
			if ends_elsewhere(&raw) {
				continue;
			}
			let decoded = if unmet.is_empty() {
				raw.decode()
			} else {
				Err(aidash_domain::Error::UnsupportedState(unmet.join(", ")))
			};
			let mut run = match decoded {
				Ok(run) => run,
				// State written by a newer build is intact; a capable worker will load it.
				Err(aidash_domain::Error::UnsupportedState(reason)) if !cancelled => {
					skipped_for_capability(m.id, &[reason]);
					continue;
				}
				// A cancelled Run no longer needs that state. Cancellation delivery reads only
				// metadata, so this worker finishes the cancellation instead of stalling it.
				Err(aidash_domain::Error::UnsupportedState(reason)) => {
					let state = RunState::Waiting(Box::new(WaitingState::FailureDelivery {
						target: FailureTarget::Cancelled,
						wake_at: now,
						last_delivery_error: None,
					}));
					let Some(locked) = lock_for_claim(scope, target, &raw).await? else {
						contended_skips += 1;
						continue;
					};
					if let Some(owned) =
						scope.repair_lease(&locked.metadata, token, seconds).await?
					{
						scope.cancel_unloadable(&owned, token, &state).await?;
						tracing::info!(run_id=%m.id, missing=%reason, "cancelled run handed to cancellation delivery without loading its state");
					} else {
						contended_skips += 1;
					}
					continue;
				}
				Err(error) => {
					let repair_now = scope.now().await?;
					let state = RunState::Waiting(Box::new(WaitingState::FailureDelivery {
						target: if m.control == RunControl::Cancelled {
							FailureTarget::Cancelled
						} else {
							FailureTarget::Failed
						},
						wake_at: repair_now,
						last_delivery_error: None,
					}));
					let Some(locked) = lock_for_claim(scope, target, &raw).await? else {
						contended_skips += 1;
						continue;
					};
					if let Some(owned) =
						scope.repair_lease(&locked.metadata, token, seconds).await?
					{
						scope
							.invalid_state(&owned, token, &state, &error.to_string(), node)
							.await?;
					} else {
						contended_skips += 1;
					}
					continue;
				}
			};
			if m.lease_owner.is_some() && !cancelled && scope.holds_recoveries() {
				// The database came back moments ago, so this lease most likely
				// expired during the outage while its worker kept running. Taking the
				// Run now would charge it a Lease Recovery its worker never caused;
				// the worker renews it first, and a dead one's Run is taken once the
				// hold ends (#786).
				tracing::info!(run_id = %m.id, "left an expired lease for its owner after a database outage");
				continue;
			}
			if m.lease_owner.is_some() {
				let recoveries = run.recovery.lease_recoveries;
				if let Some(limit) = exceeded_recovery_limit(scope, m, recoveries).await? {
					let Some(locked) = lock_for_claim(scope, target, &raw).await? else {
						contended_skips += 1;
						continue;
					};
					if let Some(owned) =
						scope.repair_lease(&locked.metadata, token, seconds).await?
					{
						fail_crash_loop(scope, &owned, token, now, node, limit, recoveries).await?;
					} else {
						contended_skips += 1;
					}
					continue;
				}
				// The first recovery marks the step for isolation. Later ones were
				// charged when their Isolated Step acquired the gate, so a Run that
				// only waited behind another Isolated Step is not charged again.
				run.recovery.lease_recoveries = recoveries.max(1);
			}
			if lock_for_claim(scope, target, &raw).await?.is_none() {
				contended_skips += 1;
				continue;
			}
			if let Some(claimed) = scope.lease(&run, token, seconds, node).await? {
				if claimed.recovery.lease_recoveries > 0 {
					tracing::warn!(run_id = %claimed.id, lease_recoveries = claimed.recovery.lease_recoveries, isolated = true, worker_pid = std::process::id(), "lease recovered; next step will run isolated");
				}
				return Ok(Some(claimed));
			}
			contended_skips += 1;
		}
		if !fresh {
			*cursor = None;
			return Ok(None);
		}
		if !more {
			*cursor = None;
			return Ok(None);
		}
		// Probe one extra page of future waits per pass. A further full
		// idle page retains the cursor for the next paced recovery.
		if contended_skips == 0 {
			if !future_wait || looked_ahead {
				return Ok(None);
			}
			looked_ahead = true;
		}
	}
}

pub enum Handoff {
	Claimed(Box<Run>, Uuid),
	Recorded,
	/// Judged now and put off to a later time. [`claim`] counts it once it is
	/// committed and answers `Recorded`.
	Deferred,
	Invalid,
}

pub async fn claim(
	outside: &mut OutsideTx,
	repository: &dyn ActivationRepository,
	envelope: &Envelope,
) -> Result<Handoff> {
	let handoff = repository.claim_envelope(outside, envelope).await?;
	// The transaction is committed by now, so these report what the database holds.
	match &handoff {
		Handoff::Claimed(run, _) => {
			metrics::counter!("aidash_activation_claims_total", "source" => "notification")
				.increment(1);
			tracing::info!(run_id=%run.id, activation_id=%envelope.activation_id, generation=envelope.generation, revision=run.revision, worker_pid=std::process::id(), "activation lease committed");
		}
		Handoff::Deferred => {
			metrics::counter!("aidash_activation_deferred_total").increment(1);
			return Ok(Handoff::Recorded);
		}
		Handoff::Recorded | Handoff::Invalid => {}
	}
	Ok(handoff)
}

/// Judge one delivery inside the caller's transaction. Report nothing here: the
/// transaction can still fail to commit (ADR 0220).
pub async fn claim_with_scope(
	scope: &mut dyn ClaimScope,
	node_id: &str,
	lease_seconds: i32,
	envelope: &Envelope,
) -> Result<Handoff> {
	let run = scope.lock_run(envelope.run_id).await?;
	let row = scope.lock_obligation(envelope.activation_id).await?;
	let Some(row) = row.filter(|r| r.matches(envelope)) else {
		return Ok(Handoff::Invalid);
	};
	if row.recorded() {
		return Ok(Handoff::Recorded);
	}
	let now = scope.now().await?;
	let obligation_state = row.obligation_state()?;
	let slot = aidash_domain::activation::ObligationSlot {
		id: row.id,
		generation: row.generation,
		run_id: row.run_id,
		run_revision: row.run_revision,
		state: obligation_state,
		due_at: Some(now),
		lease_token: None,
		claim_source: None,
		disposition: None,
		publication: aidash_domain::activation::PublicationState::initial(row.publication_epoch),
	};
	let has_newer = match &run {
		Some(run) if !run.phase().is_terminal() && run.revision > row.run_revision => {
			scope.newer_transition(&row, run).await?
		}
		_ => false,
	};
	let evaluation = aidash_domain::activation::next(
		slot,
		aidash_domain::activation::ObligationEvent::EvaluateRun {
			run_exists: run.is_some(),
			run_terminal: run.as_ref().is_some_and(|r| r.phase().is_terminal()),
			run_revision: run.as_ref().map_or(row.run_revision, |r| r.revision),
			has_newer_transition: has_newer,
		},
		now,
	)?;
	if let Some(reason) = evaluation.effects.settled {
		scope.settle(row.id, reason.as_str()).await?;
		return Ok(Handoff::Recorded);
	}
	let run = run.expect("run_exists already checked by EvaluateRun");
	let slot = evaluation.slot;
	let token = Uuid::new_v4();
	if let Some(claimed) = lease(
		scope,
		token,
		lease_seconds,
		Some(run.id),
		node_id,
		&mut None,
	)
	.await?
	{
		let _ = aidash_domain::activation::next(
			slot,
			aidash_domain::activation::ObligationEvent::Claim {
				token,
				run_revision: claimed.revision,
				lease_until: now + chrono::Duration::seconds(i64::from(lease_seconds)),
				source: aidash_domain::activation::ClaimSource::Notification,
			},
			now,
		)?;
		scope
			.record_claim(row.id, &claimed, token, lease_seconds)
			.await?;
		return Ok(Handoff::Claimed(Box::new(claimed), token));
	}
	let now = scope.now().await?;
	let refreshed = scope.read_run(run.id).await?;
	let unmet = capability_gap(&refreshed, scope.capabilities());
	let (reason, due, handoff) = if !unmet.is_empty() {
		// Deferring to `now` would renotify this incapable worker in a tight loop.
		skipped_for_capability(run.id, &unmet);
		let retry = scope.now().await? + chrono::Duration::seconds(CAPABILITY_RETRY_SECONDS);
		(
			aidash_domain::activation::DeferReason::CapabilityMismatch,
			Some(retry),
			Handoff::Recorded,
		)
	} else if scope.holds_recoveries()
		&& refreshed.metadata.control != RunControl::Cancelled
		&& refreshed.metadata.lease_owner.is_some()
		&& scope
			.lease_until(refreshed.metadata.id)
			.await?
			.is_some_and(|until| until <= now)
	{
		// `lease` left this expired lease for its owner after an outage. Come back
		// once the hold is over instead of renotifying at once (#786).
		let retry = now + chrono::Duration::seconds(i64::from(lease_seconds));
		(
			aidash_domain::activation::DeferReason::OutageHold,
			Some(retry),
			Handoff::Recorded,
		)
	} else {
		let due = due(scope, &refreshed, now, node_id).await?;
		if row.reason == "outage"
			&& due.is_some_and(|at| at > now)
			&& let Some(kind) = futile_outage_wake(scope, &refreshed, now).await?
		{
			metrics::counter!("aidash_outage_futile_wakes_total", "kind" => kind).increment(1);
		}
		(
			aidash_domain::activation::DeferReason::SchedulingWait,
			due,
			Handoff::Deferred,
		)
	};
	let deferred = aidash_domain::activation::next(
		slot,
		aidash_domain::activation::ObligationEvent::Defer {
			reason,
			due_at: due,
		},
		now,
	)?;
	scope
		.defer_with_reason(
			row.id,
			deferred.slot.due_at,
			deferred.effects.deferred.unwrap_or(reason),
		)
		.await?;
	Ok(handoff)
}

pub enum Publication {
	Published(usize),
	Backpressured,
}

pub async fn publish(
	outside: &mut OutsideTx,
	repository: Arc<dyn ActivationRepository>,
	transport: Arc<dyn ActivationTransport>,
	position: Option<StreamPosition>,
) -> Result<Publication> {
	if transport.disconnected() {
		return Err(unavailable());
	}
	let visibility = repository.visibility(outside).await?;
	let token = Uuid::new_v4();
	let rows = repository.publish_batch(outside, token, position).await?;
	// Record broker acknowledgements outside the Visibility Epoch.
	drop(visibility);
	let mut count = 0;
	let stream = position.map(|p| p.created);
	// Publication acknowledgements use one connection each. Leave half for other work.
	let semaphore = Arc::new(Semaphore::new(
		(repository.publication_pool_size() / 2).max(1),
	));
	let mut group = TaskGroup::new();
	for row in rows {
		let repository = Arc::clone(&repository);
		let transport = Arc::clone(&transport);
		let semaphore = Arc::clone(&semaphore);
		group.spawn_root(outside, move |child| {
			Box::pin(async move {
				let _permit = semaphore
					.acquire_owned()
					.await
					.expect("publication semaphore remains open");
				let Publish::Stored { sequence } = transport
					.publish(&row.envelope(repository.node_id()), row.publication_epoch)
					.await?
				else {
					return Result::Ok(false);
				};
				repository
					.published(child, &row, token, sequence, stream)
					.await?;
				metrics::counter!("aidash_activation_published_total").increment(1);
				Result::Ok(true)
			})
		});
	}
	let mut backpressured = false;
	while let Some(item) = group.join_next().await {
		item.apply_refusal_note();
		match item.value {
			Ok(true) => count += 1,
			Ok(false) => backpressured = true,
			// The broker stored this exact epoch. Leave the unconfirmed
			// receipt for its token expiry and drain all sibling sends.
			Err(crate::Error::ActivationObligationBusy) => continue,
			Err(error) => {
				group.abort_and_join().await;
				return Err(error);
			}
		}
	}
	Ok(if backpressured {
		Publication::Backpressured
	} else {
		Publication::Published(count)
	})
}

/// Retain the Visibility Epoch from the responsibility commit through ACK and execution.
pub struct DeliveryHandoff {
	pub claimed: Option<(Box<Run>, Uuid, Box<dyn VisibilityScope>)>,
	pub progressed: bool,
	pub ack_failed: bool,
}

pub async fn receive(
	outside: &mut OutsideTx,
	repository: &dyn ActivationRepository,
	message: &dyn ActivationDelivery,
	on_committed: impl FnOnce(),
) -> Result<DeliveryHandoff> {
	let envelope = match Envelope::decode(message.payload(), repository.node_id()) {
		Ok(envelope) => envelope,
		Err(reason) => {
			quarantine(outside, repository, message, reason).await?;
			return Ok(DeliveryHandoff {
				claimed: None,
				progressed: false,
				ack_failed: false,
			});
		}
	};
	let disposition = async {
		let visibility = repository.visibility(outside).await?;
		let handoff = claim(outside, repository, &envelope).await?;
		Result::Ok((visibility, handoff))
	}
	.await;
	let (visibility, handoff) = match disposition {
		Ok(value) => value,
		Err(error) => {
			let _ = tokio::time::timeout(Duration::from_secs(1), message.defer()).await;
			return Err(error);
		}
	};
	if matches!(handoff, Handoff::Invalid) {
		quarantine(
			outside,
			repository,
			message,
			QuarantineReason::InvalidReference,
		)
		.await?;
		return Ok(DeliveryHandoff {
			claimed: None,
			progressed: false,
			ack_failed: false,
		});
	}
	on_committed();
	let ack_failed = !tokio::time::timeout(Duration::from_secs(1), message.acknowledge())
		.await
		.is_ok_and(|r| r.is_ok());
	let claimed = match handoff {
		Handoff::Claimed(run, token) => Some((run, token, visibility)),
		_ => None,
	};
	Ok(DeliveryHandoff {
		claimed,
		progressed: true,
		ack_failed,
	})
}

async fn quarantine(
	outside: &mut OutsideTx,
	repository: &dyn ActivationRepository,
	message: &dyn ActivationDelivery,
	reason: QuarantineReason,
) -> Result<()> {
	repository
		.quarantine(outside, message.payload(), reason, message.sequence())
		.await?;
	message.discard().await
}

pub fn unavailable() -> crate::Error {
	crate::Error::upstream(
		crate::upstream::Service::Nats,
		"reach activation broker",
		"activation broker unavailable",
	)
}

#[cfg(test)]
mod tests;
