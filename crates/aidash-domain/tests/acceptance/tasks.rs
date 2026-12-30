//! ADR 0283: equal peers on one Task.
use crate::fixtures::*;
use aidash_domain::Error;
use aidash_domain::agent_engine::AgentEngine;
use aidash_domain::budgets::Room;
use aidash_domain::digest::raw_hex_sha256;
use aidash_domain::external_agent::Harness;
use aidash_domain::message::BoardEntryKind;
use aidash_domain::message::{Message, NewMessage, board};
use aidash_domain::task::help::{
	Admission, Coalesced, HelpRefusal, HelpRequest, Next, next_after_leaving,
};
use aidash_domain::task::specialist::{
	NewSpecialist, Specialist, SpecialistRefusal, TaskResources, WorkingSet,
};
use aidash_domain::task::{
	Actor, GoalChange, GoalProposal, GoalText, Leave, MAX_CONCURRENCY, RunKind, RunPhase, Stall,
	Task, TaskLimits, TaskRefusal, TaskRun, TaskStatus, WaitReason,
};
use rstest::rstest;
use serde_json::{Value, json};

const ROOM: Room = Room {
	for_participants: true,
	for_judge: true,
};
const NO_ROOM: Room = Room {
	for_participants: false,
	for_judge: true,
};

/// Two contribute, one leaves, and the other finishes with the exact result already shared.
#[test]
fn domain_shared_task_lifecycle_tests() {
	let (task, goal) = task_with(TaskLimits::default());
	assert_eq!(task.status, TaskStatus::Active);
	assert_eq!((task.initial_participants, goal.revision.get()), (3, 1));
	let agents = task
		.first_participants(&[agent("reader"), agent("skeptic")])
		.unwrap();
	assert_eq!(agents, [agent("reader"), agent("skeptic"), agent("reader")]);

	let (mut first, first_authority) = working(&task, 1, at(0));
	let (second, second_authority) = working(&task, 2, at(0));
	let shared = publish(
		pages(0x30, 1, 6),
		None,
		&task,
		(&first, &first_authority),
		at(1),
	);
	let handover = Message::post(
		NewMessage {
			id: id(0x40),
			reply_to: None,
			board_kind: Some(BoardEntryKind::Handover),
			body: "Pages 1 to 6 are done.".into(),
			artifact_refs: vec![shared.reference()],
		},
		Actor::Run(&first, &first_authority),
		&task,
		None,
		std::slice::from_ref(&shared),
		at(1),
	)
	.unwrap();
	retire(&mut first, &first_authority, at(1));

	// The one who left can do nothing more; what it published stays in use.
	assert!(first.admits(&first_authority, at(1)).is_err());
	let entries = board(&[handover], &[], std::slice::from_ref(&shared), at(1));
	assert_eq!(entries[0].artifacts[0].reference, shared.reference());
	let rest = publish(
		pages(0x31, 7, 12),
		None,
		&task,
		(&second, &second_authority),
		at(1),
	);
	let whole = pages(0x32, 1, 12).completed_range.unwrap();
	assert!(whole.remaining("book@1", &[shared, rest]).is_empty());
}

#[test]
fn a_task_can_start_with_one_participant_and_never_with_none() {
	let alone = TaskLimits {
		initial_participants: 1,
		..TaskLimits::default()
	};
	let (task, _) = task_with(alone);
	assert_eq!(task.first_participants(&[agent("a")]).unwrap().len(), 1);
	assert!(
		TaskLimits {
			initial_participants: 0,
			..alone
		}
		.validate()
		.is_err()
	);
}

