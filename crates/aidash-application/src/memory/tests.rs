use super::*;
use crate::{test_support::participants, workspaces::Settings};
use aidash_domain::{
	budgets::{NewReservation, Purpose, Reserved},
	memory::dreaming::ReadNote,
	task::Leave,
};
use chrono::Duration;
use serde_json::json;

fn content(text: &str) -> NoteContent {
	NoteContent {
		title: "Suggestion".into(),
		body: text.into(),
		tags: Default::default(),
	}
}

#[test]
fn dreaming_defers_then_bills_only_the_workspace_and_saves_only_supplied_facts() {
	let now = DateTime::UNIX_EPOCH;
	let (mut state, runs) = participants(1, now);
	let owner = state.workspace.owner_identity_id;
	let task = runs[0].task_id;
	let agent = state.tasks[&task].agents[0].clone();
	state.stop_task(task, owner, now).unwrap();
	let outcome = state.tasks[&task].outcome().unwrap();
	assert_eq!(
		state
			.start_dreaming(task, agent.clone(), true, 8, now)
			.unwrap(),
		Dreaming::DisabledOrOpen
	);
	state
		.change_settings(
			owner,
			Settings {
				monthly_budget_nanocredits: Some(Some(7)),
				dreaming_enabled: Some(true),
				..Default::default()
			},
			now,
		)
		.unwrap();
	assert_eq!(
		state
			.start_dreaming(task, agent.clone(), true, 8, now)
			.unwrap(),
		Dreaming::Deferred(Deferral::Budget)
	);
	assert_eq!(
		state
			.start_dreaming(task, agent.clone(), false, 7, now)
			.unwrap(),
		Dreaming::Deferred(Deferral::Model)
	);
	assert!(state.reservations.is_empty());
	let Dreaming::Started(run) = state
		.start_dreaming(task, agent.clone(), true, 7, now)
		.unwrap()
	else {
		panic!("Dreaming expected")
	};
	assert_eq!(
		state.start_dreaming(task, agent, true, 7, now).unwrap(),
		Dreaming::AlreadyScheduled(run)
	);
	let auth = state
		.acquire(task, run, "learner", Duration::minutes(1), now)
		.unwrap();
	let (sources, _): (Vec<_>, Vec<_>) = state
		.dreaming_inputs(auth, now)
		.unwrap()
		.into_iter()
		.unzip();
	let attempt_id = Uuid::new_v4().into();
	let new = NewReservation {
		attempt_id,
		authority: auth,
		purpose: Purpose::Dreaming,
		request_digest: "0".repeat(64),
		estimate_nanocredits: 7,
	};
	assert!(matches!(
		state.reserve(new, now).unwrap(),
		Reserved::Fresh(_)
	));
	assert_eq!(state.allowance(now).reserved_nanocredits, 7);
	assert!(state.settle(attempt_id, 4, now).unwrap());
	assert_eq!(
		state
			.task_allowance(&state.tasks[&task].task)
			.spent_nanocredits,
		0
	);
	assert_eq!(state.allowance(now).spent_nanocredits, 4);
	let extracted: Extraction = serde_json::from_value(json!({"facts":[
		{"title":"Tools","text":"Compare pages","kind":"experience","learning":"procedure","source":0},
		{"title":"Unbound","text":"Skip","kind":"world","learning":"fact","source":99}
	]}))
	.unwrap();
	let ids = state
		.save_extraction(auth, &sources, extracted.clone(), now)
		.unwrap();
	assert_eq!(ids.len(), 1);
	assert_eq!(
		state.memory[&ids[0]].source,
		Some(SourceItem::of_task(task))
	);
	state.delete_note(owner, ids[0], 1, now).unwrap();
	assert!(
		state
			.save_extraction(auth, &sources, extracted, now)
			.unwrap()
			.is_empty()
	);
	assert!(
		state
			.memory_lookup(Principal::Person(owner), &Lookup::default(), now)
			.unwrap()
			.notes
			.is_empty()
	);
	state.leave(auth, Leave::Done, now).unwrap();
	assert_eq!(state.tasks[&task].outcome(), Some(outcome));
	assert!(
		state
			.memory_lookup(Principal::Run(auth), &Lookup::default(), now)
			.is_err()
	);
}

#[test]
fn concurrent_edits_and_distinct_sources_are_fenced_at_synthesis() {
	let now = DateTime::UNIX_EPOCH;
	let (mut state, runs) = participants(1, now);
	let owner = state.workspace.owner_identity_id;
	let source = runs[0].task_id;
	let agent = state.tasks[&source].agents[0].clone();
	let one = state
		.create_note(Principal::Run(runs[0]), content("first"), None, now)
		.unwrap();
	let two = state
		.create_note(Principal::Run(runs[0]), content("second"), None, now)
		.unwrap();
	let manual = state
		.create_note(Principal::Person(owner), content("independent"), None, now)
		.unwrap();
	state.stop_task(source, owner, now).unwrap();
	state
		.change_settings(
			owner,
			Settings {
				dreaming_enabled: Some(true),
				..Default::default()
			},
			now,
		)
		.unwrap();
	let Dreaming::Started(run) = state.start_dreaming(source, agent, true, 1, now).unwrap() else {
		panic!("Dreaming expected")
	};
	let auth = state
		.acquire(source, run, "worker", Duration::minutes(1), now)
		.unwrap();
	let combine = |other, revision| Combination {
		read: vec![
			ReadNote { id: one, revision },
			ReadNote {
				id: other,
				revision: 1,
			},
		],
		content: content("merged"),
	};
	assert!(state.combine_notes(auth, combine(manual, 1), now).is_err());
	let cached = state
		.memory_lookup(Principal::Run(auth), &Lookup::default(), now)
		.unwrap();
	state
		.edit_note(owner, one, 1, content("corrected"), now)
		.unwrap();
	assert!(state.combine_notes(auth, combine(two, 1), now).is_err());
	state.delete_note(owner, two, 1, now).unwrap();
	assert!(state.combine_notes(auth, combine(two, 2), now).is_err());
	let current = state
		.recheck_lookup(Principal::Run(auth), cached, now)
		.unwrap();
	assert_eq!(current.notes.len(), 1);
	assert_eq!(current.notes[0].id, manual);
	assert_eq!(state.memory[&one].content.body, "corrected");
	assert!(state.memory[&two].deleted_at.is_some());
}
