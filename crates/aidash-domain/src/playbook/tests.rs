//! The Playbook document, its limits, its seats and its Task graph.
mod differences;
mod plan;
mod publication;

use super::*;
use crate::topology::Rule;
use serde_json::{Value, json};

fn agent_seat(id: &str, reference: &str) -> Value {
	json!({"id": id, "kind": "agent", "ref": reference, "why": format!("{id} does the work.")})
}

fn open_seat(id: &str, kind: &str, description: &str) -> Value {
	json!({
		"id": id,
		"kind": kind,
		"description": description,
		"why": format!("{id} is filled from the Tenant's approved definitions.")
	})
}

/// A team of one seat, with no Thread.
fn solo(seat: Value) -> Value {
	let id = seat["id"].as_str().expect("a seat id").to_owned();
	json!({
		"participants": [seat],
		"threads": [],
		"entry_points": [id],
		"exit_points": [id],
		"why_entry_exit": "The seat receives the request and returns the result."
	})
}

/// A team whose seats pass work down a chain, through a shared Thread.
fn chain(seats: Vec<Value>, order: &[&str]) -> Value {
	let pass: Vec<Value> = order
		.windows(2)
		.map(|pair| json!([pair[0], pair[1]]))
		.collect();
	json!({
		"participants": seats,
		"threads": [{
			"id": "handoff",
			"participants": order,
			"writers": order,
			"ask": [],
			"pass": pass,
			"why": "Work is passed along the chain."
		}],
		"entry_points": [order[0]],
		"exit_points": [order[order.len() - 1]],
		"why_entry_exit": "Work enters at the first seat and leaves after the last."
	})
}

fn task(id: &str, team: Value) -> Value {
	json!({
		"id": id,
		"deliverable": format!("The {id} result."),
		"completion_criteria": format!("The {id} result passes its check."),
		"topology": team
	})
}

fn playbook(tasks: Vec<Value>) -> Value {
	json!({
		"description": "Use for turning scanned book PDFs into Skills.",
		"tasks": tasks
	})
}

/// A Playbook with one fully seated Task.
fn one_task() -> Value {
	playbook(vec![task(
		"main",
		solo(agent_seat("worker", "book-skill-writer@1")),
	)])
}

/// A Playbook with two fully seated Tasks, the second waiting for the first.
fn full_playbook() -> Value {
	json!({
		"description": "Use for turning scanned book PDFs into Skills.",
		"tasks": [
			{
				"id": "write",
				"deliverable": "One Skill per book.",
				"completion_criteria": "Every book in the input has a Skill folder that passes the check.",
				"topology": chain(
					vec![
						agent_seat("writer", "book-skill-writer@1"),
						agent_seat("checker", "skill-checker@1")
					],
					&["writer", "checker"]
				)
			},
			{
				"id": "themes",
				"deliverable": "One Skill per theme.",
				"completion_criteria": "Each theme Skill cites at least two book Skills.",
				"dependencies": [
					{"producer": "write", "result": "book-skills", "confirmed_by": "conductor"}
				],
				"topology": solo(agent_seat("theme-writer", "theme-skill-writer@1"))
			}
		]
	})
}

fn decode(value: &Value) -> Playbook {
	Playbook::decode(&value.to_string())
		.unwrap_or_else(|violations| panic!("the document decodes: {violations:#?}"))
}

fn errors(value: &Value) -> Vec<Violation> {
	match Playbook::decode(&value.to_string()) {
		Ok(playbook) => playbook.violations(),
		Err(violations) => violations,
	}
}

fn decode_error(value: &Value) -> Vec<Violation> {
	match Playbook::decode(&value.to_string()) {
		Ok(_) => panic!("the document must not decode: {value}"),
		Err(violations) => violations,
	}
}

fn has(errors: &[Violation], rule: Rule, code: &str, path: &str) {
	assert!(
		errors
			.iter()
			.any(|error| error.rule == rule && error.code == code && error.path == path),
		"expected {rule:?} {code} at {path}, got {errors:#?}"
	);
}

fn lacks(errors: &[Violation], code: &str) {
	assert!(
		errors.iter().all(|error| error.code != code),
		"did not expect {code}, got {errors:#?}"
	);
}