/// A Task may start small and grow, up to 1024 Runs at work at the same time.
#[rstest]
#[case::grows(1, 1024, true)]
#[case::all_at_once(1024, 1024, true)]
#[case::starts_with_too_many(1025, 1025, false)]
#[case::grows_too_far(3, 1025, false)]
#[case::less_room_than_it_starts_with(9, 8, false)]
fn a_task_has_room_for_its_first_participants_and_at_most_1024_runs(
	#[case] initial_participants: u16,
	#[case] max_concurrency: u16,
	#[case] valid: bool,
) {
	let limits = TaskLimits {
		initial_participants,
		max_concurrency,
		..TaskLimits::default()
	};
	assert_eq!(limits.validate().is_ok(), valid);
}

/// As at the start, more has to be left for work than what is kept for the judge.
#[test]
fn an_open_tasks_budget_changes_as_long_as_it_leaves_room_for_work() {
	let limits = TaskLimits {
		budget_limit_nanocredits: Some(1_000),
		judge_headroom_nanocredits: Some(300),
		..TaskLimits::default()
	};
	let (mut task, _) = task_with(limits);
	let before = task.clone();
	for too_low in [Some(300), Some(0), Some(-1)] {
		let at_the_start = TaskLimits {
			budget_limit_nanocredits: too_low,
			..limits
		};
		assert_eq!(
			task.update_budget_limit(too_low, at(1)).unwrap_err(),
			at_the_start.validate().unwrap_err()
		);
	}
	assert_eq!(task, before);

	for limit in [Some(301), Some(5_000), None] {
		task.update_budget_limit(limit, at(2)).unwrap();
		assert_eq!(task.budget_limit_nanocredits, limit);
	}
	assert_eq!(
		(task.judge_headroom_nanocredits, task.updated_at),
		(300, at(2))
	);

	task.stop(requester(), at(3)).unwrap();
	let too_late = task.update_budget_limit(Some(9_000), at(4)).unwrap_err();
	assert_eq!(refusal(too_late), TaskRefusal::Closed.into());
}

#[test]
fn only_the_requesters_consent_changes_the_goal() {
	let (mut task, goal) = task_with(TaskLimits::default());
	let text = GoalText::parse("Summarize all 12 pages in Japanese.").unwrap();
	let proposal = GoalProposal {
		task_id: task.id,
		base: goal.revision,
		text: text.clone(),
		proposed_by: id(1),
	};
	// Neither discussing it nor the Owner's word is the Requester's agreement.
	assert!(
		task.accept_proposal(&goal, owner(), proposal.clone(), at(1))
			.unwrap_err()
			.is_forbidden()
	);
	assert_eq!(task.current_goal_revision, goal.revision);

	let GoalChange::Revised(revised) = task
		.accept_proposal(&goal, requester(), proposal.clone(), at(1))
		.unwrap()
	else {
		panic!("another text is another Goal")
	};
	assert_eq!((revised.revision.get(), revised.text), (2, text));
	// A second click on the old proposal is about a Goal that is gone.
	assert!(
		task.accept_proposal(&goal, requester(), proposal, at(2))
			.is_err()
	);
}

#[test]
fn a_clarification_that_leaves_the_goal_alone_makes_no_revision() {
	let (mut task, goal) = task_with(TaskLimits::default());
	let same = GoalText::parse(format!("  {}\n", goal.text.as_str())).unwrap();
	assert_eq!(
		task.revise_goal(&goal, requester(), goal.revision, same, at(1))
			.unwrap(),
		GoalChange::Unchanged
	);
	assert_eq!(task.current_goal_revision, goal.revision);
}

