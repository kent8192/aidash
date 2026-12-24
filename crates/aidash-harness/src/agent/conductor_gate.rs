//! Waits the Card Writer verifies before they commit (ADR 0240 §6, §2).
//!
//! A Conductor's wait or completion is evaluated against its Card's Conductor
//! Request ledger and Card-wide wait graph in the transaction that saves it.
//! A refused turn end comes back to the model as Goal feedback; the second
//! refusal over the same open requests pauses the Run with a Run-owned
//! Intervention. A Participant waiting on its own Conductor Request parks
//! only while the reply has not reached it.
use super::enter_task_wait;
use aidash_application::{
	Error, Result,
	ports::execution::{ConductorReplyGate, ExecutionHome, ExecutionStore, GatedSave, WaitGate},
};
use aidash_domain::{
	Run, RunState, TeamWaitCause, ThinkingState, ToolContinuation,
	conductor_request::{ConductorRefusals, ConductorRequestId},
	conductor_wait::{AbandoningWait, ConductorWaitDenial},
	context::{ContextEvent, EvidenceItem},
	run_state::{RunEvent, RunEventKind, RunSlot, StepObservation, TaskWaitEntry, machine},
};
use serde_json::json;
use uuid::Uuid;

/// Whether `run` is a Conductor Run, whose waits the Card Writer verifies.
pub(super) fn is_conductor(run: &Run) -> bool {
	run.agent_id == aidash_domain::tool::conductor::ID
}

/// The Tasks a suspending tool result hands the Card's work to.
pub(super) fn awaited_tasks(continuation: &ToolContinuation) -> Vec<Uuid> {
	match continuation {
		ToolContinuation::AwaitTeam(TeamWaitCause::Handoff { tasks, wait_tasks }) => {
			wait_tasks.as_ref().unwrap_or(tasks).clone()
		}
		ToolContinuation::AwaitSingleHandoff { task_id } => vec![*task_id],
		_ => Vec::new(),
	}
}

/// The gate of a thread wait a tool result asks for, if the Card Writer
/// verifies it.
pub(super) fn thread_wait_gate(run: &Run, continuation: &ToolContinuation) -> Option<WaitGate> {
	let wait = match continuation {
		ToolContinuation::AwaitConductorRequest { request } => {
			return Some(WaitGate::Participant { request: *request });
		}
		_ if !is_conductor(run) => return None,
		ToolContinuation::AwaitTaskWait { .. } => AbandoningWait::TaskWait,
		ToolContinuation::AwaitSingleHandoff { .. } => AbandoningWait::HandoffWait,
		ToolContinuation::AwaitTeam(_) => AbandoningWait::TeamWait,
		ToolContinuation::Continue
		| ToolContinuation::AwaitApproval { .. }
		| ToolContinuation::AwaitHuman { .. }
		| ToolContinuation::AwaitOperation { .. } => return None,
	};
	Some(WaitGate::ConductorAbandon {
		wait,
		tasks: awaited_tasks(continuation),
	})
}

/// Enter a Conductor's turn-end wait through the Card Writer's gate. A
/// refused wait leaves the Run thinking with the refusal as Goal feedback.
/// The caller has recorded the Model Turn and counted its step.
///
/// A hand-over or a team the Run still remembers may have ended since it last
/// looked. Then the Run forgets that wait and thinks once more with what came
/// back, so its next turn end is judged as a completion.
pub(super) async fn conductor_turn_end_wait(
	outside: &mut aidash_application::OutsideTx,
	home: &dyn ExecutionHome,
	store: &dyn ExecutionStore,
	run: &mut Run,
	token: Uuid,
	entry: TaskWaitEntry,
	tasks: &[Uuid],
) -> Result<()> {
	let before = run.clone();
	// A permitted wait ends a streak of refused turn ends.
	run.recovery.conductor_refusals = None;
	let event = enter_task_wait(run, entry)?;
	let gate = WaitGate::ConductorAbandon {
		wait: AbandoningWait::TaskWait,
		tasks: tasks.to_vec(),
	};
	match store
		.save_gated_wait(outside, run, token, event, gate)
		.await?
	{
		GatedSave::Saved => Ok(()),
		GatedSave::Denied(denial) => {
			*run = before;
			let remembered = run.recovery.team_wait || run.recovery.handoff_task.is_some();
			if remembered && denial.nothing_out() {
				end_stale_wait(outside, home, store, run, token).await
			} else {
				refuse_turn_end(store, run, token, &denial).await
			}
		}
		GatedSave::Resume { .. } => Err(Error::Internal(
			"a Conductor wait was answered as a Participant wait".into(),
		)),
	}
}

/// Forget a hand-over and a team that are no longer out.
async fn end_stale_wait(
	outside: &mut aidash_application::OutsideTx,
	home: &dyn ExecutionHome,
	store: &dyn ExecutionStore,
	run: &mut Run,
	token: Uuid,
) -> Result<()> {
	run.recovery.team_wait = false;
	run.recovery.team_tasks.clear();
	run.recovery.conductor_refusals = None;
	// The end of the hand-over was never read as a wake, so its answer goes
	// with this turn.
	if let Some(child) = run.recovery.handoff_task.take()
		&& let Some(answer) = home.handoff_answer(outside, child).await?
	{
		run.context.push(ContextEvent::Evidence {
			items: vec![EvidenceItem::new(
				"thread_events",
				None,
				false,
				json!([{"kind":"work_return","task_id":child,"answer":answer}]),
			)],
		});
	}
	run.context.push(ContextEvent::GoalFeedback {
		instruction: "Nothing you were waiting for is still out. Read what came back, then start the work that is left or give your final answer.".into(),
	});
	run.state = RunState::Thinking(ThinkingState::default());
	store
		.save_run(run, token, RunEventKind::ConductorWaitRefused)
		.await
}

