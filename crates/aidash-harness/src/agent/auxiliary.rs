//! Provider admission and Stint accounting for auxiliary requests in a Run.
use super::*;
use aidash_domain::goal::investigation::Outcome as InvestigationOutcome;
use aidash_domain::{
	harness_contract::HarnessContract,
	model_call::{Dispatch, Outcome, Purpose},
	projection::PromptCache,
	provider::ModelRequest,
	registry::EntityRef,
};

pub(super) struct Call<'a> {
	pub reference: &'a EntityRef,
	pub config: ModelConfig,
	pub request: ModelRequest,
	pub window: Option<aidash_domain::provider::cache::HistoryWindow>,
	pub purpose: Purpose,
	pub harness_contract: HarnessContract,
	/// The Agent's choice; it is resolved against this call's own model.
	pub prompt_cache: Option<PromptCache>,
	pub retry_key: String,
	pub judgment: Option<aidash_domain::goal::PendingJudgment>,
}

impl Executor<'_> {
	#[allow(clippy::too_many_arguments)]
	pub(super) async fn infer_auxiliary<T: Send>(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		token: Uuid,
		visibility: &mut dyn ExecutionVisibility,
		call: Call<'_>,
		parse: impl FnOnce(&str) -> Option<T> + Send,
	) -> Result<(Option<T>, Option<i64>)> {
		let guard = self.environment.authority();
		let store = self.environment.store();
		let Call {
			reference,
			config,
			request,
			window,
			purpose,
			harness_contract,
			prompt_cache,
			retry_key,
			judgment,
		} = call;
		let provider = self.environment.provider(config.clone())?;
		let scope = match &request.cache_scope {
			Some(scope) => Some(scope.clone()),
			None => self.environment.cache_scope(outside, run).await.ok(),
		};
		let investigating = purpose == Purpose::GoalJudge && run.context.investigation.is_some();
		let mut previous = None;
		let mut plan_retry = aidash_application::model_calls::PlanRetry::default();
		let mut request = request;
		let (result, attempt, progress, reservation, checked) = loop {
			if let Some(guard) = guard {
				guard.inference(outside).await?;
			}
			if investigating {
				self.environment
					.recheck_judgment(outside, run, reference)
					.await?;
				let state = run.context.investigation.as_deref().unwrap();
				if state.exhausted() {
					return Ok((None, None));
				}
				let (d, t) = state.remaining();
				if let aidash_domain::provider::ModelContext::Native(n) = &mut request.context {
					let mut data: Value = serde_json::from_str(&n.volatile)?;
					data["investigation"]["remaining_dispatches"] = json!(d);
					data["investigation"]["remaining_active_ms"] = json!(t);
					n.volatile = data.to_string();
				}
			}
			let dispatch = Dispatch::new(purpose, &request)?.with_retry_key(&retry_key);
			let attempt = Uuid::new_v4();
			let reservation = match guard {
				Some(guard) => guard.admit_inference(outside, attempt, &request).await?,
				None => None,
			};
			if let Err(error) = enter_provider_gate(
				outside,
				guard,
				visibility,
				provider.as_ref(),
				&mut plan_retry,
			)
			.await
			{
				if let Some(reservation) = reservation {
					reservation.abort(outside).await?;
				}
				return Err(error);
			}
			// Every physical dispatch, including a credential retry, needs its own slot.
			if let Some(pending) = judgment.as_ref() {
				if investigating {
					run.context
						.investigation
						.as_deref_mut()
						.unwrap()
						.reserve(attempt, reference.clone())?;
				}
				previous = run
					.context
					.goal_judging
					.pending
					.replace(Box::new(pending.clone()));
				if let Err(error) = store.checkpoint_goal(run, token).await {
					if let Some(reservation) = reservation {
						reservation.abort(outside).await?;
					}
					visibility.resume(outside).await?;
					return Err(error);
				}
			}
			let dispatched = store
				.record_usage_dispatch(
					run,
					token,
					&UsageDispatch {
						attempt,
						lease: token,
						response_epoch: match &run.state {
							RunState::Thinking(_) => response_epoch(run.revision, run.step),
							state => state.tool()?.response_epoch,
						},
						model_id: reference.id.clone(),
						model_version: reference.version.clone(),
						projection_version: request.context.projection_version().number(),
						harness_contract: harness_contract.number(),
						upstream_model: config.model_id.clone(),
						purpose: UsagePurpose::Auxiliary,
						model_call: Some(dispatch.clone()),
						requested_route: config
							.provider_route
							.as_ref()
							.map(|route| route.tag.clone()),
						cache_identity: request.cache_identity(),
					},
				)
				.await;
			if let Err(error) = dispatched {
				if let Some(reservation) = reservation {
					reservation.abort(outside).await?;
				}
				visibility.resume(outside).await?;
				if purpose == Purpose::GoalJudge {
					if let Some(s) = run.context.investigation.as_deref_mut() {
						s.settle(attempt, InvestigationOutcome::NotSent, 0, None, vec![])?;
					}
					run.context.goal_judging.pending = previous;
					store.checkpoint_goal(run, token).await?;
				}
				return Err(error);
			}
			// Lives only from the race to its match, so its size costs nothing.
			#[allow(clippy::large_enum_variant)]
			enum AuxiliaryRace {
				Interrupted(Result<InferenceInterruption>),
				Revoked,
				Completed {
					result: Result<aidash_domain::provider::ModelResponse>,
					retry: aidash_application::model_calls::PlanRetry,
				},
			}
			let interruption_watch = self
				.environment
				.watch_inference_interruption(run.id, run.included_input_seq());
			let task_scope = self.environment.capture_task_scope();
			let step_times = timings::share();
			let mut probe = cache::prepare(
				store,
				run,
				attempt,
				scope.clone(),
				UsagePurpose::Auxiliary,
				Some(purpose),
				CacheDecision {
					resolution: config.resolve_prompt_cache(prompt_cache),
					breakpoints: request.cache_breakpoints,
					cache_ttl: config
						.resolve_standalone_prompt_cache_ttl(prompt_cache)
						.filter(|_| request.cache_breakpoints),
				},
			)
			.await;
			if let Some(probe) = &mut probe
				&& window.is_some()
			{
				probe.window = window;
				probe.compactions = run.context.prefix_rewrites();
				probe.authorization_rewrites = run.context.authorization_rewrites;
				// A windowed call continues the main request's Run attachments.
				probe.rebuild = cache::skill_rendering_changed(&probe.previous, &run.context);
			}
			let progress = std::sync::Arc::new(cache::Silent(probe));
			let infer_provider = std::sync::Arc::clone(&provider);
			let infer_progress = std::sync::Arc::clone(&progress);
			let infer_request = request.clone();
			let mut infer_retry = std::mem::take(&mut plan_retry);
			let (recheck, refusal) = InferenceRecheck::start(outside, guard, None).await?;
			let active_limit = investigating.then(|| {
				std::time::Duration::from_millis(
					run.context.investigation.as_ref().unwrap().remaining().1,
				)
			});
			let started = std::time::Instant::now();
			let mut group: aidash_application::TaskGroup<AuxiliaryRace> =
				aidash_application::TaskGroup::new();
			if let Err(error) =
				group.try_spawn_with_context(outside, independent_child_context(), async move {
					AuxiliaryRace::Interrupted(interruption_watch.await)
				}) {
				recheck.finish().await?;
				return Err(Error::Conflict(error.to_string()));
			}
			if let Some(refusal) = refusal
				&& let Err(error) =
					group.try_spawn_with_context(outside, independent_child_context(), async move {
						let _ = refusal.await;
						AuxiliaryRace::Revoked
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
									// An auxiliary call has no turn in which the model could
									// correct broken arguments (#1193).
									let deadline = active_limit.map(|limit| child.deadline(limit));
									let inference = timings::model(infer_provider.infer_attempt(
										child,
										infer_request,
										infer_progress.as_ref(),
										&mut infer_retry,
									));
									let result = match deadline {
										Some(limit) => limit
											.run(inference)
											.await
											.unwrap_or(Err(Error::SemanticUnavailable)),
										None => inference.await,
									}
									.and_then(
										aidash_application::model_calls::require_parsed_arguments,
									);
									(result, infer_retry)
								}),
							)
							.await;
						AuxiliaryRace::Completed { result, retry }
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
			let active_ms = started.elapsed().as_millis() as u64;
			winner.apply_refusal_note();
			// A check that already started still decides, whoever won the race.
			let mut checked = recheck.finish().await;
			let result = match winner.value {
				AuxiliaryRace::Interrupted(interrupted) => {
					interrupted.and(Err(Error::TransactionPending))
				}
				AuxiliaryRace::Revoked => Err(refused(std::mem::replace(&mut checked, Ok(())))),
				AuxiliaryRace::Completed { result, retry } => {
					plan_retry = retry;
					result
				}
			};
			if let Some(guard) = guard {
				let released = guard.release().await;
				if let Err(error) = released {
					visibility.resume(outside).await?;
					return Err(error);
				}
			}
			if investigating {
				let state = run.context.investigation.as_deref_mut().unwrap();
				let (outcome, calls) = match &result {
					Ok(response) if !response.tool_calls.is_empty() => {
						(InvestigationOutcome::Tools, response.tool_calls.clone())
					}
					Ok(response)
						if aidash_domain::goal::Judgment::parse(&response.text).is_ok() =>
					{
						(InvestigationOutcome::Verdict, vec![])
					}
					Ok(_) => (InvestigationOutcome::Malformed, vec![]),
					Err(e) if e.provider_dispatch_blocked() => {
						(InvestigationOutcome::NotSent, vec![])
					}
					Err(_) => (InvestigationOutcome::Failed, vec![]),
				};
				let cost = settled_usage(&result)
					.and_then(|r| r.reported.cost.map(|cost| cost.nanocredits));
				state.settle(attempt, outcome, active_ms, cost, calls)?;
			}
			let Some(again) = plan_retry.take() else {
				break (result, attempt, progress, reservation, checked);
			};
			let refused = usage_outcome(&result);
			let recorded = cache::settle(
				outside,
				store,
				run,
				attempt,
				progress.0.as_ref(),
				&refused,
				store.complete_model_call(run, attempt, &refused, Outcome::Refused),
			)
			.await;
			let resumed = visibility.resume(outside).await;
			if let Some(reservation) = reservation {
				reservation.abort(outside).await?;
			}
			resumed?;
			recorded?;
			checked?;
			if let Some(guard) = guard {
				guard.resume(outside).await?;
			}
			if investigating {
				run.context.goal_judging.pending = previous.take();
				store.checkpoint_goal(run, token).await?;
			}
			request = again;
		};
		let parsed = result
			.as_ref()
			.ok()
			.filter(|response| response.tool_calls.is_empty())
			.and_then(|response| parse(&response.text));
		let has_tools = investigating && result.as_ref().is_ok_and(|r| !r.tool_calls.is_empty());
		let outcome = if result.is_ok() && parsed.is_none() && !has_tools {
			Outcome::Failed
		} else {
			aidash_application::model_calls::outcome(&result)
		};
		let usage = usage_outcome(&result);
		let recorded = cache::settle(
			outside,
			store,
			run,
			attempt,
			progress.0.as_ref(),
			&usage,
			store.complete_model_call(run, attempt, &usage, outcome),
		)
		.await;
		let resumed = visibility.resume(outside).await;
		if let Some(reservation) = reservation {
			if let Some(response) = settled_usage(&result) {
				reservation.settle(outside, response).await?;
			} else if matches!(&result, Err(error) if error.provider_dispatch_blocked()) {
				reservation.abort(outside).await?;
			}
		}
		resumed?;
		recorded?;
		checked?;
		if let Some(guard) = guard {
			guard.resume(outside).await?;
		}
		// The provider answered with a failure, so this attempt is settled and holds
		// no verdict. A reply that never arrived keeps its unknown outcome.
		let refused = matches!(&usage, UsageOutcome::Rejected { .. })
			|| matches!(&result, Err(error) if error.provider_outage());
		if purpose == Purpose::GoalJudge && refused {
			run.context.goal_judging.pending = previous;
			store.checkpoint_goal(run, token).await?;
		}
		if investigating && result.is_err() {
			store.checkpoint_goal(run, token).await?;
			if run
				.context
				.investigation
				.as_ref()
				.is_some_and(|s| s.exhausted())
			{
				return Ok((None, None));
			}
		}
		let response = result.map_err(Error::settled)?;
		Ok((parsed, response.reported.cost.map(|cost| cost.nanocredits)))
	}
}
