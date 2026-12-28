mod back_passes;
mod evidence;
mod external_agent;
mod joins;
mod limits;
mod simulator;
mod work_queue_items;
mod work_queues;

use super::*;
use crate::agent_result::NoticeText;
use serde_json::{Value, json};

fn agent(id: &str) -> Value {
	json!({"id":id,"agent":"worker@1","why":"standard"})
}

fn one() -> Value {
	json!({"participants":[agent("a")],"threads":[],
        "entry_points":["a"],"exit_points":["a"],"why_entry_exit":"standard"})
}

fn directed_thread(a: &str, b: &str, ask: bool, i: usize) -> Value {
	let mut thread = json!({"id":format!("link-{i}"),"participants":[a,b],"writers":[a,b],"ask":[],"pass":[],"why":"standard"});
	thread[if ask { "ask" } else { "pass" }] = json!([[a, b]]);
	thread
}

fn flow(
	names: &[&str],
	entries: &[&str],
	exits: &[&str],
	ask: &[(&str, &str)],
	pass: &[(&str, &str)],
) -> Topology {
	let mut doc = one();
	doc["participants"] = json!(names.iter().map(|s| agent(s)).collect::<Vec<_>>());
	doc["entry_points"] = json!(entries);
	doc["exit_points"] = json!(exits);
	doc["threads"] = json!(
		ask.iter()
			.map(|p| (p, true))
			.chain(pass.iter().map(|p| (p, false)))
			.enumerate()
			.map(|(i, (&(a, b), is_ask))| directed_thread(a, b, is_ask, i))
			.collect::<Vec<_>>()
	);
	decode(&doc.to_string()).unwrap()
}

fn link() -> Value {
	json!({"id":"ab","participants":["a","b"],"writers":["a","b"],"ask":[],"pass":[],"why":"standard"})
}

fn errors(v: &Value) -> Vec<Violation> {
	match decode(&v.to_string()) {
		Ok(doc) => validate(&doc, &ALL_PARTICIPANTS),
		Err(e) => e,
	}
}

fn has(errors: &[Violation], rule: Rule, code: &str, path: &str) {
	assert!(
		errors
			.iter()
			.any(|e| e.rule == rule && e.code == code && e.path == path),
		"{errors:#?}"
	);
}

#[test]
fn size_counts_bytes_before_parsing_and_text_counts_scalars() {
	let mut doc = one();
	doc["participants"][0]["why"] = json!("界".repeat(500));
	let mut input = doc.to_string();
	input.push_str(&" ".repeat(MAX_DOCUMENT_BYTES - input.len()));
	assert!(parse(&input, &ALL_PARTICIPANTS).is_ok());
	assert_eq!(
		parse(&("!".repeat(MAX_DOCUMENT_BYTES + 1)), &ALL_PARTICIPANTS).unwrap_err()[0].code,
		"document_size"
	);
	doc["participants"][0]["why"] = json!("界".repeat(501));
	doc["why_entry_exit"] = json!("　 ");
	let e = errors(&doc);
	for (code, path) in [
		("why_length", "/participants/0/why"),
		("why_length", "/why_entry_exit"),
	] {
		has(&e, Rule::Form, code, path);
	}
}

#[test]
fn asked_spoke_can_return_without_being_an_exit_but_passed_work_cannot() {
	let mut doc = one();
	doc["participants"] = json!([agent("a"), agent("b")]);
	let mut thread = link();
	thread["ask"] = json!([["a", "b"]]);
	doc["threads"] = json!([thread]);
	assert!(errors(&doc).is_empty());
	doc["threads"][0]["ask"] = json!([]);
	has(
		&errors(&doc),
		Rule::Reachability,
		"unreachable",
		"/participants/1",
	);
	doc["threads"][0]["pass"] = json!([["a", "b"]]);
	has(
		&errors(&doc),
		Rule::Carriers,
		"stranded_carrier",
		"/participants/1",
	);
}

