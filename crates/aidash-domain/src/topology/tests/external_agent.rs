use super::*;
use crate::topology::{EvidenceSource, HandoffOperation, evidence::EvidenceRequirement};
use serde_json::json;

fn ext(id: &str) -> Value {
	json!({"id": id, "external_agent": "claude-ext@1.0.0", "why": "delegated ACP seat"})
}

fn agent_v(id: &str) -> Value {
	json!({"id": id, "agent": "worker@1.0.0", "why": "internal agent seat"})
}

fn thread(
	id: &str,
	participants: &[&str],
	writers: &[&str],
	ask: &[(&str, &str)],
	pass: &[(&str, &str)],
	back: Value,
) -> Value {
	json!({
		"id": id,
		"participants": participants,
		"writers": writers,
		"ask": ask.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>(),
		"pass": pass.iter().map(|(a, b)| json!([a, b])).collect::<Vec<_>>(),
		"back": back,
		"why": "test route"
	})
}

fn has_code(errors: &[Violation], code: &str) -> bool {
	errors.iter().any(|v| v.code == code)
}

#[test]
fn valid_standalone_and_single_pass_external_agent_topologies_pass_admission() {
	let standalone = json!({
		"participants": [ext("worker")],
		"threads": [],
		"entry_points": ["worker"],
		"exit_points": ["worker"],
		"why_entry_exit": "standalone ACP seat"
	});
	parse(&standalone.to_string(), &ALL_PARTICIPANTS).unwrap();

	let linear = json!({
		"participants": [agent_v("lead"), ext("worker"), agent_v("collector")],
		"threads": [
			thread("t1", &["lead", "worker"], &["lead"], &[], &[("lead", "worker")], json!([])),
			thread("t2", &["worker", "collector"], &["worker"], &[], &[("worker", "collector")], json!([])),
		],
		"entry_points": ["lead"],
		"exit_points": ["collector"],
		"why_entry_exit": "single unconditional outgoing pass"
	});
	parse(&linear.to_string(), &ALL_PARTICIPANTS).unwrap();
}

#[test]
fn admission_refuses_outgoing_ask_branching_pass_and_back_pass_from_external_agent() {
	let ask_doc = decode(
		&json!({
			"participants": [ext("worker"), agent_v("helper")],
			"threads": [
				thread("t1", &["worker", "helper"], &["worker"], &[("worker", "helper")], &[], json!([])),
			],
			"entry_points": ["worker"],
			"exit_points": ["worker"],
			"why_entry_exit": "invalid ask"
		})
		.to_string(),
	)
	.unwrap();
	assert!(has_code(
		&validate(&ask_doc, &ALL_PARTICIPANTS),
		"external_agent_ask"
	));
	assert!(!has_code(
		&validate_for_replay(&ask_doc, &ALL_PARTICIPANTS),
		"external_agent_ask"
	));

	let branch_doc = decode(
		&json!({
			"participants": [ext("worker"), agent_v("a"), agent_v("b")],
			"threads": [
				thread("t1", &["worker", "a"], &["worker"], &[], &[("worker", "a")], json!([])),
				thread("t2", &["worker", "b"], &["worker"], &[], &[("worker", "b")], json!([])),
			],
			"entry_points": ["worker"],
			"exit_points": ["a", "b"],
			"why_entry_exit": "invalid branch"
		})
		.to_string(),
	)
	.unwrap();
	assert!(has_code(
		&validate(&branch_doc, &ALL_PARTICIPANTS),
		"external_agent_branching_pass"
	));
	assert!(!has_code(
		&validate_for_replay(&branch_doc, &ALL_PARTICIPANTS),
		"external_agent_branching_pass"
	));

	let back_doc = decode(
		&json!({
			"participants": [agent_v("draft"), ext("reviewer")],
			"threads": [
				thread(
					"t1",
					&["draft", "reviewer"],
					&["draft", "reviewer"],
					&[],
					&[("draft", "reviewer"), ("reviewer", "draft")],
					json!([{"pair": ["reviewer", "draft"], "rounds": 2, "control": "break_continue"}]),
				),
			],
			"entry_points": ["draft"],
			"exit_points": ["reviewer"],
			"why_entry_exit": "invalid back pass owner"
		})
		.to_string(),
	)
	.unwrap();
	assert!(has_code(
		&validate(&back_doc, &ALL_PARTICIPANTS),
		"external_agent_back_pass"
	));
	assert!(!has_code(
		&validate_for_replay(&back_doc, &ALL_PARTICIPANTS),
		"external_agent_back_pass"
	));
}

