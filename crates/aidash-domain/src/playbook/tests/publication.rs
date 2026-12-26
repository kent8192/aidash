//! The rules that stand between a Playbook and its publication (#1499).
use super::*;
use crate::registry::EntityRef;
use crate::topology::Violation;
use serde_json::json;

fn dependencies(ids: &[&str]) -> Vec<EntityRef> {
	ids.iter()
		.map(|id| EntityRef {
			id: (*id).to_owned(),
			version: "1.0.0".to_owned(),
		})
		.collect()
}

fn codes(violations: &[Violation]) -> Vec<&str> {
	violations.iter().map(|violation| violation.code).collect()
}

#[test]
fn publication_starts_from_the_document_rules() {
	// Check 1: the document decodes and is within limits.
	let mut value = one_task();
	value["description"] = json!("x".repeat(MAX_DESCRIPTION_CHARS + 1));
	let violations = decode(&value).publication_violations(|_| false, &[]);
	assert!(codes(&violations).contains(&"description_length"));

	// Check 2: every Task's team passes Topology validation.
	let mut value = one_task();
	value["tasks"][0]["topology"]["exit_points"] = json!(["ghost"]);
	let violations = decode(&value).publication_violations(|_| false, &[]);
	assert!(
		violations
			.iter()
			.any(|violation| violation.code == "unknown_participant"
				&& violation.path.starts_with("/tasks/main/topology")),
		"{violations:#?}"
	);

	// Check 3: dependencies name existing Tasks and form no cycle.
	let mut value = full_playbook();
	value["tasks"][0]["dependencies"] = json!([
		{"producer": "themes", "result": "themes", "confirmed_by": "conductor"}
	]);
	let violations = decode(&value).publication_violations(|_| false, &[]);
	assert!(codes(&violations).contains(&"task_dependency_cycle"));
}

#[test]
fn a_person_or_node_seat_must_be_an_open_seat() {
	for kind in ["person", "node"] {
		let mut value = one_task();
		value["tasks"][0]["topology"]["participants"] = json!([
			agent_seat("worker", "book-skill-writer@1"),
			{
				"id": "approver",
				"kind": kind,
				"ref": if kind == "person" { "requester" } else { "aidash://peer/brave-otter-k3m9q2xa" },
				"description": "Approves the result.",
				"why": "A person or peer Node approves."
			}
		]);

		value["tasks"][0]["topology"]["entry_points"] = json!(["worker"]);
		value["tasks"][0]["topology"]["exit_points"] = json!(["approver"]);
		value["tasks"][0]["topology"]["threads"] = json!([{
			"id": "handoff",
			"participants": ["worker", "approver"],
			"writers": ["worker", "approver"],
			"ask": [],
			"pass": [["worker", "approver"]],
			"why": "The result is passed for approval."
		}]);
		let violations = decode(&value).publication_violations(|_| false, &[]);
		assert!(
			violations.iter().any(|violation| {
				violation.code == "person_or_node_seat_filled"
					&& violation.path == "/tasks/main/topology/participants/approver/ref"
			}),
			"{kind}: {violations:#?}"
		);
	}
}

#[test]
fn an_open_node_seat_cannot_publish_a_private_agent() {
	let mut value = one_task();
	let mut seat = open_seat("worker", "node", "Check the result.");
	seat["agent"] = json!("private-reviewer@1.0.0");
	value["tasks"][0]["topology"]["participants"][0] = seat;
	let violations = decode(&value).publication_violations(|_| true, &[]);
	has(
		&violations,
		Rule::Form,
		"node_agent_not_applicable",
		"/tasks/main/topology/participants/worker/agent",
	);
}

#[test]
fn a_recommended_agent_must_be_built_in_or_a_declared_dependency() {
	let mut value = one_task();
	value["tasks"][0]["topology"]["participants"][0]["ref"] = json!("my-writer@1.0.0");
	let playbook = decode(&value);
	let violations = playbook.publication_violations(|_| false, &[]);
	assert!(
		violations
			.iter()
			.any(|violation| violation.code == "missing_agent_dependency"
				&& violation.path == "/tasks/main/topology/participants/worker/ref"),
		"{violations:#?}"
	);

	let mut other = dependencies(&["my-writer"]);
	other[0].version = "2.0.0".into();
	assert!(
		codes(&playbook.publication_violations(|_| false, &other))
			.contains(&"missing_agent_dependency")
	);
	assert!(
		!codes(&playbook.publication_violations(|_| false, &dependencies(&["my-writer"])))
			.contains(&"missing_agent_dependency")
	);
	assert!(
		!codes(&playbook.publication_violations(|id| id == "my-writer", &[]))
			.contains(&"missing_agent_dependency")
	);
}

#[test]
fn an_external_agent_an_open_seat_and_a_built_in_add_no_dependency() {
	let mut value = one_task();
	value["tasks"][0]["topology"]["participants"] = json!([
		{
			"id": "external",
			"kind": "external_agent",
			"ref": "claude-code@1.0.0",
			"harness": "claude_code",
			"description": "Runs Claude Code.",
			"why": "The work needs Claude Code."
		},
		{
			"id": "open",
			"kind": "any",
			"description": "Reads the source.",
			"why": "The requester fills this seat."
		}
	]);

	value["tasks"][0]["topology"]["entry_points"] = json!(["external"]);
	value["tasks"][0]["topology"]["exit_points"] = json!(["open"]);
	value["tasks"][0]["topology"]["threads"] = json!([{
		"id": "handoff",
		"participants": ["external", "open"],
		"writers": ["external", "open"],
		"ask": [],
		"pass": [["external", "open"]],
		"why": "Work is passed on."
	}]);
	let playbook = decode(&value);
	let violations = playbook.publication_violations(|_| false, &[]);
	assert!(
		!codes(&violations).contains(&"missing_agent_dependency"),
		"{violations:#?}"
	);

	let mut value = one_task();
	value["tasks"][0]["topology"]["participants"][0]["ref"] = json!("builtin-writer@1");
	assert!(
		!codes(&decode(&value).publication_violations(|id| id == "builtin-writer", &[]))
			.contains(&"missing_agent_dependency")
	);
}

