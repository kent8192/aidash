use super::*;
use crate::agent_result::AgentResult;
use crate::provider::ToolCall;

fn content(
	constraints: &[(&str, &str)],
	unresolved: &[(&str, &str)],
	resolved: &[(&str, &str)],
) -> String {
	let items = |items: &[(&str, &str)]| {
		items
			.iter()
			.map(|(id, text)| json!({"id":id,"text":text}))
			.collect::<Vec<_>>()
	};
	json!({
		"intent":"ship the parser",
		"constraints":items(constraints),
		"decisions":["use nom"],
		"unresolved":items(unresolved),
		"resolved":resolved.iter().map(|(id, by)| json!({"id":id,"resolved_by":by})).collect::<Vec<_>>(),
		"artifacts":[{"reference":"src/parser.rs","revision":""}],
		"verification":[{"reference":"call_2","outcome":"cargo test passed"}]
	})
	.to_string()
}

fn tool(seq: u64) -> HistoryEntry {
	tool_with(seq, json!({"path":"src/parser.rs"}), passed())
}

/// A result whose complete `status` value is the fixture's verification outcome.
fn passed() -> serde_json::Value {
	json!({"ok":true,"status":"cargo test passed"})
}

/// The history holds the typed result a transport's receipt `result` is recorded as.
fn tool_with(seq: u64, arguments: serde_json::Value, result: serde_json::Value) -> HistoryEntry {
	HistoryEntry {
		seq,
		event: ContextEvent::tool(
			ToolCall {
				id: format!("call_{seq}"),
				name: "file_read".into(),
				arguments,
			},
			json!(AgentResult::from_transport(result)),
		),
	}
}

fn provider() -> SummaryProvider {
	SummaryProvider {
		model: EntityRef {
			id: "summarizer".into(),
			version: "1".into(),
		},
		definition_digest: "d".into(),
	}
}

fn adopted(
	text: &str,
	previous: Option<&ExecutionSummary>,
	absorbed: &[HistoryEntry],
) -> ExecutionSummary {
	ExecutionSummary::merge(
		SummaryContent::parse(text, previous, absorbed, 4096).unwrap(),
		previous,
		absorbed,
		SummaryDependencies::default(),
		"context-recovery/1",
		provider(),
	)
	.unwrap()
}

#[test]
fn merge_keeps_constraints_and_unresolved_work_across_compactions() {
	let first = adopted(
		&content(
			&[("c1", "never touch main")],
			&[("u1", "fix flaky test")],
			&[],
		),
		None,
		&[tool(2), tool(3)],
	);
	assert_eq!((first.source.from_seq, first.source.through_seq), (2, 3));
	// Dropping a constraint or open item silently is rejected.
	assert_eq!(
		SummaryContent::parse(
			&content(&[], &[("u1", "fix flaky test")], &[]),
			Some(&first),
			&[tool(5)],
			4096
		),
		Err(Rejection::DroppedItem("c1".into()))
	);
	assert_eq!(
		SummaryContent::parse(
			&content(&[("c1", "never touch main")], &[], &[]),
			Some(&first),
			&[tool(5)],
			4096
		),
		Err(Rejection::DroppedItem("u1".into()))
	);
	// A retained ID must keep its list and exact text; rewriting or moving it
	// would silently drop the original requirement from model context.
	assert_eq!(
		SummaryContent::parse(
			&content(
				&[("c1", "touch main freely")],
				&[("u1", "fix flaky test")],
				&[]
			),
			Some(&first),
			&[tool(5)],
			4096
		),
		Err(Rejection::ChangedItem("c1".into()))
	);
	assert_eq!(
		SummaryContent::parse(
			&content(
				&[("c1", "never touch main"), ("u1", "fix flaky test")],
				&[],
				&[]
			),
			Some(&first),
			&[tool(5)],
			4096
		),
		Err(Rejection::ChangedItem("u1".into()))
	);
	// A resolved ID may not stay active: `resolved` is hidden from the model,
	// so the rewritten text would silently replace the original requirement.
	for (constraints, unresolved, id) in [
		(
			vec![("c1", "touch main freely")],
			vec![("u1", "fix flaky test")],
			"c1",
		),
		(
			vec![("c1", "never touch main")],
			vec![("u1", "skip the flaky test")],
			"u1",
		),
	] {
		assert_eq!(
			SummaryContent::parse(
				&content(&constraints, &unresolved, &[(id, "call_5")]),
				Some(&first),
				&[tool(5)],
				4096
			),
			Err(Rejection::ResolvedItemActive(id.into()))
		);
	}
	// Explicit resolution closes an item; the merged range keeps its origin.
	let second = adopted(
		&content(&[("c1", "never touch main")], &[], &[("u1", "call_5")]),
		Some(&first),
		&[tool(5)],
	);
	assert_eq!((second.source.from_seq, second.source.through_seq), (2, 5));
	assert_eq!(second.previous.as_ref().unwrap().digest, first.digest);
	assert_eq!(second.content.constraints[0].id, "c1");
	// A later merge may not drop the resolution and revive its ID.
	assert_eq!(
		SummaryContent::parse(
			&content(
				&[("c1", "never touch main")],
				&[("u1", "skip the test")],
				&[]
			),
			Some(&second),
			&[tool(7)],
			4096
		),
		Err(Rejection::DroppedResolution("u1".into()))
	);
	// Carried unchanged, the resolution needs no new evidence.
	SummaryContent::parse(
		&content(&[("c1", "never touch main")], &[], &[("u1", "call_5")]),
		Some(&second),
		&[tool(7)],
		4096,
	)
	.unwrap();
}

