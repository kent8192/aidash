//! Host-driven direct execution of `RunTarget::ExternalAgent` seats over ACP
//! with zero wrapper Aidash LLM calls (ADR 0252 §1, §3).
use super::*;
use aidash_application::external_agent::observations::{
	AdapterFailureCode, SignalTranslation, WireObservation, to_external_agent_signal,
};
use aidash_domain::{
	external_agent::{
		AcpProfileKey, DispatchProof, ExternalAgentSignal, ExternalAgentSnapshot, SignalRecovery,
	},
	run_input::RunInput,
};
use chrono::{DateTime, Utc};

const SEAT_CALL_PREFIX: &str = "external_agent_seat:";
const SEAT_TOOL_NAME: &str = "external_agent_seat";
const POLL_INTERVAL_SECS: i64 = 5;
const HOLD_POLL_SECS: i64 = 30;
const RATE_LIMIT_FALLBACK_SECS: i64 = 15;

/// Pure ADR 0252 §3 session continuation policy.
///
/// Reuses `continue_from_exchange` only within the same attempt and isolation
/// scope when cross-Pod session restore is verified. A `CorrectionRequest`,
/// retry attempt, changed item/request scope, or unverified restore starts a
/// fresh ACP session.
pub(super) fn select_continuation(
	attempt: &ExternalAgentSeatAttemptContext,
	prior_exchange: Option<Uuid>,
	prior_scope: Option<&str>,
	is_retry: bool,
) -> Option<Uuid> {
	if attempt.has_correction_request || is_retry || !attempt.session_continuation_supported {
		return None;
	}
	if attempt.continuation_scope.is_some() && attempt.continuation_scope.as_deref() != prior_scope
	{
		return None;
	}
	prior_exchange
}

/// Pure check identifying whether an ACP operation state is still in flight.
pub(super) fn is_active_state(state: &str) -> bool {
	matches!(
		state,
		"prepared"
			| "submitted"
			| "dispatching"
			| "starting"
			| "accepted"
			| "retiring"
			| "running"
			| "cancelling"
	)
}

/// Build the deterministic ACP prompt from the Task and its authorized unread
/// ADR 0221 `Run Input` messages without invoking any Aidash model.
pub(super) fn build_seat_prompt(
	task: &Task,
	inputs: &[RunInput],
	observed_seq: i64,
	seat: &ExternalAgentSnapshot,
	attempt: &ExternalAgentSeatAttemptContext,
) -> (String, i64, Vec<Uuid>) {
	let mut prompt = String::new();
	if !task.title.trim().is_empty() {
		prompt.push_str("# ");
		prompt.push_str(task.title.trim());
		prompt.push('\n');
	}
	if !task.description.trim().is_empty() {
		prompt.push('\n');
		prompt.push_str(task.description.trim());
		prompt.push('\n');
	}
	if let Some(goal) = task.goal.as_deref().filter(|g| !g.trim().is_empty()) {
		prompt.push_str("\nGoal:\n");
		prompt.push_str(goal.trim());
		prompt.push('\n');
	}
	if let Some(prefix) = attempt.output_prefix.as_deref() {
		prompt.push_str("\nWrite output files under: ");
		prompt.push_str(prefix);
		prompt.push('\n');
	}
	let mut latest_seq = observed_seq;
	let mut input_messages = Vec::new();
	let unread: Vec<&RunInput> = inputs.iter().filter(|i| i.seq > observed_seq).collect();
	if !unread.is_empty() {
		prompt.push_str("\n## Incoming Inputs\n");
		for input in unread {
			latest_seq = latest_seq.max(input.seq);
			if let Some(message_id) = input.message_id {
				input_messages.push(message_id);
			}
			prompt.push_str("\n- [seq ");
			prompt.push_str(&input.seq.to_string());
			prompt.push_str("] ");
			prompt.push_str(input.content.trim());
			prompt.push('\n');
		}
	}
	if prompt.trim().is_empty() {
		prompt.push_str(&format!(
			"Execute External Agent seat {}@{} on task {}.",
			seat.entry.id, seat.entry.version, task.id
		));
	}
	(prompt, latest_seq, input_messages)
}