#[test]
fn people_nodes_and_board_rules_use_the_written_relations() {
	let mut doc = one();
	doc["participants"] = json!([agent("a"),{"id":"b","node":"remote","why":"standard"},
        {"id":"c","person":"requester","why":"standard"}]);
	let mut thread = link();
	thread["participants"] = json!(["a", "b", "c"]);
	thread["writers"] = json!(["a"]);
	thread["pass"] = json!([["a", "b"]]);
	thread["ask"] = json!([["b", "c"]]);
	thread["wake"] = json!({"moderator":"c"});
	doc["threads"] = json!([thread]);
	doc["entry_points"] = json!(["a", "c"]);
	let e = errors(&doc);
	has(&e, Rule::EntryExit, "person_point", "/entry_points/1");
	has(
		&e,
		Rule::PeopleAndNodes,
		"node_thread",
		"/threads/0/participants/1",
	);
	has(
		&e,
		Rule::PeopleAndNodes,
		"person_receiver",
		"/threads/0/ask/0/1",
	);
	has(&e, Rule::PeopleAndNodes, "node_giver", "/threads/0/ask/0/0");
	has(
		&e,
		Rule::PeopleAndNodes,
		"node_pass_target",
		"/threads/0/pass/0/1",
	);
	has(
		&e,
		Rule::Boards,
		"board_moderator",
		"/threads/0/wake/moderator",
	);
	assert!(!e.iter().any(|e| e.rule == Rule::Reachability));
}

#[test]
fn board_uses_distinct_members_and_writers_for_reachability() {
	let mut doc = one();
	let mut board = link();
	let names: Vec<String> = (1..=9).map(|i| format!("m{i}")).collect();
	doc["participants"] = json!(names.iter().map(|s| agent(s)).collect::<Vec<_>>());
	doc["entry_points"] = json!([names[0]]);
	doc["exit_points"] = json!([names[0]]);
	board["participants"] = json!(names);
	board["writers"] = json!([names[0]]);
	board["wake"] = json!("all");
	doc["threads"] = json!([board]);
	let e = errors(&doc);
	has(&e, Rule::Boards, "wake_all_limit", "/threads/0/wake");
	assert!(!e.iter().any(|e| e.rule == Rule::Reachability));
	doc["threads"][0]["writers"] = json!([]);
	let e = errors(&doc);
	has(&e, Rule::Boards, "board_writers", "/threads/0/writers");
	has(&e, Rule::Reachability, "unreachable", "/participants/1");
}

#[test]
fn admission_collects_one_stage_before_interpreting_its_output() {
	let mut doc = one();
	doc["threads"] = json!([link()]);
	doc["entry_points"] = json!([]);
	let e = parse(&doc.to_string(), &ALL_PARTICIPANTS).unwrap_err();
	assert!(e.len() >= 2 && e.iter().all(|v| v.rule == Rule::Form));
	doc["participants"] = json!([agent("a"), agent("b")]);
	let e = parse(&doc.to_string(), &ALL_PARTICIPANTS).unwrap_err();
	has(&e, Rule::EntryExit, "empty_points", "/entry_points");
	doc["threads"] = json!([]);
	doc["entry_points"] = json!(["a"]);
	has(
		&parse(&doc.to_string(), &ALL_PARTICIPANTS).unwrap_err(),
		Rule::Reachability,
		"unreachable",
		"/participants/1",
	);
}

#[test]
fn duplicate_ids_and_thread_local_references_are_reported_at_their_use() {
	let mut doc = one();
	doc["participants"] = json!([agent("a"), agent("b"), agent("b"), agent("c")]);
	let mut t = link();
	t["id"] = json!("a");
	t["writers"] = json!(["c"]);
	t["pass"] = json!([["a", "c"]]);
	doc["threads"] = json!([t]);
	let e = errors(&doc);
	for (code, path) in [
		("duplicate_id", "/participants/2/id"),
		("duplicate_id", "/threads/0/id"),
		("outside_thread", "/threads/0/writers/0"),
		("outside_thread", "/threads/0/pass/0/1"),
	] {
		has(&e, Rule::Form, code, path);
	}
}

#[test]
fn routed_fixtures_deliver_every_copy_and_join_once() {
	use std::collections::VecDeque;
	let cases: Vec<Value> = serde_json::from_str(include_str!("tests/runtime_cases.json")).unwrap();
	for case in cases {
		let name = case["name"].as_str().unwrap();
		let doc = parse(&case["document"].to_string(), &ALL_PARTICIPANTS)
			.unwrap_or_else(|v| panic!("{name}: {v:?}"));
		let mut work = team::Work::default();
		let mut ready: VecDeque<_> = work.handoff(&doc, "Check the report.").unwrap().into();
		for step in case["steps"].as_array().unwrap() {
			let from = ready
				.pop_front()
				.unwrap_or_else(|| panic!("{name}: no ready participant at {step}"))
				.recipient
				.unwrap();
			let fields: Vec<_> = step.as_str().unwrap().split(':').collect();
			let notices = match fields.as_slice() {
				["ask", link, to] => work.ask(&doc, &from, &format!("link-{link}"), to, "Review"),
				["pass"] => work
					.pass(&doc, &from, "Draft", None, DEFAULT_MAX_ROUNDS)
					.map(|pass| pass.notices),
				["return"] => {
					if name == "bounded return to entry" {
						assert!(
							work.pass(&doc, &from, "extra round", None, DEFAULT_MAX_ROUNDS)
								.is_err()
						);
					}
					work.answer(&doc, &from, "Checked")
				}
				_ => panic!("Invalid step {step}"),
			}
			.unwrap_or_else(|error| panic!("{name} {step}: {error}"));
			ready.extend(notices);
		}
		assert_eq!(ready.len(), 1, "{name}");
		assert!(ready[0].recipient.is_none(), "{name}");
	}
}

