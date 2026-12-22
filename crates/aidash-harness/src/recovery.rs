//! Durable worker recovery. Retrying an outbox never repeats a failed tool.
use aidash_application::{
	Result,
	authorization::refusal_note,
	ports::ExecutionRecoveryStore,
	recovery::{ExecutionFailure, StepFailure},
};
use aidash_domain::run_state::{
	OutageCadence, OutageTracking, SEMANTIC_CONTEXT_OUTAGE, TerminalCause, TerminalKind,
	TransientError, WaitKind,
};
use aidash_domain::semantic::{Failure as SemanticFailure, OUTAGE_RETRIES, PENDING_REPLAY_SECONDS};
use aidash_domain::{FailureTarget, RetryState, Run, RunControl, RunPhase, RunState, WaitingState};
use chrono::{DateTime, Utc};
use uuid::Uuid;

/// The service an Outage Wait names in the dashboard ("Outage Wait: <service>").
const DECIDER: &str = "Decider";
const PLAN_ALLOWANCE: &str = "ChatGPT plan usage limit";
/// What a Run sleeps on while a Budget is at its Hard Limit (#1012).
const BUDGET: &str = "Budget";
/// How long a queue item's Run waits after a Throttle that names no `Retry-After`.
const THROTTLE_WAIT_SECONDS: i64 = 30;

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

fn track_outage<'a>(run: &'a mut Run, service: &str, now: DateTime<Utc>) -> &'a mut OutageTracking {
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
	outage.as_mut().expect("outage just recorded")
}

/// Wait out `service` until its next check (ADR 0129). Returns `false` once the
/// outage has reached its bound; the caller then pauses the Run.
///
/// `short_retries_exhausted` tracks the spent short retries of a semantic or
/// service outage across wake-ups. A Decider or Node outage has its own count.
///
/// A check at worker entry can fail while the Run still waits, as a wait wakes
/// and before its step runs. The Run then keeps what it waits for: an Outage
/// Wait moves its next check and names the service failing now, and any other
/// wait keeps its state while its wake-up is held until that check.
/// What a caller waits on: the dependency, its cadence, whether the short
/// retries are spent, and the cause and owner the requester should see.
struct OutageWait<'a> {
	service: &'a str,
	cadence: OutageCadence,
	short_retries_exhausted: bool,
	cause: Option<String>,
	asked: Option<String>,
}

