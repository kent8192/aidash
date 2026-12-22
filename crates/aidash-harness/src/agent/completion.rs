//! Goal judgment after the working model stops without a tool call.

use super::*;
use aidash_application::ports::execution::completion::GOAL_JUDGE_PROMPT;
use aidash_domain::provider::cache::HistoryWindow;
use aidash_domain::{
	goal::{
		Judgment, OutcomeDeclaration, Verdict, VerdictRecord,
		evidence::{Evidence, PublishAttempt, PublishFailure},
	},
	model_call::Purpose,
	provider::{InputFormat, ModelContext, ModelRequest, ToolCall},
	registry::EntityRef,
	tool::ToolContract,
};

impl Executor<'_> {
	pub(super) async fn restart_after_goal_edit(&self, run: &mut Run, token: Uuid) -> Result<()> {
		run.context.final_completion = None;
		run.context.goal_judging = Default::default();
		run.step += 1;
		run.state = RunState::Thinking(ThinkingState::default());
		self.environment
			.store()
			.save_run(run, token, "execution.goal_changed")
			.await
	}

	/// Outer `None` means this step saved a continuation. Inner `None`
	/// means the Task has no Goal and may complete.
	#[allow(clippy::too_many_arguments)]
	pub(super) async fn judge_goal(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		token: Uuid,
		agent: &ExecutionAgent,
		home: &dyn ExecutionHome,
		visibility: &mut dyn ExecutionVisibility,
		answer: &str,
		evidence: &Evidence,
		goal: Option<String>,
	) -> Result<Option<Option<Judgment>>> {
		let Some(goal) = goal else {
			return Ok(Some(None));
		};
		let guard = self.environment.authority();
		let store = self.environment.store();
		let epoch = run.state.tool()?.response_epoch;
		let mut last_error = None;
		let mut record = run
			.context
			.goal_judging
			.last
			.as_deref()
			.filter(|last| {
				last.run_id == run.id && last.response_epoch == epoch && last.goal == goal
			})
			.cloned();
		if record.is_none()
			&& let Some(reason) = evidence.veto()
		{
			match self.judge_model(run, agent, &goal).await {
				Ok(_) => {
					record = Some(VerdictRecord {
						run_id: run.id,
						response_epoch: epoch,
						goal: goal.clone(),
						judgment: Judgment {
							verdict: Verdict::NotYet,
							reason,
						},
						model: None,
						cost_nanocredits: None,
						judged_at: chrono::Utc::now(),
					});
				}
				Err(
					error @ (Error::BudgetExhausted { .. }
					| Error::Forbidden
					| Error::Unauthorized
					| Error::TransactionPending),
				) => return Err(error),
				Err(error) => last_error = Some(error),
			}
		}
		if record.is_none() && last_error.is_none() {
			for _ in 0..2 {
				match self
					.call_goal_judge(
						outside, run, token, agent, visibility, &goal, answer, evidence,
					)
					.await
				{
					Ok((judgment, model, cost_nanocredits)) => {
						record = Some(VerdictRecord {
							run_id: run.id,
							response_epoch: epoch,
							goal: goal.clone(),
							judgment,
							model: Some(model),
							cost_nanocredits,
							judged_at: chrono::Utc::now(),
						});
						break;
					}
					Err(
						error @ (Error::BudgetExhausted { .. }
						| Error::Forbidden
						| Error::Unauthorized
						| Error::TransactionPending),
					) => return Err(error),
					// The elected Provider probe owns the retry schedule for this Run.
					Err(Error::Port(source))
						if source.is::<aidash_application::recovery::DependencyWait>() =>
					{
						return Err(Error::Port(source));
					}
					Err(error) if !outside.is_usable() => return Err(error),
					Err(error) => last_error = Some(error),
				}
			}
		}
		if home.task().await?.goal.as_deref() != Some(goal.as_str()) {
			self.restart_after_goal_edit(run, token).await?;
			return Ok(None);
		}
		let prompt = if let Some(record) = record {
			let record = match home.record_goal_verdict(&record).await {
				Ok(record) => record,
				Err(_) if home.task().await?.goal.as_deref() != Some(&goal) => {
					return self
						.restart_after_goal_edit(run, token)
						.await
						.map(|()| None);
				}
				Err(error) => return Err(error),
			};
			if record.judgment.verdict != Verdict::NotYet {
				run.context.goal_judging.last = Some(Box::new(record.clone()));
				return Ok(Some(Some(record.judgment)));
			}
			let progress = &mut run.context.goal_judging;
			if progress
				.last
				.as_ref()
				.is_none_or(|last| last.response_epoch != epoch || last.goal != goal)
			{
				if progress.last.as_ref().is_some_and(|last| last.goal != goal) {
					progress.consecutive_not_yet = 0;
				}
				progress.consecutive_not_yet += 1;
			}
			let reason = record.judgment.reason.clone();
			let source = if record.model.is_none() {
				"Aidash"
			} else {
				"The Goal judge"
			};
			progress.last = Some(Box::new(record));
			record_model_turn(run, answer, &[])?;
			// The directive keeps the Agent working instead of re-wording a report
			// of unfinished work (#1496).
			let instruction = format!(
				"The Goal is not yet met. {source}: {reason}\nContinue the remaining work with your tools now. Do not answer with a progress or status report until the Goal is met or a blocker outside your control stops you; then name that blocker."
			);
			run.context.push(ContextEvent::GoalFeedback { instruction });
			if run.context.goal_judging.consecutive_not_yet < 3 {
				run.step += 1;
				run.state = RunState::Thinking(ThinkingState::default());
				store.save_run(run, token, "execution.goal_not_yet").await?;
				return Ok(None);
			}
			format!(
				"The Goal was judged not yet met three times without an intervening tool call. {reason}\nPlease clarify the Goal or advise how to proceed."
			)
		} else {
			let detail = last_error
				.map(|error| error.to_string())
				.unwrap_or_default();
			format!(
				"The Goal judge could not give a verdict after retrying. {detail}\nPlease advise how to proceed."
			)
		};
		if let Some(guard) = guard {
			guard.action("human.request", "run", run.id).await?;
		}
		let request = home
			.human_request(
				run,
				"INFORMATION_REQUEST",
				&prompt,
				&format!("{}:{epoch}:goal", run.id),
			)
			.await?;
		run.context.goal_judging.consecutive_not_yet = 0;
		run.step += 1;
		run.state = RunState::Waiting(Box::new(WaitingState::Human {
			request_id: request.id,
			answer_by: None,
			resume: ResumeState::Thinking(ThinkingState::default()),
		}));
		store.save_run(run, token, "execution.goal_waiting").await?;
		Ok(None)
	}

	async fn judge_model(
		&self,
		run: &Run,
		agent: &ExecutionAgent,
		goal: &str,
	) -> Result<(EntityRef, ModelConfig)> {
		let remote = self
			.environment
			.authority()
			.is_some_and(|authority| authority.is_remote());
		let judge = if remote {
			None
		} else {
			self.environment.goal_judge_model(run).await?
		};
		let definition = match judge {
			Some(definition) => definition,
			None => {
				self.environment
					.catalog()
					.get_for_run(run, &agent.model.id, &agent.model.version)
					.await?
			}
		};
		let reference = EntityRef {
			id: definition.id,
			version: definition.version,
		};
		let config = ModelConfig::from_stored(definition.config)?;
		aidash_domain::goal::validate_goal_window(goal, config.context_window)?;
		Ok((reference, config))
	}

	#[allow(clippy::too_many_arguments)]
	async fn call_goal_judge(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		token: Uuid,
		agent: &ExecutionAgent,
		visibility: &mut dyn ExecutionVisibility,
		goal: &str,
		answer: &str,
		evidence: &Evidence,
	) -> Result<(Judgment, EntityRef, Option<i64>)> {
		let (reference, config) = self.judge_model(run, agent, goal).await?;
		let transcript =
			run.context.goal_transcript.as_ref().ok_or_else(|| {
				Error::Invalid("The working model transcript is unavailable".into())
			})?;
		let cache = if run.context.cache_features().model_calls {
			Some(JudgeCache {
				scope: self.environment.cache_scope(run).await?,
				run: run.id,
				explicit: agent.prompt_cache == PromptCache::Explicit
					&& config.accepts_cache_breakpoints(),
			})
		} else {
			None
		};
		let (request, window) =
			build_judge_request(goal, transcript, answer, &config, evidence, cache.as_ref())?;
		let (judgment, cost_nanocredits) = self
			.infer_auxiliary(
				outside,
				run,
				token,
				visibility,
				super::auxiliary::Call {
					reference: &reference,
					config,
					request,
					window,
					purpose: Purpose::GoalJudge,
					harness_contract: agent.harness_contract,
					retry_key: None,
				},
				|text| Judgment::parse(text).ok(),
				"The Goal judge returned invalid JSON",
			)
			.await?;
		Ok((judgment, reference, cost_nanocredits))
	}
}

