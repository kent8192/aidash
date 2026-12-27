use super::work_queue::{MAX_LIMIT_REASON, QueueLimit};
use super::*;
use crate::agent_result::NoticeText;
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
	assert!(parse(&agent_model.to_string(), &ALL_PARTICIPANTS).is_ok());
	let mut node_model = one();
	node_model["participants"][0] =
		json!({"id": "a", "node": "aidash://peer/acme", "model": "gpt@1.0.0", "why": "standard"});
	let violations = validate(&decode(&node_model.to_string()).unwrap(), &ALL_PARTICIPANTS);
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

fn queue_document() -> serde_json::Value {
	let doc = flow(
		&["lead", "a", "b", "finish"],
		&["lead"],
		&["finish"],
		&[],
		&[("lead", "a"), ("a", "b"), ("b", "finish")],
	);
	let mut raw = serde_json::to_value(doc).unwrap();
	raw["load_balancing"] = json!([{
		"queue":"docs","members":["a","b"],"completion_criteria":"Finish the document.",
		"scaling":{"mode":"dynamic"},"why":"Process documents independently."
	}]);
	raw
}

#[test]
fn queue_members_determine_entries_exits_and_upstream() {
	let raw = queue_document();
	let doc = parse(&raw.to_string(), &ALL_PARTICIPANTS).unwrap();
	let schema = schemars::schema_for!(Topology);
	assert!(
		jsonschema::validator_for(schema.as_value())
			.unwrap()
			.is_valid(&raw)
	);
	let slots = team::queued_slots(&doc);
	assert_eq!(
		slots,
		[team::QueuedSlot {
			queue: "docs".into(),
			members: ["a".into(), "b".into()].into(),
			entries: ["a".into()].into(),
			exits: ["b".into()].into(),
			upstream: ["lead".into()].into(),
		}]
	);
	assert!(team::can_enqueue(&doc, "lead", "docs"));
	for id in ["a", "b"] {
		assert!(!team::can_enqueue(&doc, id, "docs"));
		assert!(!team::tools(&doc, id).contains(&"work_return"));
	}
	for id in ["lead", "a", "b"] {
		assert!(team::tools(&doc, id).contains(&"task_outcome"));
		assert!(team::tools(&doc, id).contains(&"report_invalid_input"));
	}
}

#[test]
fn every_entry_point_has_exactly_one_kind() {
	let mut raw = queue_document();
	raw["participants"].as_array_mut().unwrap().push(
		json!({"id":"remote","node":"aidash://peer/brave-otter-k3m9q2xa","why":"Check remotely."}),
	);
	raw["threads"].as_array_mut().unwrap().push(json!({
		"id":"lead-remote","participants":["lead","remote"],"writers":["lead","remote"],
		"ask":[],"pass":[["lead","remote"]],"why":"Hand the check over."
	}));
	raw["exit_points"] = json!(["finish", "remote"]);
	raw["entry_points"] = json!(["a", "remote", "lead"]);
	let doc = parse(&raw.to_string(), &ALL_PARTICIPANTS).unwrap();
	assert_eq!(
		doc.classified_entry_points(),
		[
			EntryPoint::Queued {
				id: "a",
				queue: "docs"
			},
			EntryPoint::Node { id: "remote" },
			EntryPoint::Persistent { id: "lead" },
		]
	);
}

#[test]
fn a_node_cannot_work_inside_a_work_queue() {
	let mut raw = queue_document();
	raw["participants"][1] =
		json!({"id":"a","node":"aidash://peer/brave-otter-k3m9q2xa","why":"Read remotely."});
	has(
		&errors(&raw),
		Rule::WorkQueues,
		"node_queue_member",
		"/load_balancing/0/members/0",
	);
}

