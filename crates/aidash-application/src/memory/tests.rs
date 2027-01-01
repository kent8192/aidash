use super::*;
use crate::{coordination::WorkspaceState, test_support::participants, workspaces::Settings};
use aidash_domain::{
	budgets::{Charge, NewReservation, Payment, Purpose, Reserved},
	memory::dreaming::ReadNote,
	task::Leave,
};
use chrono::Duration;
use serde_json::json;
use std::sync::Arc;

/// The one Model of the Tenant.
fn set_model(state: &mut WorkspaceState, enabled: bool) {
	let registry = Arc::make_mut(&mut state.registry);
	let model = registry.models.values_mut().next().expect("a Model");
	model.enabled = enabled;
}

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
	let owner = state.tenant.owner_identity_id;
	let task = runs[0].task_id;
	state.stop_task(task, owner, now).unwrap();
	let outcome = state.tasks[&task].outcome().unwrap();
	assert_eq!(
		state.start_dreaming(task, now).unwrap(),
		Dreaming::DisabledOrOpen
	);
	set_model(&mut state, false);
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
	assert_eq!(
		state.start_dreaming(task, now).unwrap(),
		Dreaming::WaitsForModel
	);
	assert!(state.reservations.is_empty() && state.tasks[&task].dreaming_pending);
	set_model(&mut state, true);
	let Dreaming::Started(run) = state.start_dreaming(task, now).unwrap() else {
		panic!("Dreaming expected")
	};
	assert!(!state.tasks[&task].dreaming_pending);
	assert_eq!(
		state.start_dreaming(task, now).unwrap(),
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
		tenant_id: state.tenant.id,
		authority: auth,
		purpose: Purpose::Dreaming,
		request_digest: "0".repeat(64),
		payment: Payment::Metered,
	};
	assert!(matches!(
		state.reserve(new, now).unwrap(),
		Reserved::Fresh(_)
	));
	assert_eq!(state.reservations[&attempt_id].charge(), Charge::Pending);
	assert!(state.settle(attempt_id, Some(4), now).unwrap());
	assert_eq!(state.task_spending(task).spent_nanocredits, 0);
	assert_eq!(state.spending(now).spent_nanocredits, 4);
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
	let second = state
		.create_note(
			Principal::Person(owner),
			content("An independent observation"),
			None,
			now,
		)
		.unwrap();
	let conclusions=serde_json::from_value(json!([{"title":"Double check","text":"Check both observations","support":[0,1],"proposed_goal":"Check both invoices"}])).unwrap();
	state
		.synthesize(auth, &[(ids[0], 1), (second, 1)], conclusions, now)
		.unwrap();
	let proposal = *state
		.task(task)
		.unwrap()
		.discovery
		.proposals
		.keys()
		.next()
		.unwrap();
	assert!(state.pending_task(owner, task, proposal).is_ok());
	let cached = state
		.memory_lookup(Principal::Person(owner), &Lookup::default(), now)
		.unwrap();
	assert_eq!(cached.notes.len(), 3);
	state.delete_note(owner, ids[0], 1, now).unwrap();
	assert!(state.pending_task(owner, task, proposal).is_err());
	let remaining = state
		.recheck_lookup(Principal::Person(owner), cached, now)
		.unwrap();
	assert_eq!(remaining.notes.len(), 1);
	assert_eq!(remaining.notes[0].id, second);
	state.delete_note(owner, second, 1, now).unwrap();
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
	let owner = state.tenant.owner_identity_id;
	let source = runs[0].task_id;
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
	let Dreaming::Started(run) = state.start_dreaming(source, now).unwrap() else {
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

#[test]
fn mixed_queries_rank_a_tagged_customer_above_a_generic_match() {
	let now = DateTime::UNIX_EPOCH;
	let (mut state, runs) = participants(1, now);
	let owner = Principal::Person(state.tenant.owner_identity_id);
	let mut customer = content("山田商事（A社）への請求書には発注番号が必要");
	customer.tags.insert("invoice".into());
	let expected = state.create_note(owner, customer, None, now).unwrap();
	state
		.create_note(owner, content("B社への請求書 generic invoice"), None, now)
		.unwrap();
	for query in ["山田商事 INVOICE", "A社 invoice", "A社への請求書"] {
		let result = state
			.memory_lookup(
				Principal::Run(runs[0]),
				&Lookup {
					query: Some(query.into()),
					limit: Some(1),
					..Default::default()
				},
				now,
			)
			.unwrap();
		assert_eq!(result.notes[0].id, expected);
		assert!(result.has_more);
	}
}

#[test]
fn manual_terms_match_without_dreaming_and_recall_respects_withdrawal_and_room() {
	let now = DateTime::UNIX_EPOCH;
	let (mut state, runs) = participants(1, now);
	let owner = state.tenant.owner_identity_id;
	let key = state
		.create_note(
			Principal::Person(owner),
			content("山田商事への請求書"),
			None,
			now,
		)
		.unwrap();
	let query = Lookup {
		query: Some("invoice".into()),
		..Default::default()
	};
	assert!(
		state
			.memory_lookup(Principal::Run(runs[0]), &query, now)
			.unwrap()
			.notes
			.is_empty()
	);
	state
		.discovery_policy
		.equivalents
		.insert(("請求書".into(), "invoice".into()));
	let found = state
		.memory_lookup(Principal::Run(runs[0]), &query, now)
		.unwrap();
	assert_eq!(found.notes[0].id, key);
	state.task_mut(runs[0].task_id).unwrap().duty_input = Some(json!("山田商事 invoice"));
	assert!(state.recall(runs[0], 32, now).unwrap().is_none());
	let summary = state.recall(runs[0], 2500, now).unwrap().unwrap();
	assert!(summary.to_string().len() <= 2500);
	state.delete_note(owner, key, 1, now).unwrap();
	assert!(state.recall(runs[0], 2500, now).unwrap().is_none());
}

#[test]
fn independent_review_coalesces_manual_edits_without_selecting_a_requester() {
	let now = DateTime::UNIX_EPOCH;
	let (mut state, runs) = participants(1, now);
	let owner = state.tenant.owner_identity_id;
	let task = runs[0].task_id;
	state.stop_task(task, owner, now).unwrap();
	state.workspace.dreaming_enabled = true;
	let first = state
		.create_note(
			Principal::Person(owner),
			content("First invoice"),
			None,
			now,
		)
		.unwrap();
	state
		.create_note(
			Principal::Person(owner),
			content("Second invoice"),
			None,
			now,
		)
		.unwrap();
	state
		.edit_note(owner, first, 1, content("Updated invoice"), now)
		.unwrap();
	assert_eq!(state.tasks[&task].discovery.maintenance.len(), 1);
	assert!(
		state
			.acquire_next("worker", Duration::minutes(1), now)
			.unwrap()
			.is_none()
	);
	let later = now + Duration::seconds(11);
	let auth = state
		.acquire_next("worker", Duration::minutes(1), later)
		.unwrap()
		.unwrap();
	assert!(state.dreaming_inputs(auth, later).unwrap().is_empty());
	let sample: Vec<_> = state
		.learning_sample(auth, later)
		.unwrap()
		.iter()
		.map(|n| (n.id, n.revision))
		.collect();
	assert!(sample.contains(&(first, 2)));
	let conclusions=serde_json::from_value(json!([{"title":"Double check","text":"Check both observations","support":[0,1],"proposed_goal":"Check both invoices"}])).unwrap();
	state.synthesize(auth, &sample, conclusions, later).unwrap();
	assert_eq!(state.memory.len(), 3);
	assert!(state.tasks[&task].discovery.proposals.is_empty());
	state.stop_dreaming(later);
	assert!(state.admit(auth, later).is_err());
}