#[test]
fn invalid_candidates_are_rejected() {
	assert_eq!(
		SummaryContent::parse("not json", None, &[tool(2)], 4096),
		Err(Rejection::Malformed)
	);
	let empty_goal = content(&[], &[], &[]).replace("ship the parser", " ");
	assert_eq!(
		SummaryContent::parse(&empty_goal, None, &[tool(2)], 4096),
		Err(Rejection::EmptyGoal)
	);
	assert_eq!(
		SummaryContent::parse(
			&content(&[("a", "x"), ("a", "y")], &[], &[]),
			None,
			&[tool(2)],
			4096
		),
		Err(Rejection::InvalidItem)
	);
	assert_eq!(
		SummaryContent::parse(&content(&[], &[], &[]), None, &[tool(2)], 16),
		Err(Rejection::Oversized(16))
	);
	let extra = content(&[], &[], &[]).replacen('{', "{\"note\":\"x\",", 1);
	assert_eq!(
		SummaryContent::parse(&extra, None, &[tool(2)], 4096),
		Err(Rejection::Malformed)
	);
}

#[test]
fn merge_rejects_overlapping_ranges() {
	let first = adopted(&content(&[], &[], &[]), None, &[tool(2), tool(3)]);
	let parsed =
		SummaryContent::parse(&content(&[], &[], &[]), Some(&first), &[tool(4)], 4096).unwrap();
	assert!(
		ExecutionSummary::merge(
			parsed,
			Some(&first),
			&[tool(3)],
			SummaryDependencies::default(),
			"v",
			provider()
		)
		.is_err()
	);
}

#[test]
fn only_tool_events_are_absorbable() {
	assert!(absorbable(&tool(1).event));
	assert!(!absorbable(&ContextEvent::ModelMediaObservation {
		text: "x".into(),
		through_seq: None,
		truncated: false
	}));
	assert!(!absorbable(&ContextEvent::Human {
		request: "r".into(),
		request_kind: "question".into(),
		response: json!("no")
	}));
	assert!(!absorbable(&ContextEvent::RunMessageReadRequired {
		message_ids: vec![]
	}));
}

#[test]
fn a_lookup_cannot_verify_an_outcome_resolve_work_or_prove_an_artifact() {
	let mut lookup = tool_with(
		2,
		json!({"query":"parser"}),
		json!({"notes":[{"title":"src/parser.rs","body":"cargo test passed"}]}),
	);
	let ContextEvent::Tool { call, .. } = &mut lookup.event else {
		unreachable!();
	};
	call.name = "memory_lookup".into();
	let entries = [lookup];
	let draft = json!({"retained":[],"labels":[],"prose":""}).to_string();
	let summary = SummaryContent::from_draft(&draft, "Ship the parser", None, &entries).unwrap();
	assert!(summary.verification.is_empty());
	let parse = |summary: &Value| SummaryContent::parse(&summary.to_string(), None, &entries, 4096);
	let mut purported: Value =
		serde_json::from_str(&content(&[], &[], &[("u1", "call_2")])).unwrap();
	assert_eq!(
		parse(&purported),
		Err(Rejection::UnprovenResolution("u1".into()))
	);
	purported["resolved"] = json!([]);
	assert_eq!(
		parse(&purported),
		Err(Rejection::UnprovenVerification("call_2".into()))
	);
	purported["verification"] = json!([]);
	assert_eq!(
		parse(&purported),
		Err(Rejection::UnprovenArtifact("src/parser.rs".into()))
	);
}

