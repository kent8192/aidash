//! Duty Router and Watcher scripts (#1011, ADR 0142). A Run that executes a
//! Duty's script makes its own tool calls instead of asking a model: its Ready
//! step enters ToolCall with the calls [`scripts::plan`] makes, each runs
//! through the bound `shell` or `code_interpreter` tool under the Run's own
//! authority and waits for its Pod operation like any call, and the script's
//! stdout completes the Task. A script Run never records a Model Turn,
//! publishes text, recalls memory or reaches Thinking.
use super::*;
use aidash_domain::capabilities::operations::projection::CommandPage;
use aidash_domain::duties::scripts::{self, Invocation, Language, TaskScript};
use aidash_domain::invocation::InvocationState;
use std::sync::Arc;

enum ScriptOutput {
	Duty { stdout: String, receipt: Value },
	Tool(String),
}

/// A Run of a Task whose Duty script is gone fails: it never falls through to
/// a model turn on the Task's stub description (#1011).
pub(super) fn gone() -> Error {
	Error::Invalid(TaskScript::GONE.into())
}

/// Whether a pending response is a script Run's own: every call carries the
/// script prefix. Only then does a step ask the store for the script.
pub(super) fn script_response(response: &aidash_domain::provider::ModelResponse) -> bool {
	!response.tool_calls.is_empty()
		&& response
			.tool_calls
			.iter()
			.all(|call| call.id.starts_with(scripts::CALL_PREFIX))
}

/// Why a script cannot run on this Run's Agent.
fn unavailable(language: Language) -> String {
	format!(
		"this Duty's Agent cannot run {} scripts: approve {} for the Duty's Node in the Catalog and bind it to the Agent",
		language.as_str(),
		language.operation()
	)
}

fn runs_operation(run: &Run, tool: &dyn ExecutionTool, operation: &str) -> bool {
	let contract = tool.contract();
	!contract.behavior.tenant_tool_call()
		&& core_operation(&run.context, &contract.identity) == Some(operation)
}

/// The bound tool that runs `operation`, found by its operation identity
/// rather than its alias, as an Operation wait finds its poll tool.
fn bound(run: &Run, tools: &Tools, operation: &str) -> Option<(String, Arc<dyn ExecutionTool>)> {
	tools
		.iter()
		.find(|(_, tool)| runs_operation(run, tool.as_ref(), operation))
		.map(|(name, tool)| (name.clone(), tool.clone()))
}

/// What went wrong with a settled call, if anything: a refused, failed,
/// cancelled, timed-out or uncertain operation, or (for a write) a nonzero exit.
fn problem(header: &OperationHeader, fields: &CommandPage, last: bool) -> Option<String> {
	let error = fields.error.as_ref().map(|error| error.command_message());
	let status = header.status.as_deref().unwrap_or("completed");
	if status != "completed" || error.is_some() {
		let tail: String = {
			let text = fields.output.as_str();
			let start = text
				.char_indices()
				.rev()
				.nth(499)
				.map_or(0, |(index, _)| index);
			text[start..].trim().to_owned()
		};
		let mut message = format!("the script's {status} call ended");
		if let Some(error) = error {
			message.push_str(&format!(" with {error}"));
		}
		if !tail.is_empty() {
			message.push_str(&format!(": {tail}"));
		}
		return Some(message);
	}
	// The last call's exit code is the script's, which its output explains.
	match fields.exit_code {
		Some(code) if code != 0 && !last => Some(format!(
			"the script could not be written into the Scratch Space (exit code {code}): {}",
			fields.output.as_str().trim()
		)),
		_ => None,
	}
}

