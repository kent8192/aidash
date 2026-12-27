//! The host-derived differences between a Playbook and the Task Plan.
use super::*;
use crate::playbook::DepartureReport;
use crate::playbook::departures as compare;
use crate::registry::EntityRef;
use crate::topology::task_plan::{
	ActivePlan, Confirmation, Execution, PlanEntry, PlannedTask, TaskDependency, TaskPlan,
};
use crate::topology::{Participant, Topology};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

fn reference() -> EntityRef {
	EntityRef {
		id: "books".into(),
		version: "1.0.0".into(),
	}
}

fn active_plan(plan: &TaskPlan) -> ActivePlan {
	let entries = plan
		.tasks
		.iter()
		.map(|task| {
			let mut task = task.clone();
			for dependency in &mut task.dependencies {
				dependency.version = Some(Uuid::from_u128(1));
			}
			(
				task.id.clone(),
				PlanEntry {
					task,
					execution: Execution::Ready,
					stop_reason: None,
					replaced_by: None,
					retired: None,
					started_at: None,
					last_change_at: None,
				},
			)
		})
		.collect();
	ActivePlan {
		revision: 0,
		entries,
	}
}

fn reasons(key: &str) -> BTreeMap<String, String> {
	BTreeMap::from([(
		key.to_owned(),
		"The requester needs it this way.".to_owned(),
	)])
}

fn declared(keys: &[&str]) -> BTreeSet<String> {
	keys.iter().map(|key| (*key).to_owned()).collect()
}

fn plan_entry<'a>(active: &'a mut ActivePlan, task: &str) -> &'a mut PlannedTask {
	&mut active.entries.get_mut(task).expect("the plan Task").task
}

fn agent<'a>(active: &'a mut ActivePlan, task: &str, id: &str) -> &'a mut Participant {
	active
		.entries
		.get_mut(task)
		.expect("the plan Task")
		.task
		.topology
		.as_mut()
		.expect("the Task's team")
		.participants
		.iter_mut()
		.find(|participant| participant.id() == id)
		.expect("the participant")
}

#[test]
fn a_departure_serializes_as_the_plan_view_reads_it() {
	let playbook = decode(&full_playbook());
	let mut active = active_plan(&playbook.task_plan().expect("a full Playbook"));
	active.entries.remove("themes");
	let report = compare(
		&[(reference(), playbook)],
		&active,
		&declared(&["task_removed:books.themes"]),
		&reasons("task_removed:books.themes"),
	);
	let value = serde_json::to_value(&report).expect("the report serializes");
	let departure = &value["departures"][0];
	assert_eq!(departure["key"], "task_removed:books.themes");
	assert_eq!(departure["playbook"]["id"], "books");
	assert_eq!(departure["playbook"]["version"], "1.0.0");
	assert_eq!(departure["reason"], "The requester needs it this way.");
	assert!(departure["description"].is_string());
	assert!(value["seat_filled"].is_null(), "no Open Seat was filled");
}

#[test]
fn an_as_written_plan_that_matches_its_playbook_departs_in_no_way() {
	let playbook = decode(&full_playbook());
	let plan = playbook.task_plan().expect("a full Playbook");
	let report = compare(
		&[(reference(), playbook)],
		&active_plan(&plan),
		&BTreeSet::new(),
		&BTreeMap::new(),
	);
	assert_eq!(report, DepartureReport::default());
}

#[test]
fn a_plan_task_that_no_playbook_task_names_is_added() {
	let playbook = decode(&full_playbook());
	let mut active = active_plan(&playbook.task_plan().expect("a full Playbook"));
	active.entries.insert(
		"review".into(),
		PlanEntry {
			task: PlannedTask {
				id: "review".into(),
				parent: None,
				deliverable: "A review.".into(),
				completion_criteria: "The review is done.".into(),
				required_byproducts: Vec::new(),
				approvals: Vec::new(),
				duty_observation: None,
				topology: None,
				dependencies: Vec::new(),
				fold_verification: None,
			},
			execution: Execution::Ready,
			stop_reason: None,
			replaced_by: None,
			retired: None,
			started_at: None,
			last_change_at: None,
		},
	);
	let report = compare(
		&[(reference(), playbook)],
		&active,
		&BTreeSet::new(),
		&BTreeMap::new(),
	);
	assert_eq!(report.keys().collect::<Vec<_>>(), vec!["task_added:review"]);
	assert_eq!(report.departures[0].playbook, reference());
}