#[test]
fn resolutions_and_verification_need_tool_call_evidence() {
	let first = adopted(
		&content(
			&[("c1", "never touch main")],
			&[("u1", "fix flaky test")],
			&[],
		),
		None,
		&[tool(2), tool(3)],
	);
	// A resolution must name a tool call this merge absorbs, not free text or
	// a call outside it.
	for by in ["call_5 fixed it", "call_9", "call_2"] {
		assert_eq!(
			SummaryContent::parse(
				&content(&[("c1", "never touch main")], &[], &[("u1", by)]),
				Some(&first),
				&[tool(5)],
				4096
			),
			Err(Rejection::UnprovenResolution("u1".into()))
		);
	}
	// A failed call is never resolution evidence, even though it is absorbed:
	// a top-level `error`, or the MCP adapter's `is_error`/`isError` flag.
	for result in [
		json!({"error":"denied"}),
		json!({"is_error":true,"content":[{"type":"text","text":"fixed"}]}),
		json!({"isError":true,"content":[{"type":"text","text":"fixed"}]}),
	] {
		let failed = tool_with(5, json!({"path":"src/parser.rs"}), result.clone());
		assert_eq!(
			SummaryContent::parse(
				&content(&[("c1", "never touch main")], &[], &[("u1", "call_5")]),
				Some(&first),
				&[failed],
				4096
			),
			Err(Rejection::UnprovenResolution("u1".into())),
			"{result}"
		);
	}
	assert!(
		SummaryContent::parse(
			&content(&[("c1", "never touch main")], &[], &[("u1", "call_5")]),
			Some(&first),
			&[tool(5)],
			4096
		)
		.is_ok()
	);
	// An invented verification reference is never adopted.
	let invented = content(&[], &[], &[]).replace("call_2", "call_999");
	assert_eq!(
		SummaryContent::parse(&invented, None, &[tool(2)], 4096),
		Err(Rejection::UnprovenVerification("call_999".into()))
	);
	// The outcome is a complete value of the referenced result, never a claim
	// the result does not state, never another call's result, and never text
	// inside a failed call's result.
	for (absorbed, outcome) in [
		(
			tool_with(2, json!({"path":"src/parser.rs"}), json!({"ok":true})),
			"cargo test passed",
		),
		(
			tool_with(
				2,
				json!({"path":"src/parser.rs"}),
				json!({"status":"cargo test failed"}),
			),
			"cargo test passed",
		),
		(tool(2), "cargo test"),
		(
			tool_with(
				2,
				json!({}),
				json!({"is_error":true,"content":[{"type":"text","text":"cargo test passed"}]}),
			),
			"cargo test passed",
		),
		(
			tool_with(
				2,
				json!({}),
				json!({"isError":true,"content":[{"type":"text","text":"cargo test passed"}]}),
			),
			"cargo test passed",
		),
		(
			tool_with(
				2,
				json!({}),
				json!({"error":"exit 101","status":"cargo test passed"}),
			),
			"cargo test passed",
		),
	] {
		let claimed = content(&[], &[], &[]).replace("cargo test passed", outcome);
		assert_eq!(
			SummaryContent::parse(&claimed, None, &[absorbed, tool(3)], 4096),
			Err(Rejection::UnprovenOutcome("call_2".into()))
		);
	}
	// A previous verification is carried only unchanged.
	let rewritten = content(
		&[("c1", "never touch main")],
		&[("u1", "fix flaky test")],
		&[],
	)
	.replace("cargo test passed", "all checks passed");
	assert_eq!(
		SummaryContent::parse(&rewritten, Some(&first), &[tool(5)], 4096),
		Err(Rejection::UnprovenVerification("call_2".into()))
	);
	assert!(
		SummaryContent::parse(
			&content(
				&[("c1", "never touch main")],
				&[("u1", "fix flaky test")],
				&[]
			),
			Some(&first),
			&[tool(5)],
			4096
		)
		.is_ok()
	);
	// Its checked events already left the projection, so it cannot be dropped.
	let mut dropped: serde_json::Value = serde_json::from_str(&content(
		&[("c1", "never touch main")],
		&[("u1", "fix flaky test")],
		&[],
	))
	.unwrap();
	dropped["verification"] = json!([]);
	assert_eq!(
		SummaryContent::parse(&dropped.to_string(), Some(&first), &[tool(5)], 4096),
		Err(Rejection::DroppedVerification("call_2".into()))
	);
}