#[test]
fn admission_refuses_external_agent_as_queue_producer_and_allows_internal_back_pass_to_ext() {
	let producer_doc = decode(
		&json!({
			"participants": [ext("feeder"), agent_v("worker"), agent_v("collector")],
			"threads": [
				thread("t1", &["feeder", "worker"], &["feeder"], &[], &[("feeder", "worker")], json!([])),
				thread("t2", &["worker", "collector"], &["worker"], &[], &[("worker", "collector")], json!([])),
			],
			"entry_points": ["feeder"],
			"exit_points": ["collector"],
			"why_entry_exit": "external agent feeds queue",
			"load_balancing": [{
				"queue": "work",
				"members": ["worker"],
				"completion_criteria": "done",
				"why": "queue"
			}]
		})
		.to_string(),
	)
	.unwrap();
	assert!(has_code(
		&validate(&producer_doc, &ALL_PARTICIPANTS),
		"external_agent_queue_producer"
	));
	assert!(!has_code(
		&validate_for_replay(&producer_doc, &ALL_PARTICIPANTS),
		"external_agent_queue_producer"
	));

	// Internal Agent may pass back to an External Agent worker for revision.
	let ok_doc = decode(
		&json!({
			"participants": [ext("worker"), agent_v("reviewer")],
			"threads": [
				thread(
					"t1",
					&["worker", "reviewer"],
					&["worker", "reviewer"],
					&[],
					&[("worker", "reviewer"), ("reviewer", "worker")],
					json!([{"pair": ["reviewer", "worker"], "rounds": 2, "control": "fixed"}]),
				),
			],
			"entry_points": ["worker"],
			"exit_points": ["reviewer"],
			"why_entry_exit": "internal reviewer owns back pass"
		})
		.to_string(),
	)
	.unwrap();
	assert!(validate(&ok_doc, &ALL_PARTICIPANTS).is_empty());
}

