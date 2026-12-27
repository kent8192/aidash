//! Durable worker recovery. Retrying an outbox never repeats a failed tool.
//!
//! Recovery classifies observed failures into typed [`StepObservation`]s and
//! delegates every state, retry, wait, and diagnostic transition to
//! `aidash_domain::run_state::machine` (ADR 0226 §3).
use aidash_application::{
	Error, Result,
	authorization::refusal_note,
	ports::{ExecutionRecoveryStore, activation::OutageTurn, execution::ExecutionStore},
	recovery::{DependencyWait, ExecutionFailure, StepFailure},
};
use aidash_domain::run_state::{
	OUTAGE_BOUND, OutageCadence, OutageTracking, OutageWaitRequest, RetryKind, RunEvent,
	RunEventKind, RunSlot, SEMANTIC_CONTEXT_OUTAGE, StepObservation, TerminalCause, TerminalKind,
	TransientError, WaitKind, machine,
};
use aidash_domain::semantic::{Failure as SemanticFailure, OUTAGE_RETRIES, PENDING_REPLAY_SECONDS};
use aidash_domain::settlement::BoundaryFailure;
use aidash_domain::{FailureTarget, Run, RunControl, RunPhase, RunState, WaitingState};
use chrono::{DateTime, Utc};
use uuid::Uuid;

/// The service an Outage Wait names in the dashboard ("Outage Wait: <service>").
const DECIDER: &str = "Decider";
const PLAN_ALLOWANCE: &str = "ChatGPT plan usage limit";
/// What a Run sleeps on while a Budget is at its Hard Limit (#1012).
const BUDGET: &str = "Budget";
/// How long a queue item's Run waits after a Throttle that names no `Retry-After`.
const THROTTLE_WAIT_SECONDS: i64 = 30;
/// How often a Run that waits for something else looks again at a shared Outage.
const UNNAMED_OUTAGE_POLL_SECONDS: i64 = 30;

/// Legacy service and semantic waits predate the exhaustion flag.
pub(crate) fn restore_outage_wait(run: &mut Run, service: &str) {
	if let RunState::Waiting(wait) = &run.state
		&& let WaitingState::Outage {
			service: waiting_for,
			started_at,
			cadence: OutageCadence::Service,
			..
		} = wait.as_ref()
		&& waiting_for == service
		&& service != DECIDER
		&& !service.starts_with("Node ")
	{
		run.recovery.outage = Some(OutageTracking {
			service: service.into(),
			started_at: *started_at,
			short_retries_exhausted: true,
		});
	}
}

fn track_outage_exhausted(run: &mut Run, service: &str, now: DateTime<Utc>) -> bool {
	restore_outage_wait(run, service);
	let outage = &mut run.recovery.outage;
	if outage
		.as_ref()
		.is_none_or(|outage| outage.service != service)
	{
		*outage = Some(OutageTracking {
			service: service.into(),
			started_at: now,
			short_retries_exhausted: false,
		});
	}
	outage
		.as_ref()
		.expect("outage just recorded")
		.short_retries_exhausted
}

async fn apply_and_save(
	store: &dyn ExecutionRecoveryStore,
	run: &mut Run,
	token: Uuid,
	observation: StepObservation,
	now: DateTime<Utc>,
) -> Result<()> {
	let transition = machine::next(RunSlot::from_run(run), RunEvent::Observed(observation), now)?;
	transition.slot.apply_to_run(run);
	store.save(run, token, transition.effects.event_kind).await
}

async fn wait_outage(
	store: &dyn ExecutionRecoveryStore,
	run: &mut Run,
	token: Uuid,
	req: OutageWaitRequest,
	now: DateTime<Utc>,
) -> Result<bool> {
	let Some(transition) = machine::next_outage_wait(RunSlot::from_run(run), req, now)? else {
		return Ok(false);
	};
	transition.slot.apply_to_run(run);
	store
		.save(run, token, transition.effects.event_kind)
		.await?;
	Ok(true)
}

fn plain_tool_name(name: &str) -> bool {
	(1..=64).contains(&name.len())
		&& name
			.bytes()
			.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
}

