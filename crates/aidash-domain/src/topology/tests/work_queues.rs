use super::work_queue::{MAX_LIMIT_REASON, QueueLimit};
use super::*;
use serde_json::json;

#[test]
fn slim_participants_reject_conductor_overrides_and_drafts() {
	for bad_field in [
		("role", json!("Override role")),
		("tools", json!(["file_read"])),
		("secrets", json!(["API_KEY"])),
	] {
		let mut doc = one();
		doc["participants"][0][bad_field.0] = bad_field.1;
		assert!(decode(&doc.to_string()).is_err(), "{}", bad_field.0);
	}
	// An Agent seat may name a model for an Agent without one (ADR 0192); the
	// host checks the Agent's own model. No other kind of seat may name one.
	let mut agent_model = one();
	agent_model["participants"][0]["model"] = json!("gpt@1.0.0");
	assert!(parse(&agent_model.to_string(), &STAGE_THREE).is_ok());
	let mut node_model = one();
	node_model["participants"][0] =
		json!({"id": "a", "node": "aidash://peer/acme", "model": "gpt@1.0.0", "why": "standard"});
	let violations = validate(&decode(&node_model.to_string()).unwrap(), &STAGE_THREE);
	assert!(
		violations.iter().any(|v| v.code == "model_not_applicable"),
		"{violations:?}"
	);
	let mut draft_doc = one();
	draft_doc["participants"][0] = json!({
		"id": "a",
		"draft": {"policy": "default", "instructions": "do work"},
		"why": "standard"
	});
	assert!(decode(&draft_doc.to_string()).is_err());
}

#[test]
fn queued_parallel_single_and_subgraph_validate_and_match_schema() {
	let parallel_single = json!({
		"participants": [
			{"id": "ocr", "agent": "ocr@1.0.0", "why": "Per-item document extraction"}
		],
		"shape": {
			"parallel": {
				"queue": "ingest-docs",
				"body": {"one": "ocr", "why": "Single document item"}
			},
			"why": "Process independent documents dynamically"
		},
		"threads": [],
		"entry_points": ["ocr"],
		"exit_points": ["ocr"],
		"why_entry_exit": "standard",
		"load_balancing": [
			{
				"queue": "ingest-docs",
				"source": {"glob": "docs/*.pdf"},
				"completion_criteria": "A verified extraction file exists for the document",
				"why": "Dynamic scaling across all received client files"
			}
		]
	});
	let doc = parse(&parallel_single.to_string(), &STAGE_THREE).unwrap();
	let schema = serde_json::to_value(schemars::schema_for!(Topology)).unwrap();
	assert!(
		jsonschema::validator_for(&schema)
			.unwrap()
			.is_valid(&parallel_single)
	);
	let slots = team::queued_slots(&doc);
	assert_eq!(slots.len(), 1);
	assert_eq!(slots[0].queue, "ingest-docs");
	assert!(slots[0].members.contains("ocr"));
}

#[test]
fn star_spoke_subgraph_with_external_agent_validates_and_restricts_enqueue() {
	let consulting = json!({
		"participants": [
			{"id": "hub", "agent": "engagement-manager@1.0.0", "why": "Issue framing and integration"},
			{"id": "slide_author", "external_agent": "claude-code-slides@1.0.0", "why": "Chapter slide authoring"},
			{"id": "fact_checker", "agent": "fact-checker@1.0.0", "why": "Independent figure verification"}
		],
		"shape": {
			"star": {
				"hub": "hub",
				"spokes": [
					{
						"queue": "slide-sections",
						"body": {
							"chain": ["slide_author", "fact_checker"],
							"why": "Author and verify each chapter as one item"
						}
					}
				]
			},
			"why": "EM dispatches chapter waves and integrates verified outputs"
		},
		"threads": [
			{
				"id": "hub-to-author",
				"participants": ["hub", "slide_author"],
				"writers": ["hub", "slide_author"],
				"ask": [["hub", "slide_author"]],
				"pass": [],
				"why": "standard"
			},
			{
				"id": "author-to-check",
				"participants": ["slide_author", "fact_checker"],
				"writers": ["slide_author", "fact_checker"],
				"ask": [],
				"pass": [["slide_author", "fact_checker"]],
				"why": "standard"
			}
		],
		"entry_points": ["hub"],
		"exit_points": ["hub"],
		"why_entry_exit": "standard",
		"load_balancing": [
			{
				"queue": "slide-sections",
				"scaling": {"mode": "dynamic"},
				"completion_criteria": "The chapter is authored and fact-checked",
				"why": "Scale chapter production dynamically across waves"
			}
		]
	});
	let doc = parse(&consulting.to_string(), &STAGE_THREE).unwrap();
	// Only upstream hub gets queue_enqueue; queued body members cannot self-enqueue
	assert!(team::can_enqueue(&doc, "hub", "slide-sections"));
	assert!(!team::can_enqueue(&doc, "slide_author", "slide-sections"));
	assert!(!team::can_enqueue(&doc, "fact_checker", "slide-sections"));
	assert!(team::tools(&doc, "hub").contains(&"queue_enqueue"));
	assert!(team::tools(&doc, "hub").contains(&"work_return"));
	for member in ["hub", "slide_author", "fact_checker"] {
		assert!(team::tools(&doc, member).contains(&"task_outcome"));
	}
	assert!(!team::tools(&doc, "slide_author").contains(&"queue_enqueue"));
	assert!(!team::tools(&doc, "slide_author").contains(&"work_return"));
	assert!(!team::tools(&doc, "fact_checker").contains(&"queue_enqueue"));
	assert!(!team::tools(&doc, "fact_checker").contains(&"work_return"));
}

