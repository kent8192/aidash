//! From a Playbook document to a Task Plan, a saved-Topology team, or a
//! one-Task Playbook carried over from a saved Topology.
use super::*;
use crate::topology::task_plan::{ActivePlan, Change, Confirmation, Execution, Operation};
use serde_json::json;
use uuid::Uuid;

#[test]
fn task_plan_fails_once_per_open_seat() {
	let playbook = decode(&contract_example());
	let violations = playbook.task_plan().unwrap_err();
	assert_eq!(violations.len(), 2, "{violations:#?}");
	assert_eq!(
		violations
			.iter()
			.map(|violation| (violation.code, violation.path.as_str()))
			.collect::<Vec<_>>(),
		vec![
			("open_seat", "/tasks/write/topology/participants/checker"),
			(
				"open_seat",
				"/tasks/themes/topology/participants/theme-writer"
			)
		]
	);
}

#[test]
fn a_full_playbook_becomes_a_task_plan_the_host_can_append() {
	let playbook = decode(&full_playbook());
	assert!(
		playbook.violations().is_empty(),
		"{:#?}",
		playbook.violations()
	);
	let plan = playbook
		.task_plan()
		.expect("a full Playbook has a Task Plan");
	assert_eq!(plan.tasks.len(), 2);
	let write = plan.tasks[0].clone();
	assert_eq!(write.id, "write");
	assert_eq!(
		write
			.topology
			.as_ref()
			.expect("the Task keeps its team")
			.participants
			.iter()
			.map(|participant| participant.id())
			.collect::<Vec<_>>(),
		vec!["writer", "checker"]
	);
	assert!(write.dependencies.is_empty());
	let mut themes = plan.tasks[1].clone();
	assert_eq!(themes.dependencies[0].confirmed_by, Confirmation::Conductor);
	assert_eq!(
		themes.dependencies[0].result, "book-skills",
		"the Task waits for the result it declares"
	);
	assert!(
		themes.dependencies[0].version.is_none(),
		"the host fills the confirmed version"
	);
	themes.dependencies[0].version = Some(Uuid::from_u128(1));

	let first = ActivePlan::default()
		.transition(Change {
			revision: 0,
			operations: vec![Operation::Append { task: write }],
		})
		.expect("the first Task appends");
	assert_eq!(
		first.admit,
		std::collections::BTreeSet::from(["write".into()])
	);
	let mut running = first.plan;
	running
		.entries
		.get_mut("write")
		.expect("the first Task")
		.execution = Execution::Running;
	let second = running
		.transition(Change {
			revision: 1,
			operations: vec![Operation::Append { task: themes }],
		})
		.expect("the dependent Task appends once its result is confirmed");
	assert_eq!(
		second.admit,
		std::collections::BTreeSet::from(["themes".into()])
	);
}

#[test]
fn a_seat_keeps_its_id_why_and_model_and_drops_what_the_team_does_not_need() {
	let mut value = one_task();
	value["tasks"][0]["topology"]["participants"][0] = json!({
		"id": "worker",
		"kind": "agent",
		"ref": "book-skill-writer@2",
		"harness": null,
		"description": "Writes one Skill from one book.",
		"why": "One book per Skill.",
		"model": "some-model",
		"instruction": "Keep page markers."
	});
	let playbook = decode(&value);
	let plan = playbook.task_plan().expect("the seat is filled");
	let participant = &plan.tasks[0]
		.topology
		.as_ref()
		.expect("the team")
		.participants[0];
	assert_eq!(participant.id(), "worker");
	assert_eq!(participant.why(), "One book per Skill.");
	assert_eq!(participant.model(), Some("some-model"));
	match participant {
		crate::topology::Participant::Agent { agent, .. } => {
			assert_eq!(
				agent, "book-skill-writer@2",
				"the version is copied as written"
			)
		}
		other => panic!("expected an Agent seat, got {other:?}"),
	}
}