/// The stage an unnamed authority refusal is reported under: the tool being called, else the
/// Run's phase.
fn stage(run: &Run) -> String {
	match run.phase() {
		RunPhase::ToolCall => run
			.state
			.tool()
			.ok()
			.and_then(|state| state.response.tool_calls.get(state.cursor))
			// The name comes from the model's response and reaches the Run's `error`, so only a
			// plain tool name is shown.
			.filter(|call| plain_tool_name(&call.name))
			.map_or_else(|| "tool call".into(), |call| call.name.clone()),
		RunPhase::Ready => "worker start".into(),
		RunPhase::Thinking => "model call".into(),
		RunPhase::Waiting => "resume".into(),
		RunPhase::Completed | RunPhase::Failed | RunPhase::Cancelled => "run".into(),
	}
}

/// Returns whether a generic worker-retry metric should be incremented.
/// Every write is fenced by the original worker token in the repository.
pub async fn recover(
	store: &dyn ExecutionRecoveryStore,
	token: Uuid,
	failure: impl Into<StepFailure>,
	now: DateTime<Utc>,
) -> Result<bool> {
	let StepFailure { failure, boundary } = failure.into();
	let Some(mut current) = store.leased_run(token).await? else {
		return Ok(false);
	};
	// A delivery already owes Home one specific outcome. Classify it before
	// generic outage, capacity or worker retries can replace that obligation.
	if current.state.failure_delivery() {
		retry_failure_delivery(store, &mut current, token, &failure, now).await?;
		return Ok(false);
	}
	// Cancellation stops new work. A transient publication failure after
	// the completion fence must retry only that saved delivery.
	let retry_completion = current.context.final_completion.is_some()
		&& current.state.tool().is_ok_and(|tool| tool.finalizing)
		&& matches!(
			failure,
			ExecutionFailure::DatabaseUnavailable | ExecutionFailure::Deferred
		);
	if current.control == RunControl::Cancelled && !retry_completion {
		// The cancel can commit while the step still runs. Nothing below may
		// retry, wait or pause then: the Run gives its lease back and delivers
		// the cancel now instead of when the lease expires (ADR 0123).
		enter_failure_delivery(
			store,
			&mut current,
			token,
			FailureTarget::Cancelled,
			&failure,
			boundary,
			now,
		)
		.await?;
		return Ok(false);
	}
	let attempts = current
		.recovery
		.retry
		.as_ref()
		.map_or(0, |retry| retry.count)
		+ 1;
	if let ExecutionFailure::Semantic(reason) = failure {
		let outage_retries_exhausted = reason == SemanticFailure::Unavailable
			&& track_outage_exhausted(&mut current, SEMANTIC_CONTEXT_OUTAGE, now);
		if reason == SemanticFailure::Stale && attempts <= OUTAGE_RETRIES {
			// The Home refused a reused retrieval whose corpus changed (ADR
			// 0020). Drop the cached Source observation so the retry retrieves
			// once more, under a READY operation of its own step.
			current.context.source_observation = None;
			apply_and_save(
				store,
				&mut current,
				token,
				StepObservation::RetryScheduled {
					retry_kind: RetryKind::Semantic,
					count: attempts,
					at: now + chrono::Duration::seconds(1),
					waits: 0,
					wait_kind: WaitKind::Semantic,
					detail: reason.to_string(),
					transient: Some(TransientError::Semantic),
					semantic_reason: Some(reason),
					decider_retry: None,
					node_retry: None,
					track_outage_service: None,
				},
				now,
			)
			.await?;
		} else if reason == SemanticFailure::Pending
			|| (reason.transient() && attempts <= OUTAGE_RETRIES && !outage_retries_exhausted)
		{
			let delay = if reason == SemanticFailure::Pending {
				if current.recovery.retry.is_some()
					&& current.recovery.semantic_reason == Some(SemanticFailure::Pending)
				{
					PENDING_REPLAY_SECONDS
				} else {
					1
				}
			} else {
				2_i64.pow(attempts)
			};
			apply_and_save(
				store,
				&mut current,
				token,
				StepObservation::RetryScheduled {
					retry_kind: RetryKind::Semantic,
					count: if reason == SemanticFailure::Pending {
						attempts - 1
					} else {
						attempts
					},
					at: now + chrono::Duration::seconds(delay),
					waits: 0,
					wait_kind: WaitKind::Semantic,
					detail: reason.to_string(),
					transient: Some(TransientError::Semantic),
					semantic_reason: Some(reason),
					decider_retry: None,
					node_retry: None,
					track_outage_service: None,
				},
				now,
			)
			.await?;
		} else if reason == SemanticFailure::Unavailable {
			current.recovery.semantic_reason = Some(reason);
			if !wait_outage(
				store,
				&mut current,
				token,
				OutageWaitRequest {
					service: SEMANTIC_CONTEXT_OUTAGE.into(),
					cadence: OutageCadence::Service,
					started_at: None,
					short_retries_exhausted: true,
					cause: Some("the semantic context service is unavailable".to_owned()),
					asked: None,
					outage_id: None,
					wait_kind: None,
					wait_detail: None,
					transient: None,
					decider_retry_increment: false,
				},
				now,
			)
			.await?
			{
				current.recovery.semantic_reason = Some(SemanticFailure::RetriesExhausted);
				store
					.pause_semantic(&current, token, SemanticFailure::RetriesExhausted)
					.await?;
			}
		} else {
			let reason = if reason.transient() || reason == SemanticFailure::Stale {
				SemanticFailure::RetriesExhausted
			} else {
				reason
			};
			current.recovery.semantic_reason = Some(reason);
			store.pause_semantic(&current, token, reason).await?;
		}
	} else if matches!(failure, ExecutionFailure::DeciderOutage) {
		let retries = current.recovery.decider_retry.saturating_add(1);
		if retries <= OUTAGE_RETRIES {
			apply_and_save(
				store,
				&mut current,
				token,
				StepObservation::RetryScheduled {
					retry_kind: RetryKind::Decider,
					count: retries,
					at: now + chrono::Duration::seconds(2_i64.pow(retries)),
					waits: 0,
					wait_kind: WaitKind::Decider,
					detail: failure.message(),
					transient: Some(TransientError::Decider),
					semantic_reason: None,
					decider_retry: Some(retries),
					node_retry: None,
					track_outage_service: Some(DECIDER.into()),
				},
				now,
			)
			.await?;
		} else {
			current.recovery.decider_retry = retries;
			let reason = aidash_domain::context::recovery::Failure::DeciderUnavailable;
			current.recovery.context_reason = Some(reason);
			if !wait_outage(
				store,
				&mut current,
				token,
				OutageWaitRequest {
					service: DECIDER.into(),
					cadence: OutageCadence::Service,
					started_at: None,
					short_retries_exhausted: false,
					cause: Some("every Decider Route is unavailable".to_owned()),
					asked: None,
					outage_id: None,
					wait_kind: None,
					wait_detail: None,
					transient: None,
					decider_retry_increment: false,
				},
				now,
			)
			.await?
			{
				store.pause_context(&current, token, reason).await?;
			}
		}
	} else if let ExecutionFailure::NodeUnreachable { ref node, .. } = failure {
		let service = format!("Node {node}");
		let retries = current.recovery.node_retry.saturating_add(1);
		if retries <= OUTAGE_RETRIES {
			apply_and_save(
				store,
				&mut current,
				token,
				StepObservation::RetryScheduled {
					retry_kind: RetryKind::Node,
					count: retries,
					at: now + chrono::Duration::seconds(2_i64.pow(retries)),
					waits: 0,
					wait_kind: WaitKind::Node,
					detail: failure.message(),
					transient: Some(TransientError::Node),
					semantic_reason: None,
					decider_retry: None,
					node_retry: Some(retries),
					track_outage_service: Some(service),
				},
				now,
			)
			.await?;
		} else if wait_outage(
			store,
			&mut current,
			token,
			OutageWaitRequest {
				service,
				cadence: OutageCadence::Service,
				started_at: None,
				short_retries_exhausted: false,
				cause: Some(failure.message()),
				asked: None,
				outage_id: None,
				wait_kind: None,
				wait_detail: None,
				transient: None,
				decider_retry_increment: false,
			},
			now,
		)
		.await?
		{
			// Waiting; the Run goes on by itself once the Node answers.
		} else {
			store
				.pause(
					&current,
					token,
					&failure.message(),
					aidash_application::recovery::Pause::Node,
					None,
				)
				.await?;
		}
	} else if let ExecutionFailure::SummaryExhausted(block) = failure {
		let reason = aidash_domain::context::recovery::Failure::SummaryAllowanceExhausted;
		current.recovery.context_reason = Some(reason);
		current.recovery.summary_exhaustion = Some(block.details);
		current.recovery.manual_summary = None;
		current.recovery.summary_retry_through = block.retry_through;
		store.pause_context(&current, token, reason).await?;
	} else if let ExecutionFailure::Context(reason) = failure {
		current.recovery.context_reason = Some(reason);
		store.pause_context(&current, token, reason).await?;
	} else if let ExecutionFailure::Authority(authority) = failure {
		let authority = authority.named(&stage(&current), refusal_note::take());
		store
			.pause(
				&current,
				token,
				&authority.reason(),
				authority.pause(),
				authority.refusal(),
			)
			.await?;
	} else if let ExecutionFailure::DependencyWait(ref wait) = failure {
		let (service, cadence, message, pause_event) = if wait.reason == "plan_allowance" {
			(
				PLAN_ALLOWANCE,
				OutageCadence::PlanAllowance,
				aidash_domain::plan_connections::Failure::UsageLimit.to_string(),
				aidash_application::recovery::Pause::PlanAllowance,
			)
		} else {
			(
				wait.service.as_str(),
				OutageCadence::Service,
				wait.to_string(),
				aidash_application::recovery::Pause::Service,
			)
		};
		let (kind, error) = if service == PLAN_ALLOWANCE {
			(WaitKind::PlanAllowance, None)
		} else {
			(WaitKind::Service, Some(TransientError::Service))
		};
		// Shared dependency wait uses the authoritative wait.next_try bounded by 24h.
		let deadline = wait.started_at + OUTAGE_BOUND;
		if now >= deadline {
			store
				.pause(&current, token, &message, pause_event, None)
				.await?;
			return Ok(false);
		}
		let at = wait.next_try.min(deadline);
		if let RunState::Waiting(existing) = &current.state
			&& let WaitingState::Outage {
				outage_id: Some(id),
				wake_at,
				..
			} = existing.as_ref()
			&& wait.outage_id.as_ref() == Some(id)
			&& if wait.probes {
				*wake_at == at
			} else {
				*wake_at > now
			} {
			// Still the same wait with a wake already saved, so the Run does not change.
			store.release_lease(&current, token).await?;
			return Ok(false);
		}
		let mut slot = RunSlot::from_run(&current);
		if wait.service == DECIDER {
			slot.recovery.decider_retry = slot.recovery.decider_retry.saturating_add(1);
		}
		let req = OutageWaitRequest {
			service: service.into(),
			cadence,
			started_at: Some(wait.started_at),
			short_retries_exhausted: false,
			cause: Some(wait.reason.clone()),
			asked: wait.asked.clone(),
			outage_id: wait.outage_id.clone(),
			wait_kind: Some(kind),
			wait_detail: Some(message),
			transient: error,
			decider_retry_increment: false,
		};
		let mut transition = machine::next(
			slot,
			RunEvent::Observed(StepObservation::WaitOnOutage(req)),
			now,
		)?;
		if let RunState::Waiting(existing) = &mut transition.slot.state {
			if let WaitingState::Outage { wake_at, .. } = existing.as_mut() {
				*wake_at = at;
			} else {
				// This wait does not name the Outage, so no change of it can wake the
				// Run: look again soon instead of after the safety net.
				let at = at.min(now + chrono::Duration::seconds(UNNAMED_OUTAGE_POLL_SECONDS));
				transition.slot.recovery.retry = Some(aidash_domain::RetryState {
					count: 0,
					at,
					waits: 0,
				});
			}
		}
		transition.slot.apply_to_run(&mut current);
		store
			.save(&current, token, transition.effects.event_kind)
			.await?;
	} else if match &failure {
		ExecutionFailure::ServiceOutage(service) => {
			// Keep tracking the outage even after the retry limit.
			!track_outage_exhausted(&mut current, service, now) && attempts <= OUTAGE_RETRIES
		}
		ExecutionFailure::OperatorNeeded(_) => attempts <= OUTAGE_RETRIES,
		_ => false,
	} {
		apply_and_save(
			store,
			&mut current,
			token,
			StepObservation::RetryScheduled {
				retry_kind: RetryKind::Generic,
				count: attempts,
				at: now + chrono::Duration::seconds(2_i64.pow(attempts)),
				waits: 0,
				wait_kind: WaitKind::Service,
				detail: failure.message(),
				transient: Some(TransientError::Service),
				semantic_reason: None,
				decider_retry: None,
				node_retry: None,
				track_outage_service: None,
			},
			now,
		)
		.await?;
		return Ok(true);
	} else if let ExecutionFailure::ServiceOutage(ref service) = failure {
		if !wait_outage(
			store,
			&mut current,
			token,
			OutageWaitRequest {
				service: service.clone(),
				cadence: OutageCadence::Service,
				started_at: None,
				short_retries_exhausted: true,
				cause: Some(failure.message()),
				asked: None,
				outage_id: None,
				wait_kind: Some(WaitKind::Service),
				wait_detail: Some(failure.message()),
				transient: Some(TransientError::Service),
				decider_retry_increment: false,
			},
			now,
		)
		.await?
		{
			store
				.pause(
					&current,
					token,
					&failure.message(),
					aidash_application::recovery::Pause::Service,
					None,
				)
				.await?;
		}
	} else if let ExecutionFailure::OperatorNeeded(ref refusal) = failure {
		// Only a person can end this: the bounded retries, then a pause.
		store
			.pause(
				&current,
				token,
				&format!("{refusal} An operator is needed."),
				aidash_application::recovery::Pause::OperatorNeeded,
				None,
			)
			.await?;
	} else if let ExecutionFailure::Budget { stop, ref message } = failure {
		current.recovery.retry = None;
		if stop
			|| !wait_outage(
				store,
				&mut current,
				token,
				OutageWaitRequest {
					service: BUDGET.into(),
					cadence: OutageCadence::Budget,
					started_at: None,
					short_retries_exhausted: false,
					cause: Some(message.clone()),
					asked: None,
					outage_id: None,
					wait_kind: Some(WaitKind::Budget),
					wait_detail: Some(message.clone()),
					transient: None,
					decider_retry_increment: false,
				},
				now,
			)
			.await?
		{
			store
				.pause(
					&current,
					token,
					message,
					aidash_application::recovery::Pause::Budget,
					None,
				)
				.await?;
		}
	} else if let ExecutionFailure::PlanAllowance(ref message) = failure {
		if !wait_outage(
			store,
			&mut current,
			token,
			OutageWaitRequest {
				service: PLAN_ALLOWANCE.into(),
				cadence: OutageCadence::PlanAllowance,
				started_at: None,
				short_retries_exhausted: false,
				cause: Some(message.clone()),
				asked: None,
				outage_id: None,
				wait_kind: Some(WaitKind::PlanAllowance),
				wait_detail: Some(message.clone()),
				transient: None,
				decider_retry_increment: false,
			},
			now,
		)
		.await?
		{
			store
				.pause(
					&current,
					token,
					message,
					aidash_application::recovery::Pause::PlanAllowance,
					None,
				)
				.await?;
		}
	} else if let ExecutionFailure::MediaRoute(ref message) = failure {
		store
			.pause(
				&current,
				token,
				message,
				aidash_application::recovery::Pause::MediaRoute,
				None,
			)
			.await?;
	} else if let ExecutionFailure::Throttle {
		retry_after,
		ref message,
		..
	} = failure
		&& !current.state.failure_delivery()
		&& store.work_queue_item(&current).await?
	{
		let delay = retry_after
			.and_then(|delay| chrono::Duration::from_std(delay).ok())
			.filter(|delay| *delay > chrono::Duration::zero())
			.unwrap_or_else(|| chrono::Duration::seconds(THROTTLE_WAIT_SECONDS));
		apply_and_save(
			store,
			&mut current,
			token,
			StepObservation::RetryScheduled {
				retry_kind: RetryKind::Generic,
				count: attempts - 1,
				at: now + delay,
				waits: 0,
				wait_kind: WaitKind::Provider,
				detail: message.clone(),
				transient: Some(TransientError::ProviderThrottle),
				semantic_reason: None,
				decider_retry: None,
				node_retry: None,
				track_outage_service: None,
			},
			now,
		)
		.await?;
		return Ok(true);
	} else if let ExecutionFailure::ToolRetry {
		count,
		retry_after,
		ref message,
	} = failure
		&& !current.state.failure_delivery()
	{
		let _ = track_outage_exhausted(&mut current, "Tool endpoint", now);
		let started_at = current
			.recovery
			.outage
			.as_ref()
			.expect("outage just recorded")
			.started_at;
		let deadline = started_at + aidash_domain::run_state::OUTAGE_BOUND;
		let backoff = if count <= OUTAGE_RETRIES {
			2_i64.pow(count)
		} else {
			300
		};
		let permille = 800 + (Uuid::new_v4().as_u128() % 401) as i64;
		let local = chrono::Duration::milliseconds(backoff * permille);
		let minimum = retry_after.map_or(Some(chrono::Duration::zero()), |delay| {
			chrono::Duration::from_std(delay).ok()
		});
		let next = minimum.and_then(|min| now.checked_add_signed(min.max(local)));
		let Some(at) = next.filter(|at| *at <= deadline) else {
			store
				.pause(
					&current,
					token,
					message,
					aidash_application::recovery::Pause::Service,
					None,
				)
				.await?;
			return Ok(false);
		};
		apply_and_save(
			store,
			&mut current,
			token,
			StepObservation::RetryScheduled {
				retry_kind: RetryKind::Generic,
				count,
				at,
				waits: 0,
				wait_kind: WaitKind::ToolEndpoint,
				detail: message.clone(),
				transient: Some(TransientError::ToolEndpoint),
				semantic_reason: None,
				decider_retry: None,
				node_retry: None,
				track_outage_service: None,
			},
			now,
		)
		.await?;
		return Ok(true);
	} else if matches!(
		failure,
		ExecutionFailure::Deferred
			| ExecutionFailure::DatabaseUnavailable
			| ExecutionFailure::TaskPodCapacityPending(_)
	) {
		let waiting = matches!(
			failure,
			ExecutionFailure::DatabaseUnavailable | ExecutionFailure::TaskPodCapacityPending(_)
		);
		let (delay, waits) = match &failure {
			ExecutionFailure::TaskPodCapacityPending(pending) => (
				chrono::Duration::from_std(pending.retry_after())
					.unwrap_or_else(|_| chrono::Duration::seconds(1)),
				0,
			),
			ExecutionFailure::DatabaseUnavailable => {
				let waits = current
					.recovery
					.retry
					.as_ref()
					.map_or(0, |retry| retry.waits)
					.saturating_add(1);
				(database_wait_delay(waits, Uuid::new_v4().as_u128()), waits)
			}
			_ => (chrono::Duration::seconds(1), 0),
		};
		apply_and_save(
			store,
			&mut current,
			token,
			StepObservation::RetryScheduled {
				retry_kind: RetryKind::Generic,
				count: if waiting { attempts - 1 } else { attempts },
				at: now + delay,
				waits,
				wait_kind: failure.wait_kind(),
				detail: failure.message(),
				transient: failure.transient_error(),
				semantic_reason: None,
				decider_retry: None,
				node_retry: None,
				track_outage_service: None,
			},
			now,
		)
		.await?;
		if matches!(failure, ExecutionFailure::DatabaseUnavailable) {
			tracing::debug!(
				run = %current.id,
				waits,
				retry_count = attempts - 1,
				retry_at = %(now + delay),
				"worker database wait saved without spending a retry"
			);
		}
		return Ok(true);
	} else if failure.retryable() && attempts <= 5 {
		let backoff = chrono::Duration::seconds(2_i64.pow(attempts));
		let stated = match &failure {
			ExecutionFailure::Throttle { retry_after, .. } => retry_after
				.and_then(|delay| chrono::Duration::from_std(delay).ok())
				.unwrap_or_else(chrono::Duration::zero),
			_ => chrono::Duration::zero(),
		};
		apply_and_save(
			store,
			&mut current,
			token,
			StepObservation::RetryScheduled {
				retry_kind: RetryKind::Generic,
				count: attempts,
				at: now + backoff.max(stated),
				waits: 0,
				wait_kind: failure.wait_kind(),
				detail: failure.message(),
				transient: failure.transient_error(),
				semantic_reason: None,
				decider_retry: None,
				node_retry: None,
				track_outage_service: None,
			},
			now,
		)
		.await?;
		return Ok(true);
	} else if !matches!(
		failure,
		ExecutionFailure::ProjectionRetired(_) | ExecutionFailure::TaskPodCapacityExhausted(_)
	) && let Some(need) = aidash_application::connection_wait::failure_need(&current)
		&& let Some(policy) = store.connection_wait_policy(&current).await?
	{
		let key = format!(
			"{}:failure:connection:{}",
			current.id,
			aidash_domain::registry::rules::digest(&serde_json::json!(need.resource))
		);
		let request = store
			.connection_request(&current, &need.prompt_for(&current), &key)
			.await?;
		let deadline = policy.deadline(request.created_at, 0);
		apply_and_save(
			store,
			&mut current,
			token,
			StepObservation::FailureDeferredForConnection {
				request_id: request.id,
				resource: need.resource,
				started_at: request.created_at,
				answer_by: deadline,
				key,
				detail: failure.message(),
			},
			now,
		)
		.await?;
	} else {
		let target = if matches!(failure, ExecutionFailure::QueueLimit) {
			FailureTarget::QueueLimit
		} else {
			FailureTarget::Failed
		};
		enter_failure_delivery(store, &mut current, token, target, &failure, boundary, now).await?;
	}
	Ok(false)
}