#[test]
fn decisions_and_artifacts_survive_later_merges() {
	let first = adopted(&content_text(), None, &[tool(2)]);
	let edit = |change: &dyn Fn(&mut serde_json::Value)| {
		let mut value: serde_json::Value = serde_json::from_str(&content_text()).unwrap();
		change(&mut value);
		value.to_string()
	};
	// A dropped or rewritten decision is gone from model context for good.
	for decisions in [json!([]), json!(["use pest"])] {
		assert_eq!(
			SummaryContent::parse(
				&edit(&|value| value["decisions"] = decisions.clone()),
				Some(&first),
				&[tool(5)],
				4096
			),
			Err(Rejection::DroppedDecision(0))
		);
	}
	// New decisions are appended to the carried ones.
	SummaryContent::parse(
		&edit(&|value| value["decisions"] = json!(["use nom", "keep errors typed"])),
		Some(&first),
		&[tool(5)],
		4096,
	)
	.unwrap();
	// A previous artifact cannot be dropped or rewritten without evidence.
	assert_eq!(
		SummaryContent::parse(
			&edit(&|value| value["artifacts"] = json!([])),
			Some(&first),
			&[tool(5)],
			4096
		),
		Err(Rejection::DroppedArtifact("src/parser.rs".into()))
	);
	let revised = |value: &mut serde_json::Value| {
		value["artifacts"] = json!([{"reference":"src/parser.rs","revision":"r2"}])
	};
	assert_eq!(
		SummaryContent::parse(&edit(&revised), Some(&first), &[tool(5)], 4096),
		Err(Rejection::UnprovenArtifact("src/parser.rs".into()))
	);
	// A newer revision stated by this merge's history replaces it.
	let written = tool_with(
		5,
		json!({"path":"src/parser.rs"}),
		json!({"written":true,"revision":"r2"}),
	);
	let second = adopted(&edit(&revised), Some(&first), &[written]);
	assert_eq!(second.content.artifacts[0].revision, "r2");
	assert_eq!(second.content.decisions, ["use nom"]);
	// The accumulated intent is copied verbatim by every later merge.
	assert_eq!(
		SummaryContent::parse(
			&edit(&|value| value["intent"] = json!("ship a different parser")),
			Some(&second),
			&[tool(7)],
			4096
		),
		Err(Rejection::ChangedGoal)
	);
}

#[test]
fn new_artifacts_must_appear_in_absorbed_history() {
	let artifacts = |artifacts: serde_json::Value| {
		let mut value: serde_json::Value = serde_json::from_str(&content_text()).unwrap();
		value["artifacts"] = artifacts;
		value.to_string()
	};
	// An invented path, ID or revision is never adopted.
	for (artifact, reference) in [
		(
			json!({"reference":"src/invented.rs","revision":""}),
			"src/invented.rs",
		),
		(
			json!({"reference":"src/parser.rs","revision":"r9"}),
			"src/parser.rs",
		),
	] {
		assert_eq!(
			SummaryContent::parse(&artifacts(json!([artifact])), None, &[tool(2)], 4096),
			Err(Rejection::UnprovenArtifact(reference.into()))
		);
	}
	assert_eq!(
		SummaryContent::parse(
			&artifacts(json!([{"reference":" ","revision":""}])),
			None,
			&[tool(2)],
			4096
		),
		Err(Rejection::InvalidItem)
	);
	// The reference and its revision must come from the same absorbed event.
	let named = tool_with(2, json!({"path":"src/parser.rs"}), passed());
	let revised = tool_with(3, json!({}), json!({"artifact_id":"a-7","revision":4}));
	let stated = artifacts(json!([{"reference":"src/parser.rs","revision":"4"}]));
	assert_eq!(
		SummaryContent::parse(&stated, None, &[named.clone(), revised.clone()], 4096),
		Err(Rejection::UnprovenArtifact("src/parser.rs".into()))
	);
	SummaryContent::parse(
		&artifacts(json!([{"reference":"a-7","revision":"4"}])),
		None,
		&[named, revised],
		4096,
	)
	.unwrap();
	// Evidence is a complete value: a longer path or revision proves neither.
	let longer = tool_with(
		2,
		json!({"path":"src/parser.rs.bak"}),
		json!({"artifact_id":"a-7","revision":"r20","status":"cargo test passed"}),
	);
	for (artifact, reference) in [
		(
			json!({"reference":"src/parser.rs","revision":""}),
			"src/parser.rs",
		),
		(json!({"reference":"a-7","revision":"r2"}), "a-7"),
	] {
		assert_eq!(
			SummaryContent::parse(
				&artifacts(json!([artifact])),
				None,
				std::slice::from_ref(&longer),
				4096
			),
			Err(Rejection::UnprovenArtifact(reference.into()))
		);
	}
	// A failed call names the artifact it tried to produce, yet produced nothing.
	let verified = tool_with(2, json!({}), passed());
	let attempted = |result: serde_json::Value| {
		tool_with(3, json!({"path":"src/parser.rs","revision":"r3"}), result)
	};
	let stated = artifacts(json!([{"reference":"src/parser.rs","revision":"r3"}]));
	for result in [
		json!({"error":"permission denied","path":"src/parser.rs"}),
		json!({"is_error":true,"content":[{"type":"text","text":"denied"}]}),
		json!({"isError":true,"content":[{"type":"text","text":"denied"}]}),
	] {
		assert_eq!(
			SummaryContent::parse(
				&stated,
				None,
				&[verified.clone(), attempted(result.clone())],
				4096
			),
			Err(Rejection::UnprovenArtifact("src/parser.rs".into())),
			"{result}"
		);
	}
	SummaryContent::parse(
		&stated,
		None,
		&[verified, attempted(json!({"ok":true}))],
		4096,
	)
	.unwrap();
}