/// The document of contract section 1, with the `themes` team completed.
fn contract_example() -> Value {
	json!({
		"description": "Use for turning scanned book PDFs into Skills. The books are cleaned one by one, then ...",
		"inputs": [
			{"name": "books", "description": "The PDF files, one per book, in the Thread's files."}
		],
		"goal_example": "Every book has a Skill that passes skill_check, and each theme Skill cites its books.",
		"tasks": [
			{
				"id": "write",
				"deliverable": "One Skill per book.",
				"completion_criteria": "Every book in the input has a Skill folder that passes the check.",
				"topology": {
					"participants": [
						{
							"id": "writer",
							"kind": "agent",
							"ref": "book-skill-writer",
							"why": "Writes one Skill from one book.",
							"instruction": "Keep page markers. Front-load SKILL.md."
						},
						{
							"id": "checker",
							"kind": "any",
							"description": "Checks a Skill folder against the Skill format and reports each defect.",
							"why": "An independent check before the result returns."
						}
					],
					"threads": [],
					"entry_points": ["writer"],
					"exit_points": ["checker"],
					"why_entry_exit": "Work enters at the writer and leaves after the check."
				}
			},
			{
				"id": "themes",
				"deliverable": "One Skill per theme.",
				"completion_criteria": "Each theme Skill cites at least two book Skills.",
				"dependencies": [
					{"producer": "write", "result": "book-skills", "confirmed_by": "conductor"}
				],
				"topology": solo(open_seat(
					"theme-writer",
					"any",
					"Groups book Skills into themes and writes a Skill for each theme."
				))
			}
		]
	})
}

#[test]
fn from_topology_limits_the_description_and_keeps_the_task_deliverable() {
	let topology = decode(&one_task()).single_topology().unwrap();
	let description = "é".repeat(MAX_DESCRIPTION_CHARS + 1);
	let playbook = Playbook::from_topology(&topology, &description);

	assert_eq!(playbook.description.chars().count(), MAX_DESCRIPTION_CHARS);
	assert_eq!(playbook.tasks[0].deliverable, description);
	assert!(playbook.violations().is_empty());
}

#[test]
fn lengths_are_counted_in_characters_at_their_edges() {
	let mut value = one_task();
	value["description"] = json!("界".repeat(MAX_DESCRIPTION_CHARS));
	assert!(errors(&value).is_empty());
	value["description"] = json!("界".repeat(MAX_DESCRIPTION_CHARS + 1));
	has(
		&errors(&value),
		Rule::Form,
		"description_length",
		"/description",
	);
	value["description"] = json!("   ");
	has(
		&errors(&value),
		Rule::Form,
		"description_length",
		"/description",
	);

	let mut value = one_task();
	value["goal_example"] = json!("界".repeat(MAX_GOAL_EXAMPLE_CHARS));
	assert!(errors(&value).is_empty());
	value["goal_example"] = json!("界".repeat(MAX_GOAL_EXAMPLE_CHARS + 1));
	has(
		&errors(&value),
		Rule::Form,
		"goal_example_length",
		"/goal_example",
	);
}

#[test]
fn a_seat_kind_governs_its_harness_and_its_recommendation() {
	// `any` is an Open Seat, so it cannot name a definition.
	let mut value = one_task();
	value["tasks"][0]["topology"]["participants"][0] = json!({
		"id": "worker",
		"kind": "any",
		"ref": "some-agent@1",
		"description": "Reads one book.",
		"why": "An Agent or an External Agent may read the book."
	});
	has(
		&errors(&value),
		Rule::Form,
		"any_seat_filled",
		"/tasks/main/topology/participants/worker/ref",
	);

	// An `any` Open Seat may name a harness.
	let mut value = one_task();
	value["tasks"][0]["topology"]["participants"][0] = json!({
		"id": "worker",
		"kind": "any",
		"harness": "codex",
		"description": "Reads one book.",
		"why": "An Agent or an External Agent may read the book."
	});
	assert!(errors(&value).is_empty());

	// A person seat may not.
	let mut value = one_task();
	value["tasks"][0]["topology"]["participants"][0] = json!({
		"id": "worker",
		"kind": "person",
		"ref": "requester",
		"harness": "codex",
		"description": "Approves the result.",
		"why": "A person approves."
	});
	has(
		&errors(&value),
		Rule::Form,
		"harness_not_applicable",
		"/tasks/main/topology/participants/worker/harness",
	);

	// A model sits only on an Agent seat.
	let mut value = one_task();
	value["tasks"][0]["topology"]["participants"][0] = json!({
		"id": "worker",
		"kind": "person",
		"ref": "requester",
		"model": "some-model",
		"description": "Approves the result.",
		"why": "A person approves."
	});
	has(
		&errors(&value),
		Rule::Models,
		"model_not_applicable",
		"/tasks/main/topology/participants/worker/model",
	);
}