async fn retry_failure_delivery(
	store: &dyn ExecutionRecoveryStore,
	run: &mut Run,
	token: Uuid,
	failure: &ExecutionFailure,
	now: DateTime<Utc>,
) -> Result<()> {
	use aidash_domain::run_state::host_retry::{Action, Budget, Outcome, Preconditions};
	let attempt =
		aidash_domain::settlement::AttemptId::for_run(run.id, run.context.completion_attempt);
	let facts = Preconditions {
		attempt,
		home_terminal: None,
		owner: run.task_id,
		generation: u64::from(run.context.completion_attempt),
		cancelled: run.control == RunControl::Cancelled,
	};
	let budget = run
		.recovery
		.failure_delivery_budget
		.get_or_insert_with(|| Budget::failure_delivery(attempt, now));
	let outcome = match failure {
		ExecutionFailure::DatabaseUnavailable => Outcome::TransientDatabaseFault,
		ExecutionFailure::DependencyWait(_)
		| ExecutionFailure::ServiceOutage(_)
		| ExecutionFailure::Deferred => Outcome::ExternalDependencyPending,
		ExecutionFailure::NodeUnreachable { .. } => Outcome::UnknownExternalEffect,
		_ => Outcome::PermanentRefusal,
	};
	let previous = budget.clone();
	let wake_at = match budget.observe(outcome, facts, now) {
		Action::Retry => (now + chrono::Duration::seconds(2_i64.pow(budget.attempts.min(5))))
			.min(budget.deadline),
		// Wake on the dependency's change. The timer only enforces expiry.
		Action::WaitForChange if *budget == previous => return Ok(()),
		Action::WaitForChange => budget.deadline,
		Action::Intervene(_) | Action::RetireObsolete => {
			let error = failure.message();
			if let RunState::Waiting(wait) = &mut run.state
				&& let WaitingState::FailureDelivery {
					last_delivery_error,
					..
				} = wait.as_mut()
			{
				*last_delivery_error = Some(error.clone());
			}
			return store
				.pause(
					run,
					token,
					&error,
					aidash_application::recovery::Pause::OperatorNeeded,
					None,
				)
				.await;
		}
		Action::Stopped | Action::FinishReconciled => return Ok(()),
	};
	apply_and_save(
		store,
		run,
		token,
		StepObservation::FailureDeliveryRetried {
			wake_at,
			error: failure.message(),
		},
		now,
	)
	.await
}