pub(super) struct JudgeCache {
	pub scope: aidash_domain::projection::CacheScope,
	pub run: Uuid,
	pub explicit: bool,
}

/// Transfer evidence as quoted data. The judge never inherits a system
/// instruction, tool, assistant role or provider activity from the worker.
/// Corrections extend the quoted transcript. Fresh facts and the current
/// proposed answer belong after it, including when commands were shortened.
fn independent_transcript(
	goal: &str,
	mut transcript: ModelContext,
	answer: &str,
	deliverable: &Value,
	commands: &[Value],
	omitted: usize,
	omitted_attachments: usize,
) -> ModelContext {
	use aidash_domain::projection::native::{
		Envelope, NativeContext, NativeMessage, Source, Trust,
	};
	let quote = |scope: &str, content: Value| Envelope {
		source: Source::Evidence,
		provenance: json!({"scope":scope}),
		revision: None,
		trust: Trust::Data,
		content,
	};
	let attachments = vec![quote("goal", json!({"goal":goal}))];
	let mut history = Vec::new();
	if let ModelContext::Native(native) = &mut transcript {
		if !native.attachments.is_empty() {
			// The working transcript may be shortened or folded. Its quoted
			// attachments move with it, leaving the Goal protected throughout.
			history.push(NativeMessage::Data {
				envelope: quote(
					"transcript_attachments",
					json!(std::mem::take(&mut native.attachments)),
				),
				media: Vec::new(),
			});
		}
		for entry in std::mem::take(&mut native.history) {
			history.push(NativeMessage::Data {
				envelope: quote("transcript_item", json!(entry)),
				media: Vec::new(),
			});
		}
	}
	let mut current = json!({
		"aidash_deliverable_record":deliverable,
		"aidash_captured_shell_results":commands,
		"transcript":{"context":transcript,"answer":answer}
	});
	if omitted > 0 || omitted_attachments > 0 {
		current["omitted_earlier_messages"] = json!(omitted);
		current["omitted_attachments"] = json!(omitted_attachments);
	}
	ModelContext::Native(NativeContext {
		revision: ProjectionVersion::NativeV5,
		standalone: false,
		attachments,
		history,
		run_message_summary: None,
		volatile: current.to_string(),
		harness: None,
	})
}