/// Extract a [`WireObservation`] from a settled External Agent operation result.
pub(super) fn wire_observation_from_result(
	operation_id: Uuid,
	state: &str,
	result: &Value,
	now: DateTime<Utc>,
) -> WireObservation {
	let status = result["status"].as_str().unwrap_or(state);
	let stop_reason = result["stop_reason"].as_str();
	let failure_code = match (state, status, stop_reason) {
		(_, "completed", _) => None,
		(_, "cancelled", _) => Some(AdapterFailureCode::CancelledBeforePrompt),
		(_, "authentication_required", _) => Some(AdapterFailureCode::AuthenticationRequired),
		(_, "anthropic_api_key_required" | "api_key_required", _) => {
			Some(AdapterFailureCode::ApiKeyRequired)
		}
		(_, "anthropic_api_key_rejected" | "api_key_rejected", _) => {
			Some(AdapterFailureCode::ApiKeyRejected)
		}
		(_, "allowance_exhausted", _) => Some(AdapterFailureCode::AllowanceExhausted),
		(_, "rate_limited", _) => Some(AdapterFailureCode::RateLimited),
		("uncertain", _, _) | (_, "uncertain", _) => Some(AdapterFailureCode::Disconnected),
		(_, _, Some(reason)) => Some(AdapterFailureCode::from_wire(reason)),
		(_, other, _) => Some(AdapterFailureCode::from_wire(other)),
	};
	let resets_at = result["allowance_resets_at"]
		.as_str()
		.and_then(|raw| DateTime::parse_from_rfc3339(raw).ok())
		.map(|dt| dt.with_timezone(&Utc));
	let retry_after = result["retry_after_secs"]
		.as_u64()
		.and_then(|secs| WireObservation::retry_after_from_secs(now, secs));
	let exchange_id = result["exchange_id"]
		.as_str()
		.and_then(|raw| Uuid::parse_str(raw).ok())
		.unwrap_or(operation_id);
	let session_id = result["session"].as_str().map(str::to_owned);
	let detail = result["message"]
		.as_str()
		.or_else(|| result["error"].as_str())
		.or_else(|| result["stop_reason"].as_str())
		.unwrap_or(status)
		.to_owned();
	let effective_profile_mode = result
		.get("effective_profile_mode")
		.and_then(|v| serde_json::from_value(v.clone()).ok());
	WireObservation {
		dispatch: DispatchProof::from_observation(result["prompt_queued"].as_bool()),
		failure_code,
		resets_at,
		retry_after,
		credential_generation: result["credential_generation"].as_u64(),
		exchange_id,
		session_id,
		detail,
		effective_profile_mode,
	}
}

/// Send every failure whose prompt may have left the host to reconciliation.
///
/// Without this, a fenced sign-in failure would run again at once, and an
/// unclassified one would end the Run as an infrastructure failure, which a
/// Work Queue retries.
fn settle_only_proven_failures(
	translation: SignalTranslation,
	observation: &WireObservation,
	profile: AcpProfileKey,
) -> SignalTranslation {
	match translation {
		SignalTranslation::StaleCredentialGeneration {
			signal,
			replayability,
			..
		} if !replayability.is_safe() => SignalTranslation::Classified { signal },
		SignalTranslation::Unclassified {
			code,
			dispatch,
			detail,
		} if dispatch != DispatchProof::ProvenUnqueued => SignalTranslation::Classified {
			signal: ExternalAgentSignal::UnknownDisconnect {
				profile,
				exchange_id: observation.exchange_id,
				session_id: observation.session_id.clone(),
				detail: format!("{code}: {detail}"),
				dispatch,
			},
		},
		other => other,
	}
}

fn seat_turn_state(
	run: &Run,
	turn: u64,
	operation_id: Uuid,
	exchange_id: Option<Uuid>,
	continuation_scope: Option<&str>,
	included_input_seq: i64,
) -> Box<ToolCallState> {
	Box::new(ToolCallState {
		response: aidash_domain::provider::ModelResponse {
			tool_calls: vec![aidash_domain::provider::ToolCall {
				id: format!("{SEAT_CALL_PREFIX}{turn}"),
				name: SEAT_TOOL_NAME.into(),
				arguments: json!({
					"turn": turn,
					"operation_id": operation_id,
					"exchange_id": exchange_id,
					"continuation_scope": continuation_scope,
				}),
			}],
			usage_complete: true,
			..Default::default()
		},
		response_epoch: response_epoch(run.revision, run.step),
		included_input_seq,
		..Default::default()
	})
}