async fn enter_failure_delivery(
	store: &dyn ExecutionRecoveryStore,
	run: &mut Run,
	token: Uuid,
	target: FailureTarget,
	failure: &ExecutionFailure,
	boundary: BoundaryFailure,
	now: DateTime<Utc>,
) -> Result<()> {
	let attempt =
		aidash_domain::settlement::AttemptId::for_run(run.id, run.context.completion_attempt);
	run.recovery.failure_delivery_budget.get_or_insert_with(|| {
		aidash_domain::run_state::host_retry::Budget::failure_delivery(attempt, now)
	});
	// A could_not the Agent declared before this failure stays the cause, even
	// if the save that would have recorded it is what failed.
	let declared_cause = TerminalCause::declared(run.context.task_outcome.as_ref());
	let mut causes = run.causes.clone();
	if let Some(declared) = declared_cause.clone() {
		causes.end(declared);
	}
	let target = if causes.ended_by() == Some(TerminalKind::CouldNot) {
		FailureTarget::Failed
	} else {
		target
	};
	let ending_cause = match (&target, failure) {
		(FailureTarget::Cancelled, _) => TerminalCause::new(TerminalKind::Cancelled),
		(_, ExecutionFailure::Database(_)) => {
			TerminalCause::failed(TerminalKind::DatabaseError, failure.message())
				.from_boundary(boundary)
		}
		_ => TerminalCause::failed(TerminalKind::HarnessFailure, failure.message())
			.from_boundary(boundary),
	};
	apply_and_save(
		store,
		run,
		token,
		StepObservation::FailureDeliveryEntered {
			target,
			wake_at: now,
			declared_cause,
			ending_cause,
			detail: failure.message(),
		},
		now,
	)
	.await
}