#[test]
fn invalid_work_queue_members_and_boundaries_are_refused() {
	let valid = queue_document();
	let mut raw = valid.clone();
	raw["load_balancing"][0]["members"] = json!(["ghost"]);
	has(
		&errors(&raw),
		Rule::WorkQueues,
		"unknown_queue_member",
		"/load_balancing/0/members/0",
	);
	raw["load_balancing"][0]["members"] = json!([]);
	has(
		&errors(&raw),
		Rule::WorkQueues,
		"empty_queue_interface",
		"/load_balancing/0/members",
	);
	raw = valid.clone();
	let mut nested = valid["load_balancing"][0].clone();
	nested["queue"] = json!("other");
	raw["load_balancing"].as_array_mut().unwrap().push(nested);
	has(
		&errors(&raw),
		Rule::WorkQueues,
		"nested_work_queue",
		"/load_balancing/1/members/0",
	);
	raw = valid.clone();
	raw["load_balancing"][0]["queue"] = json!("INVALID");
	has(
		&errors(&raw),
		Rule::WorkQueues,
		"invalid_queue_name",
		"/load_balancing/0/queue",
	);
	raw = valid;
	raw["threads"]
		.as_array_mut()
		.unwrap()
		.push(directed_thread("lead", "b", true, 3));
	has(
		&errors(&raw),
		Rule::WorkQueues,
		"queue_boundary_entry",
		"/threads/3/ask/0/1",
	);
	raw["threads"][3]["participants"] = json!(["lead", "a", "b"]);
	raw["threads"][3]["wake"] = json!("named");
	has(
		&errors(&raw),
		Rule::WorkQueues,
		"queue_boundary_board",
		"/threads/3",
	);
}