#[test]
fn admission_refuses_incompatible_evidence_requirements_for_external_agent_queues() {
	let base = json!({
		"participants": [agent_v("feeder"), agent_v("reader_a"), ext("reader_b"), agent_v("collector")],
		"threads": [
			thread("t1", &["feeder", "reader_a"], &["feeder"], &[], &[("feeder", "reader_a")], json!([])),
			thread("t2", &["feeder", "reader_b"], &["feeder"], &[], &[("feeder", "reader_b")], json!([])),
			thread("t3", &["reader_a", "collector"], &["reader_a"], &[], &[("reader_a", "collector")], json!([])),
			thread("t4", &["reader_b", "collector"], &["reader_b"], &[], &[("reader_b", "collector")], json!([])),
		],
		"entry_points": ["feeder"],
		"exit_points": ["collector"],
		"why_entry_exit": "mixed queue evidence",
		"load_balancing": [{
			"queue": "ocr",
			"members": ["reader_a", "reader_b"],
			"completion_criteria": "done",
			"why": "queue"
		}]
	});

	let mut doc: Topology = decode(&base.to_string()).unwrap();
	// File requirements on old ACP queues remain readable.
	doc.load_balancing[0].evidence_requirements = vec![EvidenceRequirement::File {
		path: "report.md".into(),
		participant: Some("reader_b".into()),
	}];
	assert!(validate_for_replay(&doc, &ALL_PARTICIPANTS).is_empty());

	let book = crate::media::MediaSourceRef::drive("able-oak-abcd1234", "books/book.pdf").unwrap();
	for req in [
		EvidenceRequirement::IndependentReading {
			source: EvidenceSource::Bound(book.clone()),
			page: 1,
			participants: vec!["reader_a".into(), "reader_b".into()],
		},
		EvidenceRequirement::PageImage {
			source: EvidenceSource::Bound(book.clone()),
			page: 1,
			participant: "reader_b".into(),
		},
		EvidenceRequirement::ReadBack {
			path: "report.md".into(),
			participant: Some("reader_b".into()),
		},
		EvidenceRequirement::Command {
			command: "cargo test".into(),
			participant: Some("reader_b".into()),
		},
		EvidenceRequirement::Handoff {
			from: "reader_b".into(),
			to: "collector".into(),
			operation: HandoffOperation::Ask,
		},
	] {
		let mut bad = doc.clone();
		bad.load_balancing[0].evidence_requirements = vec![req.clone()];
		assert!(
			has_code(
				&validate(&bad, &ALL_PARTICIPANTS),
				"external_agent_evidence_incompatible"
			),
			"expected rejection for {req:?}"
		);
		assert!(
			!has_code(
				&validate_for_replay(&bad, &ALL_PARTICIPANTS),
				"external_agent_evidence_incompatible"
			),
			"replay must stay permissive for {req:?}"
		);
		// An item stored before the rule existed keeps running; a new one is refused.
		let item = crate::topology::QueueItemSpec {
			item_id: "p1".into(),
			instruction: "Read page 1".into(),
			inputs: vec![],
			completion_criteria: None,
			evidence_requirements: vec![req.clone()],
		};
		let queue = &doc.load_balancing[0];
		let refused = |mode| {
			queue
				.validate_item_evidence(&doc, &item, mode)
				.is_err_and(|error| error.contains("evidence_requirements_retired"))
		};
		assert!(refused(ValidationMode::Admission), "{req:?}");
		assert!(!refused(ValidationMode::Replay), "{req:?}");
	}

	// An all-external queue cannot satisfy unattributed Command/ReadBack requirements.
	let all_ext = json!({
		"participants": [agent_v("feeder"), ext("worker"), agent_v("collector")],
		"threads": [
			thread("t1", &["feeder", "worker"], &["feeder"], &[], &[("feeder", "worker")], json!([])),
			thread("t2", &["worker", "collector"], &["worker"], &[], &[("worker", "collector")], json!([])),
		],
		"entry_points": ["feeder"],
		"exit_points": ["collector"],
		"why_entry_exit": "all-external queue",
		"load_balancing": [{
			"queue": "work",
			"members": ["worker"],
			"completion_criteria": "done",
			"why": "queue"
		}]
	});
	let mut all_ext_doc: Topology = decode(&all_ext.to_string()).unwrap();
	all_ext_doc.load_balancing[0].evidence_requirements = vec![EvidenceRequirement::Command {
		command: "lint".into(),
		participant: None,
	}];
	assert!(has_code(
		&validate(&all_ext_doc, &ALL_PARTICIPANTS),
		"external_agent_evidence_incompatible"
	));
	assert!(!has_code(
		&validate_for_replay(&all_ext_doc, &ALL_PARTICIPANTS),
		"external_agent_evidence_incompatible"
	));
	// The host performs a read-back that names nobody.
	let read_back = EvidenceRequirement::ReadBack {
		path: "report.md".into(),
		participant: None,
	};
	all_ext_doc.load_balancing[0].evidence_requirements = vec![read_back];
	assert!(!has_code(
		&validate(&all_ext_doc, &ALL_PARTICIPANTS),
		"external_agent_evidence_incompatible"
	));

	// A mixed queue: an Agent that only the other feeder reaches does not help.
	let mut routes = base.clone();
	routes["participants"]
		.as_array_mut()
		.unwrap()
		.push(agent_v("other_feeder"));
	routes["threads"][1] = thread(
		"t2",
		&["other_feeder", "reader_b"],
		&["other_feeder"],
		&[],
		&[("other_feeder", "reader_b")],
		json!([]),
	);
	routes["entry_points"] = json!(["feeder", "other_feeder"]);
	let command = vec![EvidenceRequirement::Command {
		command: "lint".into(),
		participant: None,
	}];
	for (document, refused) in [(&base, false), (&routes, true)] {
		let mut doc: Topology = decode(&document.to_string()).unwrap();
		doc.load_balancing[0].evidence_requirements = command.clone();
		assert_eq!(
			has_code(
				&validate(&doc, &ALL_PARTICIPANTS),
				"external_agent_evidence_incompatible"
			),
			refused
		);
	}
}