/// Wait again after a wake that changed nothing. A Conductor's wait goes
/// through the Card Writer's gate: `Some(denial)` means nothing was saved and
/// the Run wakes instead, since something only it can move is waiting.
pub(super) async fn save_reentry(
	outside: &mut aidash_application::OutsideTx,
	store: &dyn ExecutionStore,
	run: &mut Run,
	token: Uuid,
	event: RunEventKind,
) -> Result<Option<Box<ConductorWaitDenial>>> {
	if !is_conductor(run) {
		store.save_run(run, token, event).await?;
		return Ok(None);
	}
	let tasks: Vec<Uuid> = run
		.recovery
		.handoff_task
		.into_iter()
		.chain(run.recovery.team_tasks.iter().copied())
		.collect();
	let wait = if run.recovery.team_wait {
		AbandoningWait::TeamWait
	} else if run.recovery.handoff_task.is_some() {
		AbandoningWait::HandoffWait
	} else {
		AbandoningWait::TaskWait
	};
	let gate = WaitGate::ConductorAbandon { wait, tasks };
	match store
		.save_gated_wait(outside, run, token, event, gate)
		.await?
	{
		GatedSave::Saved => Ok(None),
		GatedSave::Denied(denial) => Ok(Some(denial)),
		GatedSave::Resume { .. } => Err(Error::Internal(
			"a Conductor wait was answered as a Participant wait".into(),
		)),
	}
}

/// Undo a refused wait re-entry: the Run wakes as it was, told why.
pub(super) fn wake_refused(run: &mut Run, before: Run, denial: &ConductorWaitDenial) {
	*run = before;
	run.context.push(ContextEvent::GoalFeedback {
		instruction: denial.goal_feedback(),
	});
}

/// Tell the Conductor why it may not end its turn yet. The second refusal
/// over the same open requests pauses the Run and opens a Run-owned
/// Intervention instead of asking the model again.
pub(super) async fn refuse_turn_end(
	store: &dyn ExecutionStore,
	run: &mut Run,
	token: Uuid,
	denial: &ConductorWaitDenial,
) -> Result<()> {
	let escalate = ConductorRefusals::record(
		&mut run.recovery.conductor_refusals,
		denial.open_requests().to_vec(),
	);
	run.context.push(ContextEvent::GoalFeedback {
		instruction: denial.goal_feedback(),
	});
	run.state = RunState::Thinking(ThinkingState::default());
	let event = if escalate {
		let transition = machine::next(
			RunSlot::from_run(run),
			RunEvent::Observed(StepObservation::ConductorRequestsUnresolved {
				detail: denial.message(),
			}),
			chrono::Utc::now(),
		)?;
		transition.slot.apply_to_run(run);
		transition.effects.event_kind
	} else {
		RunEventKind::ConductorWaitRefused
	};
	store.save_run(run, token, event).await
}

/// What a Participant parked on its Conductor Request does when it wakes.
pub(super) enum ReplyWake {
	/// The reply reached this Run's inputs, or the request closed.
	Resume(Option<String>),
	/// Parked again; the caller returns.
	Parked,
}

/// A Participant parked on `request` woke. It goes on once its reply is in
/// its readable inputs or the request closed; otherwise `park` parks it again
/// with no model call.
pub(super) async fn participant_reply_wake(
	outside: &mut aidash_application::OutsideTx,
	store: &dyn ExecutionStore,
	run: &mut Run,
	token: Uuid,
	request: ConductorRequestId,
	park: impl FnOnce(&mut Run) -> Result<RunEventKind>,
) -> Result<ReplyWake> {
	match store.conductor_reply(outside, run, request).await? {
		ConductorReplyGate::Resume => {
			run.recovery.conductor_request = None;
			Ok(ReplyWake::Resume(None))
		}
		ConductorReplyGate::Closed { note } => {
			run.recovery.conductor_request = None;
			Ok(ReplyWake::Resume(Some(note)))
		}
		ConductorReplyGate::Wait { .. } => {
			let before = run.clone();
			let event = park(run)?;
			match store
				.save_gated_wait(
					outside,
					run,
					token,
					event,
					WaitGate::Participant { request },
				)
				.await?
			{
				GatedSave::Saved => Ok(ReplyWake::Parked),
				// The reply landed between the check and the park.
				GatedSave::Resume { note } => {
					*run = before;
					run.recovery.conductor_request = None;
					Ok(ReplyWake::Resume(Some(note)))
				}
				GatedSave::Denied(_) => Err(Error::Internal(
					"a Participant wait was answered as a Conductor wait".into(),
				)),
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn a_handoff_awaits_the_tasks_it_narrows_to() {
		let (a, b) = (Uuid::from_u128(1), Uuid::from_u128(2));
		let team = ToolContinuation::AwaitTeam(TeamWaitCause::Handoff {
			tasks: vec![a, b],
			wait_tasks: Some(vec![b]),
		});
		assert_eq!(awaited_tasks(&team), vec![b]);
		assert_eq!(
			awaited_tasks(&ToolContinuation::AwaitSingleHandoff { task_id: a }),
			vec![a]
		);
		assert!(awaited_tasks(&ToolContinuation::Continue).is_empty());
	}
}
