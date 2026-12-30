//! Goal judgment after the working model stops without a tool call.

use super::*;
use aidash_application::ports::execution::completion::GOAL_JUDGE_PROMPT;
use aidash_application::ports::execution::investigation as investigate;
use aidash_domain::goal::investigation::{Extension, Investigation, Observation, Policy};
use aidash_domain::provider::cache::HistoryWindow;
use aidash_domain::{
	goal::{
		JudgeCandidateModel, JudgeSelection, Judgment, JudgmentOutcome, OutcomeDeclaration,
		PendingJudgment, Verdict, VerdictRecord,
		budget::NotYetBudget,
		evidence::{
			Evidence, JudgmentValidityFingerprint, ProgressEvidenceFingerprint,
			ProgressFingerprintInput, PublishAttempt,
		},
		judge_input_digest,
		scope::GoalRevision,
		select_goal_judge,
		settlement::{DEFAULT_MAX_PARSE_ATTEMPTS, JudgmentSubject, LogicalJudgmentKey},
	},
	model_call::Purpose,
	provider::{InputFormat, ModelContext, ModelRequest, ToolCall},
	registry::EntityRef,
	tool::ToolContract,
};

/// Failure reports and held work do not dispatch a judge. Older Homes
/// can still accept these reports without advertising a Goal revision.
pub(super) async fn completion_target(
	outside: &mut aidash_application::OutsideTx,
	home: &dyn ExecutionHome,
	judge: bool,
) -> Result<(aidash_domain::Task, Option<GoalRevision>)> {
	if !judge {
		return Ok((home.task(outside).await?, None));
	}
	let (task, revision) = home.task_for_judgment(outside).await?;
	Ok((task, Some(revision)))
}

async fn goal_changed(
	outside: &mut aidash_application::OutsideTx,
	home: &dyn ExecutionHome,
	goal: &str,
	revision: GoalRevision,
) -> Result<bool> {
	let (task, current) = home.task_for_judgment(outside).await?;
	Ok(task.goal.as_deref() != Some(goal) || current != revision)
}

fn recorded_revision(record: &VerdictRecord) -> GoalRevision {
	record
		.identity
		.as_ref()
		.map_or(GoalRevision::INITIAL, |identity| identity.goal_revision)
}