#[test]
fn a_published_playbook_declares_no_queue_source_and_no_concurrency_ceiling() {
	let mut value = one_task();
	value["tasks"][0]["topology"]["load_balancing"] = json!([{
		"queue": "books", "members": ["worker"],
		"source": {"items": ["one-book"]},
		"scaling": {"mode": "dynamic", "max_concurrency": 4},
		"completion_criteria": "Each book becomes a Skill.",
		"why": "One item per book."
	}]);
	let violations = decode(&value).publication_violations(|_| false, &[]);
	assert!(codes(&violations).contains(&"playbook_queue_source"));
	assert!(codes(&violations).contains(&"person_sets_max_concurrency"));
}

#[test]
fn a_publishable_playbook_has_no_violations() {
	let playbook = decode(&full_playbook());
	assert!(
		playbook.publication_violations(|_| true, &[]).is_empty(),
		"{:#?}",
		playbook.publication_violations(|_| true, &[])
	);
}

/// A Task whose team works with one Duty.
fn with_duty(duty: serde_json::Value) -> serde_json::Value {
	let mut value = one_task();
	value["tasks"][0]["topology"]["duties"] = json!([duty]);
	value
}

fn standing_duty(chosen: Option<&str>) -> serde_json::Value {
	let mut duty = json!({
		"kind": "standing",
		"id": "inbox",
		"why": "Mail starts the next step.",
		"description": "Watches the publisher's inbox.",
		"wait": {"condition": "A mail arrives."}
	});
	if let Some(chosen) = chosen {
		duty["duty"] = json!(chosen);
	}
	duty
}

#[test]
fn a_published_playbook_leaves_its_standing_duties_open() {
	let open = decode(&with_duty(standing_duty(None)));
	assert!(open.publication_violations(|_| true, &[]).is_empty());
	let filled = decode(&with_duty(standing_duty(Some(
		"6f6f5b0e-5a37-4a4b-9a55-0d2f5a1f6a11",
	))));
	has(
		&filled.publication_violations(|_| true, &[]),
		Rule::NamedEntities,
		"standing_duty_filled",
		"/tasks/main/topology/duties/inbox/duty",
	);
}

#[test]
fn what_a_duty_seat_names_must_be_available_to_the_installer() {
	let playbook = decode(&with_duty(json!({
		"kind": "seat",
		"id": "release",
		"why": "The release appears later.",
		"duty": {
			"title": "Watch the release",
			"mission": "Report the archive.",
			"watcher": {"every_seconds": 300},
			"watcher_tool": "release-feed@1.0.0",
			"agent": {"id": "release-checker", "version": "1.0.0"}
		}
	})));
	let built_in = |id: &str| id == "book-skill-writer";
	let violations = playbook.publication_violations(built_in, &[]);
	for field in ["duty/agent", "duty/watcher_tool"] {
		has(
			&violations,
			Rule::NamedEntities,
			"missing_duty_dependency",
			&format!("/tasks/main/topology/duties/release/{field}"),
		);
	}
	let declared = dependencies(&["release-checker", "release-feed"]);
	assert!(
		playbook
			.publication_violations(built_in, &declared)
			.is_empty()
	);
}

#[test]
fn no_two_duties_of_a_playbook_share_a_choice_key() {
	assert_eq!(duty_key("main", "inbox"), "main/inbox");
	assert_eq!(duty_key("a/b", "c"), "a~1b/c");
	assert_eq!(duty_key("a", "b/c"), "a/b~1c");
	assert_eq!(duty_key("a~1b", "c"), "a~01b/c");
}

#[test]
fn an_open_standing_duty_is_chosen_before_the_playbook_runs_as_written() {
	let chosen = uuid::Uuid::from_u128(7);
	let mut playbook = decode(&with_duty(standing_duty(None)));
	assert_eq!(
		playbook.open_duties(),
		[("main".to_owned(), "inbox".to_owned())]
	);
	assert!(playbook.single_topology().is_none());
	assert!(codes(&playbook.task_plan().unwrap_err()).contains(&"open_standing_duty"));

	let wrong = [("main/other".to_owned(), chosen)].into();
	assert_eq!(
		codes(&playbook.choose_duties(&wrong).unwrap_err()),
		["no_open_standing_duty"]
	);
	let right = [(duty_key("main", "inbox"), chosen)].into();
	playbook.choose_duties(&right).unwrap();
	assert!(playbook.open_duties().is_empty());
	let team = playbook.single_topology().unwrap();
	assert!(matches!(
		&team.duties[0],
		crate::topology::DocumentDuty::Standing { duty: Some(duty), .. } if *duty == chosen
	));
	// What the Playbook names itself is never replaced.
	assert!(playbook.choose_duties(&right).is_err());
}
