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