impl Executor<'_> {
	pub(super) async fn restart_after_goal_edit(&self, run: &mut Run, token: Uuid) -> Result<()> {
		clear_completion_draft(&mut run.context);
		run.context.goal_judging = Default::default();
		run.context.investigation = None;
		run.step += 1;
		run.state = RunState::Thinking(ThinkingState::default());
		self.environment
			.store()
			.save_run(
				run,
				token,
				aidash_domain::run_state::RunEventKind::GoalChanged,
			)
			.await
	}

	/// The Task refused the form of the final answer (#1657 d21). The Agent
	/// reads why and answers again; keep the current Goal revision's judging
	/// budget and evidence intact because the Goal itself did not change.
	pub(super) async fn correct_answer(
		&self,
		run: &mut Run,
		token: Uuid,
		reason: &str,
	) -> Result<()> {
		let text = run.state.tool()?.response.text.clone();
		record_model_turn(run, &text, &[])?;
		run.context.push(ContextEvent::GoalFeedback {
			notice: GoalNotice::AnswerFormRefused {
				reason: reason.to_owned(),
			},
		});
		clear_completion_draft(&mut run.context);
		run.step += 1;
		run.state = RunState::Thinking(ThinkingState::default());
		self.environment
			.store()
			.save_run(
				run,
				token,
				aidash_domain::run_state::RunEventKind::AnswerInvalid,
			)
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
		attachments: &[String],
		goal: Option<String>,
		revision: GoalRevision,
	) -> Result<Option<Option<Judgment>>> {
		let epoch = run.state.tool()?.response_epoch;
		let mut hold_reason = None;
		let mut record = run
			.context
			.goal_judging
			.last
			.as_deref()
			.filter(|last| last.run_id == run.id && last.response_epoch == epoch)
			.cloned();
		// A finalization retry can carry a verdict recorded before a Goal edit.
		if record.as_ref().is_some_and(|last| {
			Some(&last.goal) != goal.as_ref() || recorded_revision(last) != revision
		}) {
			self.restart_after_goal_edit(run, token).await?;
			return Ok(None);
		}
		let pending = run
			.context
			.goal_judging
			.pending
			.as_deref()
			.filter(|p| p.key.response_epoch == epoch)
			.cloned();
		if pending
			.as_ref()
			.is_some_and(|p| p.key.goal_revision != revision || goal.is_none())
		{
			self.restart_after_goal_edit(run, token).await?;
			return Ok(None);
		}
		let Some(goal) = goal else {
			return Ok(Some(None));
		};
		let digest = judge_input_digest(evidence, answer, revision)?;
		let key = LogicalJudgmentKey {
			subject: JudgmentSubject::StandaloneRun { run_id: run.id },
			response_epoch: epoch,
			goal_revision: revision,
			validity: JudgmentValidityFingerprint::parse(digest.as_str())?,
		};
		if pending.as_ref().is_some_and(|p| p.key != key)
			|| record
				.as_ref()
				.is_some_and(|r| r.input_digest.as_ref().is_some_and(|old| old != &digest))
		{
			return self.restart_after_evidence_change(run, token).await;
		}
		let investigating = run.context.judgment_policy == Policy::Investigate;
		// Home uses the portable Goal validity digest. A recovery on this
		// executor must also prove that the evidence shared with the judge
		// is still the one that belonged to this working response.
		let pin = investigating.then(|| {
			let identity = Uuid::new_v5(&run.id, format!("judgment:{epoch}").as_bytes());
			let fingerprint = aidash_domain::registry::rules::digest(&json!([
				key.canonical_digest(),
				run.task_id,
				goal,
				run.context.goal_transcript,
				run.context.binding_snapshot,
				run.context.source_deliveries,
				run.context.accepted_page_images,
				run.context.execution_summary,
				run.context.message_inference_coverage
			]));
			(identity, fingerprint)
		});
		if let Some((identity, fingerprint)) = &pin
			&& run
				.context
				.investigation
				.as_ref()
				.is_some_and(|saved| saved.id == *identity && &saved.fingerprint != fingerprint)
		{
			return self.restart_after_evidence_change(run, token).await;
		}
		let guard = self.environment.authority();
		let store = self.environment.store();
		let mut last_error = None;
		let mut failed_attempt = None;
		let mut attempt_index = 0;
		if let Some(pending) = pending {
			match pending.outcome {
				JudgmentOutcome::Recorded(saved) => record = Some(*saved),
				JudgmentOutcome::InFlightUnknown => {
					last_error = Some(Error::Invalid("The previous Goal judge request has an unknown outcome. It will not be sent again.".into()));
				}
				JudgmentOutcome::Malformed => {
					attempt_index = pending.attempt_index.saturating_add(1)
				}
			}
		}
		if record.is_none() && last_error.is_none() {
			if let Some((identity, fingerprint)) = pin
				&& run
					.context
					.investigation
					.as_ref()
					.is_none_or(|s| s.id != identity)
			{
				let settings = self.environment.judgment_settings(outside, run).await?;
				run.context.investigation = Some(Box::new(Investigation::new(
					identity,
					fingerprint,
					settings.limits(run.task_id, None),
				)));
			}
			while attempt_index < DEFAULT_MAX_PARSE_ATTEMPTS {
				if investigating {
					match self.investigate_tools(outside, run, token).await {
						Err(Error::ForbiddenBecause(_)) => {
							record = Some(VerdictRecord {
								run_id: run.id,
								response_epoch: epoch,
								goal: goal.clone(),
								judgment: Judgment {
									verdict: Verdict::ObservationGap,
									reason: "Essential evidence is no longer authorized.".into(),
									unmet_criterion: None,
									correction: None,
								},
								model: None,
								same_family_judge: false,
								cost_nanocredits: None,
								judged_at: chrono::Utc::now(),
								input_digest: Some(digest.clone()),
								identity: None,
							});
							break;
						}
						checked => checked?,
					}
					let state = run.context.investigation.as_ref().unwrap();
					if state.exhausted() || state.incomplete {
						let ceiling = self
							.environment
							.judgment_settings(outside, run)
							.await?
							.ceilings;
						if let Some(increment) = state.extension(ceiling) {
							if let Some(g) = guard {
								g.action(outside, "human.request", "run", run.id).await?
							}
							let prompt = state.prompt(increment);
							let request = home
								.human_request(
									outside,
									run,
									"APPROVAL_REQUIRED",
									&prompt,
									&format!(
										"judgment:{}:extend:{}",
										state.id,
										state.answered.len()
									),
								)
								.await?;
							run.context.investigation.as_deref_mut().unwrap().pending =
								Some(Extension {
									request: request.id,
									increment,
								});
							run.state = RunState::Waiting(Box::new(
								aidash_domain::run_state::WaitingState::Human {
									request_id: request.id,
									answer_by: None,
									resume: run.state.clone().resume()?,
								},
							));
							store
								.save_run(
									run,
									token,
									aidash_domain::run_state::RunEventKind::GoalWaiting,
								)
								.await?;
							return Ok(None);
						}
						run.context.investigation.as_deref_mut().unwrap().incomplete = true;
						last_error = Some(Error::Invalid(
							"Verification incomplete. No investigation allowance remains.".into(),
						));
						break;
					}
					if let Some(g) = guard {
						g.recheck_inference().await?
					}
				}
				let pending = PendingJudgment {
					key: key.clone(),
					attempt_index,
					outcome: JudgmentOutcome::InFlightUnknown,
				};
				let called = match self
					.call_goal_judge(
						outside, run, token, agent, visibility, &goal, answer, evidence, pending,
					)
					.await
				{
					Err(Error::ForbiddenBecause(_)) if investigating => {
						record = Some(VerdictRecord {
							run_id: run.id,
							response_epoch: epoch,
							goal: goal.clone(),
							judgment: Judgment {
								verdict: Verdict::ObservationGap,
								reason: "Essential evidence is no longer authorized.".into(),
								unmet_criterion: None,
								correction: None,
							},
							model: None,
							same_family_judge: false,
							cost_nanocredits: None,
							judged_at: chrono::Utc::now(),
							input_digest: Some(digest.clone()),
							identity: None,
						});
						break;
					}
					Err(Error::ContextOverflow) if investigating => {
						hold_reason = Some("The required evidence could not fit the judge window.");
						break;
					}
					// The provider answered this attempt with an error. Like a reply
					// that cannot be parsed, it is a failed call: one retry, then the
					// requester (ADR 0161).
					Err(error @ Error::ProviderRejected { .. }) if outside.is_usable() => {
						failed_attempt = Some(error);
						JudgeCallOutcome::Refused
					}
					other => other?,
				};
				let verdict_reply = match called {
					JudgeCallOutcome::Verdict {
						judgment,
						model,
						same_family_judge,
						cost_nanocredits,
					} => Some((judgment, model, same_family_judge, cost_nanocredits)),
					JudgeCallOutcome::Refused => None,
					JudgeCallOutcome::Hold(reason) => {
						hold_reason = Some(reason);
						break;
					}
				};
				let progress = investigating
					&& verdict_reply.is_some()
					&& run.context.investigation.as_ref().is_some_and(|s| {
						!s.calls.is_empty()
							|| (s.exhausted()
								&& s.attempts.last().is_some_and(|a| {
									matches!(
										a.outcome,
										aidash_domain::goal::investigation::Outcome::Failed
											| aidash_domain::goal::investigation::Outcome::NotSent
									)
								}))
					});
				if progress {
					run.context.goal_judging.pending = None;
				} else {
					let outcome = match verdict_reply {
						Some((Some(judgment), model, same_family_judge, cost_nanocredits)) => {
							let judgment = if let Some(state) = run.context.investigation.as_ref() {
								investigate::feedback(judgment, state)
							} else {
								judgment
							};
							let paid = VerdictRecord {
								run_id: run.id,
								response_epoch: epoch,
								goal: goal.clone(),
								judgment,
								model: Some(model),
								same_family_judge,
								cost_nanocredits,
								judged_at: chrono::Utc::now(),
								input_digest: Some(digest.clone()),
								identity: None,
							};
							record = Some(paid.clone());
							JudgmentOutcome::Recorded(Box::new(paid))
						}
						Some((None, _, _, _)) => {
							failed_attempt = Some(Error::Invalid(
								"The Goal judge returned invalid JSON".into(),
							));
							JudgmentOutcome::Malformed
						}
						None => JudgmentOutcome::Malformed,
					};
					run.context.goal_judging.pending = Some(Box::new(PendingJudgment {
						key: key.clone(),
						attempt_index,
						outcome,
					}));
				}
				// Never contact Home with a paid result until another worker can recover it.
				store.checkpoint_goal(run, token).await?;
				if goal_changed(outside, home, &goal, revision).await? {
					self.restart_after_goal_edit(run, token).await?;
					return Ok(None);
				}
				let fresh = self
					.environment
					.goal_evidence(outside, run, Some(&goal), attachments)
					.await?;
				if judge_input_digest(&fresh, answer, revision)? != digest {
					return self.restart_after_evidence_change(run, token).await;
				}
				if record.is_some() {
					break;
				}
				if progress {
					attempt_index = 0;
				} else {
					attempt_index += 1;
				}
			}
			if record.is_none() && last_error.is_none() && hold_reason.is_none() {
				// A Run resumed after its last attempt no longer knows why it failed.
				last_error = Some(failed_attempt.unwrap_or_else(|| {
					Error::Invalid("Its earlier attempts returned no valid verdict.".into())
				}));
			}
		}
		if goal_changed(outside, home, &goal, revision).await? {
			self.restart_after_goal_edit(run, token).await?;
			return Ok(None);
		}
		if investigating && let Some(model) = record.as_ref().and_then(|paid| paid.model.as_ref()) {
			let checked = async {
				if let Some(g) = guard {
					g.recheck_inference().await?;
				}
				self.environment.recheck_judgment(outside, run, model).await
			}
			.await;
			match checked {
				Err(Error::ForbiddenBecause(_)) => {
					record = Some(VerdictRecord {
						run_id: run.id,
						response_epoch: epoch,
						goal: goal.clone(),
						judgment: Judgment {
							verdict: Verdict::ObservationGap,
							reason: "Essential evidence is no longer authorized.".into(),
							unmet_criterion: None,
							correction: None,
						},
						model: None,
						same_family_judge: false,
						cost_nanocredits: None,
						judged_at: chrono::Utc::now(),
						input_digest: Some(digest.clone()),
						identity: None,
					});
				}
				other => other?,
			}
		}
		let mut candidate;
		let prompt = if let Some(record) = record {
			let record = match home.record_goal_verdict(outside, &record, revision).await {
				Ok(record) => record,
				Err(Error::Conflict(_) | Error::Domain(aidash_domain::Error::Conflict(_)))
					if goal_changed(outside, home, &goal, revision).await? =>
				{
					return self
						.restart_after_goal_edit(run, token)
						.await
						.map(|()| None);
				}
				Err(error) => return Err(error),
			};
			if record
				.identity
				.as_ref()
				.is_some_and(|identity| identity.goal_revision != revision)
			{
				if goal_changed(outside, home, &goal, revision).await? {
					self.restart_after_goal_edit(run, token).await?;
					return Ok(None);
				}
				return Err(Error::Conflict(
					"Home returned a verdict for a different Goal revision".into(),
				));
			}
			if record
				.input_digest
				.as_ref()
				.is_some_and(|old| old != &digest)
			{
				return self.restart_after_evidence_change(run, token).await;
			}
			if matches!(record.judgment.verdict, Verdict::Met | Verdict::Impossible) {
				run.context.goal_judging.pending = None;
				run.context.goal_judging.last = Some(Box::new(record.clone()));
				return Ok(Some(Some(record.judgment)));
			}
			// Do not leak a rejected correction into a later save of the live Run.
			candidate = run.clone();
			let run = &mut candidate;
			let progress = &mut run.context.goal_judging;
			progress.pending = None;
			let previous = progress
				.budget
				.as_ref()
				.map(|budget| budget.goal_revision())
				.or_else(|| progress.last.as_deref().map(recorded_revision));
			if progress.last.as_ref().is_some_and(|last| last.goal != goal)
				|| previous.is_some_and(|previous| previous != revision)
			{
				*progress = Default::default();
			}
			if progress.budget.is_none() {
				progress.budget = Some(Box::new(NotYetBudget::from_legacy_progress(
					progress, revision,
				)));
			}
			if record.judgment.verdict == Verdict::ObservationGap {
				let reason = record.judgment.reason.clone();
				progress.last = Some(Box::new(record));
				record_model_turn(run, answer, &[])?;
				Some(format!(
					"The Goal judge needs your decision. {reason}\nPlease clarify the Goal or advise how to proceed."
				))
			} else {
				let budget = progress.budget.as_mut().expect("initialized above");
				let digest = match &record.input_digest {
					Some(digest) => digest.clone(),
					None => judge_input_digest(evidence, answer, revision)?,
				};
				let mut verified_reads = evidence.verified_reads.clone();
				for delivery in &run.context.source_deliveries {
					verified_reads.push(aidash_domain::goal::evidence::VerifiedReadDigest {
						path: format!("source:{}", delivery.identity.key()),
						content_digest: delivery.content_digest.clone(),
					});
				}
				for image in &run.context.accepted_page_images {
					verified_reads.push(aidash_domain::goal::evidence::VerifiedReadDigest {
						path: format!("page:{}:{}", image.origin.source_ref(), image.page),
						content_digest: format!("{}:{}", image.source_digest, image.page_image),
					});
				}
				// Only host-verified publication content digests count toward
				// progress (ADR 0238 §4); caller-supplied `OutsideVersion` notes
				// remain deliverable/validity context only.
				budget.record_not_yet(
					&LogicalJudgmentKey {
						subject: JudgmentSubject::StandaloneRun {
							run_id: record.run_id,
						},
						response_epoch: record.response_epoch,
						goal_revision: revision,
						validity: JudgmentValidityFingerprint::parse(digest.as_str())?,
					},
					ProgressEvidenceFingerprint::compute(&ProgressFingerprintInput {
						evidence: Some(evidence),
						attachment_digests: &evidence.attachment_digests,
						verified_reads: &verified_reads,
						verified_publications: &evidence.verified_publications,
					}),
				)?;
				progress.consecutive_not_yet = budget.stalled();
				let total_exhausted = budget.total() >= budget.effective_max_total();
				let stalled = budget.stalled() >= budget.limits().max_stalled;
				let reason = record.judgment.feedback();
				let source = if record.model.is_none() {
					"Aidash"
				} else {
					"The Goal judge"
				};
				progress.last = Some(Box::new(record));
				record_model_turn(run, answer, &[])?;
				// The notice keeps the Agent working instead of re-wording a report
				// of unfinished work (#1496).
				run.context.push(ContextEvent::GoalFeedback {
					notice: GoalNotice::NotYetMet {
						source: source.into(),
						reason: reason.clone(),
					},
				});
				if !stalled && !total_exhausted {
					None
				} else {
					let message = if total_exhausted {
						"The Goal has reached its total limit for not yet met verdicts."
					} else {
						"The Goal was judged not yet met three times without a change in the recorded evidence."
					};
					Some(format!(
						"{message} {reason}\nPlease clarify the Goal or advise how to proceed."
					))
				}
			}
		} else if let Some(reason) = hold_reason {
			candidate = run.clone();
			Some(format!(
				"Goal judgment is on hold: {reason}\nPlease update the Tenant Goal judge settings or advise how to proceed."
			))
		} else {
			candidate = run.clone();
			let detail = last_error
				.map(|error| error.to_string())
				.unwrap_or_default();
			Some(format!(
				"The Goal judge could not give a verdict. {detail}\nPlease advise how to proceed."
			))
		};
		if prompt.is_some()
			&& let Some(guard) = guard
		{
			guard
				.action(outside, "human.request", "run", run.id)
				.await?;
		}
		if home.local() {
			match store
				.save_local_goal_progress(&candidate, token, revision, prompt.as_deref())
				.await?
			{
				Some(saved) => *run = saved,
				None => self.restart_after_goal_edit(run, token).await?,
			}
		} else {
			// The remote Home fences its commands with the grant's Task revision.
			if goal_changed(outside, home, &goal, revision).await? {
				self.restart_after_goal_edit(run, token).await?;
				return Ok(None);
			}
			let request = if let Some(prompt) = prompt {
				Some(
					home.human_request(
						outside,
						&candidate,
						"INFORMATION_REQUEST",
						&prompt,
						&format!("{}:{epoch}:goal", run.id),
					)
					.await?
					.id,
				)
			} else {
				None
			};
			let event = aidash_application::ports::execution::completion::advance_goal_progress(
				&mut candidate,
				request,
			);
			store.save_run(&candidate, token, event).await?;
			*run = candidate;
		}
		Ok(None)
	}

	async fn restart_after_evidence_change(
		&self,
		run: &mut Run,
		token: Uuid,
	) -> Result<Option<Option<Judgment>>> {
		// Keep the correction budget for this Goal. Only the current draft is stale.
		discard_completion(&mut run.context);
		run.context.investigation = None;
		run.context.goal_judging.pending = None;
		run.step += 1;
		run.state = RunState::Thinking(ThinkingState::default());
		self.environment
			.store()
			.save_run(
				run,
				token,
				aidash_domain::run_state::RunEventKind::GoalChanged,
			)
			.await?;
		Ok(None)
	}

	async fn investigate_tools(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		token: Uuid,
	) -> Result<()> {
		while let Some((state, ordinal, call)) = run
			.context
			.investigation
			.as_deref()
			.and_then(|s| s.next().map(|(i, c)| (s, i, c)))
		{
			if let Some(g) = self.environment.authority() {
				g.recheck_inference().await?;
				g.action(outside, "run.read", "run", run.id).await?;
			}
			let attempt = state
				.attempts
				.last()
				.ok_or_else(|| Error::Conflict("Missing Judgment tool dispatch".into()))?;
			self.environment
				.recheck_judgment(outside, run, &attempt.model)
				.await?;
			let turn = state.turn;
			let mut active = 0;
			let mut observation = investigate::refused(turn, ordinal);
			match investigate::Query::parse(call).filter(|q| q.run() == run.id) {
				Some(investigate::Query::Journal(j)) if j.through <= run.context.journal.head => {
					if let Some(entries) = self
						.environment
						.judge_journal(outside, run, &j, &attempt.model)
						.await?
					{
						observation = investigate::journal(turn, ordinal, run, &j, &entries);
					}
				}
				Some(investigate::Query::Check(check)) => {
					let operation = Uuid::new_v5(
						&state.id,
						format!("tests:{}:{turn}:{ordinal}", run.id).as_bytes(),
					);
					if let Some((result, duration)) = self
						.environment
						.judge_check(outside, run, check.suite, operation, state.remaining().1)
						.await?
					{
						observation = Observation {
							turn,
							ordinal,
							operation: "rerun_tests".into(),
							source_run: Some(run.id),
							target: None,
							result,
						};
						active = duration;
					}
				}
				Some(investigate::Query::File(f)) => {
					if let Some((target, result)) =
						self.environment.judge_file(outside, run, &f).await?
					{
						observation = Observation {
							turn,
							ordinal,
							operation: "file_read".into(),
							source_run: Some(run.id),
							target: Some(target),
							result,
						};
					}
				}
				_ => {}
			}
			run.context
				.investigation
				.as_deref_mut()
				.unwrap()
				.observe(observation, active)?;
			self.environment.store().checkpoint_goal(run, token).await?;
		}
		Ok(())
	}

	async fn judge_model(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &Run,
		agent: &ExecutionAgent,
	) -> Result<JudgeSelection> {
		let working_model = agent.required_model()?;
		let working_entry = self
			.environment
			.catalog()
			.get_for_run(run, &working_model.id, &working_model.version)
			.await?;
		let working_candidate = JudgeCandidateModel {
			reference: EntityRef {
				id: working_entry.id,
				version: working_entry.version,
			},
			config: ModelConfig::from_stored(working_entry.config)?,
		};
		let working_family = working_candidate.config.model_family();
		// Resolve in the executing Tenant for both local and remote Runs (ADR 0270).
		let policy = self.environment.goal_judge_config(outside, run).await?;
		let mut candidates = Vec::with_capacity(policy.models.len());
		for definition in policy.models {
			let reference = EntityRef {
				id: definition.id,
				version: definition.version,
			};
			let config = ModelConfig::from_stored(definition.config)?;
			candidates.push(JudgeCandidateModel { reference, config });
		}
		select_goal_judge(
			&[working_family],
			&candidates,
			Some(&working_candidate),
			policy.require_distinct_judge_family,
		)
		.ok_or_else(|| Error::Invalid("No Goal judge model available".into()))
	}

	#[allow(clippy::too_many_arguments)]
	async fn call_goal_judge(
		&self,
		outside: &mut aidash_application::OutsideTx,
		run: &mut Run,
		token: Uuid,
		agent: &ExecutionAgent,
		visibility: &mut dyn ExecutionVisibility,
		goal: &str,
		answer: &str,
		evidence: &Evidence,
		pending: PendingJudgment,
	) -> Result<JudgeCallOutcome> {
		let (reference, config, same_family_judge) =
			match self.judge_model(outside, run, agent).await? {
				JudgeSelection::Selected {
					reference,
					config,
					same_family_judge,
				} => (reference, config, same_family_judge),
				JudgeSelection::Hold { reason } => return Ok(JudgeCallOutcome::Hold(reason)),
			};
		let transcript =
			run.context.goal_transcript.as_ref().ok_or_else(|| {
				Error::Invalid("The working model transcript is unavailable".into())
			})?;
		let cache_ttl = config.resolve_standalone_prompt_cache_ttl(agent.prompt_cache);
		let cache = if run.context.cache_features().model_calls {
			Some(JudgeCache {
				scope: self.environment.cache_scope(outside, run).await?,
				run: run.id,
				explicit: cache_ttl.is_some(),
				ttl: cache_ttl,
			})
		} else {
			None
		};
		let quoted;
		let transcript = if run.context.investigation.is_some() {
			quoted = investigate::conversation(transcript);
			&quoted
		} else {
			transcript.as_ref()
		};
		let (mut request, mut window) = build_assessment(
			goal,
			transcript,
			answer,
			&config,
			evidence,
			cache.as_ref(),
			run.context.investigation.is_some(),
		)?;
		if let Some(state) = &run.context.investigation {
			let omitted = investigate::equip(
				&mut request,
				state,
				json!([investigate::source(
					run,
					self.environment.has_judgment_runner()
				)]),
				config.context_window,
			)?;
			if let Some(HistoryWindow::Goal { messages, .. }) = &mut window {
				*messages = omitted;
			}
		}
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
					prompt_cache: agent.prompt_cache,
					retry_key: match run.context.investigation.as_ref() {
						Some(s) => format!(
							"judgment:{}:turn:{}:parse:{}",
							s.id, s.turn, pending.attempt_index
						),
						None => format!(
							"{}:{}",
							pending.key.canonical_digest(),
							pending.attempt_index
						),
					},
					judgment: Some(pending),
				},
				|text| Judgment::parse(text).ok(),
			)
			.await?;
		Ok(JudgeCallOutcome::Verdict {
			judgment,
			model: reference,
			same_family_judge,
			cost_nanocredits,
		})
	}
}