#[test]
fn board_posts_wake_the_declared_readers() {
	let cases: Vec<Value> = serde_json::from_str(include_str!("tests/runtime_cases.json")).unwrap();
	let doc = &cases.iter().find(|c| c["name"] == "board").unwrap()["document"];
	for (wake, from, named, expected) in [
		(json!("named"), "a", vec!["c"], vec!["c"]),
		(json!("all"), "a", vec![], vec!["b", "c"]),
		(json!({"moderator":"b"}), "a", vec!["c"], vec!["b"]),
		(json!({"moderator":"b"}), "b", vec!["c"], vec!["c"]),
	] {
		let mut doc = doc.clone();
		doc["threads"][0]["wake"] = wake;
		let doc = parse(&doc.to_string(), &ALL_PARTICIPANTS).unwrap();
		let named: Vec<String> = named.into_iter().map(str::to_owned).collect();
		assert_eq!(
			team::note_recipients(&doc.threads[0], from, &named).unwrap(),
			expected
		);
		assert!(team::note_recipients(&doc.threads[0], "outside", &named).is_err());
		assert!(team::note_recipients(&doc.threads[0], from, &["outside".into()]).is_err());
	}
}

#[test]
fn outstanding_mesh_asks_keep_their_thread_and_cannot_wait_on_each_other() {
	let cases: Vec<Value> = serde_json::from_str(include_str!("tests/runtime_cases.json")).unwrap();
	let mesh = &cases
		.iter()
		.find(|case| case["name"] == "reciprocal asks")
		.unwrap()["document"];
	let doc = parse(&mesh.to_string(), &ALL_PARTICIPANTS).unwrap();
	let mut work = team::Work::default();
	work.handoff(&doc, "Review").unwrap();
	work.ask(&doc, "a", "link-ab", "b", "Check the details")
		.unwrap();
	assert_eq!(
		work.ask(&doc, "b", "link-ab", "a", "Check first")
			.unwrap_err(),
		"This ask would create a circular wait."
	);
	let mut renamed = doc.clone();
	renamed.threads[0].id = "replacement".into();
	assert!(work.check_replacement(&renamed).is_err());
	work.answer(&doc, "b", "Checked").unwrap();
	assert!(work.check_replacement(&renamed).is_ok());
}

#[test]
fn replacement_keeps_an_exit_point_reachable_for_held_work() {
	let cases: Vec<Value> = serde_json::from_str(include_str!("tests/runtime_cases.json")).unwrap();
	let mesh = &cases
		.iter()
		.find(|case| case["name"] == "reciprocal asks")
		.unwrap()["document"];
	let doc = parse(&mesh.to_string(), &ALL_PARTICIPANTS).unwrap();
	let mut work = team::Work::default();
	work.handoff(&doc, "Review").unwrap();
	assert!(work.check_replacement(&doc).is_ok());
	let mut replacement = doc.clone();
	replacement.exit_points = vec!["b".into()];
	assert!(work.check_replacement(&replacement).is_err());
}

#[test]
fn concurrent_handoffs_to_one_node_keep_their_own_returns() {
	let mut doc = one();
	doc["participants"][0] =
		json!({"id":"a","node":"aidash://peer/brave-otter-k3m9q2xa","why":"Keeps the receipts."});
	let doc = parse(&doc.to_string(), &ALL_PARTICIPANTS).unwrap();
	let first = uuid::Uuid::from_u128(1);
	let second = uuid::Uuid::from_u128(2);
	let mut work = team::Work::default();
	work.handoff(&doc, "first").unwrap();
	work.bind_node("a", first, None).unwrap();
	work.handoff(&doc, "second").unwrap();
	work.bind_node("a", second, None).unwrap();
	assert!(
		work.answer_node(&doc, "a", uuid::Uuid::nil(), "wrong")
			.is_err()
	);
	assert!(
		work.answer_node(&doc, "a", second, "second result")
			.unwrap()
			.is_empty()
	);
	assert!(work.unfinished("a"));
	assert!(work.answer_node(&doc, "a", second, "duplicate").is_err());
	let done = work.answer_node(&doc, "a", first, "first result").unwrap();
	assert_eq!(
		done,
		vec![team::Notice {
			recipient: None,
			messages: vec![
				NoticeText::agent("second result"),
				NoticeText::agent("first result")
			],
			pieces: Vec::new(),
		}]
	);
}