#[test]
fn work_queue_static_validation_catches_missing_orphan_limit_and_boundary_faults() {
	// Missing load_balancing entry
	let missing_lb = json!({
		"participants": [{"id": "a", "agent": "w@1.0.0", "why": "standard"}],
		"shape": {"parallel": {"queue": "docs", "body": {"one": "a", "why": "standard"}}, "why": "standard"},
		"threads": [],
		"entry_points": ["a"],
		"exit_points": ["a"],
		"why_entry_exit": "standard"
	});
	let err = parse(&missing_lb.to_string(), &STAGE_THREE).unwrap_err();
	has(
		&err,
		Rule::WorkQueues,
		"missing_load_balancing",
		"/shape/parallel",
	);

	// Orphan load_balancing entry
	let mut orphan = one();
	orphan["load_balancing"] = json!([
		{
			"queue": "ghost-queue",
			"completion_criteria": "done",
			"why": "orphan"
		}
	]);
	let err = validate(&decode(&orphan.to_string()).unwrap(), &STAGE_THREE);
	has(
		&err,
		Rule::WorkQueues,
		"unknown_queue",
		"/load_balancing/0/queue",
	);

	// Nested Work Queue inside another Work Queue
	let nested = json!({
		"participants": [{"id": "a", "agent": "w@1.0.0", "why": "standard"}],
		"shape": {
			"parallel": {
				"queue": "outer",
				"body": {"parallel": {"queue": "inner", "body": {"one": "a", "why": "standard"}}, "why": "standard"}
			},
			"why": "standard"
		},
		"threads": [],
		"entry_points": ["a"],
		"exit_points": ["a"],
		"why_entry_exit": "standard",
		"load_balancing": [
			{"queue": "outer", "completion_criteria": "done", "why": "outer"},
			{"queue": "inner", "completion_criteria": "done", "why": "inner"}
		]
	});
	let err = parse(&nested.to_string(), &STAGE_THREE).unwrap_err();
	has(
		&err,
		Rule::WorkQueues,
		"nested_work_queue",
		"/shape/parallel",
	);

	// Board crossing a Work Queue boundary violates closed-subgraph rule
	let crossing_board = json!({
		"participants": [
			{"id": "hub", "agent": "em@1.0.0", "why": "standard"},
			{"id": "a", "agent": "w@1.0.0", "why": "standard"},
			{"id": "b", "agent": "w@1.0.0", "why": "standard"}
		],
		"shape": {
			"overlay": [
				{
					"star": {
						"hub": "hub",
						"spokes": [
							{"queue": "q", "body": {"chain": ["a", "b"], "why": "standard"}}
						]
					},
					"why": "standard"
				},
				{
					"board": {"members": ["hub", "a", "b"], "wake": "named", "entry_points": ["hub"], "exit_points": ["hub"]},
					"why": "standard"
				}
			],
			"why": "standard"
		},
		"threads": [
			{"id": "t1", "participants": ["hub", "a"], "writers": ["hub", "a"], "ask": [["hub", "a"]], "pass": [], "why": "standard"},
			{"id": "t2", "participants": ["a", "b"], "writers": ["a", "b"], "ask": [], "pass": [["a", "b"]], "why": "standard"},
			{"id": "t3", "participants": ["hub", "a", "b"], "writers": ["hub", "a", "b"], "ask": [["hub", "a"], ["hub", "b"], ["a", "hub"], ["a", "b"], ["b", "hub"], ["b", "a"]], "pass": [], "wake": "named", "why": "standard"}
		],
		"entry_points": ["hub"],
		"exit_points": ["hub"],
		"why_entry_exit": "standard",
		"load_balancing": [{"queue": "q", "completion_criteria": "done", "why": "standard"}]
	});
	let err = validate(&decode(&crossing_board.to_string()).unwrap(), &STAGE_THREE);
	has(&err, Rule::WorkQueues, "queue_boundary_board", "/threads/2");
}