enum JudgeCallOutcome {
	Verdict {
		judgment: Option<Judgment>,
		model: EntityRef,
		same_family_judge: bool,
		cost_nanocredits: Option<i64>,
	},
	/// The provider refused the request, so the attempt holds no verdict.
	Refused,
	Hold(&'static str),
}

/// Counts the exact UTF-8 byte length a JSON string acquires when serialized
/// inside another JSON string (e.g. `NativeContext.volatile` inside a message).
struct EscapedStringCountWriter(usize);

impl std::io::Write for EscapedStringCountWriter {
	fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
		for &b in buf {
			self.0 += match b {
				b'"' | b'\\' | b'\n' | b'\r' | b'\t' | 0x08 | 0x0c => 2,
				0x00..=0x1f => 6,
				_ => 1,
			};
		}
		Ok(buf.len())
	}

	fn flush(&mut self) -> std::io::Result<()> {
		Ok(())
	}
}

/// Routing and cache policy for the judge request.
pub(super) struct JudgeCache {
	pub scope: aidash_domain::projection::CacheScope,
	pub run: Uuid,
	pub explicit: bool,
	pub ttl: Option<aidash_domain::provider::cache::ResolvedCacheTtl>,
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
		revision: aidash_domain::projection::ProjectionVersion::NativeV5,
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

#[cfg(test)]
pub(super) fn build_judge_request(
	goal: &str,
	transcript: &ModelContext,
	answer: &str,
	config: &ModelConfig,
	evidence: &Evidence,
	cache: Option<&JudgeCache>,
) -> Result<(ModelRequest, Option<HistoryWindow>)> {
	build_assessment(goal, transcript, answer, config, evidence, cache, false)
}

/// The judge's request. A long Run's transcript may not fit the judge model's window, so the
/// oldest history messages are left out first, then the Run-stable attachments; the judge
/// receives as many recent turns as fit, sees the answer, and is told how many
/// messages were left out. Captured command output is shortened if it still
/// prevents the request from fitting, while retaining the command and exit code.
///
/// Candidate windows borrow the transcript. Only the selected window needs a clone (ADR 0246).
fn build_assessment(
	goal: &str,
	transcript: &ModelContext,
	answer: &str,
	config: &ModelConfig,
	evidence: &Evidence,
	cache: Option<&JudgeCache>,
	investigating: bool,
) -> Result<(ModelRequest, Option<HistoryWindow>)> {
	let deliverable = evidence.deliverable_block()?;
	let commands = evidence.command_block();
	let input_format = InputFormat::for_model(config);
	let byte_quota = config.context_window;

	// Build a single owned ModelRequest from the winning candidate parameters.
	let build_owned = |omitted: usize, attachments: bool, cmds: &[Value]| {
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
						cmds,
						omitted,
						omitted_attachments,
					),
					cache_scope: Some(cache.scope.clone()),
					routing_run: Some(cache.run),
					cache_breakpoints: cache.explicit,
					cache_ttl: cache.ttl.filter(|_| cache.explicit),
					input_format,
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
			"aidash_captured_shell_results": cmds,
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
				input_format,
				..Default::default()
			},
			None,
		)
	};

	// Constant wire framing overhead outside `native.volatile` (measured once with empty data).
	let empty_volatile = ModelRequest {
		instructions: GOAL_JUDGE_PROMPT.into(),
		context: ModelContext::Native(aidash_domain::projection::native::NativeContext {
			revision: Default::default(),
			run_message_summary: None,
			standalone: true,
			attachments: Vec::new(),
			history: Vec::new(),
			volatile: String::new(),
			harness: None,
		}),
		input_format,
		..Default::default()
	};
	let frame_overhead = empty_volatile.projection_bytes();

	let candidate_bytes = |omitted: usize, attachments: bool, cmds: &[Value]| -> usize {
		let mut omitted_attachments = 0;
		let mut count = EscapedStringCountWriter(0);
		let mut emit = || -> aidash_domain::Result<()> {
			let mut obj = aidash_domain::digest::CanonicalObject::begin(&mut count)?;
			obj.field_json("aidash_captured_shell_results", cmds)?;
			obj.field_json("aidash_deliverable_record", &deliverable)?;
			obj.field_str("goal", goal)?;
			let show_omitted = match transcript {
				ModelContext::Native(native) => {
					if !attachments {
						omitted_attachments = native.attachments.len()
							+ usize::from(native.run_message_summary.is_some());
					}
					omitted > 0 || omitted_attachments > 0
				}
				ModelContext::Sampling(_) => omitted > 0,
			};
			if show_omitted {
				obj.field_u64("omitted_attachments", omitted_attachments as u64)?;
				obj.field_u64("omitted_earlier_messages", omitted as u64)?;
			}
			obj.field_with("transcript", |w| {
				let mut inner = aidash_domain::digest::CanonicalObject::begin(w)?;
				inner.field_str("answer", answer)?;
				inner.field_with("context", |w| match transcript {
					ModelContext::Native(native) => {
						let mut ctx = aidash_domain::digest::CanonicalObject::begin(w)?;
						if attachments {
							ctx.field_with("attachments", |w| {
								aidash_domain::digest::write_canonical_slice(w, &native.attachments)
							})?;
						} else {
							ctx.field_with("attachments", |w| {
								use std::io::Write as _;
								w.write_all(b"[]")
									.map_err(|e| aidash_domain::Error::Invalid(e.to_string()))
							})?;
						}
						if let Some(harness) = &native.harness {
							ctx.field_str("harness", harness)?;
						}
						let start = omitted.min(native.history.len());
						ctx.field_with("history", |w| {
							aidash_domain::digest::write_canonical_slice(
								w,
								&native.history[start..],
							)
						})?;
						if !native.revision.is_original_native() {
							ctx.field_json("revision", &native.revision)?;
						}
						if attachments && let Some(summary) = &native.run_message_summary {
							ctx.field_json("run_message_summary", summary)?;
						}
						if native.standalone {
							ctx.field_bool("standalone", true)?;
						}
						ctx.field_str("volatile", &native.volatile)?;
						ctx.finish()
					}
					ModelContext::Sampling(sample) => {
						let mut ctx = aidash_domain::digest::CanonicalObject::begin(w)?;
						ctx.field_with("sampling_messages", |w| {
							aidash_domain::digest::write_canonical_slice(
								w,
								&sample.sampling_messages,
							)
						})?;
						ctx.finish()
					}
				})?;
				inner.finish()
			})?;
			obj.finish()
		};
		if emit().is_err() {
			usize::MAX
		} else {
			frame_overhead.saturating_add(count.0)
		}
	};

	// Let the investigation fit its entire copy together with the tools and
	// receipts. The legacy cutoff could drop a human instruction or a summary
	// before the judge got a chance to offload recoverable results.
	if investigating {
		return Ok(build_owned(0, true, &judge_commands(&commands, usize::MAX)));
	}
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
	// Keep command evidence and the most recent optional history within
	// the byte quota. Mandatory evidence is always sent.
	if candidate_bytes(0, true, &full_commands) <= byte_quota {
		return Ok(build_owned(0, true, &full_commands));
	}
	for limit in limits {
		let shortened;
		let commands = if limit == usize::MAX {
			&full_commands
		} else {
			shortened = judge_commands(&commands, limit);
			&shortened
		};
		// Leaving out more messages never makes the request larger, so search for the fewest.
		for attachments in [true, false] {
			if candidate_bytes(history, attachments, commands) > byte_quota {
				continue;
			}
			let (mut fits, mut low) = (history, 0);
			while low < fits {
				let middle = low + (fits - low) / 2;
				if candidate_bytes(middle, attachments, commands) <= byte_quota {
					fits = middle;
				} else {
					low = middle + 1;
				}
			}
			return Ok(build_owned(fits, attachments, commands));
		}
	}
	Ok(build_owned(history, false, &judge_commands(&commands, 0)))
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
///
/// `result` is the call's typed result, which a live call and a replayed one both hold. The
/// tool's receipt is not passed: a replayed error has none.
pub(super) fn record_completion_tool(
	context: &mut Context,
	contract: &ToolContract,
	call: &ToolCall,
	result: &Value,
) {
	let output = aidash_domain::agent_result::payload(result);
	if contract.behavior.tenant_tool_call() {
		return;
	}
	let operation = match &contract.identity {
		ToolIdentity::Builtin(name) => name.strip_prefix("builtin:"),
		ToolIdentity::Descriptor(reference) => reference
			.id
			.strip_prefix("aidash.")
			.filter(|name| core_operation(context, &contract.identity) == Some(*name)),
		_ => None,
	};
	if operation == Some("task_outcome")
		&& let Ok(declaration) = serde_json::from_value::<OutcomeDeclaration>(output.clone())
		&& declaration.validate().is_ok()
	{
		context.task_outcome = Some(declaration);
	}
	use aidash_domain::tool::receipts::{PublishCall, PublishReceipt};
	use serde::Deserialize;
	if operation == Some("drive_publish")
		&& let Ok(call) = PublishCall::deserialize(&call.arguments)
		&& let Ok(receipt) = PublishReceipt::deserialize(output)
		&& let Some(failure) = receipt.immediate_failure()
	{
		context.publish_failures.push(PublishAttempt {
			destination: call.destination.trim_matches('/').to_owned(),
			at: chrono::Utc::now(),
			failure: Some(failure),
		});
	}
	if operation == Some("file_read")
		&& output.get("encoding").and_then(Value::as_str) == Some("utf8")
		&& let Some(drive_node) = call
			.arguments
			.get("drive")
			.and_then(|d| d.get("node"))
			.and_then(Value::as_str)
		&& let Some(file_obj) = output.get("file")
		&& let Ok(file) = serde_json::from_value::<aidash_domain::drive::File>(file_obj.clone())
		&& let Ok(bytes) = u64::try_from(file.size)
		&& let Some(start) = output.get("offset").and_then(Value::as_u64)
		&& let Some(content) = output.get("content").and_then(Value::as_str)
	{
		let end = start.saturating_add(content.len() as u64).min(bytes);
		context.record_drive_text_read(
			drive_node.to_owned(),
			file.path,
			file.added_in_version,
			file.digest,
			bytes,
			start,
			end,
		);
	}
}