#[test]
fn a_document_carrying_the_person_limit_is_refused_with_the_rule() {
	for (field, value) in [
		("max_concurrency", json!(4)),
		("why_limit", json!("Protect the renderer quota")),
	] {
		let mut raw = queue_document();
		raw["load_balancing"][0]["scaling"][field] = value;
		let err = parse(&raw.to_string(), &ALL_PARTICIPANTS).unwrap_err();
		has(
			&err,
			Rule::WorkQueues,
			"person_sets_max_concurrency",
			&format!("/load_balancing/0/scaling/{field}"),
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

#[test]
fn load_balancing_requires_queue_completion_criteria() {
	let mut missing = queue_document();
	missing["load_balancing"][0]
		.as_object_mut()
		.unwrap()
		.remove("completion_criteria");
	// Act / Assert: absent field is refused at decode.
	assert!(decode(&missing.to_string()).is_err());
	// A blank one is refused by validation.
	let mut blank = missing.clone();
	blank["load_balancing"][0]["completion_criteria"] = json!("  ");
	let err = validate(&decode(&blank.to_string()).unwrap(), &ALL_PARTICIPANTS);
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
		acceptance: None,
		queue: "docs".into(),
		members: vec!["a".into()],
		source: None,
		scaling: None,
		completion_criteria: "queue rule".into(),
		evidence_requirements: vec![],
		fold_verification: None,
		why: "standard".into(),
	};
	let mut item = QueueItemSpec {
		item_id: "a".into(),
		instruction: "do".into(),
		inputs: vec![],
		completion_criteria: Some("own rule".into()),
		evidence_requirements: vec![],
	};
	// Act / Assert
	assert_eq!(lb.effective_criteria(&item), "own rule");
	item.completion_criteria = Some("  ".into());
	assert_eq!(lb.effective_criteria(&item), "queue rule");
	item.completion_criteria = None;
	assert_eq!(lb.effective_criteria(&item), "queue rule");
}

fn completed_item(
	entry: &str,
	id: &str,
	choice: Option<team::LoopChoice>,
) -> work_queue::QueueItemRecord {
	let mut queue = work_queue::WorkQueueState::new("docs", None);
	queue
		.enqueue_wave(entry, None, vec![review_spec(id)])
		.unwrap();
	queue.record_success(id, None, None);
	let mut item = queue.items.remove(id).unwrap();
	item.pass = choice.map(|choice| work_queue::QueuePass {
		choice: Some(choice),
		content: "Review".into(),
	});
	item
}

#[test]
fn queue_settlement_forwards_only_its_own_piece_through_the_written_members() {
	let doc = parse(&queue_document().to_string(), &ALL_PARTICIPANTS).unwrap();
	let mut work = team::Work::default();
	for id in ["first", "second"] {
		work.handoff(&doc, "start").unwrap();
		work.pass(&doc, "lead", id, None, 32).unwrap();
		work.bind_queue("a", id).unwrap();
	}
	assert!(work.pass(&doc, "a", "early", None, 32).is_err());
	for (id, other_pending) in [("second", true), ("first", false)] {
		let step = work
			.settle_queue(
				&doc,
				&completed_item("a", id, None),
				&["author done".into()],
				32,
			)
			.unwrap();
		assert_eq!(step.notices[0].recipient.as_deref(), Some("b"));
		work.bind_queue("b", id).unwrap();
		let step = work
			.settle_queue(
				&doc,
				&completed_item("b", id, None),
				&["review done".into()],
				32,
			)
			.unwrap();
		assert_eq!(step.notices[0].recipient.as_deref(), Some("finish"));
		assert_eq!(work.unfinished("a"), other_pending);
		let replies = work.answer(&doc, "finish", id).unwrap();
		if other_pending {
			assert!(replies.is_empty());
		} else {
			assert_eq!(
				replies,
				[team::Notice {
					recipient: None,
					messages: vec![NoticeText::agent("second"), NoticeText::agent("first")],
					pieces: Vec::new(),
				}]
			);
		}
	}
}

#[test]
fn queued_ocr_reviewer_can_answer_the_readers_ask() {
	let mut doc = flow(
		&["feeder", "reader", "reviewer", "collector"],
		&["feeder"],
		&["collector"],
		&[("reader", "reviewer")],
		&[("feeder", "reader"), ("reader", "collector")],
	);
	doc.load_balancing = parse(&queue_document().to_string(), &ALL_PARTICIPANTS)
		.unwrap()
		.load_balancing;
	doc.load_balancing[0].members = vec!["reader".into(), "reviewer".into()];
	assert!(validate(&doc, &ALL_PARTICIPANTS).is_empty());
	assert!(team::tools(&doc, "reader").contains(&"ask"));
	assert!(team::tools(&doc, "reviewer").contains(&"work_return"));
}

fn review_loop() -> Topology {
	let mut raw = queue_document();
	raw["threads"][0]["pass"] = json!([["lead", "a"], ["a", "lead"]]);
	raw["threads"][0]["back"] = json!([{"pair":["a","lead"]}]);
	parse(&raw.to_string(), &ALL_PARTICIPANTS).unwrap()
}

fn review_spec(id: &str) -> QueueItemSpec {
	QueueItemSpec {
		item_id: id.into(),
		instruction: "Check the draft.".into(),
		inputs: vec![],
		completion_criteria: None,
		evidence_requirements: vec![],
	}
}

#[test]
fn failed_review_releases_its_slot_and_reports_once_without_a_pass() {
	use work_queue::{DispatchAdmission, WorkQueueState};
	let doc = review_loop();
	let mut work = team::Work::default();
	let mut queue = WorkQueueState::new("docs", Some(1));
	for id in ["first", "second"] {
		work.handoff(&doc, "start").unwrap();
		work.pass(&doc, "lead", "draft", None, 1).unwrap();
		work.bind_queue("a", id).unwrap();
		queue
			.enqueue_wave("a", Some(id.into()), vec![review_spec(id)])
			.unwrap();
	}
	let admit = || DispatchAdmission {
		budget_refused: false,
		capacity_waiting: false,
		now: chrono::Utc::now(),
	};
	assert_eq!(queue.next_dispatch_batch(admit()), ["first"]);
	queue.bind_child_task("first", uuid::Uuid::from_u128(1), None);
	assert!(queue.next_dispatch_batch(admit()).is_empty());
	queue.record_logical_failure("first", "No source.".into());
	let manifest: NoticeText = serde_json::to_string(&queue.manifest(&queue.items["first"].wave))
		.unwrap()
		.into();
	let item = &queue.items["first"];
	let result = work
		.settle_queue(&doc, item, std::slice::from_ref(&manifest), 1)
		.unwrap();
	assert_eq!(
		result.notices,
		[team::Notice {
			recipient: None,
			messages: vec![manifest.clone()],
			pieces: Vec::new(),
		}]
	);
	assert!(result.destinations.is_empty() && result.ceilings_reached.is_empty());
	assert!(!work.holds_item("a", "first"));
	assert!(
		work.settle_queue(&doc, item, std::slice::from_ref(&manifest), 1)
			.is_err()
	);
	assert!(work.holds_item("a", "second"));
	assert!(!work.unfinished("lead") && !work.unfinished("b"));
	assert_eq!(queue.running_count(), 0);
	assert_eq!(queue.next_dispatch_batch(admit()), ["second"]);

	// A worker may have chosen a route before its attempt failed.
	queue.items.get_mut("second").unwrap().pass = Some(work_queue::QueuePass {
		choice: Some(team::LoopChoice::Continue),
		content: "Try another lap.".into(),
	});
	queue.record_logical_failure("second", "Review failed.".into());
	let second = work
		.settle_queue(&doc, &queue.items["second"], &["Review failed.".into()], 1)
		.unwrap();
	assert_eq!(
		second.notices,
		[team::Notice {
			recipient: None,
			messages: vec!["Review failed.".into()],
			pieces: Vec::new(),
		}]
	);
	assert!(second.destinations.is_empty());
	assert!(!work.unfinished("a") && !work.unfinished("lead"));
}

#[test]
fn queued_loop_cannot_settle_without_the_holders_choice() {
	let doc = review_loop();
	let mut work = team::Work::default();
	work.handoff(&doc, "start").unwrap();
	work.pass(&doc, "lead", "draft", None, 1).unwrap();
	work.bind_queue("a", "first").unwrap();
	let refusal = work
		.settle_queue(
			&doc,
			&completed_item("a", "first", None),
			&["review".into()],
			1,
		)
		.unwrap_err();
	assert!(refusal.contains("continue") && refusal.contains("break"));
	assert!(work.holds_item("a", "first"));
	use team::LoopChoice::{Break, Continue};
	assert_eq!(
		work.check_queue_pass(&doc, "a", "first", None, 1)
			.unwrap_err(),
		refusal
	);
	let mut early = work.clone();
	let done = early
		.settle_queue(
			&doc,
			&completed_item("a", "first", Some(Break)),
			&["approved".into()],
			1,
		)
		.unwrap();
	assert_eq!(done.notices[0].recipient.as_deref(), Some("b"));
	assert!(done.ceilings_reached.is_empty());

	work.check_queue_pass(&doc, "a", "first", Some(Continue), 1)
		.unwrap();
	assert!(work.holds_item("a", "first"));
	let lap = work
		.settle_queue(
			&doc,
			&completed_item("a", "first", Some(Continue)),
			&["revise".into()],
			1,
		)
		.unwrap();
	assert_eq!(lap.notices[0].recipient.as_deref(), Some("lead"));
	assert_eq!(lap.ceilings_reached.len(), 1);
	work.pass(&doc, "lead", "redraft", None, 1).unwrap();
	work.bind_queue("a", "second").unwrap();
	let error = work
		.check_queue_pass(&doc, "a", "second", Some(Continue), 1)
		.unwrap_err();
	assert!(error.contains("rounds are used up"));
	assert_eq!(
		work.settle_queue(
			&doc,
			&completed_item("a", "second", Some(Continue)),
			&["again".into()],
			1
		)
		.unwrap_err(),
		error
	);
	let done = work
		.settle_queue(
			&doc,
			&completed_item("a", "second", None),
			&["finished".into()],
			1,
		)
		.unwrap();
	assert_eq!(done.notices[0].recipient.as_deref(), Some("b"));
	assert!(done.ceilings_reached.is_empty());
}

#[test]
fn concurrent_manifests_bind_only_the_work_for_their_node_task() {
	let mut raw = queue_document();
	raw["participants"][3] = json!({"id":"finish","node":"aidash://peer/brave-otter-k3m9q2xa","why":"Return the audit."});
	let doc = parse(&raw.to_string(), &ALL_PARTICIPANTS).unwrap();
	let mut work = team::Work::default();
	for item in ["one", "two"] {
		work.handoff(&doc, item).unwrap();
		work.pass(&doc, "lead", item, None, 32).unwrap();
		work.bind_queue("a", item).unwrap();
		work.settle_queue(&doc, &completed_item("a", item, None), &[item.into()], 32)
			.unwrap();
		work.bind_queue("b", item).unwrap();
		let result = work
			.settle_queue(&doc, &completed_item("b", item, None), &[item.into()], 32)
			.unwrap();
		assert_eq!(
			result.notices,
			[team::Notice {
				recipient: Some("finish".into()),
				messages: vec![item.into()],
				pieces: Vec::new(),
			}]
		);
		work.bind_queue("finish", item).unwrap();
	}
	let first = uuid::Uuid::from_u128(1);
	let second = uuid::Uuid::from_u128(2);
	let mut work: team::Work = serde_json::from_value(json!(work)).unwrap();
	assert!(work.bind_node("finish", first, None).is_err());
	work.bind_node("finish", second, Some("two")).unwrap();
	assert!(work.bind_node("finish", first, Some("two")).is_err());
	work.bind_node("finish", first, Some("one")).unwrap();
	assert!(
		work.answer_node(&doc, "finish", first, "ok 1")
			.unwrap()
			.is_empty()
	);
	assert!(
		work.answer_node(&doc, "finish", first, "duplicate")
			.is_err()
	);
	assert_eq!(
		work.answer_node(&doc, "finish", second, "ok 2").unwrap(),
		[team::Notice {
			recipient: None,
			messages: vec![NoticeText::agent("ok 1"), NoticeText::agent("ok 2")],
			pieces: Vec::new(),
		}]
	);
	assert!(!work.unfinished("finish"));
}

#[test]
fn queue_delivery_and_wave_tools_follow_recipient_and_feeder_routes() {
	let mut doc = flow(
		&[
			"feeder",
			"q1_in",
			"q1_out",
			"q2_entry",
			"collector",
			"observer",
		],
		&["feeder"],
		&["collector"],
		&[("feeder", "observer")],
		&[
			("feeder", "q1_in"),
			("q1_in", "q1_out"),
			("q1_out", "q2_entry"),
			("q2_entry", "collector"),
		],
	);
	doc.load_balancing = vec![
		LoadBalancing {
			acceptance: None,
			queue: "q1".into(),
			members: vec!["q1_in".into(), "q1_out".into()],
			source: None,
			scaling: None,
			completion_criteria: "Process q1 item.".into(),
			evidence_requirements: vec![],
			fold_verification: None,
			why: "Scale q1 items.".into(),
		},
		LoadBalancing {
			acceptance: None,
			queue: "q2".into(),
			members: vec!["q2_entry".into()],
			source: None,
			scaling: None,
			completion_criteria: "Process q2 item.".into(),
			evidence_requirements: vec![],
			fold_verification: None,
			why: "Scale q2 items.".into(),
		},
	];
	assert!(validate(&doc, &ALL_PARTICIPANTS).is_empty());

	let feeder_tools = team::tools(&doc, "feeder");
	assert!(feeder_tools.contains(&"queue_enqueue"));
	assert!(feeder_tools.contains(&"queue_wave_read"));
	assert!(!feeder_tools.contains(&"queue_delivery_read"));
	assert!(!feeder_tools.contains(&"queue_delivery_decide"));

	for internal in ["q1_in", "q1_out"] {
		let tools = team::tools(&doc, internal);
		assert!(!tools.contains(&"queue_enqueue"), "{internal}: {tools:?}");
		assert!(!tools.contains(&"queue_wave_read"), "{internal}: {tools:?}");
		assert!(
			!tools.contains(&"queue_delivery_read"),
			"{internal}: {tools:?}"
		);
		assert!(
			!tools.contains(&"queue_delivery_decide"),
			"{internal}: {tools:?}"
		);
	}

	// Queued recipient in Q2 receiving deliveries from Q1 exit.
	let q2_recipient_tools = team::tools(&doc, "q2_entry");
	assert!(q2_recipient_tools.contains(&"queue_delivery_read"));
	assert!(q2_recipient_tools.contains(&"queue_delivery_decide"));
	assert!(!q2_recipient_tools.contains(&"queue_wave_read"));
	assert!(!q2_recipient_tools.contains(&"queue_enqueue"));

	// Outside recipient receiving deliveries from Q2 exit.
	let collector_tools = team::tools(&doc, "collector");
	assert!(collector_tools.contains(&"queue_delivery_read"));
	assert!(collector_tools.contains(&"queue_delivery_decide"));
	assert!(!collector_tools.contains(&"queue_wave_read"));
	assert!(!collector_tools.contains(&"queue_enqueue"));

	// Passive ask participant is neither a feeder nor a delivery recipient.
	let observer_tools = team::tools(&doc, "observer");
	assert!(!observer_tools.contains(&"queue_wave_read"));
	assert!(!observer_tools.contains(&"queue_delivery_read"));
	assert!(!observer_tools.contains(&"queue_delivery_decide"));
}

#[test]
fn admission_retires_proof_fields_without_breaking_pinned_pass_only_queues() {
	let mut raw = queue_document();
	raw["load_balancing"][0]["acceptance"] = json!({"recipients":["finish"]});
	assert!(parse(&raw.to_string(), &ALL_PARTICIPANTS).is_ok());
	raw["load_balancing"][0]["acceptance"]["require_evidence"] = json!(true);
	let doc = decode(&raw.to_string()).unwrap();
	assert!(validate_for_replay(&doc, &ALL_PARTICIPANTS).is_empty());
	let errors = parse(&raw.to_string(), &ALL_PARTICIPANTS).unwrap_err();
	assert!(errors.iter().any(|v| v.code == "require_evidence_retired"
		&& v.path == "/load_balancing/0/acceptance/require_evidence"));
}

#[test]
fn load_balancing_validates_fold_verification_policy() {
	let mut doc = flow(
		&["feeder", "worker", "collector"],
		&["feeder"],
		&["collector"],
		&[],
		&[("feeder", "worker"), ("worker", "collector")],
	);
	doc.load_balancing = vec![LoadBalancing {
		acceptance: None,
		queue: "ocr".into(),
		members: vec!["worker".into()],
		source: None,
		scaling: None,
		completion_criteria: "Process item.".into(),
		evidence_requirements: vec![],
		fold_verification: Some(crate::scratch::FoldVerificationPolicy {
			command: None,
			integration_criteria: Some("   ".into()),
		}),
		why: "Parallel OCR".into(),
	}];
	let violations = validate(&doc, &ALL_PARTICIPANTS);
	assert!(
		violations.iter().any(|v| {
			v.code == "invalid_fold_verification" && v.path == "/load_balancing/0/fold_verification"
		}),
		"{violations:?}"
	);

	doc.load_balancing[0].fold_verification = Some(crate::scratch::FoldVerificationPolicy {
		command: Some("pytest -q".into()),
		integration_criteria: Some("Terms match glossary.".into()),
	});
	assert!(validate(&doc, &ALL_PARTICIPANTS).is_empty());
}
