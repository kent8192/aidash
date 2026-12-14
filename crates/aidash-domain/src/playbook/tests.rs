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
fn the_contract_example_decodes_and_keeps_what_it_says() {
	let playbook = decode(&contract_example());
	assert_eq!(playbook.tasks.len(), 2);
	assert_eq!(playbook.inputs.len(), 1);
	assert_eq!(playbook.inputs[0].name, "books");
	assert_eq!(playbook.tasks[0].id, "write");
	assert_eq!(
		playbook.tasks[0].seats()[0].r#ref.as_deref(),
		Some("book-skill-writer")
	);
	assert_eq!(playbook.tasks[0].seats()[1].kind, SeatKind::Any);
	assert_eq!(
		playbook.tasks[1].dependencies[0].confirmed_by,
		crate::topology::task_plan::Confirmation::Conductor
	);
	assert_eq!(
		playbook.open_seats(),
		vec![
			("write".to_owned(), "checker".to_owned()),
			("themes".to_owned(), "theme-writer".to_owned())
		]
	);
	assert_eq!(
		playbook
			.seat_instructions("write")
			.get("writer")
			.map(String::as_str),
		Some("Keep page markers. Front-load SKILL.md.")
	);
	assert!(playbook.seat_instructions("themes").is_empty());
	assert!(playbook.seat_instructions("no-such-task").is_empty());
	// Without a Thread from the writer, no work can reach the checker.
	let violations = playbook.violations();
	assert!(
		violations
			.iter()
			.any(|violation| violation.code == "unreachable"
				&& violation.path.starts_with("/tasks/write/topology"))
	);
	lacks(&violations, "unknown_participant");
}