#[cfg(test)]
pub(super) fn judge_request(
	goal: &str,
	transcript: &ModelContext,
	answer: &str,
	config: &ModelConfig,
	evidence: &Evidence,
) -> Result<ModelRequest> {
	build_judge_request(goal, transcript, answer, config, evidence, None)
		.map(|(request, _)| request)
}

/// The judge's request. A long Run's transcript may not fit the judge model's window, so the
/// oldest history messages are left out first, then the Run-stable attachments; the judge
/// receives as many recent turns as fit, sees the answer, and is told how many
/// messages were left out. Captured command output is shortened if it still
/// prevents the request from fitting, while retaining the command and exit code.
pub(super) fn build_judge_request(
	goal: &str,
	transcript: &ModelContext,
	answer: &str,
	config: &ModelConfig,
	evidence: &Evidence,
	cache: Option<&JudgeCache>,
) -> Result<(ModelRequest, Option<HistoryWindow>)> {
	let deliverable = evidence.deliverable_block()?;
	let commands = evidence.command_block();
	let build = |omitted: usize, attachments: bool, output: u32, commands: &[Value]| {
		let mut transcript = transcript.clone();
		let mut omitted_attachments = 0;
		if let ModelContext::Native(native) = &mut transcript {
			native.history.drain(..omitted.min(native.history.len()));
			if !attachments {
				// Both revisions may omit the Run Message Summary as a last resort.
				omitted_attachments = native.attachments.len()
					+ usize::from(native.run_message_summary.take().is_some());
				native.attachments.clear();
			}
		}
		if let Some(cache) = cache {
			return (
				ModelRequest {
					instructions: GOAL_JUDGE_PROMPT.into(),
					context: independent_transcript(
						goal,
						transcript,
						answer,
						&deliverable,
						commands,
						omitted,
						omitted_attachments,
					),
					cache_scope: Some(cache.scope.clone()),
					routing_run: Some(cache.run),
					cache_breakpoints: cache.explicit,
					max_output_tokens: output,
					disable_provider_transforms: true,
					input_format: InputFormat::for_model(config),
					..Default::default()
				},
				Some(HistoryWindow::Goal {
					messages: omitted as u64,
					attachments: omitted_attachments as u64,
				}),
			);
		}
		let mut data = json!({
			"goal": goal,
			"aidash_deliverable_record": deliverable,
			"aidash_captured_shell_results": commands,
			"transcript": {"context": transcript, "answer": answer},
		});
		if omitted > 0 || omitted_attachments > 0 {
			data["omitted_earlier_messages"] = json!(omitted);
			data["omitted_attachments"] = json!(omitted_attachments);
		}
		(
			ModelRequest {
				instructions: GOAL_JUDGE_PROMPT.into(),
				context: ModelContext::native_data(&data),
				max_output_tokens: output,
				disable_provider_transforms: true,
				input_format: InputFormat::for_model(config),
				..Default::default()
			},
			None,
		)
	};
	let window = config.context_window;
	let fit_output = |(mut request, selection): (ModelRequest, Option<HistoryWindow>)| {
		request.fit_output(window, config.provider_max_output_tokens as usize)?;
		Ok((request, selection))
	};
	let full_commands = judge_commands(&commands, usize::MAX);
	let longest_output = commands
		.iter()
		.map(|command| command.output.len())
		.max()
		.unwrap_or(0);
	let limits = std::iter::once(usize::MAX).chain(
		[4096, 1024, 256, 0]
			.into_iter()
			.filter(|&limit| limit < longest_output),
	);
	let history = match transcript {
		ModelContext::Native(native) => native.history.len(),
		ModelContext::Sampling(_) => 0,
	};
	// Preserve command evidence and prefer the configured Reply Room when it fits.
	for reserve in [config.reply_room(window).max(1), 1] {
		let full = build(0, true, reserve, &full_commands);
		if full.0.ensure_fits(window).is_ok() {
			return fit_output(full);
		}
		for limit in limits.clone() {
			let shortened;
			let commands = if limit == usize::MAX {
				&full_commands
			} else {
				shortened = judge_commands(&commands, limit);
				&shortened
			};
			// Leaving out more messages never makes the request larger, so search for the fewest.
			for attachments in [true, false] {
				if build(history, attachments, reserve, commands)
					.0
					.ensure_fits(window)
					.is_err()
				{
					continue;
				}
				let (mut fits, mut low) = (history, 0);
				while low < fits {
					let middle = low + (fits - low) / 2;
					if build(middle, attachments, reserve, commands)
						.0
						.ensure_fits(window)
						.is_ok()
					{
						fits = middle;
					} else {
						low = middle + 1;
					}
				}
				return fit_output(build(fits, attachments, reserve, commands));
			}
		}
	}
	fit_output(build(history, false, 1, &judge_commands(&commands, 0)))
}