async fn wait_outage(
	store: &dyn ExecutionRecoveryStore,
	run: &mut Run,
	token: Uuid,
	wait: OutageWait<'_>,
	now: DateTime<Utc>,
) -> Result<bool> {
	let OutageWait {
		service,
		cadence,
		short_retries_exhausted,
		cause,
		asked,
	} = wait;
	let outage = track_outage(run, service, now);
	let started_at = outage.started_at;
	let Some(wake_at) = cadence.next_wake(started_at, now) else {
		return Ok(false);
	};
	outage.short_retries_exhausted = short_retries_exhausted;
	run.recovery.retry = None;
	if let RunState::Waiting(wait) = &mut run.state {
		if let WaitingState::Outage {
			service: waiting_for,
			started_at: since,
			wake_at: next,
			cadence: every,
			cause: current_cause,
			asked: current_asked,
			..
		} = wait.as_mut()
		{
			*waiting_for = service.into();
			*since = started_at;
			*next = wake_at;
			*every = cadence;
			*current_cause = cause;
			*current_asked = asked;
		} else {
			// Activation wakes a wait no earlier than its retry (`activation::due`).
			run.recovery.retry = Some(RetryState {
				count: 0,
				at: wake_at,
				waits: 0,
			});
		}
	} else {
		run.suspend(|resume| WaitingState::Outage {
			service: service.into(),
			started_at,
			wake_at,
			resume,
			cadence,
			cause,
			asked,
		})?;
	}
	store.save(run, token, "execution.outage_waiting").await?;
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
	let attempts = current
		.recovery
		.retry
		.as_ref()
		.map_or(0, |retry| retry.count)
		+ 1;
	if let ExecutionFailure::Semantic(reason) = failure {
		let outage_retries_exhausted = reason == SemanticFailure::Unavailable
			&& track_outage(&mut current, SEMANTIC_CONTEXT_OUTAGE, now).short_retries_exhausted;
		if reason == SemanticFailure::Stale && attempts <= OUTAGE_RETRIES {
			// The Home refused a reused retrieval whose corpus changed (ADR
			// 0020). Drop the cached Source observation so the retry retrieves
			// once more, under a READY operation of its own step.
			current.context.source_observation = None;
			current.recovery.semantic_reason = Some(reason);
			current.recovery.retry = Some(RetryState {
				count: attempts,
				at: now + chrono::Duration::seconds(1),
				waits: 0,
			});
			current.causes.wait(
				WaitKind::Semantic,
				reason.to_string(),
				Some(TransientError::Semantic),
			);
			store
				.save(&current, token, "execution.semantic_retrying")
				.await?;
		} else if reason == SemanticFailure::Pending
			|| (reason.transient() && attempts <= OUTAGE_RETRIES && !outage_retries_exhausted)
		{
			let delay = if reason == SemanticFailure::Pending {
				// Each replay repeats the whole semantic-context step, including
				// its charged thread embedding, so only the first check of a
				// live memory attempt comes after a second; later ones wait
				// PENDING_REPLAY_SECONDS until the attempt answers or expires.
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
			current.recovery.semantic_reason = Some(reason);
			current.recovery.retry = Some(RetryState {
				count: if reason == SemanticFailure::Pending {
					attempts - 1
				} else {
					attempts
				},
				at: now + chrono::Duration::seconds(delay),
				waits: 0,
			});
			current.causes.wait(
				WaitKind::Semantic,
				reason.to_string(),
				Some(TransientError::Semantic),
			);
			store
				.save(&current, token, "execution.semantic_retrying")
				.await?;
		} else if reason == SemanticFailure::Unavailable {
			// The Run still retries by itself, so it stays `Unavailable` with a
			// scheduled retry and management offers only `wait`: nobody is told
			// to act before the bound (ADR 0129). The bound pauses it as
			// `RetriesExhausted`.
			current.recovery.semantic_reason = Some(reason);
			if !wait_outage(
				store,
				&mut current,
				token,
				OutageWait {
					service: SEMANTIC_CONTEXT_OUTAGE,
					cadence: OutageCadence::Service,
					short_retries_exhausted: true,
					cause: Some("the semantic context service is unavailable".to_owned()),
					asked: None,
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
		track_outage(&mut current, DECIDER, now);
		// Every Decider Route failed. Retry after 2, 4, 8, 16 and 32 s, each
		// time as a new decision, then pause until a person resumes (ADR 0066).
		let retries = current.recovery.decider_retry.saturating_add(1);
		if retries <= OUTAGE_RETRIES {
			current.recovery.decider_retry = retries;
			current.recovery.retry = Some(RetryState {
				count: retries,
				at: now + chrono::Duration::seconds(2_i64.pow(retries)),
				waits: 0,
			});
			current.causes.wait(
				WaitKind::Decider,
				failure.message(),
				Some(TransientError::Decider),
			);
			store
				.save(&current, token, "execution.decider_retrying")
				.await?;
		} else {
			current.recovery.decider_retry = retries;
			let reason = aidash_domain::context::recovery::Failure::DeciderUnavailable;
			current.recovery.context_reason = Some(reason);
			if !wait_outage(
				store,
				&mut current,
				token,
				OutageWait {
					service: DECIDER,
					cadence: OutageCadence::Service,
					short_retries_exhausted: false,
					cause: Some("every Decider Route is unavailable".to_owned()),
					asked: None,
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
		track_outage(&mut current, &service, now);
		// Another Node did not answer. As with a Decider outage, retry after 2,
		// 4, 8, 16 and 32 s, then wait out the outage (ADR 0129). A Run never
		// goes on unconfirmed (#751). After a tool's effect (`retry` false) the
		// step is not run again: its invocation stays STARTED, and taking the
		// step up again reconciles it, exactly as a manual resume used to.
		let retries = current.recovery.node_retry.saturating_add(1);
		if retries <= OUTAGE_RETRIES {
			current.recovery.node_retry = retries;
			current.recovery.retry = Some(RetryState {
				count: retries,
				at: now + chrono::Duration::seconds(2_i64.pow(retries)),
				waits: 0,
			});
			current.causes.wait(
				WaitKind::Node,
				failure.message(),
				Some(TransientError::Node),
			);
			store
				.save(&current, token, "execution.node_retrying")
				.await?;
		} else if wait_outage(
			store,
			&mut current,
			token,
			OutageWait {
				service: &service,
				cadence: OutageCadence::Service,
				short_retries_exhausted: false,
				cause: Some(failure.message()),
				asked: None,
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
		// Final for this step and never a transport retry. Local and remote-hosted
		// Runs share this path: the store records the typed reason, pauses, and
		// emits `execution.context_blocked`, like every other execution pause.
		current.recovery.context_reason = Some(reason);
		store.pause_context(&current, token, reason).await?;
	} else if let ExecutionFailure::Authority(authority) = failure {
		// The tool call that raised a named refusal has already named it; any other step is
		// named after the stage the Run was in and the note its checks left.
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
		if wait.service == DECIDER {
			current.recovery.decider_retry = current.recovery.decider_retry.saturating_add(1);
		}
		// The dependency coordinates the retry across Runs. Keep the plan-specific
		// wait and notification even when that retry came from the shared gate.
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
		let deadline = wait.started_at + aidash_domain::run_state::OUTAGE_BOUND;
		if now >= deadline {
			store
				.pause(&current, token, &message, pause_event, None)
				.await?;
			return Ok(false);
		}
		let at = wait.next_try.min(deadline);
		// A plan's usage limit is not a failure; a shared service outage is.
		let (kind, error) = if service == PLAN_ALLOWANCE {
			(WaitKind::PlanAllowance, None)
		} else {
			(WaitKind::Service, Some(TransientError::Service))
		};
		current.causes.wait(kind, message, error);
		current.recovery.retry = None;
		if let RunState::Waiting(existing) = &mut current.state {
			if let WaitingState::Outage {
				service: waiting_for,
				started_at,
				wake_at,
				cadence: current_cadence,
				cause,
				asked,
				..
			} = existing.as_mut()
			{
				*waiting_for = service.into();
				*started_at = wait.started_at;
				*wake_at = at;
				*current_cadence = cadence;
				*cause = Some(wait.reason.clone());
				*asked = wait.asked.clone();
			} else {
				current.recovery.retry = Some(RetryState {
					count: 0,
					at,
					waits: 0,
				});
			}
		} else {
			current.suspend(|resume| WaitingState::Outage {
				service: service.into(),
				started_at: wait.started_at,
				wake_at: at,
				resume,
				cadence,
				cause: Some(wait.reason.clone()),
				asked: wait.asked.clone(),
			})?;
		}
		store
			.save(&current, token, "execution.outage_waiting")
			.await?;
	} else if let ExecutionFailure::ServiceOutage(ref service) = failure {
		// A service that will come back by itself: retry after 2, 4, 8, 16
		// and 32 s, then wait it out (ADR 0129).
		let outage_retries_exhausted =
			track_outage(&mut current, service, now).short_retries_exhausted;
		current.causes.wait(
			WaitKind::Service,
			failure.message(),
			Some(TransientError::Service),
		);
		if attempts <= OUTAGE_RETRIES && !outage_retries_exhausted {
			current.recovery.retry = Some(RetryState {
				count: attempts,
				at: now + chrono::Duration::seconds(2_i64.pow(attempts)),
				waits: 0,
			});
			store.save(&current, token, "execution.retrying").await?;
			return Ok(true);
		}
		if !wait_outage(
			store,
			&mut current,
			token,
			OutageWait {
				service,
				cadence: OutageCadence::Service,
				short_retries_exhausted: true,
				cause: Some(failure.message()),
				asked: None,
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
	} else if let ExecutionFailure::Budget { stop, ref message } = failure {
		// A Budget at its Hard Limit is a person's money decision, never a
		// failure: stop for them, or sleep until it has room again (#1012).
		current.recovery.retry = None;
		current.causes.wait(WaitKind::Budget, message.clone(), None);
		if stop
			|| !wait_outage(
				store,
				&mut current,
				token,
				OutageWait {
					service: BUDGET,
					cadence: OutageCadence::Budget,
					short_retries_exhausted: false,
					cause: Some(message.clone()),
					asked: None,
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
		// The plan's usage limit lifts by itself at a time OpenAI does not give,
		// so the Run waits and tries again every hour (ADR 0129).
		current
			.causes
			.wait(WaitKind::PlanAllowance, message.clone(), None);
		if !wait_outage(
			store,
			&mut current,
			token,
			OutageWait {
				service: PLAN_ALLOWANCE,
				cadence: OutageCadence::PlanAllowance,
				short_retries_exhausted: false,
				cause: Some(message.clone()),
				asked: None,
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
		&& current.control != RunControl::Cancelled
		&& !current.state.failure_delivery()
		&& store.work_queue_item(&current).await?
	{
		// A queue item overshoots by waiting, never by failing: the Run waits
		// for the provider's `Retry-After` (30 s when it gave none), spends no
		// attempt and has no deadline (#1403 decision 10).
		let delay = retry_after
			.and_then(|delay| chrono::Duration::from_std(delay).ok())
			.filter(|delay| *delay > chrono::Duration::zero())
			.unwrap_or_else(|| chrono::Duration::seconds(THROTTLE_WAIT_SECONDS));
		current.recovery.retry = Some(RetryState {
			count: attempts - 1,
			at: now + delay,
			waits: 0,
		});
		current.causes.wait(
			WaitKind::Provider,
			message.clone(),
			Some(TransientError::ProviderThrottle),
		);
		store.save(&current, token, "execution.retrying").await?;
		return Ok(true);
	} else if let ExecutionFailure::ToolRetry {
		count,
		retry_after,
		ref message,
	} = failure
		&& current.control != RunControl::Cancelled
		&& !current.state.failure_delivery()
	{
		let started_at = track_outage(&mut current, "Tool endpoint", now).started_at;
		let deadline = started_at + aidash_domain::run_state::OUTAGE_BOUND;
		let backoff = if count <= OUTAGE_RETRIES {
			2_i64.pow(count)
		} else {
			300
		};
		// Each persisted retry gets independent jitter. A service's stated
		// minimum always wins, including when it exceeds our 24-hour bound.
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
		current.recovery.retry = Some(RetryState {
			count,
			at,
			waits: 0,
		});
		current.causes.wait(
			WaitKind::ToolEndpoint,
			message.clone(),
			Some(TransientError::ToolEndpoint),
		);
		store.save(&current, token, "execution.retrying").await?;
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
		// A Task waiting for Pod room backs off from 1 to 30 seconds; the
		// server ends the tool call once the Deployment's limit passes
		// (#1384 decisions 10 and 11). A busy or unavailable database backs
		// off the same way here, counting its consecutive waits (#1847).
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
		current.recovery.retry = Some(RetryState {
			// Waiting for a resource spends none of the attempts that bound a step failure.
			count: if waiting { attempts - 1 } else { attempts },
			at: now + delay,
			waits,
		});
		// Say what the Run waits for instead of showing the error of an earlier step.
		current.causes.wait(
			failure.wait_kind(),
			failure.message(),
			failure.transient_error(),
		);
		store.save(&current, token, "execution.retrying").await?;
		return Ok(true);
	} else if current.state.failure_delivery() {
		if let RunState::Waiting(wait) = &mut current.state
			&& let WaitingState::FailureDelivery {
				wake_at,
				last_delivery_error,
				..
			} = wait.as_mut()
		{
			*last_delivery_error = Some(failure.message());
			*wake_at = now + chrono::Duration::seconds(5);
		}
		current.causes.wait(
			WaitKind::Delivery,
			failure.message(),
			Some(TransientError::Delivery),
		);
		store
			.save(&current, token, "execution.failure_pending")
			.await?;
	} else if failure.retryable() && attempts <= 5 && current.control != RunControl::Cancelled {
		// A provider's `Retry-After` is the earliest the step may run again.
		let backoff = chrono::Duration::seconds(2_i64.pow(attempts));
		let stated = match &failure {
			ExecutionFailure::Throttle { retry_after, .. } => retry_after
				.and_then(|delay| chrono::Duration::from_std(delay).ok())
				.unwrap_or_else(chrono::Duration::zero),
			_ => chrono::Duration::zero(),
		};
		current.recovery.retry = Some(RetryState {
			count: attempts,
			at: now + backoff.max(stated),
			waits: 0,
		});
		current.causes.wait(
			failure.wait_kind(),
			failure.message(),
			failure.transient_error(),
		);
		store.save(&current, token, "execution.retrying").await?;
		return Ok(true);
	} else if current.control != RunControl::Cancelled
		&& !matches!(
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
		current
			.recovery
			.connection_waited
			.insert(need.resource.clone());
		current.recovery.connection_wait = Some(aidash_domain::run_state::ConnectionWait {
			request_id: request.id,
			resource: need.resource,
			started_at: request.created_at,
			answer_by: deadline,
			call: None,
			key,
		});
		current.state = RunState::Waiting(Box::new(WaitingState::Human {
			request_id: request.id,
			answer_by: Some(deadline),
			resume: aidash_domain::ResumeState::Thinking(Default::default()),
		}));
		current
			.causes
			.wait(WaitKind::Person, failure.message(), None);
		store
			.save(&current, token, "execution.failure_deferred_for_connection")
			.await?;
	} else {
		// A could_not the Agent declared before this failure stays the cause,
		// even if the save that would have recorded it is what failed.
		if let Some(declared) = TerminalCause::declared(current.context.task_outcome.as_ref()) {
			current.causes.end(declared);
		}
		let target = if current.causes.ended_by() == Some(TerminalKind::CouldNot) {
			FailureTarget::Failed
		} else if current.control == RunControl::Cancelled {
			FailureTarget::Cancelled
		} else if matches!(failure, ExecutionFailure::QueueLimit) {
			FailureTarget::QueueLimit
		} else {
			FailureTarget::Failed
		};
		// The failure decides how the Run ends, unless an earlier declaration
		// already did (#1848). The Run then waits to deliver it.
		let ending = match (&target, &failure) {
			(FailureTarget::Cancelled, _) => TerminalKind::Cancelled,
			(_, ExecutionFailure::Database(_)) => TerminalKind::DatabaseError,
			_ => TerminalKind::HarnessFailure,
		};
		current.state = RunState::Waiting(Box::new(WaitingState::FailureDelivery {
			target,
			wake_at: now,
			last_delivery_error: None,
		}));
		current.causes.end(match ending {
			TerminalKind::Cancelled => TerminalCause::new(ending),
			_ => TerminalCause::failed(ending, failure.message()).from_boundary(boundary),
		});
		current
			.causes
			.wait(WaitKind::Delivery, failure.message(), None);
		store
			.save(&current, token, "execution.failure_pending")
			.await?;
	}
	Ok(false)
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

#[cfg(test)]
mod tests;