/// Waiting for money never looks like waiting for an outside service.
#[rstest]
#[case::question(
	WaitReason::HumanQuestion,
	json!(["waiting_for_human", "human_question"])
)]
#[case::operation(
	WaitReason::ExternalOperation,
	json!(["waiting_for_operation", "external_operation"])
)]
#[case::consent(WaitReason::Consent, json!(["waiting_for_operation", "consent"]))]
#[case::money(WaitReason::Budget, json!(["waiting_for_operation", "budget"]))]
fn a_waiting_run_gives_its_slot_back_says_why_and_resumes_as_itself(
	#[case] reason: WaitReason,
	#[case] shown_as: Value,
) {
	let shown = |run: &TaskRun| {
		let run = serde_json::to_value(run).unwrap();
		json!([run["phase"], run["wait_reason"]])
	};
	let task = task();
	let (mut run, authority) = working(&task, 1, at(0));
	run.leave(&authority, Leave::Wait(reason), at(1)).unwrap();
	assert_eq!(shown(&run), shown_as);
	assert_eq!(run.lease_holder_worker_id, None);
	assert!(run.acquire("worker-2", LEASE, at(2)).is_err());

	run.resume(at(600)).unwrap();
	assert_eq!(shown(&run), json!(["ready", null]));
	let resumed = run.acquire("worker-2", LEASE, at(600)).unwrap();
	assert_eq!(resumed.run_id, authority.run_id);
	assert!(resumed.generation > authority.generation);
	assert!(run.admits(&authority, at(600)).is_err());
}

#[test]
fn a_run_that_no_longer_waits_has_no_reason_to() {
	let task = task();
	let (mut waiting, authority) = working(&task, 1, at(0));
	let for_money = Leave::Wait(WaitReason::Budget);
	waiting.leave(&authority, for_money, at(1)).unwrap();
	for end in [TaskRun::stop, TaskRun::wind_down] {
		let mut ended = waiting.clone();
		end(&mut ended);
		assert_eq!(ended.wait_reason, None);
	}
	// A stored Run whose wait was resolved without its reason being cleared.
	waiting.phase = RunPhase::Ready;
	waiting.acquire("worker-2", LEASE, at(2)).unwrap();
	assert_eq!(waiting.wait_reason, None);
}

#[test]
fn a_lost_worker_is_replaced_under_a_newer_generation_and_files_after_the_copy_are_reported_gone() {
	let task = task();
	let (mut run, lost) = working(&task, 1, at(0));
	assert!(run.acquire("worker-2", LEASE, at(1)).is_err());

	let digest = raw_hex_sha256(b"saved");
	let copy = run
		.checkpoint_scratch(&lost, id(7), 4, &digest, at(1))
		.unwrap();
	let taken = run.acquire("worker-2", LEASE, at(2)).unwrap();
	assert!(run.admits(&lost, at(2)).is_err());
	assert!(run.admits(&taken, at(2)).is_ok());
	assert!(
		run.checkpoint_scratch(&lost, id(8), 5, &digest, at(2))
			.is_err()
	);
	assert!(run.restore_scratch(&lost, 4, [], at(2)).is_err());
	assert_eq!(run.scratch_checkpoint_id, Some(copy.id));
	let archive = [(&copy, digest.as_str())];
	run.restore_scratch(&taken, 4, archive, at(2)).unwrap();
	assert!(!run.scratch_gap_detected);
	run.restore_scratch(&taken, 6, archive, at(3)).unwrap();
	assert!(run.scratch_gap_detected);
	assert_eq!(run.scratch_checkpoint_id, Some(copy.id));
	assert!(run.renew_lease(&taken, LEASE, at(4)).is_err(), "it ran out");
	assert!(run.restore_scratch(&taken, 6, archive, at(4)).is_err());
}

#[test]
fn a_new_run_never_inherits_the_files_of_the_one_it_replaces() {
	let task = task();
	let (mut first, authority) = working(&task, 1, at(0));
	let digest = raw_hex_sha256(b"private");
	let copy = first
		.checkpoint_scratch(&authority, id(7), 1, &digest, at(0))
		.unwrap();
	assert_eq!(first.scratch_to_delete(), None);
	retire(&mut first, &authority, at(1));
	assert_eq!(first.scratch_checkpoint_id, None);
	assert_eq!(first.scratch_to_delete(), Some(copy.space));
	assert!(first.scratch_space(&authority, at(1)).is_err());

	let mut second = TaskRun::ready(id(2), &task, RunKind::Participant, first.agent(), at(1));
	assert_eq!(second.scratch_checkpoint_id, None);
	let replacement = second.acquire("worker-2", LEASE, at(1)).unwrap();
	assert_ne!(
		second.scratch_space(&replacement, at(1)).unwrap(),
		copy.space
	);
	assert_eq!(
		second
			.restore_scratch(&replacement, 1, [(&copy, digest.as_str())], at(1))
			.unwrap(),
		None
	);
	assert!(second.scratch_gap_detected);
}