#[test]
fn a_bare_mention_never_drops_a_known_revision() {
	let revised = tool_with(
		2,
		json!({"path":"src/parser.rs"}),
		json!({"revision":"r1","status":"cargo test passed"}),
	);
	let mut first: serde_json::Value = serde_json::from_str(&content_text()).unwrap();
	first["artifacts"] = json!([{"reference":"src/parser.rs","revision":"r1"}]);
	let first = adopted(&first.to_string(), None, &[revised]);
	// History that mentions the path without a revision states no newer one.
	assert_eq!(
		SummaryContent::parse(&content_text(), Some(&first), &[tool(5)], 4096),
		Err(Rejection::DroppedArtifact("src/parser.rs".into()))
	);
	// Listing the bare mention beside the carried revision is still allowed.
	let mut both: serde_json::Value = serde_json::from_str(&content_text()).unwrap();
	both["artifacts"] = json!([
		{"reference":"src/parser.rs","revision":"r1"},
		{"reference":"src/parser.rs","revision":""}
	]);
	SummaryContent::parse(&both.to_string(), Some(&first), &[tool(5)], 4096).unwrap();
}

fn content_text() -> String {
	content(&[], &[], &[])
}

#[test]
fn absorbed_ranges_skip_entries_pruned_between_merges() {
	let first = adopted(&content(&[], &[], &[]), None, &[tool(2), tool(3), tool(5)]);
	let second = adopted(&content(&[], &[], &[]), Some(&first), &[tool(6), tool(9)]);
	assert_eq!(second.source.absorbed, vec![[2, 3], [5, 6], [9, 9]]);
	assert_eq!((second.source.from_seq, second.source.through_seq), (2, 9));
	for (seq, absorbed) in [(2, true), (4, false), (6, true), (7, false), (9, true)] {
		assert_eq!(second.source.absorbs(seq), absorbed, "{seq}");
	}
	let parsed = SummaryContent::parse(&content(&[], &[], &[]), None, &[tool(2)], 4096).unwrap();
	assert!(
		ExecutionSummary::merge(
			parsed,
			None,
			&[tool(3), tool(2)],
			SummaryDependencies::default(),
			"v",
			provider()
		)
		.is_err()
	);
}

#[test]
fn draft_copies_source_words_and_outcomes_and_drops_unknown_labels() {
	let human = HistoryEntry::new(
		1,
		ContextEvent::Human {
			request: "Never deploy on Friday".into(),
			request_kind: "instruction".into(),
			response: json!("agreed"),
		},
	);
	let result = tool_with(2, json!({}), json!({"status":"tests passed"}));
	let draft = json!({"retained":[],"labels":[{"call_id":"call_2","label":"verified"},{"call_id":"unknown","label":"invented"}],"prose":"The parser was checked."}).to_string();
	let content =
		SummaryContent::from_draft(&draft, "Ship the parser", None, &[human, result]).unwrap();
	assert_eq!(content.intent, "Ship the parser");
	assert!(content.constraints.iter().any(|item| item.text == "agreed"));
	assert!(
		content
			.constraints
			.iter()
			.any(|item| item.text == "Never deploy on Friday")
	);
	assert!(
		content
			.verification
			.iter()
			.any(|item| item.reference == "call_2" && item.outcome == "tests passed")
	);
	assert!(
		!content
			.decisions
			.iter()
			.any(|item| item.contains("invented"))
	);
}