/// The delay before the `waits`-th consecutive retry that waits for the
/// database: 1, 2, 4, 8, 16 and then 30 seconds, each scaled by a factor
/// between 0.5 and 1 drawn from `entropy`, so Runs that met the same busy
/// rows do not all return together (#1847). No wait is longer than its
/// step.
fn database_wait_delay(waits: u32, entropy: u128) -> chrono::Duration {
	const SECONDS: [i64; 6] = [1, 2, 4, 8, 16, 30];
	let step = (waits.max(1) - 1).min(SECONDS.len() as u32 - 1) as usize;
	let permille = 500 + (entropy % 501) as i64;
	chrono::Duration::milliseconds(SECONDS[step] * permille)
}

/// Outcome of waking a Run parked on `WaitingState::Outage`.
pub(crate) enum OutageResume {
	Resume(RunState),
	StayParked,
}

/// Resume a Run whose turn has come. A Run woken before its turn stays parked, and
/// its row changes only when the saved wake no longer holds.
pub(crate) async fn resume_outage_wait(
	store: &dyn ExecutionStore,
	run: &mut Run,
	token: Uuid,
	mut waiting: WaitingState,
) -> Result<OutageResume> {
	let now = Utc::now();
	let WaitingState::Outage {
		service,
		started_at,
		wake_at,
		cadence,
		cause,
		asked,
		outage_id,
		..
	} = &mut waiting
	else {
		return Err(Error::Invalid("expected Outage wait state".into()));
	};
	let turn = match outage_id.as_deref() {
		Some(id) => store.outage_turn(run.id, id, now).await?,
		None => OutageTurn::Now,
	};
	let deadline = *started_at + OUTAGE_BOUND;
	let next_wake = match turn {
		OutageTurn::Now => {
			let mut slot = RunSlot::from_run(run);
			slot.state = RunState::Waiting(Box::new(waiting));
			let transition = machine::next(slot, RunEvent::OutageWake, now)?;
			transition.slot.apply_to_run(run);
			return Ok(OutageResume::Resume(run.state.clone()));
		}
		_ if now >= deadline => {
			return Err(Error::Port(Box::new(DependencyWait {
				service: service.clone(),
				reason: cause.clone().unwrap_or_else(|| "unavailable".to_owned()),
				asked: asked.clone(),
				outage_id: outage_id.clone(),
				probes: false,
				started_at: *started_at,
				next_try: now,
			})));
		}
		OutageTurn::At { due, .. } => Some(due.min(deadline)).filter(|due| due != wake_at),
		OutageTurn::Wait { kind } => {
			metrics::counter!("aidash_outage_futile_wakes_total", "kind" => kind).increment(1);
			(*wake_at <= now).then(|| {
				cadence
					.safety_net_wake(service, *started_at, now)
					.unwrap_or(deadline)
			})
		}
	};
	if let Some(at) = next_wake {
		*wake_at = at;
		run.state = RunState::Waiting(Box::new(waiting));
		store
			.save_run(run, token, RunEventKind::OutageWaiting)
			.await?;
	} else {
		store.release_lease(run.id, token).await?;
	}
	Ok(OutageResume::StayParked)
}

#[cfg(test)]
mod tests;
