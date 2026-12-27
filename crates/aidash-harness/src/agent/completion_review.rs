//! ADR 0271. Keep one immutable completion across review, including retries
//! after a worker loss. Only a new attempt may change the deliverables.
use super::*;
use aidash_domain::deliverable::Completion;
use aidash_domain::run_state::{RunEvent, RunSlot, WaitKind, next};

impl Executor<'_> {
	pub(super) async fn prepare_before_complete(
		&self,
		outside: &mut aidash_application::OutsideTx,
		home: &dyn ExecutionHome,
		run: &mut Run,
		token: Uuid,
		completion: &Completion,
	) -> Result<bool> {
		if completion.failed() {
			return Ok(true);
		}
		let event = match home.prepare_completion(outside, run, completion).await? {
			PreCompletionOutcome::Proceed => return Ok(true),
			PreCompletionOutcome::Reconcile { feedback } => {
				self.revise_completion(
					outside,
					home,
					run,
					GoalNotice::FoldVerificationFailed { details: feedback },
				)
				.await?;
				// The Stint ends on a durable wait. A direct jump to Thinking
				// would reuse its mounts and omit the next Stint's rebase.
				run.suspend(|resume| WaitingState::Timer {
					wake_at: chrono::Utc::now(),
					resume,
				})?;
				RunEventKind::FoldVerificationReconcile
			}
			PreCompletionOutcome::Escalated { detail } => {
				self.revise_completion(
					outside,
					home,
					run,
					GoalNotice::FoldVerificationFailed {
						details: detail.clone(),
					},
				)
				.await?;
				run.causes.wait(WaitKind::Person, detail, None);
				RunEventKind::FoldVerificationFailed
			}
			PreCompletionOutcome::CompletionReview { review_id } => {
				run.suspend(|resume| WaitingState::CompletionReview { review_id, resume })?;
				run.context.final_completion = Some(Box::new(completion.clone()));
				RunEventKind::WaitingForCompletionReview
			}
		};
		self.environment.store().save_run(run, token, event).await?;
		if event == RunEventKind::FoldVerificationFailed {
			// Reflect the persisted control change for the caller as well.
			next(
				RunSlot::from_run(run),
				RunEvent::StepSaved { kind: event },
				chrono::Utc::now(),
			)?
			.slot
			.apply_to_run(run);
		}
		Ok(false)
	}

	async fn revise_completion(
		&self,
		outside: &mut aidash_application::OutsideTx,
		home: &dyn ExecutionHome,
		run: &mut Run,
		notice: GoalNotice,
	) -> Result<()> {
		run.context.completion_attempt = run
			.context
			.completion_attempt
			.checked_add(1)
			.ok_or_else(|| Error::Conflict("Completion attempt limit reached".into()))?;
		run.context.final_completion = None;
		run.context.final_settlement = None;
		run.context.task_outcome = None;
		run.context.goal_transcript = None;
		run.context.goal_judging = Default::default();
		run.recovery.completion_feedback = true;
		run.context.push(ContextEvent::GoalFeedback { notice });
		run.step = run.step.saturating_add(1);
		run.recovery.task_layer_stint = None;
		run.state = if run.context.is_external_agent_seat() {
			self.revise_seat(outside, home, run).await?
		} else if run
			.state
			.tool()
			.is_ok_and(|tool| duty_script::script_response(&tool.response))
		{
			RunState::Ready(ReadyState {})
		} else {
			RunState::Thinking(ThinkingState::default())
		};
		Ok(())
	}

	pub(super) async fn resume_completion_review(
		&self,
		outside: &mut aidash_application::OutsideTx,
		home: &dyn ExecutionHome,
		run: &mut Run,
		token: Uuid,
		review_id: Uuid,
		resume: ResumeState,
	) -> Result<()> {
		let store = self.environment.store();
		match home
			.completion_review_status(outside, run, review_id)
			.await?
		{
			CompletionReviewDecisionState::Pending => {
				return store
					.save_run(run, token, RunEventKind::WaitingForCompletionReview)
					.await;
			}
			CompletionReviewDecisionState::ChangesRequested { feedback } => {
				run.state = resume.into_state();
				self.revise_completion(
					outside,
					home,
					run,
					GoalNotice::CompletionReviewChangesRequested { feedback },
				)
				.await?;
				return store.save_run(run, token, RunEventKind::Resumed).await;
			}
			CompletionReviewDecisionState::Approved => {}
		}
		let completion =
			run.context.final_completion.clone().ok_or_else(|| {
				Error::Invalid("Completion Review has no saved completion".into())
			})?;
		run.state = resume.into_state();
		let abandon = run
			.state
			.tool()
			.map(|tool| {
				tool.abandoning
					.iter()
					.map(|task| task.id)
					.collect::<Vec<_>>()
			})
			.unwrap_or_default();
		if let Some(guard) = self.environment.authority() {
			guard
				.action(outside, "task.complete", "task", run.task_id)
				.await?;
			if home.local() {
				for id in &abandon {
					guard.action(outside, "task.abandon", "task", *id).await?;
				}
			}
		}
		// Do not reopen a Stint or ask the model for another answer. Recheck
		// against today's target, then commit under the original attempt key.
		if !self
			.prepare_before_complete(outside, home, run, token, &completion)
			.await?
		{
			return Ok(());
		}
		let message = match home
			.complete(outside, &run.completion_key(), &completion, &abandon)
			.await
		{
			Ok(message) => message,
			Err(Error::UnresolvedChildren) => {
				if run.state.tool().is_ok() {
					return Box::pin(self.hold_rejected_completion(outside, home, run, token))
						.await;
				}
				self.revise_completion(
					outside,
					home,
					run,
					GoalNotice::CompletionReviewChangesRequested {
						feedback: "An unassigned child task became active during Completion Review; resolve it before completing.".into(),
					},
				)
				.await?;
				return store.save_run(run, token, RunEventKind::Resumed).await;
			}
			Err(Error::Settling) => return Ok(()),
			Err(Error::ConductorWaitDenied(denial)) => {
				run.context.final_completion = None;
				return conductor_gate::refuse_turn_end(store, run, token, &denial).await;
			}
			Err(error) => {
				if matches!(
					&error,
					Error::Conflict(detail)
						if detail == "Completion requires a current terminal Goal verdict"
				) || matches!(
					&error,
					Error::Domain(aidash_domain::Error::Conflict(detail))
						if detail == "Completion requires a current terminal Goal verdict"
				) {
					// A Goal edit occurred while Completion Review was pending;
					// invalidate the obsolete completion and re-enter Goal evaluation
					// under a fresh completion attempt.
					run.context.completion_attempt = run
						.context
						.completion_attempt
						.checked_add(1)
						.ok_or_else(|| {
							Error::Conflict("Completion attempt limit reached".into())
						})?;
					run.context.final_completion = None;
					run.context.final_settlement = None;
					run.context.task_outcome = None;
					run.context.goal_transcript = None;
					return self.restart_after_goal_edit(run, token).await;
				}
				return Err(error);
			}
		};
		let event = if message.failed() {
			run.state = RunState::Failed(TerminalState {});
			RunEventKind::Failed
		} else {
			run.state = RunState::Completed(TerminalState {});
			RunEventKind::Completed
		};
		run.context.final_completion = Some(Box::new(message));
		run.end_from_completion(None);
		run.context.goal_transcript = None;
		store.save_run(run, token, event).await
	}
}

/// The native model sees GoalFeedback via the context projection. A direct
/// seat or script needs the same data through its own input channel.
pub(super) fn feedback(run: &Run) -> Option<&str> {
	run.context.events().rev().find_map(|event| match event {
		ContextEvent::GoalFeedback {
			notice:
				GoalNotice::CompletionReviewChangesRequested { feedback }
				| GoalNotice::FoldVerificationFailed { details: feedback },
		} => Some(feedback.as_str()),
		_ => None,
	})
}