#[cfg(test)]
mod judge_tests {
	use super::*;
	use aidash_domain::projection::native::{
		Envelope, NativeContext, NativeMessage, Source, Trust,
	};

	fn test_envelope(provenance: Value, content: Value) -> Envelope {
		Envelope {
			source: Source::Step,
			provenance,
			revision: None,
			trust: Trust::Data,
			content,
		}
	}

	#[test]
	fn judge_request_zero_clone_binary_search_respects_quota() {
		let history: Vec<NativeMessage> = (0..20)
			.map(|i| NativeMessage::Data {
				envelope: test_envelope(
					json!({"i": i}),
					json!(format!("message-{i}-{}", "東京\"\\\n\t".repeat(20))),
				),
				media: Vec::new(),
			})
			.collect();
		let transcript = ModelContext::Native(NativeContext {
			revision: Default::default(),
			run_message_summary: None,
			standalone: false,
			attachments: vec![test_envelope(json!({"a": 1}), json!("attachment-payload"))],
			history,
			volatile: "{\"k\":\"v\\\"東京\\n\"}".into(),
			harness: None,
		});
		let config: ModelConfig = serde_json::from_value(json!({
			"provider": "openai_compatible",
			"model_id": "judge",
			"endpoint": "http://localhost/v1",
			"context_window": 4000,
			"modalities": ["text"],
			"cost": {}
		}))
		.unwrap();
		let req = judge_request(
			"Finish task",
			&transcript,
			"done",
			&config,
			&Evidence::default(),
		)
		.unwrap();
		assert!(req.projection_bytes() <= config.context_window);
		assert!(req.context.projection_version().number() >= 1);
	}