#[test]
fn a_stalled_run_is_warned_first_and_progress_answers_the_warning() {
	let task = task();
	let (mut run, authority) = working(&task, 1, at(0));
	assert_eq!(run.stall(at(14)), Stall::None);
	kept_alive(&mut run, &authority, at(15));
	assert_eq!(run.act_on_stall(at(15)), Stall::Warn);
	assert_eq!(run.act_on_stall(at(16)), Stall::None, "warned once");
	run.progressed(&authority, at(16)).unwrap();
	assert_eq!(run.stall(at(26)), Stall::None);

	kept_alive(&mut run, &authority, at(31));
	assert_eq!(run.act_on_stall(at(31)), Stall::Warn);
	assert_eq!(run.act_on_stall(at(41)), Stall::Reclaim);
	assert_eq!(run.phase, RunPhase::Retired);
}

fn help(task: &Task, n: u128, need: &str) -> HelpRequest {
	let (run, authority) = working(task, n, at(0));
	HelpRequest::new(task, &run, &authority, agent("reader"), need, at(0)).unwrap()
}

#[test]
fn the_same_need_brings_one_helper_whoever_asks_and_however_often() {
	let task = task();
	let mut open = vec![help(&task, 1, "Check the  tables")];
	assert_eq!(
		HelpRequest::coalesce(help(&task, 2, "check the tables"), &mut open),
		Coalesced::Existing(0)
	);
	assert_eq!(open[0].requested_by, [id(1), id(2)]);
	assert!(matches!(
		HelpRequest::coalesce(help(&task, 2, "Check the figures"), &mut open),
		Coalesced::New(_)
	));

	let joined = open[0].admit(&task, 2, ROOM, 1, id(9), at(1)).unwrap();
	assert!(matches!(joined, Admission::Joined(run) if run.id == id(9)));
	assert_eq!(
		open[0].admit(&task, 2, ROOM, 1, id(10), at(1)).unwrap(),
		Admission::Already(id(9))
	);
}

#[test]
fn help_needs_room_in_the_task_money_and_a_slot() {
	let task = task();
	let mut request = help(&task, 1, "Check the tables");
	let mut admit = |at_work, room, slots| request.admit(&task, at_work, room, slots, id(9), at(1));
	assert!(matches!(
		admit(task.max_concurrency, ROOM, 5),
		Err(Error::ToolRefused(_))
	));
	assert!(matches!(admit(1, NO_ROOM, 5), Err(Error::ToolRefused(_))));
	// It stays eligible and counts as demand until a Slot is free.
	assert_eq!(admit(1, ROOM, 0).unwrap(), Admission::WaitsForSlot);
	assert!(matches!(admit(1, ROOM, 1).unwrap(), Admission::Joined(_)));
}

#[test]
fn peers_join_until_1024_runs_are_at_work() {
	let (task, _) = task_with(TaskLimits {
		max_concurrency: MAX_CONCURRENCY,
		..TaskLimits::default()
	});
	let mut request = help(&task, 1, "Check the tables");
	let mut admit = |at_work| request.admit(&task, at_work, ROOM, 1, id(9), at(1));
	assert_eq!(
		refusal(admit(1024).unwrap_err()),
		HelpRefusal::AtConcurrencyLimit { limit: 1024 }.into()
	);
	assert!(matches!(admit(1023).unwrap(), Admission::Joined(_)));
}