impl Executor<'_> {
	/// Ready → the script's calls, without a model. A Run whose Agent has no
	/// bound tool for the script's language fails with the reason.
	pub(super) async fn start_duty_script(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		token: Uuid,
		invocation: &Invocation,
	) -> Result<()> {
		let tools = self
			.environment
			.binding_resolver()
			.tools(outside, run)
			.await?;
		let Some((name, _)) = bound(run, &tools, invocation.language.operation()) else {
			return Err(Error::Invalid(unavailable(invocation.language)));
		};
		let directory = scripts::directory(run.task_id);
		let field = invocation.language.code_field();
		let mut invocation = invocation.clone();
		let key_scope = if let Some(feedback) = completion_review::feedback(run) {
			// Router stdin is a JSON object. A Watcher normally has empty stdin.
			let mut input = if invocation.stdin.trim().is_empty() {
				json!({})
			} else {
				serde_json::from_str(&invocation.stdin)?
			};
			input
				.as_object_mut()
				.ok_or_else(|| Error::Invalid("invalid Duty script input".into()))?
				.insert("completion_feedback".into(), json!(feedback));
			invocation.stdin = serde_json::to_string(&input)?;
			aidash_domain::settlement::AttemptId::for_run(run.id, run.context.completion_attempt)
				.as_uuid()
		} else {
			run.id
		};
		let tool_calls = scripts::plan(&invocation, &directory)
			.into_iter()
			.enumerate()
			.map(|(index, code)| {
				let mut arguments = json!({
					"idempotency_key": scripts::call_key(key_scope, index),
					"expected_revision": 0,
				});
				arguments[field] = json!(code);
				aidash_domain::provider::ToolCall {
					id: format!("{}{index}", scripts::CALL_PREFIX),
					name: name.clone(),
					arguments,
				}
			})
			.collect();
		run.state = RunState::ToolCall(Box::new(ToolCallState {
			response: aidash_domain::provider::ModelResponse {
				tool_calls,
				usage_complete: true,
				..Default::default()
			},
			response_epoch: response_epoch(run.revision, run.step),
			..Default::default()
		}));
		self.environment
			.store()
			.save_run(run, token, aidash_domain::run_state::RunEventKind::Started)
			.await
	}

	/// One step of a script Run in ToolCall: the call at the cursor, and after
	/// the last one the Task's end.
	pub(super) async fn duty_script_step(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		token: Uuid,
		home: &dyn ExecutionHome,
		guard: Option<&dyn ExecutionAuthority>,
		invocation: &Invocation,
	) -> Result<()> {
		let store = self.environment.store();
		// A script Run reads no inputs: its stdin is the Duty script's own. The
		// team notice that wakes the Entry Point's Run must not make its calls
		// look stale (#1384).
		if let Some(latest) = store
			.run_inputs(outside, run.id)
			.await?
			.last()
			.map(|input| input.seq)
			&& let RunState::ToolCall(state) = &mut run.state
			&& state.included_input_seq < latest
		{
			state.included_input_seq = latest;
			run.observed_input_seq = run.observed_input_seq.max(latest);
		}
		let state = run.state.tool()?.clone();
		let cursor = state.cursor;
		let Some(call) = state.response.tool_calls.get(cursor).cloned() else {
			return Err(Error::Invalid(
				"a Duty script Run has no call left to make".into(),
			));
		};
		let last = cursor + 1 == state.response.tool_calls.len();
		let tools = self
			.environment
			.binding_resolver()
			.tools(outside, run)
			.await?;
		let Some(tool) = tools
			.get(&call.name)
			.filter(|tool| runs_operation(run, tool.as_ref(), invocation.language.operation()))
			.cloned()
		else {
			return Err(Error::Invalid(unavailable(invocation.language)));
		};
		let contract = tool.contract();
		// The script runs under the Run's current authority, as a model's call would.
		if let Some(guard) = guard {
			guard.tool(outside, &call, &contract).await?;
		}
		let key = format!("{}:{}:{}", run.id, state.response_epoch, cursor);
		let key = match state.approval {
			Some(approval) => format!("{key}:approval:{approval}"),
			None => key,
		};
		let journaled = store
			.invocation_start(
				run,
				token,
				&key,
				&call.name,
				&call.arguments,
				contract.replay_safe(),
			)
			.await?;
		if journaled.status == InvocationState::Uncertain {
			return Err(Error::Invalid(
				"the script may have run before the worker stopped, so it is not run again".into(),
			));
		}
		let waited = run.state.tool_mut()?.wait_result.take();
		let resumed = waited.is_some();
		let output = match waited {
			Some(output) => output,
			// The receipt of a stored success; a stored error is read as it is.
			None if journaled.status == InvocationState::Completed => {
				let stored = Outcome::stored(journaled.result.clone())?;
				match (stored.data(), &stored) {
					(Some(data), _) => data.clone(),
					(None, Outcome::Stored(envelope)) => envelope.clone(),
					(None, Outcome::Receipt(_) | Outcome::Refused(_)) => {
						return Err(Error::Conflict("completed invocation has no result".into()));
					}
				}
			}
			None => timings::tool(tool.invoke(outside, run, call.arguments.clone(), &key)).await?,
		};
		let framework = if resumed {
			ToolContinuation::Continue
		} else {
			decode_continuation(
				&contract,
				&output,
				&call.arguments,
				wait_receipt(run, &contract),
			)?
		};
		match framework {
			ToolContinuation::AwaitOperation {
				operation_id,
				poll_after,
			} => {
				return self
					.wait_for_operation(run, token, operation_id, poll_after)
					.await;
			}
			// An approval raised inside the call waits for its person; the call
			// then runs again under the approval's own key.
			ToolContinuation::AwaitApproval { approval_id } => {
				let mut resume = run.state.tool()?.clone();
				resume.approval = Some(approval_id);
				run.state = RunState::Waiting(Box::new(WaitingState::Approval {
					approval: ApprovalRef::Capability { approval_id },
					resume: Box::new(resume),
				}));
				return store
					.save_run(
						run,
						token,
						aidash_domain::run_state::RunEventKind::WaitingForApproval,
					)
					.await;
			}
			ToolContinuation::AwaitHuman { .. }
			| ToolContinuation::AwaitTaskWait { .. }
			| ToolContinuation::AwaitSingleHandoff { .. }
			| ToolContinuation::AwaitTeam(_)
			| ToolContinuation::AwaitConductorRequest { .. } => {
				return Err(Error::Invalid(
					"a Duty script call cannot wait for a person or for Tasks".into(),
				));
			}
			ToolContinuation::Continue => {}
		}
		// Woken at its ceiling while the command still runs: wait again.
		let header = OperationHeader::deserialize(&output)?;
		if resumed && header.active() {
			let id = header
				.id()
				.ok_or_else(|| Error::Invalid("operation result is missing a valid ID".into()))?;
			return self
				.wait_for_operation(run, token, id, BoundedWaitSeconds::clamped(300))
				.await;
		}
		if journaled.status != InvocationState::Completed {
			let envelope = Outcome::Receipt(output.clone()).envelope(
				tool.as_ref(),
				contract.replay_safe(),
				false,
				std::time::Duration::ZERO,
				run,
				&tools,
				!resumed && !journaled.unexecuted,
			)?;
			store.invocation_finish(run, token, &key, &envelope).await?;
		}
		let page = CommandPage::decode(&output)?;
		if let Some(problem) = problem(&header, &page, last) {
			return Err(Error::Invalid(problem));
		}
		if !last {
			run.state.tool_mut()?.advance(cursor + 1);
			return store
				.save_run(
					run,
					token,
					aidash_domain::run_state::RunEventKind::ToolRecorded,
				)
				.await;
		}
		let text = self
			.full_output(
				outside,
				run,
				guard,
				&tools,
				(&call, &contract, invocation.language),
				(header, page),
			)
			.await?;
		let stdout = scripts::script_output(&text).map_err(Error::Invalid)?;
		self.complete_script(
			outside,
			run,
			token,
			home,
			guard,
			ScriptOutput::Duty {
				stdout,
				receipt: output,
			},
		)
		.await
	}

	/// The one step of a Run made for a Script tool call (#1657 d9): it waits for
	/// the command without holding authority and completes with its JSON output.
	#[allow(clippy::too_many_arguments)]
	pub(super) async fn script_tool_step(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		token: Uuid,
		home: &dyn ExecutionHome,
		guard: Option<&dyn ExecutionAuthority>,
		visibility: &mut dyn ExecutionVisibility,
		invocation: Uuid,
	) -> Result<()> {
		visibility.suspend().await?;
		let output =
			timings::tool(self.environment.run_script_tool(outside, run, invocation)).await;
		if let Some(guard) = guard {
			guard.release().await?;
		}
		let resumed = visibility.resume(outside).await;
		if let Some(guard) = guard {
			guard.resume(outside).await?;
		}
		resumed?;
		let text = serde_json::to_string(&output?)?;
		self.complete_script(outside, run, token, home, guard, ScriptOutput::Tool(text))
			.await
	}

	/// Ends a Run without a model, using the script output as its Task completion.
	async fn complete_script(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		token: Uuid,
		home: &dyn ExecutionHome,
		guard: Option<&dyn ExecutionAuthority>,
		output: ScriptOutput,
	) -> Result<()> {
		let (text, receipt) = match output {
			ScriptOutput::Duty { stdout, receipt } => (stdout, Some(receipt)),
			ScriptOutput::Tool(text) => (text, None),
		};
		let key = run.completion_key();
		let mut completion =
			aidash_domain::deliverable::Completion::new(run.task_id, &key, text, None);
		self.environment
			.collect_deliverable(outside, run, &mut completion, &[])
			.await?;
		if let Some(guard) = guard {
			guard
				.action(outside, "task.complete", "task", run.task_id)
				.await?;
		}
		if !self
			.prepare_before_complete(outside, home, run, token, &completion)
			.await?
		{
			return Ok(());
		}
		match home.complete(outside, &key, &completion, &[]).await {
			// The Card Writer ends this Run; the worker no longer holds it.
			Err(Error::Settling) => return Ok(()),
			Err(Error::UnresolvedChildren) => {
				// Only a Duty runs as a ToolCall with a settled operation to resume.
				let Some(receipt) = receipt else {
					return Err(Error::UnresolvedChildren);
				};
				if let Some(guard) = guard {
					guard
						.action(outside, "human.request", "run", run.id)
						.await?;
				}
				// Only a durable wait advances the request key. Replaying a lost
				// response therefore finds the same request, even after restart.
				let request_key = format!("{}:{}:script_children", run.id, run.step);
				let prompt = "Resolve outstanding subtasks and answer to retry completion of the existing script result, or cancel the parent Task.";
				let request = home
					.human_request(outside, run, "INFORMATION_REQUEST", prompt, &request_key)
					.await?;
				// Keep the settled operation receipt and its original invocation key.
				// The answer authorizes another completion attempt, never a new script.
				let mut resume = run.state.tool()?.clone();
				resume.wait_result = Some(receipt);
				run.state = RunState::Waiting(Box::new(WaitingState::Human {
					request_id: request.id,
					answer_by: None,
					resume: ResumeState::ToolCall(Box::new(resume)),
				}));
				run.step += 1;
				return self
					.environment
					.store()
					.save_run(run, token, aidash_domain::run_state::RunEventKind::Waiting)
					.await;
			}
			result => result?,
		};
		run.state = RunState::Completed(TerminalState {});
		self.environment
			.store()
			.save_run(
				run,
				token,
				aidash_domain::run_state::RunEventKind::Completed,
			)
			.await
	}

	async fn wait_for_operation(
		&self,
		run: &mut Run,
		token: Uuid,
		operation_id: Uuid,
		poll_after: BoundedWaitSeconds,
	) -> Result<()> {
		// The operation's end wakes the Run; the wake time is only a ceiling.
		run.state = RunState::Waiting(Box::new(WaitingState::Operation {
			operation_id,
			wake_at: chrono::Utc::now() + poll_after.duration(),
			resume: Box::new(run.state.tool()?.clone()),
		}));
		self.environment
			.store()
			.save_run(
				run,
				token,
				aidash_domain::run_state::RunEventKind::WaitingForOperation,
			)
			.await
	}

	/// Every page of the last call's output: a tool result shows one page, so
	/// the rest is read through the language's poll operation. Output the
	/// Runner cut short is refused rather than read as complete.
	async fn full_output(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		guard: Option<&dyn ExecutionAuthority>,
		tools: &Tools,
		(call, contract, language): (
			&aidash_domain::provider::ToolCall,
			&aidash_domain::tool::ToolContract,
			Language,
		),
		(header, page): (OperationHeader, CommandPage),
	) -> Result<String> {
		let mut text = page.output;
		let mut truncated = page.truncated;
		let mut next = page.next_offset;
		let operation = header.operation_id;
		let poll = bound(run, tools, language.poll_operation());
		while let Some(offset) = next {
			if text.len() > scripts::MAX_OUTPUT_BYTES {
				return Err(Error::Invalid(format!(
					"the script printed more than {} bytes",
					scripts::MAX_OUTPUT_BYTES
				)));
			}
			let arguments = json!({"operation_id": operation, "offset": offset, "wait_seconds": 0});
			let page = match &poll {
				Some((name, tool)) => {
					let call = aidash_domain::provider::ToolCall {
						id: format!("{}poll", scripts::CALL_PREFIX),
						name: name.clone(),
						arguments: arguments.clone(),
					};
					if let Some(guard) = guard {
						guard.tool(outside, &call, &tool.contract()).await?;
					}
					timings::tool(tool.invoke(outside, run, arguments, "")).await?
				}
				None => {
					// The Agent holds no tool for this look, so the call that started
					// the command answers for it.
					if let Some(guard) = guard {
						guard.tool(outside, call, contract).await?;
					}
					self.environment
						.poll_operation(outside, run, language.poll_operation(), arguments)
						.await?
				}
			};
			let fields = CommandPage::decode(&page)?;
			if let Some(message) = problem(&OperationHeader::deserialize(&page)?, &fields, true) {
				return Err(Error::Invalid(message));
			}
			let chunk = &fields.output;
			truncated |= fields.truncated;
			text.push_str(chunk);
			next = fields.next_offset;
			// A page that moves nothing would read forever.
			if chunk.is_empty() && next == Some(offset) {
				break;
			}
		}
		if truncated {
			return Err(Error::Invalid(
				"the script's output was cut at the Runner's limit, so it cannot be read whole"
					.into(),
			));
		}
		Ok(text)
	}
}