#[test]
fn a_recommendation_is_written_as_an_id_or_an_id_with_a_version() {
	for reference in ["@1", "agent@", "a@1@2"] {
		let mut value = one_task();
		value["tasks"][0]["topology"]["participants"][0]["ref"] = json!(reference);
		has(
			&errors(&value),
			Rule::Form,
			"seat_ref_form",
			"/tasks/main/topology/participants/worker/ref",
		);
	}
	let mut value = one_task();
	value["tasks"][0]["topology"]["participants"][0]["ref"] = json!(" ");
	has(
		&errors(&value),
		Rule::Form,
		"seat_ref_required",
		"/tasks/main/topology/participants/worker/ref",
	);
	for reference in ["agent", "agent@1.2.3", "agent@latest"] {
		let mut value = one_task();
		value["tasks"][0]["topology"]["participants"][0]["ref"] = json!(reference);
		lacks(&errors(&value), "seat_ref_form");
		lacks(&errors(&value), "seat_ref_required");
	}
}

#[test]
fn a_saved_node_selection_round_trips_through_a_playbook() {
	for agent in [None, Some("reviewer"), Some("reviewer@1.2.3")] {
		let mut member = json!({
			"id": "worker",
			"node": "aidash://peer/brave-otter-k3m9q2xa",
			"why": "The peer Node checks the work."
		});
		if let Some(agent) = agent {
			member["agent"] = json!(agent);
		}
		let topology = serde_json::from_value(solo(member.clone())).unwrap();
		let saved = serde_json::to_value(Playbook::from_topology(&topology, "Review.")).unwrap();
		let seat = &saved["tasks"][0]["topology"]["participants"][0];
		assert_eq!(seat["ref"], member["node"]);
		assert_eq!(seat.get("agent"), member.get("agent"));
		let restored = decode(&saved);
		assert!(
			restored.violations().is_empty(),
			"{:?}",
			restored.violations()
		);
		let applied = serde_json::to_value(restored.single_topology().unwrap()).unwrap();
		assert_eq!(applied["participants"][0], member);
	}
}

#[test]
fn a_producer_must_name_a_task_and_dependencies_form_no_cycle() {
	let mut value = playbook(vec![
		task("first", solo(agent_seat("worker", "a@1"))),
		task("second", solo(agent_seat("worker", "a@1"))),
	]);
	value["tasks"][0]["dependencies"] = json!([
		{"producer": "second", "result": "second report", "confirmed_by": "conductor"}
	]);
	value["tasks"][1]["dependencies"] = json!([
		{"producer": "first", "result": "first report", "confirmed_by": "conductor"}
	]);
	has(
		&errors(&value),
		Rule::Cycles,
		"task_dependency_cycle",
		"/tasks/first",
	);

	let mut value = playbook(vec![task("first", solo(agent_seat("worker", "a@1")))]);
	value["tasks"][0]["dependencies"] = json!([
		{"producer": "ghost", "result": "report", "confirmed_by": "conductor"}
	]);
	has(
		&errors(&value),
		Rule::Form,
		"unknown_task_producer",
		"/tasks/first/dependencies/0/producer",
	);
}