#[test]
fn everyone_leaving_brings_bounded_reviews_and_then_a_question_never_success() {
	let mut task = task_with(TaskLimits {
		initial_participants: 1,
		max_all_retired_review_rounds: 2,
		..TaskLimits::default()
	})
	.0;
	let mut runs = Vec::new();
	for round in 0..3 {
		let (mut run, authority) = working(&task, 100 + round, at(0));
		assert_eq!(
			next_after_leaving(&task, &[run.clone()], &[], false, ROOM),
			Next::Nothing
		);
		retire(&mut run, &authority, at(0));
		runs.push(run);
		let next = next_after_leaving(&task, &runs, &[], false, ROOM);
		if round < 2 {
			assert_eq!(next, Next::Review { runs: 1 });
			// The count lives in the Task, so no restart or replacement resets it.
			task = serde_json::from_value(serde_json::to_value(&task).unwrap()).unwrap();
			task.begin_review(at(0)).unwrap();
		} else {
			assert_eq!(next, Next::AskRequester);
			assert!(task.begin_review(at(0)).is_err());
		}
	}
	assert_eq!(task.status, TaskStatus::Active);
	assert_eq!(
		next_after_leaving(
			&task_with(TaskLimits::default()).0,
			&runs,
			&[],
			false,
			NO_ROOM
		),
		Next::AwaitBudget
	);
}

#[test]
fn a_specialist_has_nothing_its_task_lacks_and_ends_with_it_unless_an_administrator_saves_it() {
	let task = task();
	let (run, authority) = working(&task, 1, at(0));
	let model = |n| AgentEngine::InternalModel { model_id: id(n) };
	let codex = |model: Option<&str>| AgentEngine::ExternalAcp {
		harness: Harness::Codex,
		model: model.map(str::to_owned),
		connection_id: None,
	};
	let uses = WorkingSet {
		skills: ["ocr@1".to_owned()].into(),
		..WorkingSet::default()
	};
	let mut available = TaskResources::default();
	available.add(model(0x60), uses.clone());
	available.add(codex(None), WorkingSet::default());
	let described = |engine, uses| NewSpecialist {
		agent: agent("table-reader"),
		name: "Table reader".into(),
		instructions: "Read tables.".into(),
		engine,
		uses,
	};
	let create = |new| Specialist::create(&task, &run, &authority, &available, new, at(1));
	// Another model of the same harness is another engine as well.
	for engine in [model(0x61), codex(Some("large"))] {
		let refused = create(described(engine, WorkingSet::default())).unwrap_err();
		assert_eq!(refusal(refused), SpecialistRefusal::EngineOutside.into());
	}
	for outside in [
		WorkingSet {
			skills: ["web@1".to_owned()].into(),
			..WorkingSet::default()
		},
		WorkingSet {
			plugins: ["mail@1".to_owned()].into(),
			..WorkingSet::default()
		},
		WorkingSet {
			connections: [id(0x50)].into(),
			..WorkingSet::default()
		},
	] {
		assert!(create(described(model(0x60), outside)).is_err());
	}
	let new = described(codex(None), uses);
	let specialist = create(new.clone()).unwrap();
	let mut later = task.clone();
	later.id = id(0x21);
	assert!(specialist.is_available_to(&task) && !specialist.is_available_to(&later));
	// The Tenant Registry is not every Member's to change.
	assert!(specialist.save(requester()).unwrap_err().is_forbidden());
	assert_eq!(specialist.save(owner()).unwrap(), new);
}

#[test]
fn a_stopped_task_takes_no_answer_and_only_its_requester_or_an_administrator_stops_it() {
	let mut task = task();
	assert!(task.stop(bystander(), at(1)).unwrap_err().is_forbidden());
	task.clone().stop(owner(), at(1)).unwrap();
	task.stop(requester(), at(1)).unwrap();
	assert!(task.ask_requester(at(2)).is_err());
	assert_eq!(task.status, TaskStatus::Stopped);
}