fn prior_turn_meta(resume: &ToolCallState) -> (u64, Option<Uuid>, Option<String>) {
	let Some(args) = resume
		.response
		.tool_calls
		.first()
		.map(|call| &call.arguments)
	else {
		return (0, None, None);
	};
	let turn = args["turn"].as_u64().unwrap_or(0);
	let exchange = args["exchange_id"]
		.as_str()
		.and_then(|s| Uuid::parse_str(s).ok());
	let scope = args["continuation_scope"].as_str().map(str::to_owned);
	(turn, exchange, scope)
}

impl Executor<'_> {
	/// Execute one worker step for a direct External Agent seat without
	/// invoking any Aidash LLM model.
	pub(super) async fn advance_external_agent_seat(
		&self,
		run: &mut Run,
		token: Uuid,
		guard: Option<&dyn ExecutionAuthority>,
		home: &dyn ExecutionHome,
		entry: &aidash_domain::registry::Entry,
		seat: &ExternalAgentSnapshot,
	) -> Result<()> {
		if entry.kind != "external_agent"
			|| entry.id != seat.entry.id
			|| entry.version != seat.entry.version
		{
			return Err(Error::Forbidden);
		}
		let store = self.environment.store();
		match run.state.clone() {
			RunState::Ready(_) => {
				let task = home.task().await?;
				if !task.dependencies.is_empty() {
					let mut waiting = false;
					for id in &task.dependencies {
						let dependency: Task = serde_json::from_value(
							home.read_record("task", &id.to_string()).await?,
						)?;
						if matches!(
							dependency.status,
							TaskStatus::Failed | TaskStatus::Cancelled | TaskStatus::Abandoned
						) {
							return Err(Error::Invalid(format!(
								"dependency {} is {}",
								dependency.id, dependency.status
							)));
						}
						waiting |= dependency.status != TaskStatus::Completed;
					}
					if waiting {
						run.state = RunState::Waiting(Box::new(WaitingState::Dependencies {
							wake_at: Utc::now() + chrono::Duration::seconds(2),
							resume: ReadyState {},
						}));
						timings::outcome("waiting_for_dependencies");
						store.save_run(run, token, "execution.waiting").await?;
						return Ok(());
					}
				}
				home.claim(&task, entry).await?;
				home.transition(TaskStatus::Running).await?;
				self.submit_seat_turn(run, token, guard, home, seat, &task, 1, None, None, false)
					.await
			}
			RunState::Waiting(waiting) => match *waiting {
				WaitingState::Operation {
					operation_id,
					resume,
					..
				} => {
					let status = self
						.environment
						.poll_external_agent_seat_job(run, operation_id)
						.await?;
					let (turn, _, scope) = prior_turn_meta(&resume);
					if is_active_state(&status.state) {
						run.state = RunState::Waiting(Box::new(WaitingState::Operation {
							operation_id,
							wake_at: Utc::now() + chrono::Duration::seconds(POLL_INTERVAL_SECS),
							resume,
						}));
						store
							.save_run(run, token, "execution.waiting_for_operation")
							.await?;
						return Ok(());
					}
					let task = home.task().await?;
					let attempt = self
						.environment
						.external_agent_seat_attempt_context(run, &task)
						.await?;
					self.settle_seat_job(
						run,
						token,
						guard,
						home,
						seat,
						&task,
						&attempt,
						status,
						turn.max(1),
						scope.as_deref(),
					)
					.await
				}
				WaitingState::ExternalAgentAllowance { resume, .. }
				| WaitingState::Reconciliation { resume, .. }
				| WaitingState::Approval { resume, .. } => {
					let task = home.task().await?;
					let (turn, prior_exchange, prior_scope) = prior_turn_meta(&resume);
					self.submit_seat_turn(
						run,
						token,
						guard,
						home,
						seat,
						&task,
						turn.saturating_add(1).max(1),
						prior_exchange,
						prior_scope.as_deref(),
						true,
					)
					.await
				}
				WaitingState::Timer { .. }
				| WaitingState::Human { .. }
				| WaitingState::TaskWait { .. }
				| WaitingState::Dependencies { .. }
				| WaitingState::Outage { .. } => {
					let task = home.task().await?;
					self.submit_seat_turn(
						run,
						token,
						guard,
						home,
						seat,
						&task,
						u64::try_from(run.step.max(0))
							.unwrap_or(0)
							.saturating_add(1),
						None,
						None,
						true,
					)
					.await
				}
				WaitingState::FailureDelivery { .. } => Err(Error::Invalid(
					"failure delivery requires terminal handling".into(),
				)),
			},
			RunState::Thinking(_) | RunState::ToolCall(_) => {
				// Direct External Agent seats never execute internal LLM turns.
				let task = home.task().await?;
				self.submit_seat_turn(
					run,
					token,
					guard,
					home,
					seat,
					&task,
					u64::try_from(run.step.max(0))
						.unwrap_or(0)
						.saturating_add(1),
					None,
					None,
					false,
				)
				.await
			}
			RunState::Completed(_) | RunState::Failed(_) | RunState::Cancelled(_) => {
				Err(Error::Conflict("run is not executable".into()))
			}
		}
	}

	#[allow(clippy::too_many_arguments)]
	async fn submit_seat_turn(
		&self,
		run: &mut Run,
		token: Uuid,
		guard: Option<&dyn ExecutionAuthority>,
		home: &dyn ExecutionHome,
		seat: &ExternalAgentSnapshot,
		task: &Task,
		turn: u64,
		prior_exchange: Option<Uuid>,
		prior_scope: Option<&str>,
		is_retry: bool,
	) -> Result<()> {
		let store = self.environment.store();
		let inputs = store.run_inputs(run.id).await?;
		let attempt = self
			.environment
			.external_agent_seat_attempt_context(run, task)
			.await?;
		let (prompt, latest_seq, input_messages) =
			build_seat_prompt(task, &inputs, run.observed_input_seq, seat, &attempt);
		let continue_from_exchange =
			select_continuation(&attempt, prior_exchange, prior_scope, is_retry);
		let idempotency_key = format!("external-agent-seat:{}:{turn}:{latest_seq}", run.id);
		let status = self
			.environment
			.submit_external_agent_seat_job(
				run,
				ExternalAgentSeatJobRequest {
					seat: seat.clone(),
					idempotency_key,
					prompt,
					continue_from_exchange,
					input_messages,
					output_prefix: attempt.output_prefix.clone(),
				},
			)
			.await?;
		run.observed_input_seq = run.observed_input_seq.max(latest_seq);
		if is_active_state(&status.state) {
			let resume = seat_turn_state(
				run,
				turn,
				status.operation_id,
				continue_from_exchange,
				attempt.continuation_scope.as_deref(),
				latest_seq,
			);
			run.state = RunState::Waiting(Box::new(WaitingState::Operation {
				operation_id: status.operation_id,
				wake_at: Utc::now() + chrono::Duration::seconds(POLL_INTERVAL_SECS),
				resume,
			}));
			store
				.save_run(run, token, "execution.waiting_for_operation")
				.await?;
			return Ok(());
		}
		self.settle_seat_job(
			run,
			token,
			guard,
			home,
			seat,
			task,
			&attempt,
			status,
			turn,
			attempt.continuation_scope.as_deref(),
		)
		.await
	}

	#[allow(clippy::too_many_arguments)]
	async fn settle_seat_job(
		&self,
		run: &mut Run,
		token: Uuid,
		guard: Option<&dyn ExecutionAuthority>,
		home: &dyn ExecutionHome,
		seat: &ExternalAgentSnapshot,
		task: &Task,
		attempt: &ExternalAgentSeatAttemptContext,
		status: ExternalAgentSeatJobStatus,
		turn: u64,
		continuation_scope: Option<&str>,
	) -> Result<()> {
		let store = self.environment.store();
		let now = Utc::now();
		if status.state == "completed" && status.result["status"] == "completed" {
			let response = status.result["response"]
				.as_str()
				.unwrap_or_default()
				.to_owned();
			let key = run.completion_key();
			let mut completion =
				aidash_domain::deliverable::Completion::new(run.task_id, &key, response, None);
			self.environment
				.collect_deliverable(run, &mut completion, &[])
				.await?;
			if let Some(guard) = guard {
				guard.action("task.complete", "task", run.task_id).await?;
			}
			home.complete(&key, &completion, &[]).await?;
			run.state = RunState::Completed(TerminalState {});
			timings::outcome("external_agent_seat_completed");
			store.save_run(run, token, "execution.completed").await?;
			return Ok(());
		}
		let obs =
			wire_observation_from_result(status.operation_id, &status.state, &status.result, now);
		let translation = to_external_agent_signal(
			&obs,
			status.profile.clone(),
			status.credential_generation,
			status.secret_scope,
		);
		match settle_only_proven_failures(translation, &obs, status.profile) {
			SignalTranslation::CancelledBeforePrompt => {
				self.environment
					.transition_terminal_run_messages(run, TaskStatus::Cancelled)
					.await?;
				run.state = RunState::Cancelled(TerminalState {});
				store.save_run(run, token, "execution.cancelled").await?;
				Ok(())
			}
			SignalTranslation::StaleCredentialGeneration { .. } => {
				// The prompt was never sent (`settle_only_proven_failures`). Fenced stale auth failure from an older credential generation:
				// re-run immediately without reopening sign-in (ADR 0252 §5).
				run.state = RunState::Ready(ReadyState {});
				store
					.save_run(run, token, "execution.external_agent_stale_generation")
					.await
			}
			SignalTranslation::Classified { signal } => {
				let needs_reconciliation = signal.recovery() == SignalRecovery::Reconcile;
				let exchange_id = match &signal {
					ExternalAgentSignal::UnknownDisconnect { exchange_id, .. } => {
						Some(*exchange_id)
					}
					_ => obs.session_id.as_ref().map(|_| obs.exchange_id),
				};
				if matches!(signal, ExternalAgentSignal::RateLimited { .. })
					&& !needs_reconciliation
					&& !attempt.is_work_queue_item
				{
					let wake_at = match &signal {
						ExternalAgentSignal::RateLimited {
							retry_after: Some(at),
							..
						} => *at,
						_ => now + chrono::Duration::seconds(RATE_LIMIT_FALLBACK_SECS),
					};
					let resume = seat_turn_state(
						run,
						turn,
						status.operation_id,
						exchange_id,
						continuation_scope,
						run.observed_input_seq,
					);
					run.state = RunState::Waiting(Box::new(WaitingState::ExternalAgentAllowance {
						resets_at: Some(wake_at),
						resume,
					}));
					store
						.save_run(run, token, "execution.waiting_for_external_agent_allowance")
						.await?;
					return Ok(());
				}
				match self
					.environment
					.handle_external_agent_seat_signal(
						run,
						status.operation_id,
						&signal,
						needs_reconciliation,
					)
					.await?
				{
					ExternalAgentSeatHoldOutcome::StaleGeneration => {
						run.state = RunState::Ready(ReadyState {});
						store
							.save_run(run, token, "execution.external_agent_stale_generation")
							.await
					}
					ExternalAgentSeatHoldOutcome::ProfileHold {
						request_id: Some(request_id),
						..
					} => {
						run.state = RunState::Waiting(Box::new(WaitingState::Human {
							request_id,
							answer_by: None,
							resume: ResumeState::Ready(ReadyState {}),
						}));
						store
							.save_run(run, token, "execution.waiting_for_profile_hold")
							.await
					}
					ExternalAgentSeatHoldOutcome::ProfileHold {
						request_id: None, ..
					} => {
						run.state = RunState::Waiting(Box::new(WaitingState::Timer {
							wake_at: now + chrono::Duration::seconds(HOLD_POLL_SECS),
							resume: ResumeState::Ready(ReadyState {}),
						}));
						store
							.save_run(run, token, "execution.waiting_for_profile_hold")
							.await
					}
					ExternalAgentSeatHoldOutcome::AllowanceOutage { resets_at, .. } => {
						let resume = seat_turn_state(
							run,
							turn,
							status.operation_id,
							exchange_id,
							continuation_scope,
							run.observed_input_seq,
						);
						run.state =
							RunState::Waiting(Box::new(WaitingState::ExternalAgentAllowance {
								resets_at,
								resume,
							}));
						store
							.save_run(run, token, "execution.waiting_for_external_agent_allowance")
							.await
					}
					ExternalAgentSeatHoldOutcome::NeedsReconciliation { request_id } => {
						let resume = seat_turn_state(
							run,
							turn,
							status.operation_id,
							exchange_id,
							continuation_scope,
							run.observed_input_seq,
						);
						run.state = RunState::Waiting(Box::new(WaitingState::Reconciliation {
							request_id,
							key: status.operation_id.to_string(),
							resume,
						}));
						store
							.save_run(run, token, "execution.waiting_for_reconciliation")
							.await
					}
					ExternalAgentSeatHoldOutcome::CompleteWithSignal => {
						let key = run.completion_key();
						let mut completion = aidash_domain::deliverable::Completion::new(
							run.task_id,
							&key,
							format!(
								"External Agent seat {}@{} raised signal.",
								seat.entry.id, seat.entry.version
							),
							None,
						);
						completion.external_agent_signal = Some(signal);
						if let Some(guard) = guard {
							guard.action("task.complete", "task", task.id).await?;
						}
						home.complete(&key, &completion, &[]).await?;
						run.state = RunState::Failed(TerminalState {});
						store.save_run(run, token, "execution.failed").await
					}
				}
			}
			SignalTranslation::Unclassified { code, detail, .. } => Err(Error::Invalid(format!(
				"External Agent seat {}@{} failed ({code}): {detail}",
				seat.entry.id, seat.entry.version
			))),
			SignalTranslation::None => Err(Error::Invalid(format!(
				"External Agent seat {}@{} ended with unexpected state {}",
				seat.entry.id, seat.entry.version, status.state
			))),
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::external_agent::{
		ExternalAgentAuthMode, ExternalAgentAuthorizationBasis, Harness,
	};
	use aidash_domain::registry::EntityRef;

	fn sample_seat() -> ExternalAgentSnapshot {
		ExternalAgentSnapshot {
			entry: EntityRef {
				id: "claude-ext".into(),
				version: "1.0.0".into(),
			},
			harness: Harness::ClaudeCode,
			model: Some("sonnet".into()),
			guidance: Some("Keep it terse.".into()),
			auth_mode: ExternalAgentAuthMode::SubscriptionOAuth,
			authorization: ExternalAgentAuthorizationBasis::DirectSeat {
				seat_id: "worker".into(),
				topology_revision: 1,
			},
		}
	}

	#[test]
	fn select_continuation_enforces_adr_0252_isolation_rules() {
		let exchange = Uuid::from_u128(11);
		let attempt = ExternalAgentSeatAttemptContext {
			has_correction_request: false,
			is_work_queue_item: true,
			output_prefix: Some("queues/pages/p1".into()),
			continuation_scope: Some("item-p1".into()),
			session_continuation_supported: true,
		};
		assert_eq!(
			select_continuation(&attempt, Some(exchange), Some("item-p1"), false),
			Some(exchange)
		);
		// Cross-item scope switch starts fresh.
		assert_eq!(
			select_continuation(&attempt, Some(exchange), Some("item-p2"), false),
			None
		);
		// Retry starts fresh.
		assert_eq!(
			select_continuation(&attempt, Some(exchange), Some("item-p1"), true),
			None
		);
		// CorrectionRequest starts fresh.
		let correction = ExternalAgentSeatAttemptContext {
			has_correction_request: true,
			..attempt.clone()
		};
		assert_eq!(
			select_continuation(&correction, Some(exchange), Some("item-p1"), false),
			None
		);
		// Unverified cross-Pod session restore starts fresh.
		let unverified = ExternalAgentSeatAttemptContext {
			session_continuation_supported: false,
			..attempt
		};
		assert_eq!(
			select_continuation(&unverified, Some(exchange), Some("item-p1"), false),
			None
		);
	}

	#[test]
	fn build_seat_prompt_includes_task_goal_output_prefix_and_unread_inputs() {
		let task = Task {
			task_model: None,
			id: Uuid::from_u128(1),
			thread_id: Uuid::from_u128(2),
			title: "Draft report".into(),
			description: "Summarize findings.".into(),
			goal: Some("Write summary.md".into()),
			outcome: None,
			outcome_reason: None,
			status: TaskStatus::Open,
			requirements: json!({}),
			owner: None,
			created_by: "alice".into(),
			dependencies: vec![],
			parent_id: None,
			started_by_duty: None,
			revision: 1,
			created_at: Utc::now(),
		};
		let msg_id = Uuid::from_u128(99);
		let inputs = vec![
			RunInput {
				seq: 1,
				sender: "host".into(),
				content: "already seen".into(),
				idempotency_key: "k1".into(),
				message_id: None,
				reference_only: false,
				is_data: true,
			},
			RunInput {
				seq: 2,
				sender: "host".into(),
				content: "Fresh instruction".into(),
				idempotency_key: "k2".into(),
				message_id: Some(msg_id),
				reference_only: false,
				is_data: true,
			},
		];
		let attempt = ExternalAgentSeatAttemptContext {
			output_prefix: Some("queues/pages/p1".into()),
			..Default::default()
		};
		let (prompt, seq, msgs) = build_seat_prompt(&task, &inputs, 1, &sample_seat(), &attempt);
		assert_eq!(seq, 2);
		assert_eq!(msgs, vec![msg_id]);
		assert!(prompt.contains("# Draft report"));
		assert!(prompt.contains("Summarize findings."));
		assert!(prompt.contains("Write summary.md"));
		assert!(prompt.contains("Write output files under: queues/pages/p1"));
		assert!(!prompt.contains("already seen"));
		assert!(prompt.contains("Fresh instruction"));
	}

	#[test]
	fn wire_observation_preserves_structured_failure_fields() {
		let now = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
		let op_id = Uuid::from_u128(5);
		let exchange_id = Uuid::from_u128(6);
		let obs = wire_observation_from_result(
			op_id,
			"failed",
			&json!({
				"status": "rate_limited",
				"retry_after_secs": 30,
				"prompt_queued": false,
				"exchange_id": exchange_id,
				"session": "sess-9",
				"credential_generation": 4,
				"message": "too many requests"
			}),
			now,
		);
		assert_eq!(obs.failure_code, Some(AdapterFailureCode::RateLimited));
		assert_eq!(obs.retry_after.unwrap().timestamp(), 1_800_000_030);
		assert_eq!(obs.dispatch, DispatchProof::ProvenUnqueued);
		assert_eq!(obs.exchange_id, exchange_id);
		assert_eq!(obs.session_id.as_deref(), Some("sess-9"));
		assert_eq!(obs.credential_generation, Some(4));
		assert_eq!(obs.detail, "too many requests");
	}

	#[test]
	fn only_a_proven_unsent_prompt_may_run_again() {
		let profile = AcpProfileKey::new("acme", "alice", Harness::ClaudeCode).unwrap();
		let settle = |state: &str, result: Value| {
			let obs = wire_observation_from_result(Uuid::from_u128(5), state, &result, Utc::now());
			let translation = to_external_agent_signal(&obs, profile.clone(), 5, None);
			settle_only_proven_failures(translation, &obs, profile.clone())
		};
		for (state, status) in [
			("uncertain", "authentication_required"),
			("uncertain", "rate_limited"),
			("uncertain", "allowance_exhausted"),
			("uncertain", "anthropic_api_key_rejected"),
			("uncertain", "authenticated"),
			("cancelled", "cancelled"),
			("failed", "vendor_maintenance"),
		] {
			// A result without the fact, and one that says the prompt was sent.
			for queued in [json!(null), json!(true)] {
				let settled = settle(
					state,
					json!({"status":status,"prompt_queued":queued,"credential_generation":4}),
				);
				let SignalTranslation::Classified { signal } = settled else {
					panic!("{status} with {queued} must reach a person, got {settled:?}");
				};
				assert_eq!(signal.recovery(), SignalRecovery::Reconcile, "{status}");
			}
		}
		assert!(matches!(
			settle(
				"failed",
				json!({"status":"authentication_required","prompt_queued":false,"credential_generation":4})
			),
			SignalTranslation::StaleCredentialGeneration { .. }
		));
		assert_eq!(
			settle("cancelled", json!({"prompt_queued":false})),
			SignalTranslation::CancelledBeforePrompt
		);
	}
}