#[test]
fn the_document_has_a_schema_that_accepts_the_contract_example_and_its_own_output() {
	let value = contract_example();
	let schema = serde_json::to_value(schemars::schema_for!(Playbook)).expect("a JSON schema");
	let validator = jsonschema::validator_for(&schema).expect("the derived schema is valid");
	assert!(
		validator.is_valid(&value),
		"{:#?}",
		validator.iter_errors(&value).collect::<Vec<_>>()
	);
	let playbook = decode(&value);
	let output = serde_json::to_value(&playbook).expect("the document serializes");
	assert!(validator.is_valid(&output), "{output:#}");
	assert!(Playbook::decode(&output.to_string()).is_ok());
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
fn inputs_are_bounded_and_each_name_and_description_is_bounded() {
	let mut value = one_task();
	value["inputs"] = json!(
		(0..MAX_INPUTS)
			.map(|index| json!({"name": format!("input-{index}"), "description": "A file."}))
			.collect::<Vec<_>>()
	);
	assert!(errors(&value).is_empty());
	value["inputs"] = json!(
		(0..=MAX_INPUTS)
			.map(|index| json!({"name": format!("input-{index}"), "description": "A file."}))
			.collect::<Vec<_>>()
	);
	has(&errors(&value), Rule::Form, "input_count", "/inputs");

	let mut value = one_task();
	value["inputs"] = json!([{
		"name": "n".repeat(MAX_INPUT_NAME_CHARS),
		"description": "d".repeat(MAX_INPUT_DESCRIPTION_CHARS)
	}]);
	assert!(errors(&value).is_empty());
	value["inputs"] = json!([{
		"name": "n".repeat(MAX_INPUT_NAME_CHARS + 1),
		"description": "d".repeat(MAX_INPUT_DESCRIPTION_CHARS + 1)
	}]);
	let violations = errors(&value);
	has(
		&violations,
		Rule::Form,
		"input_name_length",
		"/inputs/0/name",
	);
	has(
		&violations,
		Rule::Form,
		"input_description_length",
		"/inputs/0/description",
	);
}

#[test]
fn there_are_one_to_thirty_two_tasks() {
	let mut value = one_task();
	value["tasks"] = json!([]);
	has(&errors(&value), Rule::Form, "task_count", "/tasks");

	let tasks: Vec<Value> = (0..MAX_TASKS)
		.map(|index| {
			task(
				&format!("t{index}"),
				solo(agent_seat("worker", "an-agent@1")),
			)
		})
		.collect();
	let mut value = playbook(tasks);
	assert!(errors(&value).is_empty());
	value["tasks"].as_array_mut().unwrap().push(task(
		"one-too-many",
		solo(agent_seat("worker", "an-agent@1")),
	));
	has(&errors(&value), Rule::Form, "task_count", "/tasks");
}

#[test]
fn the_document_is_at_most_one_mebibyte_of_json() {
	let value = one_task();
	let mut input = value.to_string();
	input.push_str(&" ".repeat(MAX_DOCUMENT_BYTES - input.len()));
	assert!(Playbook::decode(&input).is_ok());
	let oversized = " ".repeat(MAX_DOCUMENT_BYTES + 1);
	assert_eq!(
		Playbook::decode(&oversized).unwrap_err()[0].code,
		"document_size"
	);
}

#[test]
fn a_seat_states_its_description_its_why_and_its_instruction_within_their_limits() {
	let mut value = one_task();
	value["tasks"][0]["topology"]["participants"][0]["instruction"] =
		json!("i".repeat(MAX_SEAT_INSTRUCTION_CHARS));
	value["tasks"][0]["topology"]["participants"][0]["description"] =
		json!("d".repeat(MAX_SEAT_DESCRIPTION_CHARS));
	assert!(errors(&value).is_empty());

	value["tasks"][0]["topology"]["participants"][0]["instruction"] =
		json!("i".repeat(MAX_SEAT_INSTRUCTION_CHARS + 1));
	value["tasks"][0]["topology"]["participants"][0]["description"] =
		json!("d".repeat(MAX_SEAT_DESCRIPTION_CHARS + 1));
	let violations = errors(&value);
	has(
		&violations,
		Rule::Form,
		"seat_instruction_length",
		"/tasks/main/topology/participants/worker/instruction",
	);
	has(
		&violations,
		Rule::Form,
		"seat_description_length",
		"/tasks/main/topology/participants/worker/description",
	);

	let mut value = one_task();
	value["tasks"][0]["topology"]["participants"][0]["why"] = json!("w".repeat(MAX_SEAT_WHY_CHARS));
	assert!(errors(&value).is_empty());
	value["tasks"][0]["topology"]["participants"][0]["why"] =
		json!("w".repeat(MAX_SEAT_WHY_CHARS + 1));
	has(
		&errors(&value),
		Rule::Form,
		"why_length",
		"/tasks/main/topology/participants/worker/why",
	);
}

#[test]
fn an_open_seat_must_say_what_it_does() {
	let mut value = one_task();
	value["tasks"][0]["topology"]["participants"][0] = open_seat(
		"worker",
		"agent",
		"Reads one book and writes one Skill for it.",
	);
	assert!(errors(&value).is_empty());

	value["tasks"][0]["topology"]["participants"][0]
		.as_object_mut()
		.unwrap()
		.remove("description");
	has(
		&errors(&value),
		Rule::Form,
		"seat_description_required",
		"/tasks/main/topology/participants/worker/description",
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
fn a_person_or_node_recommendation_is_its_subject_or_address() {
	let mut value = one_task();
	value["tasks"][0]["topology"]["participants"][0] = json!({
		"id": "worker",
		"kind": "node",
		"ref": "aidash://peer/brave-otter-k3m9q2xa",
		"description": "The peer Node runs the work.",
		"why": "The work belongs to the peer Node."
	});
	lacks(&errors(&value), "seat_ref_form");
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
fn a_named_remote_agent_requires_a_filled_node_seat_and_a_valid_reference() {
	let mut value = one_task();
	value["tasks"][0]["topology"]["participants"][0]["agent"] = json!("reviewer");
	let path = "/tasks/main/topology/participants/worker/agent";
	has(
		&errors(&value),
		Rule::Form,
		"node_agent_not_applicable",
		path,
	);
	let seat = &mut value["tasks"][0]["topology"]["participants"][0];
	seat["kind"] = json!("node");
	seat["ref"] = json!("aidash://peer/brave-otter-k3m9q2xa");
	seat["agent"] = json!("reviewer@");
	has(&errors(&value), Rule::Form, "invalid_agent_reference", path);
}

#[test]
fn a_duplicate_seat_id_is_reported_at_the_seat() {
	let mut value = one_task();
	value["tasks"][0]["topology"] = json!({
		"participants": [
			agent_seat("worker", "a@1"),
			agent_seat("worker", "b@1")
		],
		"threads": [],
		"entry_points": ["worker"],
		"exit_points": ["worker"],
		"why_entry_exit": "The seat receives and returns."
	});
	has(
		&errors(&value),
		Rule::Form,
		"duplicate_id",
		"/tasks/main/topology/participants/worker/id",
	);
}

#[test]
fn an_unknown_field_is_refused_at_every_level() {
	for (path, mutate) in [
		("/extra", 0),
		("/tasks/main/extra", 1),
		("/tasks/main/topology/participants/worker/extra", 2),
	] {
		let mut value = one_task();
		match mutate {
			0 => value["extra"] = json!(true),
			1 => value["tasks"][0]["extra"] = json!(true),
			_ => value["tasks"][0]["topology"]["participants"][0]["extra"] = json!(true),
		}
		let violations = decode_error(&value);
		has(&violations, Rule::Form, "unknown_field", path);
	}
}

#[test]
fn a_seat_cannot_name_a_secret() {
	// A seat has no `secrets` field, so the closed document refuses one. This
	// is what publication check 5's Secret part rests on.
	let mut value = one_task();
	value["tasks"][0]["topology"]["participants"][0]["secrets"] = json!(["anthropic_api_key"]);
	let violations = decode_error(&value);
	has(
		&violations,
		Rule::Form,
		"unknown_field",
		"/tasks/main/topology/participants/worker/secrets",
	);
}

#[test]
fn a_bad_thread_is_reported_under_its_task() {
	let mut value = playbook(vec![task(
		"write",
		chain(
			vec![
				agent_seat("writer", "book-skill-writer@1"),
				agent_seat("checker", "skill-checker@1"),
			],
			&["writer", "checker", "ghost"],
		),
	)]);
	// The chain names a Participant the team lacks; keep the Thread and points
	// consistent so that the only team violation is the unknown name.
	value["tasks"][0]["topology"]["entry_points"] = json!(["writer"]);
	value["tasks"][0]["topology"]["exit_points"] = json!(["ghost"]);
	let violations = errors(&value);
	has(
		&violations,
		Rule::Form,
		"unknown_participant",
		"/tasks/write/topology/threads/0/participants/2",
	);
}

#[test]
fn a_parent_must_name_a_task_and_form_no_cycle() {
	let mut value = playbook(vec![
		task("first", solo(agent_seat("worker", "a@1"))),
		task("second", solo(agent_seat("worker", "a@1"))),
	]);
	value["tasks"][0]["parent"] = json!("second");
	value["tasks"][1]["parent"] = json!("first");
	has(
		&errors(&value),
		Rule::Cycles,
		"task_parent_cycle",
		"/tasks/first",
	);

	let mut value = playbook(vec![task("first", solo(agent_seat("worker", "a@1")))]);
	value["tasks"][0]["parent"] = json!("ghost");
	has(
		&errors(&value),
		Rule::Form,
		"unknown_task_parent",
		"/tasks/first/parent",
	);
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