#[test]
fn a_declared_missing_task_is_removed_with_its_reason() {
	let playbook = decode(&full_playbook());
	let mut active = active_plan(&playbook.task_plan().expect("a full Playbook"));
	active.entries.remove("themes");
	let key = "task_removed:books.themes";

	let undeclared = compare(
		&[(reference(), playbook.clone())],
		&active,
		&BTreeSet::new(),
		&BTreeMap::new(),
	);
	assert_eq!(
		undeclared,
		DepartureReport::default(),
		"a Playbook Task that is not started is not a departure"
	);

	let report = compare(
		&[(reference(), playbook)],
		&active,
		&declared(&[key]),
		&reasons(key),
	);
	assert_eq!(report.keys().collect::<Vec<_>>(), vec![key]);
	assert_eq!(
		report.departures[0].reason.as_deref(),
		Some("The requester needs it this way.")
	);
}

#[test]
fn a_changed_deliverable_completion_criteria_parent_or_dependency_is_one_change() {
	for mutate in 0..4 {
		let playbook = decode(&full_playbook());
		let mut active = active_plan(&playbook.task_plan().expect("a full Playbook"));
		match mutate {
			0 => plan_entry(&mut active, "write").deliverable = "One Skill for every book.".into(),
			1 => {
				plan_entry(&mut active, "write").completion_criteria = "Every Skill passes.".into()
			}
			2 => plan_entry(&mut active, "write").parent = Some("themes".into()),
			_ => plan_entry(&mut active, "write")
				.dependencies
				.push(TaskDependency {
					producer: "themes".into(),
					result: "themes".into(),
					confirmed_by: Confirmation::Conductor,
					version: Some(Uuid::from_u128(1)),
					consumed_deliverables: vec![],
				}),
		}
		let report = compare(
			&[(reference(), playbook)],
			&active,
			&BTreeSet::new(),
			&BTreeMap::new(),
		);
		assert_eq!(
			report.keys().collect::<Vec<_>>(),
			vec!["task_changed:write"],
			"case {mutate}"
		);
	}
}

#[test]
fn an_exact_dependency_version_is_the_hosts_record_not_a_change() {
	let playbook = decode(&full_playbook());
	let plan = playbook.task_plan().expect("a full Playbook");
	let mut active = active_plan(&plan);
	active.entries.get_mut("themes").unwrap().task.dependencies[0].version =
		Some(Uuid::from_u128(9));
	assert_eq!(
		compare(
			&[(reference(), playbook)],
			&active,
			&BTreeSet::new(),
			&BTreeMap::new()
		),
		DepartureReport::default()
	);
}

#[test]
fn a_seat_the_plan_adds_or_drops_is_reported() {
	let playbook = decode(&full_playbook());
	let mut active = active_plan(&playbook.task_plan().expect("a full Playbook"));
	active
		.entries
		.get_mut("write")
		.unwrap()
		.task
		.topology
		.as_mut()
		.unwrap()
		.participants
		.push(Participant::Agent {
			agent: "extra-writer@1".into(),
			id: "extra".into(),
			why: "An extra hand.".into(),
			model: None,
		});
	let report = compare(
		&[(reference(), playbook.clone())],
		&active,
		&BTreeSet::new(),
		&BTreeMap::new(),
	);
	assert_eq!(
		report.keys().collect::<Vec<_>>(),
		vec!["seat_added:write/extra"]
	);

	let mut active = active_plan(&playbook.task_plan().expect("a full Playbook"));
	active
		.entries
		.get_mut("write")
		.unwrap()
		.task
		.topology
		.as_mut()
		.unwrap()
		.participants
		.retain(|participant| participant.id() != "checker");
	let report = compare(
		&[(reference(), playbook)],
		&active,
		&BTreeSet::new(),
		&BTreeMap::new(),
	);
	assert_eq!(
		report.keys().collect::<Vec<_>>(),
		vec!["seat_removed:write/checker"]
	);
}

