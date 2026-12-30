//! Aidash, rather than the SDK's automatic MRTR loop, owns human waits and replay.
use super::*;
use aidash_application::capabilities::approvals::Refusal;
use aidash_application::ports::{
	capabilities::approvals::SamplingApprovalRequest, tools::PluginInputs,
};
use aidash_domain::agent_plugin::interaction::{
	CallCheckpoint, ElicitationRequest, InputRequest, RequiredInput, SamplingRequest,
	SamplingTarget, SentRound, ToolRound,
};
use aidash_domain::agent_result::Recorded;
use aidash_domain::invocation::InvocationState;
use aidash_domain::provider::{ModelContext, ModelRequest, SamplingContext};
use aidash_domain::tool::{
	ReceiptRefusal,
	outside::{OutsideRefusal, mcp::McpFailure},
};
use async_trait::async_trait;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

pub(super) struct Call<'a> {
	pub tool: Arc<dyn ExecutionTool>,
	pub call: &'a aidash_domain::provider::ToolCall,
	pub key: &'a str,
	pub agent: &'a ExecutionAgent,
	pub guard: &'a dyn ExecutionAuthority,
	pub visibility: &'a mut dyn ExecutionVisibility,
}

struct LiveInput {
	id: String,
	request: InputRequest,
	reply: oneshot::Sender<Result<Value>>,
}
struct LiveInputs(mpsc::Sender<LiveInput>);
#[async_trait]
impl PluginInputs for LiveInputs {
	async fn request(&self, id: String, request: InputRequest) -> Result<Value> {
		let (reply, response) = oneshot::channel();
		self.0
			.try_send(LiveInput { id, request, reply })
			.map_err(|_| Error::from(McpFailure::InputOverlap.error()))?;
		response
			.await
			.map_err(|_| Error::from(McpFailure::InputClosed.error()))?
	}
}
enum Input {
	Ready(Value),
	Wait(WaitingState),
}

/// What the journal row of an MCP round holds: the transport's round, or the envelope of a
/// result Aidash typed itself (its refusal of a send or a person's reconciliation answer).
#[derive(serde::Serialize)]
#[serde(untagged)]
enum StoredRound {
	Transport(ToolRound),
	Typed(Value),
}

impl StoredRound {
	/// The envelope is recognized first: the two shapes share no key, and nothing else is read
	/// as a typed result.
	fn read(row: Value) -> Result<Self> {
		if Recorded::read(&row).is_some() {
			return Ok(Self::Typed(row));
		}
		Ok(Self::Transport(serde_json::from_value(row)?))
	}
}

/// The cause a request of an MCP server, or the call's continuation, failed for, if it is one
/// Aidash names.
fn mcp_failure(error: &Error) -> Option<McpFailure> {
	let (Error::ToolRefused(refusal) | Error::Domain(aidash_domain::Error::ToolRefused(refusal))) =
		error
	else {
		return None;
	};
	if let Some(OutsideRefusal::Mcp(failure)) = OutsideRefusal::named(refusal) {
		Some(*failure)
	} else {
		None
	}
}

