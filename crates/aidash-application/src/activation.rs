//! Database-owned execution responsibility is independent of transport delivery.
use crate::{OutsideTx, Result, TaskGroup, ports::activation::*};
use aidash_domain::{
	FailureTarget, Run, RunControl, RunState, WaitingState,
	activation::{Envelope, QuarantineReason},
	run_state::{LEASE_RECOVERY_LIMIT, PersistedCapability, RawRun, StateRequirements},
};
use chrono::{DateTime, Utc};
use std::{sync::Arc, time::Duration};
use tokio::sync::Semaphore;
use uuid::Uuid;

pub const RECONCILE_BATCH_SIZE: u64 = 128;
/// A worker that cannot load a Run's state leaves it for a capable one and looks again later.
pub const CAPABILITY_RETRY_SECONDS: i64 = 5;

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

/// Database time and locked records govern readiness, including malformed state.
pub async fn due(
	scope: &mut dyn SchedulingScope,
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
	if m.control == RunControl::Cancelled {
		return Ok(Some(now));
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
	let due = match scheduling {
		aidash_domain::run_state::SchedulingContract::CardWriter { .. }
		| aidash_domain::run_state::SchedulingContract::None => return Ok(None),
		aidash_domain::run_state::SchedulingContract::WorkerNow => Some(now),
		aidash_domain::run_state::SchedulingContract::Deadline { wake_at } => Some(wake_at),
		aidash_domain::run_state::SchedulingContract::Activation(trigger) => match trigger {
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
				Some(Approval { state, expires_at }) if state == "pending" => expires_at,
				Some(Approval { state, .. })
					if state == crate::capabilities::approvals::AWAITING_HOME =>
				{
					Some(m.updated_at + slot.recovery.home_poll.delay())
				}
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
			if at <= now && !scope.placement_turn(m.id, wait.space, now).await? {
				// Revisit a skipped candidate without resetting its original age.
				now + chrono::Duration::seconds(1)
			} else {
				at
			},
		);
	}
	Ok(due)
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
			if aidash_domain::run_state::decode(m.phase, raw.pending.clone()).is_ok_and(|(s, _)| {
				matches!(
					aidash_domain::run_state::contracts::derive_lifecycle(&s, m.control),
					aidash_domain::run_state::ExecutionLifecycle::Ending(
						aidash_domain::run_state::EndingState::FailureDelivery { .. }
							| aidash_domain::run_state::EndingState::SettleWait { .. }
					)
				)
			}) {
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
				// The count includes the recovery a lost Isolated Step charged when it
				// started, so a count above the bound means this claim would be one
				// recovery too many (#604).
				// Only a count above the smallest limit a Tenant may set needs its own.
				let limit = if !cancelled
					&& run.recovery.lease_recoveries
						> *aidash_domain::run_state::LEASE_RECOVERY_LIMITS.start()
				{
					scope.lease_recovery_limit(m.id).await?
				} else {
					LEASE_RECOVERY_LIMIT
				};
				if !cancelled && run.recovery.lease_recoveries > limit {
					let state = RunState::Waiting(Box::new(WaitingState::FailureDelivery {
						target: FailureTarget::Failed,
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
						let reason = format!(
							"This step was taken over from its worker {limit} times in a row because the worker stopped, stalled or was cut off from the database, so Aidash stopped retrying it."
						);
						scope
							.crash_loop(
								&owned,
								token,
								&state,
								&reason,
								node,
								run.recovery.lease_recoveries - 1,
							)
							.await?;
						metrics::counter!("aidash_worker_crash_loop_failures_total").increment(1);
					} else {
						contended_skips += 1;
					}
					continue;
				}
				// The first recovery marks the step for isolation. Later ones were
				// charged when their Isolated Step acquired the gate, so a Run that
				// only waited behind another Isolated Step is not charged again.
				run.recovery.lease_recoveries = run.recovery.lease_recoveries.max(1);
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
	let Some(run) = run else {
		scope.settle(row.id, "run_removed").await?;
		return Ok(Handoff::Recorded);
	};
	if run.phase().is_terminal() {
		scope.settle(row.id, "terminal").await?;
		return Ok(Handoff::Recorded);
	}
	if run.revision > row.run_revision && scope.newer_transition(&row, &run).await? {
		scope.settle(row.id, "newer_transition").await?;
		return Ok(Handoff::Recorded);
	}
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
		scope
			.record_claim(row.id, &claimed, token, lease_seconds)
			.await?;
		return Ok(Handoff::Claimed(Box::new(claimed), token));
	}
	let now = scope.now().await?;
	let refreshed = scope.read_run(run.id).await?;
	let unmet = capability_gap(&refreshed, scope.capabilities());
	if !unmet.is_empty() {
		// Deferring to `now` would renotify this incapable worker in a tight loop.
		skipped_for_capability(run.id, &unmet);
		let retry = scope.now().await? + chrono::Duration::seconds(CAPABILITY_RETRY_SECONDS);
		scope.defer(row.id, Some(retry)).await?;
		return Ok(Handoff::Recorded);
	}
	if scope.holds_recoveries()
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
		scope.defer(row.id, Some(retry)).await?;
		return Ok(Handoff::Recorded);
	}
	let due = due(scope, &refreshed, now, node_id).await?;
	scope.defer(row.id, due).await?;
	Ok(Handoff::Deferred)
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
	let visibility = repository.visibility().await?;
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
		let visibility = repository.visibility().await?;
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