#[test]
fn another_definition_replaces_a_recommended_seat_but_another_version_does_not() {
	let playbook = decode(&full_playbook());
	let mut active = active_plan(&playbook.task_plan().expect("a full Playbook"));
	match agent(&mut active, "write", "writer") {
		Participant::Agent { agent, .. } => *agent = "other-writer@3".into(),
		other => panic!("expected an Agent, got {other:?}"),
	}
	let report = compare(
		&[(reference(), playbook.clone())],
		&active,
		&BTreeSet::new(),
		&BTreeMap::new(),
	);
	assert_eq!(
		report.keys().collect::<Vec<_>>(),
		vec!["seat_replaced:write/writer"]
	);

	let mut active = active_plan(&playbook.task_plan().expect("a full Playbook"));
	match agent(&mut active, "write", "writer") {
		Participant::Agent { agent, .. } => *agent = "book-skill-writer@9".into(),
		other => panic!("expected an Agent, got {other:?}"),
	}
	assert_eq!(
		compare(
			&[(reference(), playbook)],
			&active,
			&BTreeSet::new(),
			&BTreeMap::new()
		),
		DepartureReport::default()
	);
}

#[test]
fn another_kind_replaces_a_recommended_seat() {
	let playbook = decode(&full_playbook());
	let mut active = active_plan(&playbook.task_plan().expect("a full Playbook"));
	let participants = &mut active
		.entries
		.get_mut("write")
		.unwrap()
		.task
		.topology
		.as_mut()
		.unwrap()
		.participants;
	let position = participants
		.iter()
		.position(|participant| participant.id() == "writer")
		.expect("the writer");
	participants[position] = Participant::ExternalAgent {
		external_agent: "book-skill-writer@1".into(),
		id: "writer".into(),
		why: "An External Agent writes.".into(),
		model: None,
	};
	let report = compare(
		&[(reference(), playbook)],
		&active,
		&BTreeSet::new(),
		&BTreeMap::new(),
	);
	assert_eq!(
		report.keys().collect::<Vec<_>>(),
		vec!["seat_replaced:write/writer"]
	);
}

#[rstest::rstest]
#[case::entry_point(|team: &mut Topology| team.entry_points = vec!["checker".into()])]
#[case::back_pass(|team: &mut Topology| team.threads[0].back[0].rounds = Some(4))]
#[case::queue_members(|team: &mut Topology| team.load_balancing[0].members.push("checker".into()))]
fn a_changed_team_structure_is_a_departure(#[case] change: fn(&mut Topology)) {
	let mut value = full_playbook();
	let team = &mut value["tasks"][0]["topology"];
	team["threads"][0]["pass"] = json!([["writer", "checker"], ["checker", "writer"]]);
	team["threads"][0]["back"] = json!([{"pair":["checker","writer"],"rounds":2}]);
	team["load_balancing"] = json!([{
		"queue":"books","members":["writer"],"completion_criteria":"Each book has a Skill.",
		"why":"One item per book."
	}]);
	let playbook = decode(&value);
	let mut active = active_plan(&playbook.task_plan().expect("a full Playbook"));
	let task = &mut active.entries.get_mut("write").unwrap().task;
	change(task.topology.as_mut().unwrap());
	let report = compare(
		&[(reference(), playbook)],
		&active,
		&BTreeSet::new(),
		&BTreeMap::new(),
	);
	assert_eq!(
		report.keys().collect::<Vec<_>>(),
		vec!["structure_changed:write"]
	);
}

#[test]
fn filling_an_open_seat_is_reported_apart_and_needs_no_reason() {
	let filled = decode(&full_playbook());
	let plan = filled.task_plan().expect("a full Playbook");
	let mut value = full_playbook();
	value["tasks"][0]["topology"]["participants"][0] = json!({
		"id": "writer",
		"kind": "any",
		"description": "Writes one Skill from one book.",
		"why": "Writes one Skill from one book."
	});
	let opened = decode(&value);
	let report = compare(
		&[(reference(), opened)],
		&active_plan(&plan),
		&BTreeSet::new(),
		&BTreeMap::new(),
	);
	assert!(report.departures.is_empty(), "{report:#?}");
	assert_eq!(report.seat_filled.len(), 1);
	assert_eq!(report.seat_filled[0].key, "seat_filled:write/writer");
	assert_eq!(report.seat_filled[0].definition, "book-skill-writer@1");
	assert_eq!(report.seat_filled[0].playbook, reference());
}