fn judge_commands(
	commands: &[&aidash_domain::goal::evidence::CommandResult],
	max_output_bytes: usize,
) -> Vec<Value> {
	commands
		.iter()
		.map(|command| {
			if command.output.len() <= max_output_bytes {
				return json!(command);
			}
			let head = command.cut_after_bytes.unwrap_or(command.output.len());
			let end = command
				.output
				.floor_char_boundary(head.min(max_output_bytes));
			json!({
				"command": command.command,
				"exit_code": command.exit_code,
				"output": &command.output[..end],
				"output_truncated_for_judge": true,
				"runner_output_incomplete": command.runner_output_incomplete,
			})
		})
		.collect()
}

/// Keep outcomes and failures outside model history so context compaction cannot erase them.
pub(super) fn record_completion_tool(
	context: &mut Context,
	contract: &ToolContract,
	call: &ToolCall,
	output: &Value,
) {
	if contract.behavior.tenant_tool_call() {
		return;
	}
	let operation = match &contract.identity {
		ToolIdentity::Builtin(name) => name.strip_prefix("builtin:"),
		ToolIdentity::Descriptor(reference) => reference.id.strip_prefix("aidash."),
		_ => None,
	};
	if operation == Some("task_outcome")
		&& let Ok(declaration) = serde_json::from_value::<OutcomeDeclaration>(output.clone())
		&& declaration.validate().is_ok()
	{
		context.task_outcome = Some(declaration);
	}
	if operation == Some("drive_publish")
		&& output["job_id"].is_null()
		&& let Some(destination) = call.arguments["destination"].as_str()
		&& let Some(error) = output.get("error").filter(|error| !error.is_null())
	{
		let message = error
			.as_str()
			.or_else(|| error["message"].as_str())
			.unwrap_or("Drive publication failed");
		let code = error["code"]
			.as_str()
			.or_else(|| error["kind"].as_str())
			.unwrap_or("drive_publish_failed");
		context.publish_failures.push(PublishAttempt {
			destination: destination.trim_matches('/').to_owned(),
			at: chrono::Utc::now(),
			failure: Some(PublishFailure {
				code: code.to_owned(),
				message: message.chars().take(300).collect(),
			}),
		});
	}
}