impl Executor<'_> {
	pub(super) async fn mcp_call(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		token: Uuid,
		mut call: Call<'_>,
	) -> Result<Option<Outcome>> {
		let store = self.environment.store();
		let mut checkpoint = run
			.state
			.tool()?
			.mcp
			.clone()
			.unwrap_or_else(|| CallCheckpoint::new(call.key.into()));
		if run.state.tool()?.mcp.is_none() {
			checkpoint.waited_millis = run
				.state
				.tool()?
				.connection
				.as_ref()
				.map_or(0, |state| state.waited_millis);
		}
		if checkpoint.key != call.key {
			return Err(Error::Conflict(
				"MCP checkpoint belongs to another call".into(),
			));
		}
		if run.state.tool()?.mcp.is_none() {
			run.state.tool_mut()?.mcp = Some(checkpoint.clone());
			store.checkpoint_mcp(run, token).await?;
		}
		loop {
			// A callback can have replaced the input checkpoint while a send
			// remained open. Recovery must reconcile that send before touching
			// the callback or advancing the modern continuation counter.
			let recovering_send = checkpoint.sent.is_some();
			if recovering_send {
				if let Some(active) = checkpoint.active.take() {
					checkpoint.waited_millis = checkpoint.waited_millis.saturating_add(
						(chrono::Utc::now().min(active.deadline) - active.started_at)
							.num_milliseconds()
							.max(0) as u64,
					);
				}
			} else {
				while let Some((id, request)) = checkpoint
					.next_input()
					.map(|(id, request)| (id.to_owned(), request.clone()))
				{
					match self
						.mcp_input(
							outside,
							run,
							token,
							&mut call,
							&mut checkpoint,
							&id,
							&request,
						)
						.await
					{
						Ok(Input::Ready(value)) => {
							checkpoint.answer(&id, value, chrono::Utc::now())?
						}
						Ok(Input::Wait(wait)) => {
							run.state.tool_mut()?.mcp = Some(checkpoint.clone());
							// Rebuild the resume after the input established its deadline.
							let resume = Box::new(run.state.tool()?.clone());
							run.state = RunState::Waiting(Box::new(match wait {
								WaitingState::Approval { approval, .. } => {
									WaitingState::Approval { approval, resume }
								}
								WaitingState::Human {
									request_id,
									answer_by,
									..
								} => WaitingState::Human {
									request_id,
									answer_by,
									resume: ResumeState::ToolCall(resume),
								},
								_ => return Err(Error::Invalid("invalid MCP wait".into())),
							}));
							store
								.save_run(
									run,
									token,
									aidash_domain::run_state::RunEventKind::McpWaiting,
								)
								.await?;
							return Ok(None);
						}
						Err(error) => {
							return self
								.mcp_error(
									outside,
									run,
									token,
									&checkpoint,
									call.tool.replay_safe(),
									error,
								)
								.await
								.map(Some);
						}
					}
				}
				// A checkpoint's continuation number is advanced only after every
				// input has a result. The journal, not network state, owns send replay.
				if checkpoint.input.is_some()
					&& !checkpoint.wire_pending
					&& let Err(error) = checkpoint.continue_call(self.environment.mcp_limits())
				{
					return self
						.mcp_error(
							outside,
							run,
							token,
							&checkpoint,
							call.tool.replay_safe(),
							error.into(),
						)
						.await
						.map(Some);
				}
				checkpoint.wire_pending = true;
				let wire_input = json!({"call":call.call,"request_state":checkpoint.input.as_ref().and_then(|input| input.request_state.as_ref()),"input_responses":checkpoint.responses});
				checkpoint.sent = Some(SentRound {
					key: format!("{}:mcp:round:{}", call.key, checkpoint.continuation_sends),
					input: wire_input,
				});
			}
			let sent = checkpoint.sent.as_ref().expect("MCP send identity");
			let round_key = sent.key.clone();
			if round_key != format!("{}:mcp:round:{}", call.key, checkpoint.continuation_sends)
				|| sent.input["call"] != serde_json::to_value(call.call)?
			{
				return Err(Error::Conflict(
					"MCP sent round belongs to another call".into(),
				));
			}
			let wire_input = sent.input.clone();
			// Admission persists the Run and journal row atomically. Install the
			// snapshot before admission so even a loss before the first callback
			// retains the exact request that was sent.
			run.state.tool_mut()?.mcp = Some(checkpoint.clone());
			let invocation = store
				.invocation_start(
					run,
					token,
					&round_key,
					"mcp.round",
					&wire_input,
					call.tool.replay_safe(),
				)
				.await?;
			if invocation.status == InvocationState::Uncertain
				|| (recovering_send
					&& invocation.status != InvocationState::Completed
					&& !invocation.retrying
					&& !call.tool.replay_safe())
			{
				let reason = if invocation.uncertain_reason.as_deref() == Some("answer_lost") {
					"its answer was lost after the request was sent"
				} else {
					"the worker stopped"
				};
				let prompt = format!(
					"MCP tool {} may have completed before {reason}. Reconcile its effect and answer with a JSON object containing result. It will not be sent again. Invocation: {round_key}",
					call.call.name
				);
				run.state.tool_mut()?.mcp = Some(checkpoint);
				store
					.reconciliation_request(run, token, &round_key, &prompt)
					.await?;
				store
					.save_run(run, token, aidash_domain::run_state::RunEventKind::Waiting)
					.await?;
				return Ok(None);
			}
			let round = if invocation.status == InvocationState::Completed {
				let raw = invocation
					.result
					.ok_or_else(|| Error::Conflict("MCP round has no saved result".into()))?;
				StoredRound::read(raw)?
			} else {
				enum McpRoundEvent {
					Finished {
						result: Result<ToolRound>,
						refusal_note: Option<RefusalNote>,
						visibility_stale: bool,
					},
					Input(LiveInput),
				}
				let (event_tx, mut event_rx) = mpsc::channel(2);
				let (input_tx, mut input_rx) = mpsc::channel(1);
				let state = run.clone();
				let input_handler: Arc<dyn PluginInputs> = Arc::new(LiveInputs(input_tx));
				let tool = Arc::clone(&call.tool);
				// Freeze the payload of this send while live callbacks update
				// the logical call's cumulative wait in the outer checkpoint.
				let wire_checkpoint = checkpoint.clone();
				let round_args = call.call.arguments.clone();
				let round_key_owned = round_key.clone();
				let task_scope = self.environment.capture_task_scope();
				let step_times = timings::share();
				let expected_epoch = call.visibility.expected_epoch();
				let mut round_group: aidash_application::TaskGroup<()> =
					aidash_application::TaskGroup::new();
				// The round reads under the step's lease. A live input can make the
				// step give the lease up and take it again while the round waits, so
				// it is lent only for the start of the round.
				let lease = call.guard.share_lease().await;
				let forward_tx = event_tx.clone();
				if let Err(error) = round_group.try_spawn_with_context(
					outside,
					independent_child_context(),
					async move {
						while let Some(input) = input_rx.recv().await {
							if forward_tx.send(McpRoundEvent::Input(input)).await.is_err() {
								break;
							}
						}
					},
				) {
					return Err(Error::Conflict(error.to_string()));
				}
				let round_tx = event_tx;
				if let Err(error) = round_group.try_spawn_root_with_context(
					outside,
					child_context(expected_epoch).under_lease(&lease),
					move |child| {
						Box::pin(async move {
							let (result, refusal_note) =
								aidash_application::ports::execution::worker::run_in_task_scope(
									task_scope,
									step_times.during(refusal_note::scoped(tool.mcp_round(
										child,
										&state,
										round_args,
										&round_key_owned,
										Some(&wire_checkpoint),
										Some(input_handler),
									))),
								)
								.await;
							if let Some(note) = refusal_note.clone() {
								refusal_note::set(note);
							}
							let visibility_stale =
								aidash_application::task_group::visibility::current_epoch_is_stale(
								);
							let _ = round_tx
								.send(McpRoundEvent::Finished {
									result,
									refusal_note,
									visibility_stale,
								})
								.await;
						})
					},
				) {
					round_group.abort_and_join().await;
					return Err(Error::Conflict(error.to_string()));
				}
				drop(lease);
				let mut wire_remaining = std::time::Duration::from_secs(120);
				let mut round_stale = false;
				let result = loop {
					let wire_started = tokio::time::Instant::now();
					match tokio::time::timeout(wire_remaining, event_rx.recv()).await {
						Ok(Some(McpRoundEvent::Finished {
							result,
							refusal_note,
							visibility_stale,
						})) => {
							round_stale = visibility_stale;
							break (result, refusal_note);
						}
						Ok(Some(McpRoundEvent::Input(input))) => {
							wire_remaining = wire_remaining.saturating_sub(wire_started.elapsed());
							let answer = self
								.mcp_live_input(
									outside,
									run,
									token,
									&mut call,
									&checkpoint,
									input.id,
									input.request,
								)
								.await;
							if answer
								.as_ref()
								.is_err_and(|error| mcp_failure(error).is_none())
							{
								let error = answer.expect_err("failed input");
								let _ = input
									.reply
									.send(Err(McpFailure::InputClosed.error().into()));
								round_group.abort_and_join().await;
								self.environment
									.close_plugin_sessions(outside, run.id)
									.await;
								return Err(error);
							}
							// A live callback checkpoints its own human wait while
							// this wire round still owns the logical continuation.
							if let Some(saved) = &run.state.tool()?.mcp {
								checkpoint.waited_millis =
									checkpoint.waited_millis.max(saved.waited_millis);
							}
							let _ = input.reply.send(answer);
						}
						Ok(None) => {
							break (
								Err(Error::Conflict("MCP round task ended unexpectedly".into())),
								None,
							);
						}
						Err(_) => {
							break (
								Err(Error::upstream(
									aidash_application::upstream::Service::Mcp,
									"call tool",
									"MCP request timed out",
								)),
								None,
							);
						}
					}
				};
				round_group.abort_and_join().await;
				if round_stale {
					return Err(Error::VisibilityChanged);
				}
				let delivered = DeliveredTool {
					name: &call.call.name,
					arguments: &call.call.arguments,
					index: run.state.tool()?.cursor,
					replay_safe: call.tool.replay_safe(),
				};
				let result = match Self::tool_step_result(
					run,
					&round_key,
					delivered,
					Phase::Dispatch,
					result,
				) {
					Ok(Ok(result)) => {
						// A receipt that names a refusal is not a call that went through.
						if matches!(&result, ToolRound::Complete(value) if ReceiptRefusal::result(value).is_none())
						{
							self.checkpoint_connection_success(run, token, &call.call.name)
								.await?;
						}
						StoredRound::Transport(result)
					}
					// A round sent before has no unexecuted call to wait with.
					Err(Error::Connection(cause)) if !invocation.unexecuted => {
						StoredRound::Typed(boundary::sealed(
							boundary::connection_refused(&cause, None).after_earlier_attempt(),
							false,
							std::time::Duration::ZERO,
						)?)
					}
					Err(Error::Connection(cause)) => {
						self.checkpoint_connection_refusal(
							run,
							token,
							super::connections::RefusedCall {
								call: call.call,
								tool: call.tool.as_ref(),
								guard: Some(call.guard),
								key: &round_key,
							},
							cause.clone(),
						)
						.await?;
						return Err(Error::Connection(cause));
					}
					Ok(Err(refused)) => StoredRound::Typed(boundary::sealed(
						// A continuation round follows rounds the server already received.
						if invocation.unexecuted && checkpoint.continuation_sends == 0 {
							refused
						} else {
							refused.after_earlier_attempt()
						},
						false,
						std::time::Duration::ZERO,
					)?),
					Err(Error::ToolNotDelivered {
						message,
						retry_after,
					}) => {
						let count = store
							.invocation_not_delivered(run, token, &round_key)
							.await?;
						return Err(Error::ToolRetry {
							message,
							count,
							retry_after,
						});
					}
					Err(Error::Port(source))
						if source.is::<aidash_application::recovery::DependencyWait>()
							|| source
								.downcast_ref::<aidash_application::ports::capabilities::execution_pod::PodOutage>(
								)
								.is_some_and(|outage| !outage.may_have_run) =>
					{
						// The dependency refused before the MCP endpoint received the
						// call, so the same call is retried and never reconciled as
						// UNCERTAIN.
						store
							.invocation_not_delivered(run, token, &round_key)
							.await?;
						return Err(Error::Port(source));
					}
					Err(error) if error.is_placement_contention() => {
						store
							.invocation_unplaced(outside, run, token, &round_key)
							.await?;
						return Err(error);
					}
					Err(error @ Error::TaskPodCapacityPending(_)) => {
						store
							.invocation_not_delivered(run, token, &round_key)
							.await?;
						return Err(error);
					}
					Err(error) if error.answer_may_be_lost() => {
						store.invocation_answer_lost(run, token, &round_key).await?;
						return Err(error);
					}
					// Leave the sent request unfinished. Recovery reconciles it.
					Err(error) => return Err(error),
				};
				let saved = store
					.invocation_finish(run, token, &round_key, &serde_json::to_value(&result)?)
					.await?;
				StoredRound::read(saved)?
			};
			match round {
				// The immutable journal result and the caller's atomic tool event /
				// cursor save consume this logical result once across worker loss.
				StoredRound::Transport(ToolRound::Complete(value)) => {
					return Ok(Some(Outcome::Receipt(value)));
				}
				StoredRound::Typed(envelope) => {
					return Outcome::stored(Some(envelope)).map(Some);
				}
				StoredRound::Transport(ToolRound::InputRequired(input)) => {
					checkpoint.sent = None;
					if let Err(error) = checkpoint.accept(input) {
						return self
							.mcp_error(
								outside,
								run,
								token,
								&checkpoint,
								call.tool.replay_safe(),
								error.into(),
							)
							.await
							.map(Some);
					}
					run.state.tool_mut()?.mcp = Some(checkpoint.clone());
					store.checkpoint_mcp(run, token).await?;
				}
			}
		}
	}

	async fn mcp_error(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		_token: Uuid,
		checkpoint: &CallCheckpoint,
		replay_safe: bool,
		error: Error,
	) -> Result<Outcome> {
		let Some(failure) = mcp_failure(&error) else {
			return Err(error);
		};
		self.environment
			.store()
			.emit(
				outside,
				Some(run.thread_id),
				"mcp.input_failed",
				json!({"run_id":run.id,"call":checkpoint.key,"code":failure.wire()}),
			)
			.await?;
		// The server answered an earlier send, so part of the call may have happened.
		Ok(Outcome::Refused(if replay_safe {
			AgentResult::failed(&failure, true)
		} else {
			AgentResult::uncertain(&failure)
		}))
	}

	#[allow(clippy::too_many_arguments)]
	async fn mcp_live_input(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		token: Uuid,
		call: &mut Call<'_>,
		logical: &CallCheckpoint,
		id: String,
		request: InputRequest,
	) -> Result<Value> {
		// The outer loop may have answered modern inputs since the last saved
		// checkpoint. Its logical state owns this callback's remaining budget.
		let mut checkpoint = logical.clone();
		checkpoint.accept(RequiredInput {
			request_state: None,
			requests: [(id.clone(), request.clone())].into(),
		})?;
		checkpoint.wire_pending = true;
		let mut saved_wait = false;
		loop {
			let outcome = self
				.mcp_input(outside, run, token, call, &mut checkpoint, &id, &request)
				.await;
			let outcome = match outcome {
				Ok(outcome) => outcome,
				Err(error) => {
					if let Some(active) = checkpoint.active.take() {
						checkpoint.waited_millis = checkpoint.waited_millis.saturating_add(
							(chrono::Utc::now().min(active.deadline) - active.started_at)
								.num_milliseconds()
								.max(0) as u64,
						);
					}
					checkpoint.input = logical.input.clone();
					checkpoint.responses = logical.responses.clone();
					checkpoint.wire_pending = true;
					run.state.tool_mut()?.mcp = Some(checkpoint.clone());
					self.environment.store().checkpoint_mcp(run, token).await?;
					self.mcp_error(
						outside,
						run,
						token,
						&checkpoint,
						call.tool.replay_safe(),
						McpFailure::InputDenied.error().into(),
					)
					.await?;
					return Err(error);
				}
			};
			match outcome {
				Input::Ready(answer) => {
					checkpoint.answer(&id, answer.clone(), chrono::Utc::now())?;
					// Keep cumulative waiting; this is not a modern continuation.
					checkpoint.input = logical.input.clone();
					checkpoint.wire_pending = true;
					checkpoint.responses = logical.responses.clone();
					run.state.tool_mut()?.mcp = Some(checkpoint);
					self.environment.store().checkpoint_mcp(run, token).await?;
					return Ok(answer);
				}
				Input::Wait(wait) => {
					run.state.tool_mut()?.mcp = Some(checkpoint.clone());
					let executing = run.state.tool()?.clone();
					let mut waiting = run.clone();
					waiting.state = RunState::Waiting(Box::new(match wait {
						WaitingState::Approval { approval, .. } => WaitingState::Approval {
							approval,
							resume: Box::new(executing.clone()),
						},
						WaitingState::Human {
							request_id,
							answer_by,
							..
						} => WaitingState::Human {
							request_id,
							answer_by,
							resume: ResumeState::ToolCall(Box::new(executing.clone())),
						},
						_ => return Err(Error::Invalid("invalid MCP wait".into())),
					}));
					// Save WAITING while retaining this lease and the live MCP call.
					if !saved_wait {
						self.environment
							.store()
							.checkpoint_mcp(&mut waiting, token)
							.await?;
						run.revision = waiting.revision;
						saved_wait = true;
					}
					call.guard.release().await?;
					call.visibility.suspend().await?;
					tokio::time::sleep(std::time::Duration::from_millis(500)).await;
					call.visibility.resume(outside).await?;
					call.guard.resume(outside).await?;
					call.guard.inference(outside).await?;
				}
			}
		}
	}

	#[allow(clippy::too_many_arguments)]
	async fn mcp_input(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		token: Uuid,
		call: &mut Call<'_>,
		checkpoint: &mut CallCheckpoint,
		id: &str,
		request: &InputRequest,
	) -> Result<Input> {
		let limits = self.environment.mcp_limits();
		let input_key = format!(
			"{}:mcp:input:{}:{}",
			call.key,
			checkpoint.continuation_sends,
			aidash_domain::registry::rules::digest(&json!(id))
		);
		let now = chrono::Utc::now();
		match request.method.as_str() {
			"sampling/createMessage" => {
				let working_model = call.agent.required_model()?;
				let model_entry = self
					.environment
					.catalog()
					.get_for_run(run, &working_model.id, &working_model.version)
					.await?;
				let model = super::run_model_config(run, model_entry.config)?;
				let sample = SamplingRequest::parse(
					&request.params,
					model.provider_max_output_tokens.unwrap_or(u32::MAX),
				)?;
				if let Some(saved) = self
					.environment
					.store()
					.completed_invocation(
						outside,
						run,
						token,
						&input_key,
						"mcp.sampling",
						&serde_json::to_value(&sample)?,
					)
					.await?
				{
					return sampled(saved).map(Input::Ready);
				}
				let new_wait = checkpoint.active.is_none();
				let deadline = checkpoint.begin_wait(id, now, limits.human_wait_seconds, limits)?;
				if new_wait {
					run.state.tool_mut()?.mcp = Some(checkpoint.clone());
					self.environment.store().checkpoint_mcp(run, token).await?;
				}
				let ToolIdentity::AgentPlugin(tool) = call.tool.contract().identity else {
					return Err(McpFailure::SamplingTargetInvalid.error().into());
				};
				let target = SamplingTarget {
					agent: run.agent_id.clone(),
					plugin: tool.plugin,
					server: tool.server,
					digest: tool.digest,
					origin: call
						.tool
						.external_target()
						.and_then(|url| url::Url::parse(&url).ok())
						.map(|url| url.origin().ascii_serialization())
						.unwrap_or_else(|| "stdio".into()),
				};
				match call
					.guard
					.sampling_approval(
						outside,
						run,
						SamplingApprovalRequest {
							key: input_key.clone(),
							target,
							request: sample.clone(),
							expires_at: deadline,
							area: None,
						},
					)
					.await?
				{
					ToolCallApproval::Approved { .. } => {
						if let Some(active) = &checkpoint.active {
							checkpoint.waited_millis = checkpoint.waited_millis.saturating_add(
								(now.min(active.deadline) - active.started_at)
									.num_milliseconds()
									.max(0) as u64,
							);
						}
						checkpoint.active = None;
						// Sampling admission persists the Run before provider I/O;
						// the human wait has already ended at this point.
						run.state.tool_mut()?.mcp = Some(checkpoint.clone());
						self.mcp_sample(outside, run, token, call, &input_key, sample, model)
							.await
							.map(Input::Ready)
					}
					ToolCallApproval::Refused(Refusal::Expired) => {
						Err(McpFailure::SamplingExpired.error().into())
					}
					ToolCallApproval::Refused(_) => Err(McpFailure::SamplingRefused.error().into()),
					ToolCallApproval::Pending { approval_id, .. } if deadline > now => {
						Ok(Input::Wait(WaitingState::Approval {
							approval: ApprovalRef::Capability { approval_id },
							resume: Box::new(run.state.tool()?.clone()),
						}))
					}
					_ => Err(McpFailure::SamplingExpired.error().into()),
				}
			}
			"elicitation/create" => {
				let form = ElicitationRequest::parse(&request.params)?;
				if call.guard.approval_mode(outside, run).await? == Some(ApprovalMode::DontAsk) {
					return Ok(Input::Ready(json!({"action":"decline"})));
				}
				let seconds = call
					.guard
					.answer_deadline(outside, run)
					.await?
					.map_or(limits.human_wait_seconds, |seconds| seconds.max(0) as u64);
				let new_wait = checkpoint.active.is_none();
				let deadline = checkpoint.begin_wait(id, now, seconds, limits)?;
				if new_wait {
					run.state.tool_mut()?.mcp = Some(checkpoint.clone());
					self.environment.store().checkpoint_mcp(run, token).await?;
				}
				let prompt =
					json!({"message": form.message, "schema": form.schema, "answer_by":deadline})
						.to_string();
				let home = self.environment.home(run);
				let question = home
					.human_request(outside, run, "MCP_ELICITATION", &prompt, &input_key)
					.await?;
				let answer = if let Some(answer) = question.response {
					Some(answer)
				} else if deadline <= now {
					match home
						.close_human_request(outside, question.id, json!({"action":"decline"}))
						.await
					{
						Ok(question) => question.response,
						Err(Error::Conflict(_)) => {
							home.human_request_by_id(outside, question.id)
								.await?
								.response
						}
						Err(error) => return Err(error),
					}
				} else {
					None
				};
				match answer {
					Some(answer) => {
						let answer = form.response(&answer)?;
						if answer["action"] == "accept" {
							aidash_application::tools::validate_form_answer(
								&form.schema,
								&answer["content"],
							)?;
						}
						Ok(Input::Ready(answer))
					}
					None => Ok(Input::Wait(WaitingState::Human {
						request_id: question.id,
						answer_by: Some(deadline),
						resume: ResumeState::ToolCall(Box::new(run.state.tool()?.clone())),
					})),
				}
			}
			_ => Err(McpFailure::InputUnsupported.error().into()),
		}
	}

	#[allow(clippy::too_many_arguments)]
	async fn mcp_sample(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		token: Uuid,
		call: &mut Call<'_>,
		key: &str,
		sample: SamplingRequest,
		mut model: ModelConfig,
	) -> Result<Value> {
		let store = self.environment.store();
		let input = serde_json::to_value(&sample)?;
		let journal = store
			.invocation_start(run, token, key, "mcp.sampling", &input, false)
			.await?;
		if journal.status == InvocationState::Uncertain {
			return Err(McpFailure::SamplingOutcomeUnknown.error().into());
		}
		if journal.status == InvocationState::Completed {
			let value = journal
				.result
				.ok_or_else(|| Error::Conflict("sampling result is missing".into()))?;
			return sampled(value);
		}
		call.guard.inference(outside).await?;
		model.reasoning_effort = Some(aidash_domain::model::ReasoningEffort::None);
		let mut request = ModelRequest {
			instructions: sample.system_prompt,
			input_format: aidash_domain::provider::InputFormat::for_model(&model),
			context: ModelContext::Sampling(SamplingContext {
				sampling_messages: sample.messages,
			}),
			max_output_tokens: Some(sample.max_tokens),
			..Default::default()
		};
		let model_call = aidash_domain::model_call::Dispatch::new(
			aidash_domain::model_call::Purpose::McpSampling,
			&request,
		)?
		.with_retry_key(key);
		let provider = self.environment.provider(model.clone())?;
		let mut plan_retry = aidash_application::model_calls::PlanRetry::default();
		let (attempt, result) = loop {
			let attempt = InferenceAttemptId::new();
			let scope = self.environment.cache_scope(outside, run).await.ok();
			let reservation = call
				.guard
				.admit_inference(outside, attempt.0, &request)
				.await?;
			if let Err(error) = enter_provider_gate(
				outside,
				Some(call.guard),
				call.visibility,
				provider.as_ref(),
				&mut plan_retry,
			)
			.await
			{
				if let Some(reservation) = reservation {
					reservation.abort(outside).await?;
				}
				if !error.provider_dispatch_blocked() {
					return Err(error);
				}
				// The plugin waits on this live call and cannot repeat it later, so
				// an open Outage answers it as a provider failure.
				store
					.invocation_finish(run, token, key, &json!({"mcp_error":"provider"}))
					.await?;
				return Err(Error::Invalid("MCP_SAMPLING_FAILED".into()));
			}
			let working_model = call.agent.required_model()?;
			let dispatched = store
				.record_usage_dispatch(
					run,
					token,
					&UsageDispatch {
						attempt: attempt.0,
						lease: token,
						response_epoch: run.state.tool()?.response_epoch,
						model_id: working_model.id.clone(),
						model_version: working_model.version.clone(),
						projection_version: request.context.projection_version().number(),
						harness_contract: call.agent.harness_contract.number(),
						upstream_model: model.model_id.clone(),
						purpose: UsagePurpose::Main,
						model_call: Some(model_call.clone()),
						requested_route: model
							.provider_route
							.as_ref()
							.map(|route| route.tag.clone()),
						cache_identity: None,
					},
				)
				.await;
			if let Err(error) = dispatched {
				if let Some(reservation) = reservation {
					reservation.abort(outside).await?;
				}
				call.visibility.resume(outside).await?;
				return Err(error);
			}
			if let Err(error) = store.start_inference(run, token, attempt).await {
				store
					.complete_model_call(
						run,
						attempt.0,
						&UsageOutcome::not_dispatched(),
						aidash_domain::model_call::Outcome::Refused,
					)
					.await?;
				if let Some(reservation) = reservation {
					reservation.abort(outside).await?;
				}
				call.visibility.resume(outside).await?;
				return Err(error);
			}
			let mut progress =
				progress::ProgressBuffer::withholding_text(tokio::time::Instant::now(), true);
			progress.cache = cache::prepare(
				store,
				run,
				attempt.0,
				scope,
				UsagePurpose::Auxiliary,
				Some(aidash_domain::model_call::Purpose::McpSampling),
				CacheDecision {
					resolution: model.resolve_prompt_cache(call.agent.prompt_cache),
					breakpoints: request.cache_breakpoints,
					cache_ttl: model
						.resolve_standalone_prompt_cache_ttl(call.agent.prompt_cache)
						.filter(|_| request.cache_breakpoints),
				},
			)
			.await;
			let progress = Arc::new(progress);
			// Lives only from the race to its match, so its size costs nothing.
			#[allow(clippy::large_enum_variant)]
			enum SamplingRace {
				Interrupted,
				Revoked,
				Completed {
					result: Result<aidash_domain::provider::ModelResponse>,
					retry: aidash_application::model_calls::PlanRetry,
				},
			}
			let interruption_watch = self
				.environment
				.watch_inference_interruption(run.id, i64::MAX);
			let task_scope = self.environment.capture_task_scope();
			let step_times = timings::share();
			let infer_provider = Arc::clone(&provider);
			let infer_progress = Arc::clone(&progress);
			let infer_request = request.clone();
			let mut infer_retry = std::mem::take(&mut plan_retry);
			let (recheck, refusal) =
				InferenceRecheck::start(outside, Some(call.guard), None).await?;
			let mut group: aidash_application::TaskGroup<SamplingRace> =
				aidash_application::TaskGroup::new();
			if let Err(error) =
				group.try_spawn_with_context(outside, independent_child_context(), async move {
					let _ = interruption_watch.await;
					SamplingRace::Interrupted
				}) {
				recheck.finish().await?;
				return Err(Error::Conflict(error.to_string()));
			}
			if let Some(refusal) = refusal
				&& let Err(error) =
					group.try_spawn_with_context(outside, independent_child_context(), async move {
						let _ = refusal.await;
						SamplingRace::Revoked
					}) {
				group.abort_and_join().await;
				recheck.finish().await?;
				return Err(Error::Conflict(error.to_string()));
			}
			if let Err(error) = group.try_spawn_root_with_context(
				outside,
				independent_child_context(),
				move |child| {
					Box::pin(async move {
						let (result, retry) =
							aidash_application::ports::execution::worker::run_in_task_scope(
								task_scope,
								step_times.during(async move {
									// Sampling has no turn in which the model could correct
									// broken arguments (#1193).
									let result = timings::model(infer_provider.infer_attempt(
										child,
										infer_request,
										infer_progress.as_ref(),
										&mut infer_retry,
									))
									.await
									.and_then(
										aidash_application::model_calls::require_parsed_arguments,
									);
									(result, infer_retry)
								}),
							)
							.await;
						SamplingRace::Completed { result, retry }
					})
				},
			) {
				group.abort_and_join().await;
				recheck.finish().await?;
				return Err(Error::Conflict(error.to_string()));
			}
			let winner = group.join_first_unless_draining().await;
			let Some(winner) = winner else {
				recheck.finish().await?;
				return Err(Error::TransactionPending);
			};
			winner.apply_refusal_note();
			// A check that already started still decides, whoever won the race.
			let mut checked = recheck.finish().await;
			let result = match winner.value {
				SamplingRace::Interrupted => Err(McpFailure::SamplingCancelled.error().into()),
				SamplingRace::Revoked => Err(refused(std::mem::replace(&mut checked, Ok(())))),
				SamplingRace::Completed { result, retry } => {
					plan_retry = retry;
					result
				}
			};
			let outcome = match &result {
				Ok(response) => UsageOutcome::Completed(response.reported.clone()),
				Err(error) => match error.terminal_usage() {
					Some(response) => UsageOutcome::Completed(response.reported.clone()),
					None if error.provider_dispatch_blocked() => UsageOutcome::not_dispatched(),
					None if error.provider_refused()
						|| matches!(error, Error::ContextOverflow | Error::Plan(_)) =>
					{
						UsageOutcome::Rejected {
							class: "provider_rejected".into(),
						}
					}
					None => UsageOutcome::Unknown,
				},
			};
			cache::settle(
				outside,
				store,
				run,
				attempt.0,
				progress.cache.as_ref(),
				&outcome,
				store.complete_model_call(
					run,
					attempt.0,
					&outcome,
					if matches!(
						&result,
						Err(Error::TerminalResponse(
							aidash_domain::context::recovery::Failure::OutputTruncated,
							_
						))
					) {
						aidash_domain::model_call::Outcome::Accepted
					} else {
						aidash_application::model_calls::outcome(&result)
					},
				),
			)
			.await?;
			if let Some(reservation) = reservation {
				match &result {
					Ok(response) => reservation.settle(outside, response).await?,
					Err(error) => match error.terminal_usage() {
						Some(response) => reservation.settle(outside, response).await?,
						None if matches!(outcome, UsageOutcome::Rejected { .. }) => {
							reservation.abort(outside).await?
						}
						None => {}
					},
				}
			}
			let resumed = async {
				call.visibility
					.resume(outside)
					.await
					.map_err(|error| (InterruptionReason::StreamError, error))?;
				checked.map_err(|error| (InterruptionReason::Revoked, error))?;
				call.guard
					.resume(outside)
					.await
					.map_err(|error| (InterruptionReason::Revoked, error))?;
				call.guard
					.inference(outside)
					.await
					.map_err(|error| (InterruptionReason::Revoked, error))
			}
			.await;
			if let Err((reason, error)) = resumed {
				self.close_inference(run, token, attempt, ProgressOutcome::Interrupted(reason))
					.await?;
				store
					.invocation_finish(run, token, key, &failed_sampling()?)
					.await?;
				return Err(error);
			}
			let Some(again) = plan_retry.take() else {
				break (attempt, result);
			};
			self.close_inference(
				run,
				token,
				attempt,
				ProgressOutcome::Interrupted(InterruptionReason::StreamError),
			)
			.await?;
			request = again;
		};
		let (response, stop_reason) = match result {
			Ok(response) => (response, "endTurn"),
			Err(Error::TerminalResponse(
				aidash_domain::context::recovery::Failure::OutputTruncated,
				response,
			)) => (*response, "maxTokens"),
			Err(_) => {
				store
					.finish_inference(
						run,
						token,
						attempt,
						ProgressOutcome::Interrupted(InterruptionReason::StreamError),
					)
					.await?;
				store
					.invocation_finish(run, token, key, &failed_sampling()?)
					.await?;
				return Err(McpFailure::SamplingFailed.error().into());
			}
		};
		let value = json!({"role":"assistant","content":{"type":"text","text":response.text},"model":model.model_id,"stopReason":stop_reason});
		let answer = boundary::sealed(
			AgentResult::Done { data: value },
			false,
			std::time::Duration::ZERO,
		)?;
		let saved = store
			.finish_sampling(run, token, key, &answer, attempt)
			.await?;
		sampled(saved)
	}
}

/// The row of a model call for sampling that gave no answer. The provider may have run.
fn failed_sampling() -> Result<Value> {
	boundary::sealed(
		AgentResult::failed(&McpFailure::SamplingFailed, true),
		false,
		std::time::Duration::ZERO,
	)
}

/// The answer a finished sampling row holds for the MCP server.
fn sampled(row: Value) -> Result<Value> {
	let recorded =
		Recorded::read(&row).ok_or_else(|| Error::Conflict("sampling result is missing".into()))?;
	recorded
		.data()
		.cloned()
		.ok_or_else(|| McpFailure::SamplingFailed.error().into())
}