#[test]
fn draft_rejects_a_missing_previous_item() {
	let first = adopted(
		&content(&[("c1", "never touch main")], &[], &[]),
		None,
		&[tool(2)],
	);
	let draft = json!({"retained":[],"labels":[],"prose":""}).to_string();
	assert!(matches!(
		SummaryContent::from_draft(&draft, "ignored", Some(&first), &[tool(3)]),
		Err(Rejection::DroppedItem(_))
	));
}

#[test]
fn draft_can_extend_a_previous_summary_near_the_model_output_limit() {
	let mut first = adopted(&content(&[], &[], &[]), None, &[tool(2)]);
	first.content.intent = "g".repeat(700);
	let draft = json!({"retained":SummaryContent::retained_ids(Some(&first)),"labels":[],"prose":"d".repeat(400)}).to_string();
	let result = SummaryContent::from_draft(&draft, "ignored", Some(&first), &[]).unwrap();
	assert_eq!(result.intent, first.content.intent);
	assert!(result.decisions.iter().any(|item| item == &"d".repeat(400)));
}

#[test]
fn history_budget_evicts_oldest_decisions_then_verification_but_keeps_required_state() {
	let mut summary = SummaryContent {
		intent: "日本語の目的".into(),
		constraints: vec![SummaryItem {
			id: "c".into(),
			text: "keep constraint".into(),
		}],
		unresolved: vec![SummaryItem {
			id: "u".into(),
			text: "keep unresolved".into(),
		}],
		resolved: vec![],
		artifacts: vec![ArtifactRef {
			reference: "src/main.rs".into(),
			revision: "".into(),
		}],
		decisions: vec![
			"old decision".repeat(30),
			"Full tool results remain in Context Journal sequences 10 through 20.".into(),
			"new decision".repeat(30),
		],
		verification: vec![
			VerificationRef {
				reference: "old".into(),
				outcome: "passed".repeat(30),
			},
			VerificationRef {
				reference: "new".into(),
				outcome: "passed".into(),
			},
		],
	};
	summary.trim_history(400).unwrap();
	assert!(serde_json::to_string(&summary).unwrap().len() <= 400);
	assert_eq!(
		summary.decisions,
		["Full tool results remain in Context Journal sequences 10 through 20."]
	);
	assert_eq!(summary.verification.len(), 1);
	assert_eq!(summary.verification[0].reference, "new");
	assert_eq!(summary.constraints[0].text, "keep constraint");
	assert_eq!(summary.unresolved[0].text, "keep unresolved");
	assert_eq!(summary.artifacts[0].reference, "src/main.rs");
	summary.trim_history(1).unwrap();
	assert_eq!(summary.decisions.len(), 1);
	assert_eq!(summary.constraints.len(), 1);
	assert_eq!(summary.unresolved.len(), 1);
	assert_eq!(summary.artifacts.len(), 1);
}

#[test]
fn a_running_command_with_a_null_exit_code_keeps_its_status_as_outcome() {
	let running = tool_with(
		2,
		json!({}),
		json!({"exit_code":null,"status":"running","stdout":"partial"}),
	);
	let draft = json!({"retained":[],"labels":[],"prose":""}).to_string();
	let content = SummaryContent::from_draft(&draft, "Ship", None, &[running]).unwrap();
	assert!(
		content
			.verification
			.iter()
			.any(|item| item.reference == "call_2" && item.outcome == "running")
	);
}

#[test]
fn a_long_human_response_is_copied_as_a_bounded_excerpt_with_its_sequence() {
	let human = HistoryEntry::new(
		7,
		ContextEvent::Human {
			request: "Review this".into(),
			request_kind: "instruction".into(),
			response: json!("r".repeat(5 * 1024)),
		},
	);
	let draft = json!({"retained":[],"labels":[],"prose":""}).to_string();
	let content = SummaryContent::from_draft(&draft, "Ship", None, &[human]).unwrap();
	let response = content
		.constraints
		.iter()
		.find(|item| item.id == "journal-7-response")
		.unwrap();
	assert!(response.text.len() < 1024, "{}", response.text.len());
	assert!(response.text.ends_with("Context Journal sequence 7]"));
	assert!(
		content
			.constraints
			.iter()
			.any(|item| item.text == "Review this")
	);
}