#[test]
fn a_document_carrying_the_person_limit_is_refused_with_the_rule() {
	// The Conductor never introduces or changes the protective ceiling: it is
	// a person's decision, keyed by (Thread, queue) outside the document.
	let mut doc = one();
	doc["shape"] = json!({
		"parallel": {"queue": "docs", "body": {"one": "a", "why": "standard"}},
		"why": "standard"
	});
	doc["load_balancing"] = json!([
		{"queue": "docs", "scaling": {"mode": "dynamic"}, "completion_criteria": "done", "why": "standard"}
	]);
	assert!(parse(&doc.to_string(), &STAGE_THREE).is_ok());

	for (field, value) in [
		("max_concurrency", json!(4)),
		("why_limit", json!("Protect the deck renderer quota")),
	] {
		let mut carrying = doc.clone();
		carrying["load_balancing"][0]["scaling"][field] = value;
		let err = parse(&carrying.to_string(), &STAGE_THREE).unwrap_err();
		has(
			&err,
			Rule::WorkQueues,
			"person_sets_max_concurrency",
			&format!("/load_balancing/0/scaling/{field}"),
		);
		assert!(
			err.iter().any(|e| e
				.message
				.contains("A person sets max_concurrency through the queue limit control")),
			"{err:#?}"
		);
	}
}

#[test]
fn the_person_limit_rule_covers_concurrency_and_reason() {
	assert_eq!(
		QueueLimit {
			max_concurrency: 0,
			why_limit: "Protect the quota".into()
		}
		.validate(),
		Err("max_concurrency must be at least 1.".into())
	);
	for why in ["", "   ", &"x".repeat(MAX_LIMIT_REASON + 1)] {
		assert!(
			QueueLimit {
				max_concurrency: 3,
				why_limit: why.into()
			}
			.validate()
			.is_err(),
			"{why:?}"
		);
	}
	assert!(
		QueueLimit {
			max_concurrency: 3,
			why_limit: "Protect the deck renderer quota".into()
		}
		.validate()
		.is_ok()
	);
}

/// A Work Queue binds scaling to a position; it is not a shape of its own
/// (#1397). Only `parallel` and a `star` spoke take `{ "queue", "body" }`.
#[test]
fn a_work_queue_is_not_a_shape() {
	let mut standalone = one();
	standalone["shape"] = json!({
		"queue": "docs",
		"body": {"one": "a", "why": "standard"},
		"why": "standard"
	});
	standalone["load_balancing"] =
		json!([{"queue": "docs", "completion_criteria": "done", "why": "standard"}]);
	let err = decode(&standalone.to_string()).unwrap_err();
	assert!(
		err.iter()
			.any(|v| v.message.contains("a Work Queue is not a shape")),
		"{err:?}"
	);

	let mut queued = standalone.clone();
	queued["shape"] = json!({
		"parallel": {"queue": "docs", "body": {"one": "a", "why": "standard"}},
		"why": "standard"
	});
	parse(&queued.to_string(), &STAGE_THREE).unwrap();
}

#[test]
fn load_balancing_requires_queue_completion_criteria() {
	// Arrange
	let mut missing = one();
	missing["shape"] = json!({"parallel": {"queue": "docs", "body": {"one": "a", "why": "standard"}}, "why": "standard"});
	missing["load_balancing"] = json!([{"queue": "docs", "why": "standard"}]);
	// Act / Assert: absent field is refused at decode.
	assert!(decode(&missing.to_string()).is_err());
	// A blank one is refused by validation.
	let mut blank = missing.clone();
	blank["load_balancing"][0]["completion_criteria"] = json!("  ");
	let err = validate(&decode(&blank.to_string()).unwrap(), &STAGE_THREE);
	has(
		&err,
		Rule::WorkQueues,
		"completion_criteria_length",
		"/load_balancing/0/completion_criteria",
	);
}

#[test]
fn item_criteria_override_the_queue_criteria() {
	// Arrange
	let lb = LoadBalancing {
		queue: "docs".into(),
		source: None,
		scaling: None,
		completion_criteria: "queue rule".into(),
		why: "standard".into(),
	};
	let mut item = QueueItemSpec {
		item_id: "a".into(),
		instruction: "do".into(),
		inputs: vec![],
		completion_criteria: Some("own rule".into()),
	};
	// Act / Assert
	assert_eq!(lb.effective_criteria(&item), "own rule");
	item.completion_criteria = Some("  ".into());
	assert_eq!(lb.effective_criteria(&item), "queue rule");
	item.completion_criteria = None;
	assert_eq!(lb.effective_criteria(&item), "queue rule");
}