#[test]
fn left_as_written_is_a_departure_only_for_one_playbook() {
	let playbook = decode(&full_playbook());
	let plan = playbook.task_plan().expect("a full Playbook");
	let report = compare(
		&[(reference(), playbook.clone())],
		&active_plan(&plan),
		&declared(&["left_as_written"]),
		&reasons("left_as_written"),
	);
	assert_eq!(report.keys().collect::<Vec<_>>(), vec!["left_as_written"]);
	assert_eq!(
		report.departures[0].reason.as_deref(),
		Some("The requester needs it this way.")
	);

	let second = EntityRef {
		id: "consulting".into(),
		version: "2.0.0".into(),
	};
	let report = compare(
		&[(reference(), playbook.clone()), (second, playbook)],
		&active_plan(&plan),
		&declared(&["left_as_written"]),
		&BTreeMap::new(),
	);
	assert!(
		report.keys().all(|key| key != "left_as_written"),
		"as written needs exactly one Playbook"
	);
}

#[test]
fn several_playbooks_are_matched_by_their_qualified_task_ids() {
	let books = decode(&full_playbook());
	let mut consulting = decode(&playbook(vec![task(
		"diagnose",
		solo(agent_seat("consultant", "consultant@1")),
	)]));
	consulting.description = "Use for a consulting engagement.".into();
	let mut plan = books.task_plan().expect("a full Playbook");
	plan.tasks[0].id = "books.write".into();
	plan.tasks[1].id = "books.themes".into();
	plan.tasks[1].dependencies[0].producer = "books.write".into();
	let mut diagnose = consulting.task_plan().expect("one Task");
	diagnose.tasks[0].id = "consulting.diagnose".into();
	plan.tasks.push(diagnose.tasks.remove(0));
	let mut active = active_plan(&plan);
	assert_eq!(
		compare(
			&[
				(reference(), books.clone()),
				(
					EntityRef {
						id: "consulting".into(),
						version: "2.0.0".into(),
					},
					consulting.clone(),
				),
			],
			&active,
			&BTreeSet::new(),
			&BTreeMap::new()
		),
		DepartureReport::default()
	);

	active.entries.remove("books.themes");
	let report = compare(
		&[
			(reference(), books),
			(
				EntityRef {
					id: "consulting".into(),
					version: "2.0.0".into(),
				},
				consulting,
			),
		],
		&active,
		&declared(&["task_removed:books.themes"]),
		&BTreeMap::new(),
	);
	assert_eq!(
		report.keys().collect::<Vec<_>>(),
		vec!["task_removed:books.themes"]
	);
}

#[test]
fn only_a_matching_open_seat_needs_person_confirmation() {
	use crate::tool::conductor::{approval_summary, person_assignments};
	let mut book = full_playbook();
	book["tasks"][0]["topology"]["participants"][0] =
		json!({"id":"writer","kind":"any","description":"Writes.","why":"Writes."});
	let books = [(reference(), decode(&book))];
	let mut task =
		serde_json::to_value(&decode(&full_playbook()).task_plan().unwrap().tasks[0]).unwrap();
	task["id"] = json!("books.write");
	task["topology"]["participants"][0] =
		json!({"id":"writer","person":"alice","why":"Private context."});
	let document =
		json!({"revision":0,"operations":[{"operation":"append","task":task}]}).to_string();
	let mut people = person_assignments(&document, true);
	assert_eq!(people.len(), 1);
	assert!(crate::playbook::fills_open_seat(&books, &people[0]));
	people[0].task = Some("themes".into());
	assert!(!crate::playbook::fills_open_seat(&books, &people[0]));
	let summary = approval_summary(&json!({"document":document}));
	assert!(summary.contains("alice") && !summary.contains("Private context."));
}

#[test]
fn retiring_a_playbook_task_supplies_the_removal_reason_without_a_declaration() {
	let book = decode(&full_playbook());
	let mut plan = active_plan(&book.task_plan().unwrap());
	let reason = "The requester dropped this step.";
	let change = crate::topology::task_plan::Change {
		revision: plan.revision,
		operations: vec![crate::topology::task_plan::Operation::Replace {
			id: "themes".into(),
			reason: reason.into(),
			successor: None,
			invalidate_deliverables: vec![],
		}],
	};
	plan = plan.transition(change).unwrap().plan;
	let report = compare(
		&[(reference(), book)],
		&plan,
		&BTreeSet::new(),
		&BTreeMap::new(),
	);
	assert_eq!(
		report.keys().collect::<Vec<_>>(),
		vec!["task_removed:books.themes"]
	);
	assert_eq!(report.departures[0].reason.as_deref(), Some(reason));
}