#[test]
fn a_playbook_declares_no_work_queue_source_and_no_concurrency_ceiling() {
	let mut value = one_task();
	value["tasks"][0]["topology"]["load_balancing"] = json!([{
		"queue": "books", "members": ["worker"],
		"source": {"items": ["one-book"]},
		"scaling": {"mode": "dynamic", "max_concurrency": 4, "why_limit": "A person set this."},
		"completion_criteria": "Each book becomes a Skill.",
		"why": "One item per book."
	}]);
	let violations = errors(&value);
	has(
		&violations,
		Rule::WorkQueues,
		"playbook_queue_source",
		"/tasks/main/topology/load_balancing/0/source",
	);
	has(
		&violations,
		Rule::WorkQueues,
		"person_sets_max_concurrency",
		"/tasks/main/topology/load_balancing/0/scaling/max_concurrency",
	);
	has(
		&violations,
		Rule::WorkQueues,
		"person_sets_max_concurrency",
		"/tasks/main/topology/load_balancing/0/scaling/why_limit",
	);
}

#[test]
fn playbook_start_order_combines_parent_and_required_results() {
	let mut value = playbook(vec![
		task("a", solo(agent_seat("worker", "a@1"))),
		task("b", solo(agent_seat("worker", "a@1"))),
	]);
	value["tasks"][0]["dependencies"] =
		json!([{"producer":"b","result":"report","confirmed_by":"conductor"}]);
	value["tasks"][1]["parent"] = json!("a");
	has(
		&errors(&value),
		Rule::Cycles,
		"task_start_cycle",
		"/tasks/a",
	);
}

#[test]
fn playbook_keeps_reusable_evidence_checks_and_refuses_concrete_input_pages() {
	let mut value = playbook(vec![task(
		"main",
		chain(
			vec![
				agent_seat("feeder", "feeder@1"),
				agent_seat("reader", "reader@1"),
				agent_seat("reviewer", "reviewer@1"),
				agent_seat("collector", "collector@1"),
			],
			&["feeder", "reader", "collector"],
		),
	)]);
	let team = &mut value["tasks"][0]["topology"];
	team["threads"] = json!([
		{"id":"feed","participants":["feeder","reader"],"writers":["feeder","reader"],"ask":[],"pass":[["feeder","reader"]],"why":"Feed the queue."},
		{"id":"collect","participants":["reader","collector"],"writers":["reader","collector"],"ask":[],"pass":[["reader","collector"]],"why":"Collect output."}
	]);
	team["threads"].as_array_mut().unwrap().push(json!({
		"id": "ask-review",
		"participants": ["reader", "reviewer"],
		"writers": ["reader", "reviewer"],
		"ask": [["reader", "reviewer"]],
		"pass": [],
		"why": "Reader asks reviewer to check the draft."
	}));
	team["load_balancing"] = json!([{
		"queue": "pages",
		"members": ["reader", "reviewer"],
		"completion_criteria": "Each page is transcribed and verified.",
		"why": "One item per page.",
		"evidence_requirements": [
			{"kind": "file", "path": "page.txt", "participant": "reader"},
			{"kind": "read_back", "path": "page.txt", "participant": "reader"},
			{"kind": "command", "command": "ocr-verify page.txt", "participant": "reviewer"},
			{"kind": "handoff", "from": "reader", "to": "reviewer", "operation": "ask"}
		]
	}]);
	assert!(errors(&value).is_empty(), "{:#?}", errors(&value));

	// Concrete input page checks cannot be hardcoded in a Playbook.
	for concrete in [
		json!({"kind": "page_image", "source": "books/secret.pdf", "page": 1, "participant": "reader"}),
		json!({"kind": "independent_reading", "source": "books/secret.pdf", "page": 1, "participants": ["reader", "reviewer"]}),
	] {
		let mut bad = value.clone();
		bad["tasks"][0]["topology"]["load_balancing"][0]["evidence_requirements"]
			.as_array_mut()
			.unwrap()
			.push(concrete);
		let violations = errors(&bad);
		has(
			&violations,
			Rule::WorkQueues,
			"playbook_concrete_evidence_input",
			"/tasks/main/topology/load_balancing/0/evidence_requirements/4",
		);
		assert!(
			decode(&bad)
				.publication_violations(|_| true, &[])
				.iter()
				.any(|v| v.code == "playbook_concrete_evidence_input")
		);
	}
}
