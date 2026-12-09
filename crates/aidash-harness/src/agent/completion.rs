//! Goal judgment after the working model stops without a tool call.

use super::*;
use aidash_application::ports::execution::completion::GOAL_JUDGE_PROMPT;
use aidash_domain::{
	goal::{
		Judgment, OutcomeDeclaration, Verdict, VerdictRecord,
		evidence::{Evidence, PublishAttempt, PublishFailure},
	},
	model_call::{Dispatch, Outcome, Purpose},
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
					.call_goal_judge(run, token, agent, visibility, &goal, answer, evidence)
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
			let instruction = format!("The Goal is not yet met. {source}: {reason}");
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
				"The Goal judge could not give a verdict. {detail}\nPlease advise how to proceed."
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
		let definition = match self.environment.goal_judge_model(run).await? {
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
		run: &Run,
		token: Uuid,
		agent: &ExecutionAgent,
		visibility: &mut dyn ExecutionVisibility,
		goal: &str,
		answer: &str,
		evidence: &Evidence,
	) -> Result<(Judgment, EntityRef, Option<i64>)> {
		let guard = self.environment.authority();
		let store = self.environment.store();
		let (reference, config) = self.judge_model(run, agent, goal).await?;
		let transcript =
			run.context.goal_transcript.as_ref().ok_or_else(|| {
				Error::Invalid("The working model transcript is unavailable".into())
			})?;
		let request = judge_request(goal, transcript, answer, &config, evidence)?;
		let provider = self.environment.provider(config.clone())?;
		if let Some(guard) = guard {
			guard.inference().await?;
		}
		let attempt = Uuid::new_v4();
		let dispatch = Dispatch::new(Purpose::GoalJudge, &request)?;
		let reservation = match guard {
			Some(guard) => guard.admit_inference(attempt, &request).await?,
			None => None,
		};
		let dispatched = store
			.record_usage_dispatch(
				run,
				token,
				&UsageDispatch {
					attempt,
					lease: token,
					response_epoch: run.state.tool()?.response_epoch,
					model_id: reference.id.clone(),
					model_version: reference.version.clone(),
					projection_version: request.context.projection_version().number(),
					harness_contract: agent.harness_contract.number(),
					upstream_model: config.model_id,
					purpose: UsagePurpose::Auxiliary,
					model_call: Some(dispatch),
					requested_route: config
						.provider_route
						.as_ref()
						.map(|route| route.tag.clone()),
					estimate: request.request_estimate(),
					shadow_estimates: Vec::new(),
					calibration_sample: false,
					cache_identity: None,
				},
			)
			.await;
		if let Err(error) = dispatched {
			if let Some(reservation) = reservation {
				reservation.abort().await?;
			}
			return Err(error);
		}
		if let Some(guard) = guard {
			guard.suspend().await?;
		}
		visibility.suspend().await?;
		let recheck = async {
			match guard {
				Some(guard) => wait_for_inference_refusal(guard).await,
				None => std::future::pending().await,
			}
		};
		let result = tokio::select! {
			biased;
			interrupted = self.environment.wait_for_inference_interruption(run.id, run.included_input_seq()) => {
				interrupted.and(Err(Error::TransactionPending))
			}
			error = recheck => Err(error),
			result = provider.infer(request, &aidash_application::ports::NoProgress) => result,
		};
		if let Some(guard) = guard {
			let suspended = guard.suspend().await;
			if let Err(error) = suspended {
				visibility.resume().await?;
				return Err(error);
			}
		}
		let parsed = result.as_ref().ok().and_then(|response| {
			response
				.tool_calls
				.is_empty()
				.then(|| Judgment::parse(&response.text))
				.and_then(|result| result.ok())
		});
		let outcome = if result.is_ok() && parsed.is_none() {
			Outcome::Failed
		} else {
			aidash_application::model_calls::outcome(&result)
		};
		let recorded = store
			.complete_model_call(run, attempt, &usage_outcome(&result), outcome)
			.await;
		let resumed = visibility.resume().await;
		if let Some(reservation) = reservation
			&& let Some(response) = settled_usage(&result)
		{
			reservation.settle(response).await?;
		}
		resumed?;
		recorded?;
		if let Some(guard) = guard {
			guard.resume().await?;
		}
		let response = result.map_err(Error::settled)?;
		let judgment =
			parsed.ok_or_else(|| Error::Invalid("The Goal judge returned invalid JSON".into()))?;
		Ok((
			judgment,
			reference,
			response.reported.cost.map(|cost| cost.nanocredits),
		))
	}
}

/// The judge's request. A long Run's transcript may not fit the judge model's window, so the
/// oldest history messages are left out first, then the Run-stable attachments; the judge
/// always sees the newest turns, their tool results and the answer, and is told how many
/// messages were left out.
pub(super) fn judge_request(
	goal: &str,
	transcript: &ModelContext,
	answer: &str,
	config: &ModelConfig,
	evidence: &Evidence,
) -> Result<ModelRequest> {
	let deliverable = evidence.deliverable_block()?;
	let commands = evidence.command_block();
	let build = |omitted: usize, attachments: bool, output: u32| {
		let mut transcript = transcript.clone();
		let mut omitted_attachments = 0;
		if let ModelContext::Native(native) = &mut transcript {
			native.history.drain(..omitted.min(native.history.len()));
			if !attachments {
				omitted_attachments = native.attachments.len();
				native.attachments.clear();
			}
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
		ModelRequest {
			instructions: GOAL_JUDGE_PROMPT.into(),
			context: ModelContext::native_data(&data),
			max_output_tokens: output,
			disable_provider_transforms: true,
			input_format: InputFormat::for_model(config),
			..Default::default()
		}
	};
	let window = config.context_window;
	let fit_output = |mut request: ModelRequest| {
		request.fit_output(window, config.provider_max_output_tokens as usize)?;
		Ok(request)
	};
	let history = match transcript {
		ModelContext::Native(native) => native.history.len(),
		ModelContext::Sampling(_) => 0,
	};
	// Prefer Reply Room by trimming optional material. If the mandatory input
	// needs part of that room, fit the call with whatever output space remains.
	for reserve in [config.reply_room(window).max(1), 1] {
		let full = build(0, true, reserve);
		if full.ensure_fits(window).is_ok() {
			return fit_output(full);
		}
		for attachments in [true, false] {
			if build(history, attachments, reserve)
				.ensure_fits(window)
				.is_err()
			{
				continue;
			}
			let (mut fits, mut low) = (history, 0);
			while low < fits {
				let middle = low + (fits - low) / 2;
				if build(middle, attachments, reserve)
					.ensure_fits(window)
					.is_ok()
				{
					fits = middle;
				} else {
					low = middle + 1;
				}
			}
			return fit_output(build(fits, attachments, reserve));
		}
	}
	fit_output(build(history, false, 1))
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