	#[test]
	fn judge_request_candidate_size_matches_projection_bytes_for_utf8_and_truncation() {
		let history: Vec<NativeMessage> = (0..6)
			.map(|i| NativeMessage::Data {
				envelope: test_envelope(
					json!({"i": i}),
					json!(format!(
						"東京\"\\\r\n\t\x08\x0c\x01-{i}-{}",
						"あ".repeat(12)
					)),
				),
				media: Vec::new(),
			})
			.collect();
		let transcript = ModelContext::Native(NativeContext {
			revision: Default::default(),
			run_message_summary: None,
			standalone: false,
			attachments: vec![test_envelope(
				json!({"att": "x\"y"}),
				json!("添付\\ファイル\n内容"),
			)],
			history,
			volatile: "{\"note\":\"v\\n\\\"東京\\\"\"}".into(),
			harness: None,
		});
		let mut evidence = Evidence::default();
		evidence.commands.push((
			"cmd-1".into(),
			Some(aidash_domain::goal::evidence::CommandResult {
				command: "echo \"hi\"".into(),
				exit_code: Some(0),
				output: format!("line1\n{}\t\"end\"", "漢".repeat(1500)),
				cut_after_bytes: None,
				runner_output_incomplete: false,
			}),
		));
		let empty_volatile = ModelRequest {
			instructions: GOAL_JUDGE_PROMPT.into(),
			context: ModelContext::Native(NativeContext {
				revision: Default::default(),
				run_message_summary: None,
				standalone: true,
				attachments: Vec::new(),
				history: Vec::new(),
				volatile: String::new(),
				harness: None,
			}),
			input_format: InputFormat::Chat,
			..Default::default()
		};
		let frame_overhead = empty_volatile.projection_bytes();
		let deliverable = evidence.deliverable_block().unwrap();
		let cmds_ref = evidence.command_block();
		for (omitted, attachments, max_out) in [
			(0usize, true, usize::MAX),
			(2usize, true, 1024usize),
			(6usize, false, 256usize),
			(6usize, false, 0usize),
		] {
			let cmds = judge_commands(&cmds_ref, max_out);
			let mut owned_transcript = transcript.clone();
			let mut omitted_attachments = 0;
			if let ModelContext::Native(native) = &mut owned_transcript {
				native.history.drain(..omitted.min(native.history.len()));
				if !attachments {
					omitted_attachments = native.attachments.len()
						+ usize::from(native.run_message_summary.take().is_some());
					native.attachments.clear();
				}
			}
			let mut data = json!({
				"goal": "Goal \"東京\"",
				"aidash_deliverable_record": deliverable,
				"aidash_captured_shell_results": cmds,
				"transcript": {"context": owned_transcript, "answer": "Ans\n\"\\"},
			});
			if omitted > 0 || omitted_attachments > 0 {
				data["omitted_earlier_messages"] = json!(omitted);
				data["omitted_attachments"] = json!(omitted_attachments);
			}
			let owned = ModelRequest {
				instructions: GOAL_JUDGE_PROMPT.into(),
				context: ModelContext::native_data(&data),
				input_format: InputFormat::Chat,
				..Default::default()
			};
			let mut count = EscapedStringCountWriter(0);
			let mut obj = aidash_domain::digest::CanonicalObject::begin(&mut count).unwrap();
			obj.field_json("aidash_captured_shell_results", &cmds)
				.unwrap();
			obj.field_json("aidash_deliverable_record", &deliverable)
				.unwrap();
			obj.field_str("goal", "Goal \"東京\"").unwrap();
			if omitted > 0 || omitted_attachments > 0 {
				obj.field_u64("omitted_attachments", omitted_attachments as u64)
					.unwrap();
				obj.field_u64("omitted_earlier_messages", omitted as u64)
					.unwrap();
			}
			obj.field_with("transcript", |w| {
				let mut inner = aidash_domain::digest::CanonicalObject::begin(w)?;
				inner.field_str("answer", "Ans\n\"\\")?;
				inner.field_with("context", |w| match &transcript {
					ModelContext::Native(native) => {
						let mut ctx = aidash_domain::digest::CanonicalObject::begin(w)?;
						if attachments {
							ctx.field_with("attachments", |w| {
								aidash_domain::digest::write_canonical_slice(w, &native.attachments)
							})?;
						} else {
							ctx.field_with("attachments", |w| {
								use std::io::Write as _;
								w.write_all(b"[]")
									.map_err(|e| aidash_domain::Error::Invalid(e.to_string()))
							})?;
						}
						if let Some(harness) = &native.harness {
							ctx.field_str("harness", harness)?;
						}
						let start = omitted.min(native.history.len());
						ctx.field_with("history", |w| {
							aidash_domain::digest::write_canonical_slice(
								w,
								&native.history[start..],
							)
						})?;
						if !native.revision.is_original_native() {
							ctx.field_json("revision", &native.revision)?;
						}
						if attachments && let Some(summary) = &native.run_message_summary {
							ctx.field_json("run_message_summary", summary)?;
						}
						if native.standalone {
							ctx.field_bool("standalone", true)?;
						}
						ctx.field_str("volatile", &native.volatile)?;
						ctx.finish()
					}
					ModelContext::Sampling(_) => unreachable!(),
				})?;
				inner.finish()
			})
			.unwrap();
			obj.finish().unwrap();
			assert_eq!(
				frame_overhead + count.0,
				owned.projection_bytes(),
				"mismatch for omitted={omitted}, attachments={attachments}, max_out={max_out}"
			);
		}
	}
}