fn rendered(texts: &[crate::agent_result::NoticeText]) -> Vec<String> {
	texts.iter().map(|text| text.render()).collect()
}

/// What a receiver reads about the Host Return of `host_input(id)`.
fn returned(id: u128) -> String {
	crate::agent_result::NoticeText::from(crate::agent_result::TeamNotice::HostReturned {
		message: uuid::Uuid::from_u128(id),
	})
	.render()
}

fn host_input(id: u128) -> crate::federation::execution::node_handoff::ConfirmedInput {
	crate::federation::execution::node_handoff::ConfirmedInput {
		thread: uuid::Uuid::from_u128(id + 100),
		message: uuid::Uuid::from_u128(id),
		attachments: vec![
			crate::federation::execution::node_handoff::ConfirmedAttachment {
				id: uuid::Uuid::from_u128(id + 200),
				sha256: format!("{id:064x}"),
			},
		],
	}
}

#[test]
fn host_return_to_a_node_pins_each_completion_message_and_its_attachments() {
	let mut doc = one();
	doc["participants"] = json!([agent("a"),agent("b"),{"id":"c","node":"aidash://peer/brave-otter-k3m9q2xa","why":"Audit"}]);
	doc["entry_points"] = json!(["a", "b"]);
	doc["exit_points"] = json!(["c"]);
	doc["threads"] = json!([
		{"id":"ac","participants":["a","c"],"writers":["a","c"],"pass":[["a","c"]],"ask":[],"why":"Read"},
		{"id":"bc","participants":["b","c"],"writers":["b","c"],"pass":[["b","c"]],"ask":[],"why":"Check"}
	]);
	let doc = decode(&doc.to_string()).unwrap();
	let mut work = team::Work::default();
	work.handoff(&doc, "request").unwrap();
	// The join waits for b, so the first Host Return stays buffered.
	let (waiting, notices) = work
		.host_return(&doc, "a", &host_input(1), DEFAULT_MAX_ROUNDS)
		.unwrap();
	assert!(notices.is_empty());
	assert!(!waiting.unfinished("a"));
	assert!(waiting.node_inputs("c", None, &[]).is_empty());
	let restored: team::Work = serde_json::from_value(json!(waiting)).unwrap();
	let (mut joined, notices) = restored
		.host_return(&doc, "b", &host_input(2), DEFAULT_MAX_ROUNDS)
		.unwrap();
	assert_eq!(notices.len(), 1);
	assert_eq!(notices[0].recipient.as_deref(), Some("c"));
	assert_eq!(rendered(&notices[0].messages), [returned(1), returned(2)]);
	assert!(joined.node_inputs("a", None, &[]).is_empty());
	assert_eq!(
		joined.node_inputs("c", None, &[]),
		[host_input(1), host_input(2)]
	);
	joined
		.bind_node("c", uuid::Uuid::from_u128(10), None)
		.unwrap();
	assert!(joined.node_inputs("c", None, &[]).is_empty());

	// An explicit pass carries no host pin, but releases the buffered one.
	let mut explicit = restored.clone();
	explicit
		.pass(&doc, "b", "checked", None, DEFAULT_MAX_ROUNDS)
		.unwrap();
	assert_eq!(explicit.node_inputs("c", None, &[]), [host_input(1)]);
	assert_eq!(
		explicit.node_inputs("c", None, &[host_input(1)]),
		[host_input(1)]
	);
}

