use super::*;
use crate::task::{AgentRef, GoalText, Leave, NewTask, RunKind, Task, TaskLimits, WaitReason};
use chrono::Duration;

const START: DateTime<Utc> = DateTime::UNIX_EPOCH;
const LEASE: Duration = Duration::minutes(1);

pub(super) fn running_run(id: u128) -> TaskRun {
	let (task, _) = Task::start(
		NewTask {
			id: Uuid::from_u128(100).into(),
			workspace_id: Uuid::from_u128(200).into(),
			requester: Uuid::from_u128(300).into(),
			title: "Read a book".into(),
			goal: GoalText::parse("Read all pages.").unwrap(),
			limits: TaskLimits::default(),
			duty_event_id: None,
		},
		START,
	)
	.unwrap();
	let mut run = TaskRun::ready(
		Uuid::from_u128(id).into(),
		&task,
		RunKind::Participant,
		AgentRef {
			agent_id: "reader".into(),
			agent_version: "1.0.0".into(),
		},
		START,
	);
	run.acquire("first", LEASE, START).unwrap();
	run
}

#[test]
fn a_pause_keeps_the_archive_and_every_terminal_transition_reclaims_it() {
	let mut run = running_run(1);
	let authority = run.authority();
	let saved = Uuid::from_u128(7);
	run.checkpoint_scratch(&authority, saved, START).unwrap();
	let space = run.scratch_space(&authority, START).unwrap();
	run.leave(&authority, Leave::Wait(WaitReason::HumanQuestion), START)
		.unwrap();
	assert!(run.scratch_to_delete().is_none());
	assert_eq!(run.scratch_checkpoint_id, Some(saved));
	assert!(run.scratch_space(&authority, START).is_err());
	run.resume(START).unwrap();
	let fresh = run.acquire("second", LEASE, START).unwrap();
	assert_eq!(run.scratch_space(&fresh, START).unwrap(), space);
	for leave in [
		Some(Leave::Done),
		Some(Leave::Retire),
		Some(Leave::Failed),
		None,
	] {
		let mut ended = run.clone();
		if let Some(leave) = leave {
			ended.leave(&fresh, leave, START).unwrap();
		} else {
			ended.stop();
		}
		assert_eq!(ended.scratch_to_delete(), Some(space));
		assert_eq!(ended.scratch_checkpoint_id, None);
		assert!(
			ended
				.restore_scratch(&fresh, Some(saved), false, START)
				.is_err()
		);
	}
}