#[test]
fn single_topology_needs_one_unparented_task_without_dependencies_or_open_seats() {
	let one = decode(&one_task());
	let topology = one.single_topology().expect("one Task");
	assert_eq!(topology.participants.len(), 1);
	assert_eq!(topology.participants[0].id(), "worker");
	assert_eq!(topology.entry_points, vec!["worker".to_owned()]);

	let full = decode(&full_playbook());
	assert!(full.single_topology().is_none(), "two Tasks");

	let mut value = one_task();
	value["tasks"][0]["topology"]["participants"][0] =
		open_seat("worker", "agent", "Writes one Skill from one book.");
	let open = decode(&value);
	assert!(open.single_topology().is_none(), "an Open Seat");

	let mut value = one_task();
	value["tasks"][0]["parent"] = json!("elsewhere");
	let parented = decode(&value);
	assert!(parented.single_topology().is_none(), "a parent");
}

fn saved_team() -> serde_json::Value {
	json!({
		"participants": [
			{"id": "author", "agent": "writer@1", "why": "Writes the report."},
			{"id": "reviewer", "agent": "reviewer@2", "why": "Reviews it."}
		],
		"shape": {"chain": ["author", "reviewer"], "why": "A review follows the writing."},
		"threads": [{
			"id": "handoff",
			"participants": ["author", "reviewer"],
			"writers": ["author", "reviewer"],
			"ask": [],
			"pass": [["author", "reviewer"]],
			"why": "Work is passed to the reviewer."
		}],
		"entry_points": ["author"],
		"exit_points": ["reviewer"],
		"why_entry_exit": "Work enters at the author and leaves after the review."
	})
}

#[test]
fn from_topology_round_trips_a_saved_team() {
	let value = saved_team();
	let topology: crate::topology::Topology =
		serde_json::from_value(value.clone()).expect("the fixture is a Topology");
	let playbook = Playbook::from_topology(&topology, "A saved team for writing a report.");
	assert_eq!(playbook.description, "A saved team for writing a report.");
	assert_eq!(playbook.tasks.len(), 1);
	assert_eq!(playbook.tasks[0].id, "main");
	assert_eq!(playbook.tasks[0].parent, None);
	assert!(playbook.tasks[0].dependencies.is_empty());
	assert_eq!(playbook.tasks[0].seats().len(), 2);
	assert_eq!(
		playbook.tasks[0].seats()[0].r#ref.as_deref(),
		Some("writer@1")
	);
	assert!(
		playbook.violations().is_empty(),
		"{:#?}",
		playbook.violations()
	);
	let single = playbook.single_topology().expect("one Task");
	assert_eq!(serde_json::to_value(&single).expect("a JSON team"), value);
}

#[test]
fn from_topology_uses_the_teams_own_reason_when_the_description_is_blank() {
	let topology: crate::topology::Topology =
		serde_json::from_value(saved_team()).expect("the fixture is a Topology");
	let playbook = Playbook::from_topology(&topology, "   ");
	assert_eq!(
		playbook.description,
		"Work enters at the author and leaves after the review."
	);
	assert_eq!(
		playbook.tasks[0].deliverable,
		"Work enters at the author and leaves after the review."
	);
}

#[test]
fn from_topology_drops_a_saved_work_queue_source() {
	let mut value = saved_team();
	value["load_balancing"] = json!([{
		"queue": "reports",
		"source": {"items": ["one-report"]},
		"scaling": {"mode": "dynamic"},
		"completion_criteria": "Each report is reviewed.",
		"why": "One item per report."
	}]);
	let topology: crate::topology::Topology =
		serde_json::from_value(value).expect("the fixture is a Topology");
	let playbook = Playbook::from_topology(&topology, "A saved team for writing reports.");
	assert_eq!(
		serde_json::to_value(&playbook.tasks[0].topology)
			.expect("a JSON team")
			.pointer("/load_balancing/0/source"),
		None,
		"a Playbook stores the declaration without its source"
	);
}