#[test]
fn host_return_answers_asks_and_passes_only_to_a_unique_target() {
	let mut doc = one();
	doc["participants"] = json!([agent("a"), agent("b"), agent("c")]);
	doc["entry_points"] = json!(["a", "b"]);
	doc["exit_points"] = json!(["c"]);
	doc["threads"] = json!([
		{"id":"ab","participants":["a","b"],"writers":["a","b"],"ask":[["a","b"]],"pass":[],"why":"Review"},
		{"id":"bc","participants":["b","c"],"writers":["b","c"],"ask":[],"pass":[["b","c"]],"why":"Publish"}
	]);
	let mut doc = decode(&doc.to_string()).unwrap();
	let mut work = team::Work::default();
	work.handoff(&doc, "request").unwrap();
	let a_before = work.held_revision("a").unwrap();
	let b_before = work.held_revision("b").unwrap();
	assert!(work.answer(&doc, "b", "premature").is_err());
	assert_eq!(work.held_revision("b"), Some(b_before));
	work.ask(&doc, "a", "ab", "b", "review").unwrap();
	assert_eq!(work.held_revision("a"), Some(a_before));
	assert_ne!(work.held_revision("b"), Some(b_before));
	let b_after_ask = work.held_revision("b").unwrap();
	work.enqueued("b");
	assert_ne!(work.held_revision("b"), Some(b_after_ask));
	let (after, notices) = work
		.host_return(&doc, "b", &host_input(1), DEFAULT_MAX_ROUNDS)
		.unwrap();
	assert_eq!(notices.len(), 2);
	for target in ["a", "c"] {
		assert!(
			notices
				.iter()
				.any(|n| n.recipient.as_deref() == Some(target)
					&& rendered(&n.messages) == [returned(1)])
		);
	}
	assert!(!after.unfinished("b"));
	assert!(after.unfinished("a") && after.unfinished("c"));
	// A Host Return to an agent seat pins nothing.
	assert!(after.node_inputs("c", None, &[]).is_empty());

	let mut no_route = doc.clone();
	no_route.threads.retain(|thread| thread.id != "bc");
	let (after, notices) = work
		.host_return(&no_route, "b", &host_input(1), DEFAULT_MAX_ROUNDS)
		.unwrap();
	assert_eq!(notices.len(), 1);
	assert_eq!(notices[0].recipient.as_deref(), Some("a"));
	assert!(after.unfinished("b"));

	doc.exit_points = vec!["a".into(), "b".into()];
	let (after, notices) = work
		.host_return(&doc, "b", &host_input(1), DEFAULT_MAX_ROUNDS)
		.unwrap();
	assert_eq!(notices.len(), 1);
	assert_eq!(notices[0].recipient.as_deref(), Some("a"));
	let (_, notices) = after
		.host_return(&doc, "a", &host_input(2), DEFAULT_MAX_ROUNDS)
		.unwrap();
	assert_eq!(notices[0].recipient, None);
	assert_eq!(rendered(&notices[0].messages), [returned(1), returned(2)]);
}

fn queued(item: Value) -> Value {
	json!({"participants":[agent("ocr")],
		"threads":[],"entry_points":["ocr"],"exit_points":["ocr"],"why_entry_exit":"standard",
		"load_balancing":[{"queue":"books","members":["ocr"],"why":"standard","completion_criteria":"standard",
			"source":{"items":[item]}}]})
}

#[test]
fn malformed_queue_items_name_the_unknown_and_missing_fields() {
	let item = "/load_balancing/0/source/items/0";
	let e = errors(&queued(
		json!({"item_id":"growth","payload":"2oku-to-10oku v1"}),
	));
	has(&e, Rule::Form, "unknown_field", &format!("{item}/payload"));
	has(
		&e,
		Rule::Form,
		"missing_field",
		&format!("{item}/instruction"),
	);
	assert!(!e.iter().any(|v| v.code == "document_variant"), "{e:#?}");
	let e = errors(&queued(json!({"id":"growth","payload":"2oku-to-10oku v1"})));
	has(&e, Rule::Form, "unknown_field", &format!("{item}/id"));
	has(&e, Rule::Form, "missing_field", &format!("{item}/item_id"));
	has(
		&e,
		Rule::Form,
		"missing_field",
		&format!("{item}/instruction"),
	);
	for ok in [
		json!("2oku-to-10oku v1"),
		json!({"item_id":"growth","instruction":"Transcribe it."}),
	] {
		decode(&queued(ok).to_string()).unwrap();
	}
}

#[test]
fn task_plans_name_the_fields_of_their_malformed_topologies() {
	let plan = json!({"tasks":[{"id":"t","deliverable":"d","completion_criteria":"c","dependencies":[],
		"topology":queued(json!({"item_id":"growth","payload":"2oku-to-10oku v1"}))}]});
	let e = task_plan::decode(&plan.to_string()).unwrap_err();
	let item = "/tasks/0/topology/load_balancing/0/source/items/0";
	has(&e, Rule::Form, "unknown_field", &format!("{item}/payload"));
	has(
		&e,
		Rule::Form,
		"missing_field",
		&format!("{item}/instruction"),
	);
	let e = task_plan::decode(r#"{"tasks":[{"id":"t"}]"#).unwrap_err();
	has(&e, Rule::Form, "task_plan_document", "");
}
