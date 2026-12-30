use super::*;
use crate::digest::raw_hex_sha256;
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
fn a_vanished_volume_recovers_from_its_newest_verified_copy() {
	let mut run = running_run(1);
	let mut peer = running_run(2);
	let digest = |step| raw_hex_sha256(&[step]);
	let save = |run: &mut TaskRun, step: u8| {
		run.checkpoint_scratch(
			&run.authority(),
			Uuid::from_u128(step.into()),
			step.into(),
			&digest(step),
			START + Duration::seconds(step.into()),
		)
		.unwrap()
	};
	let first = save(&mut run, 1);
	let intact = save(&mut run, 3);
	let damaged = save(&mut run, 4);
	let missing = save(&mut run, 5);
	let other = save(&mut peer, 6);

	// The Pod disappeared. The recorded tip no longer has an archive, and the
	// preceding one no longer matches the bytes that were written.
	let mut resumed: TaskRun = serde_json::from_value(serde_json::to_value(run).unwrap()).unwrap();
	assert_eq!(resumed.scratch_checkpoint_id, Some(missing.id));
	let now = START + LEASE;
	let authority = resumed.acquire("replacement", LEASE, now).unwrap();
	let recovered = resumed
		.restore_scratch(
			&authority,
			6,
			[
				(&other, digest(6).as_str()),
				(&intact, digest(3).as_str()),
				(&first, digest(1).as_str()),
				(&damaged, raw_hex_sha256(b"damaged").as_str()),
			],
			now,
		)
		.unwrap();
	assert_eq!(recovered, Some(intact.id));
	assert_eq!(resumed.scratch_checkpoint_id, Some(intact.id));
	assert!(resumed.scratch_gap_detected);
}

#[test]
fn a_pause_keeps_the_archive_and_every_terminal_transition_reclaims_it() {
	let mut run = running_run(1);
	let authority = run.authority();
	let saved = run
		.checkpoint_scratch(
			&authority,
			Uuid::from_u128(7),
			1,
			&raw_hex_sha256(b"books"),
			START,
		)
		.unwrap();
	run.leave(&authority, Leave::Wait(WaitReason::HumanQuestion), START)
		.unwrap();
	assert!(run.scratch_to_delete().is_none());
	assert_eq!(run.scratch_checkpoint_id, Some(saved.id));
	assert!(run.scratch_space(&authority, START).is_err());
	run.resume(START).unwrap();
	let fresh = run.acquire("second", LEASE, START).unwrap();
	assert_eq!(run.scratch_space(&fresh, START).unwrap(), saved.space);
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
		assert_eq!(ended.scratch_to_delete(), Some(saved.space));
		assert_eq!(ended.scratch_checkpoint_id, None);
		assert!(
			ended
				.restore_scratch(&fresh, 1, [(&saved, saved.sha256.as_str())], START)
				.is_err()
		);
	}
}