#[test]
fn a_thread_team_reports_replacements_and_open_seats_without_a_plan() {
	let book = decode(&one_task());
	let mut team = book.single_topology().unwrap();
	let report = |book: &Playbook, team: &Topology, reasons: BTreeMap<String, String>| {
		thread_team_departures(&reference(), &book.tasks[0], team, &reasons)
	};
	assert!(report(&book, &team, BTreeMap::new()).departures.is_empty());
	let Participant::Agent { agent, .. } = &mut team.participants[0] else {
		panic!("Agent seat")
	};
	*agent = "reviewer@1".into();
	let key = "seat_replaced:main/worker";
	for reason in [None, Some("  ".to_string()), Some("字".repeat(501))] {
		let reasons = reason
			.map(|value| (key.to_string(), value))
			.into_iter()
			.collect();
		let errors = report(&book, &team, reasons).checked_reasons().unwrap_err();
		assert_eq!(errors[0].path, format!("/departure_reasons/{key}"));
	}
	let valid = BTreeMap::from([(key.to_owned(), "字".repeat(500))]);
	assert_eq!(
		report(&book, &team, valid.clone())
			.checked_reasons()
			.unwrap(),
		valid
	);
	let mut open = one_task();
	open["tasks"][0]["topology"]["participants"][0] =
		open_seat("worker", "any", "Check the result.");
	let filled = report(&decode(&open), &team, BTreeMap::new());
	assert!(filled.departures.is_empty());
	assert_eq!(filled.seat_filled[0].key, "seat_filled:main/worker");
	assert_eq!(filled.seat_filled[0].definition, "reviewer@1");
}

#[test]
fn changing_the_agent_on_the_same_node_replaces_the_recommendation() {
	let mut value = one_task();
	value["tasks"][0]["topology"]["participants"][0] = json!({
		"id": "worker", "kind": "node", "ref": "aidash://peer/brave-otter-k3m9q2xa",
		"agent": "reviewer", "why": "The peer reviews."
	});
	let book = decode(&value);
	let mut team = book.single_topology().unwrap();
	let key = "seat_replaced:main/worker";
	for (selection, replaced) in [
		(Some("reviewer@1.0.0"), false),
		(Some("writer"), true),
		(None, true),
	] {
		let previous = team.clone();
		let Participant::Node { agent, .. } = &mut team.participants[0] else {
			panic!("Node seat")
		};
		*agent = selection.map(str::to_owned);
		let mut carried = reasons(key);
		retain_team_reasons(&mut carried, "main", Some(&previous), Some(&team));
		assert!(!carried.contains_key(key));
		let report = thread_team_departures(&reference(), &book.tasks[0], &team, &carried);
		assert_eq!(report.keys().any(|k| k == key), replaced);
	}
}

#[test]
fn a_replacement_reason_belongs_to_the_selected_definition_not_the_seat_id() {
	let book = decode(&one_task());
	let task = &book.tasks[0];
	let mut team = book.single_topology().unwrap();
	let Participant::Agent { agent, .. } = &mut team.participants[0] else {
		panic!("Agent seat")
	};
	*agent = "reviewer@1".into();
	let key = "seat_replaced:main/worker";
	let previous = team.clone();
	let carry = |next: &Topology| {
		let mut stored =
			BTreeMap::from([(key.to_owned(), "The reviewer checks claims.".to_owned())]);
		retain_team_reasons(&mut stored, &task.id, Some(&previous), Some(next));
		thread_team_departures(&reference(), task, next, &stored).checked_reasons()
	};
	assert_eq!(carry(&team).unwrap()[key], "The reviewer checks claims.");
	for replacement in ["writer@1", "reviewer@2"] {
		let Participant::Agent { agent, .. } = &mut team.participants[0] else {
			panic!("Agent seat")
		};
		*agent = replacement.into();
		assert_eq!(
			carry(&team).unwrap_err()[0].path,
			format!("/departure_reasons/{key}")
		);
	}
}

#[test]
fn a_pinned_team_explains_a_replacement_with_the_changed_participants_why() {
	let book = decode(&one_task());
	let original = book.single_topology().unwrap();
	let mut new = original.clone();
	let Participant::Agent { agent, why, .. } = &mut new.participants[0] else {
		panic!("Agent seat")
	};
	*agent = "writer@1".into();
	*why = "The writer checks translation.".into();
	let mut report = thread_team_departures(&reference(), &book.tasks[0], &new, &BTreeMap::new());
	report.use_legacy_whys(Some(&original), &new);
	assert_eq!(
		report.checked_reasons().unwrap()["seat_replaced:main/worker"],
		"The writer checks translation."
	);
}
