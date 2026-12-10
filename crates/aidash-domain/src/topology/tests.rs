mod compositions;
mod joins;
mod limits;
mod shapes;
mod simulator;
mod work_queues;

use super::*;
use serde_json::{Value, json};

fn agent(id: &str) -> Value {
	json!({"id":id,"agent":"worker@1","why":"standard"})
}

fn one() -> Value {
	json!({"participants":[agent("a")],"threads":[],"shape":{"one":"a","why":"standard"},
        "entry_points":["a"],"exit_points":["a"],"why_entry_exit":"standard"})
}

fn link() -> Value {
	json!({"id":"ab","participants":["a","b"],"writers":["a","b"],"ask":[],"pass":[],"why":"standard"})
}

fn errors(v: &Value) -> Vec<Violation> {
	match decode(&v.to_string()) {
		Ok(doc) => validate(&doc, &STAGE_ONE),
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
fn one_round_trips_and_matches_schema() {
	let value = one();
	let doc = parse(&value.to_string(), &STAGE_ONE).unwrap();
	let schema = serde_json::to_value(schemars::schema_for!(Topology)).unwrap();
	let validator = jsonschema::validator_for(&schema).unwrap();
	assert!(validator.is_valid(&value));
	assert!(parse(&serde_json::to_string(&doc).unwrap(), &STAGE_ONE).is_ok());
	for path in ["/shape", "/participants/0", ""] {
		let mut bad = value.clone();
		bad.pointer_mut(path).unwrap()["unknown"] = json!(true);
		assert!(!validator.is_valid(&bad));
		assert!(parse(&bad.to_string(), &STAGE_ONE).is_err());
	}
}

#[test]
fn size_counts_bytes_before_parsing_and_text_counts_scalars() {
	let mut doc = one();
	doc["participants"][0]["why"] = json!("界".repeat(500));
	let mut input = doc.to_string();
	input.push_str(&" ".repeat(MAX_DOCUMENT_BYTES - input.len()));
	assert!(parse(&input, &STAGE_ONE).is_ok());
	assert_eq!(
		parse(&("!".repeat(MAX_DOCUMENT_BYTES + 1)), &STAGE_ONE).unwrap_err()[0].code,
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
fn vocabulary_is_decoded_before_host_support_is_checked() {
	let child = one()["shape"].clone();
	for mut shape in [
		json!({"chain":["a","b"]}),
		json!({"star":{"hub":"a","spokes":["b"]}}),
		json!({"tree":{"root":"a","children":{"a":["b"]}}}),
		json!({"ring":{"order":["a","b"],"rounds":2}}),
		json!({"mesh":{"members":["a","b"]}}),
		json!({"board":{"members":["a","b"],"wake":{"moderator":"a"}}}),
		json!({"parallel":[child,child]}),
		json!({"series":[child,child]}),
		json!({"overlay":[child,child]}),
		json!({"loop":{"body":child,"rounds":1}}),
		json!({"substitute":{"in":child,"replace":"a","with":child}}),
	] {
		shape["why"] = json!("standard");
		let mut doc = one();
		doc["shape"] = shape;
		has(&errors(&doc), Rule::Form, "not_supported_yet", "/shape");
	}
	for (key, value) in [
		("person", json!("requester")),
		("node", json!("remote")),
		("external_agent", json!("claude-code@1.0.0")),
	] {
		let mut doc = one();
		let p = doc["participants"][0].as_object_mut().unwrap();
		p.remove("agent");
		p.insert(key.into(), value);
		has(
			&errors(&doc),
			Rule::Form,
			"not_supported_yet",
			"/participants/0",
		);
	}
}

#[test]
fn rounds_fit_u64_and_references_include_nested_shapes() {
	let mut doc = one();
	doc["shape"] = json!({"loop":{"body":{"ring":{"order":["x"],"rounds":0},"why":" "},"rounds":12345},"why":"standard"});
	let raw = doc.to_string().replace("12345", &u64::MAX.to_string());
	assert!(decode(&raw).is_ok());
	for invalid in ["18446744073709551616", "-1", "1.5"] {
		assert!(decode(&doc.to_string().replace("12345", invalid)).is_err());
	}
	let e = parse(&raw, &STAGE_ONE).unwrap_err();
	has(
		&e,
		Rule::Form,
		"round_count",
		"/shape/loop/body/ring/rounds",
	);
	has(
		&e,
		Rule::Form,
		"unknown_participant",
		"/shape/loop/body/ring/order/0",
	);
	has(&e, Rule::Form, "why_length", "/shape/loop/body/why");
	assert_eq!(e.iter().filter(|e| e.code == "round_count").count(), 1);
}

#[test]
fn malformed_shape_and_participant_fields_are_rejected() {
	for shape in [
		r#"{"one":"a","why":"x","one":"a"}"#,
		r#"{"one":"a","why":"x","chain":[]}"#,
		r#"{"one":"a"}"#,
	] {
		let input = one()
			.to_string()
			.replace(&one()["shape"].to_string(), shape);
		assert!(parse(&input, &STAGE_ONE).is_err());
	}
	let mut doc = one();
	doc["participants"][0]["person"] = json!("requester");
	assert!(parse(&doc.to_string(), &STAGE_ONE).is_err());
}

#[test]
fn reports_independent_violations_together() {
	let mut doc = one();
	doc["participants"] = json!([agent("a"), agent("b"), agent("c")]);
	let mut thread = link();
	thread["pass"] = json!([["a", "b"], ["b", "a"]]);
	doc["threads"] = json!([thread]);
	doc["exit_points"] = json!([]);
	let e = errors(&doc);
	has(&e, Rule::EntryExit, "empty_points", "/exit_points");
	has(&e, Rule::Reachability, "unreachable", "/participants/2");
	has(&e, Rule::Carriers, "stranded_carrier", "/participants/1");
	assert!(e.iter().any(|e| e.rule == Rule::Cycles));
	has(&e, Rule::Expansion, "unexpected_thread", "/threads/0");
	has(&e, Rule::Expansion, "different_points", "/exit_points");
}

#[test]
fn asked_spoke_can_return_without_being_an_exit_but_passed_work_cannot() {
	let mut doc = one();
	doc["participants"] = json!([agent("a"), agent("b")]);
	let mut thread = link();
	thread["ask"] = json!([["a", "b"]]);
	doc["threads"] = json!([thread]);
	assert!(errors(&doc).iter().all(|v| v.rule == Rule::Expansion));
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
fn agent_only_stage_refuses_people_nodes_and_external_agents() {
	for participant in [
		json!({"id":"a","person":"requester","why":"standard"}),
		json!({"id":"a","node":"remote","why":"standard"}),
		json!({
			"id":"a",
			"external_agent":"claude-code@1.0.0",
			"why":"standard"
		}),
	] {
		let mut doc = one();
		doc["participants"] = json!([participant]);
		let violations = parse(&doc.to_string(), &STAGE_THREE_AGENTS).unwrap_err();
		let refusal = violations
			.iter()
			.find(|violation| violation.code == "not_supported_yet")
			.unwrap_or_else(|| panic!("{violations:?}"));
		assert_eq!(refusal.path, "/participants/0");
		assert!(
			refusal.message.contains("is not supported yet"),
			"{refusal:?}"
		);
	}
}

#[test]
fn malformed_objects_report_the_independent_field_paths() {
	let mut doc = one();
	doc["participants"][0]
		.as_object_mut()
		.unwrap()
		.remove("why");
	doc["shape"]["typo/why"] = json!("text");
	doc["extra"] = json!([]);
	let e = errors(&doc);
	has(&e, Rule::Form, "missing_field", "/participants/0/why");
	has(&e, Rule::Form, "unknown_field", "/shape/typo~1why");
	has(&e, Rule::Form, "unknown_field", "/extra");
}

#[test]
fn board_uses_distinct_members_and_writers_for_reachability() {
	let mut doc = one();
	let mut board = link();
	let names: Vec<String> = (1..=9).map(|i| format!("m{i}")).collect();
	doc["participants"] = json!(names.iter().map(|s| agent(s)).collect::<Vec<_>>());
	doc["entry_points"] = json!([names[0]]);
	doc["exit_points"] = json!([names[0]]);
	doc["shape"]["one"] = json!(names[0]);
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
	let e = parse(&doc.to_string(), &STAGE_ONE).unwrap_err();
	assert!(e.len() >= 2 && e.iter().all(|v| v.rule == Rule::Form));
	doc["participants"] = json!([agent("a"), agent("b")]);
	let e = parse(&doc.to_string(), &STAGE_ONE).unwrap_err();
	assert_eq!(e.len(), 2);
	assert!(e.iter().all(|v| v.rule == Rule::Expansion));
	doc["threads"] = json!([]);
	doc["entry_points"] = json!(["a"]);
	has(
		&parse(&doc.to_string(), &STAGE_ONE).unwrap_err(),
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
fn a_wider_host_can_admit_a_root_only_tree() {
	let mut doc = one();
	doc["shape"] = json!({"tree":{"root":"a","children":{}},"why":"standard"});
	assert!(parse(&doc.to_string(), &STAGE_THREE).is_ok());
	has(
		&parse(&doc.to_string(), &STAGE_TWO).unwrap_err(),
		Rule::Form,
		"not_supported_yet",
		"/shape",
	);
}

#[test]
fn composition_arity_matches_the_guide_and_schema() {
	let schema = schemars::schema_for!(Topology);
	let validator = jsonschema::validator_for(schema.as_value()).unwrap();
	for key in ["series", "parallel", "overlay"] {
		for n in 0..=4 {
			let mut doc = one();
			doc["shape"] = json!({key:vec![one()["shape"].clone();n],"why":"standard"});
			let valid = n >= 2 && (key != "overlay" || n == 2);
			assert_eq!(validator.is_valid(&doc), valid);
			if key == "overlay" {
				assert_eq!(decode(&doc.to_string()).is_ok(), valid);
			} else {
				assert_eq!(
					errors(&doc).iter().any(|e| e.code == "composition_arity"),
					!valid
				);
			}
		}
	}
}

#[test]
fn routed_star_returns_to_each_asker_and_chain_keeps_the_conductors_address() {
	for star in [true, false] {
		let ids = ["lead", "second", "third"];
		let mut doc = one();
		doc["participants"] = json!(ids.map(agent));
		doc["entry_points"] = json!(["lead"]);
		doc["exit_points"] = if star {
			json!(["lead"])
		} else {
			json!(["third"])
		};
		doc["shape"] = if star {
			json!({"star":{"hub":"lead","spokes":["second","third"]},"why":"standard"})
		} else {
			json!({"chain":ids,"why":"standard"})
		};
		doc["threads"] = json!(
			(1..3)
				.map(|i| {
					let a = if star { "lead" } else { ids[i - 1] };
					let b = ids[i];
					let mut l = link();
					l["id"] = json!(format!("to-{b}"));
					l["participants"] = json!([a, b]);
					l["writers"] = json!([a, b]);
					l[if star { "ask" } else { "pass" }] = json!([[a, b]]);
					l
				})
				.collect::<Vec<_>>()
		);
		let doc = parse(&doc.to_string(), &STAGE_TWO).unwrap();
		let mut work = team::Work::default();
		let wake = work.handoff(&doc, "request").unwrap();
		assert_eq!(wake[0].recipient.as_deref(), Some("lead"));
		assert!(work.ask(&doc, "lead", "absent", "third", "bypass").is_err());
		if star {
			for id in &ids[1..] {
				assert_eq!(
					work.ask(&doc, "lead", &format!("to-{id}"), id, "research")
						.unwrap()[0]
						.recipient
						.as_deref(),
					Some(*id)
				);
				assert!(work.answer(&doc, "lead", "too early").is_err());
				assert_eq!(
					work.answer(&doc, id, "found").unwrap()[0]
						.recipient
						.as_deref(),
					Some("lead")
				);
			}
			assert_eq!(
				work.answer(&doc, "lead", "combined").unwrap()[0].recipient,
				None
			);
		} else {
			assert!(work.answer(&doc, "lead", "too early").is_err());
			assert_eq!(
				work.pass(&doc, "lead", "draft").unwrap()[0]
					.recipient
					.as_deref(),
				Some("second")
			);
			assert_eq!(
				work.pass(&doc, "second", "edited").unwrap()[0]
					.recipient
					.as_deref(),
				Some("third")
			);
			assert_eq!(
				work.answer(&doc, "third", "complete").unwrap()[0].recipient,
				None
			);
		}
	}
}

#[test]
fn routed_fixtures_deliver_every_copy_and_join_once() {
	use std::collections::VecDeque;
	let cases: Vec<Value> = serde_json::from_str(include_str!("tests/runtime_cases.json")).unwrap();
	for case in cases {
		let name = case["name"].as_str().unwrap();
		let doc = parse(&case["document"].to_string(), &STAGE_THREE)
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
				["pass"] => work.pass(&doc, &from, "Draft"),
				["return"] => {
					if name == "ring" {
						assert!(work.pass(&doc, &from, "extra round").is_err());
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
		doc["shape"]["board"]["wake"] = wake.clone();
		doc["threads"][0]["wake"] = wake;
		let doc = parse(&doc.to_string(), &STAGE_THREE).unwrap();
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
	let mesh = &cases.iter().find(|case| case["name"] == "mesh").unwrap()["document"];
	let doc = parse(&mesh.to_string(), &STAGE_THREE).unwrap();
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
	let mesh = &cases.iter().find(|case| case["name"] == "mesh").unwrap()["document"];
	let doc = parse(&mesh.to_string(), &STAGE_THREE).unwrap();
	let mut work = team::Work::default();
	work.handoff(&doc, "Review").unwrap();
	assert!(work.check_replacement(&doc).is_ok());
	let mut replacement = doc.clone();
	replacement.exit_points = vec!["b".into()];
	assert!(work.check_replacement(&replacement).is_err());
}

#[test]
fn a_second_handoff_waits_for_the_other_handoffs_copies() {
	let d = parse(&one().to_string(), &STAGE_THREE).unwrap();
	let mut work = team::Work::default();
	assert_eq!(work.handoff(&d, "first").unwrap().len(), 1);
	assert_eq!(work.handoff(&d, "second").unwrap().len(), 1);
	assert!(work.unfinished("a"));
	let notices = work.answer(&d, "a", "both checked").unwrap();
	assert_eq!(notices.len(), 1);
	assert!(notices[0].recipient.is_none());
	assert!(!work.unfinished("a"));
}

#[test]
fn replacing_a_changed_agent_needs_its_own_reason() {
	let original = parse(&one().to_string(), &STAGE_THREE).unwrap();
	let mut edited = one();
	edited["participants"][0]["agent"] = json!("reviewer@2");
	let changed = parse(&edited.to_string(), &STAGE_THREE).unwrap();
	assert_eq!(
		team::stale_reason(&original, &changed).as_deref(),
		Some("participants/a")
	);
	edited["participants"][0]["why"] = json!("The requester wants an independent review.");
	let changed = parse(&edited.to_string(), &STAGE_THREE).unwrap();
	assert!(team::stale_reason(&original, &changed).is_none());
	assert_eq!(
		team::change_reasons(Some(&original), &changed),
		["participants/a: The requester wants an independent review."]
	);
}

#[test]
fn concurrent_handoffs_to_one_node_keep_their_own_returns() {
	let mut doc = one();
	doc["participants"][0] =
		json!({"id":"a","node":"aidash://peer/brave-otter-k3m9q2xa","why":"Keeps the receipts."});
	let doc = parse(&doc.to_string(), &STAGE_THREE).unwrap();
	let first = uuid::Uuid::from_u128(1);
	let second = uuid::Uuid::from_u128(2);
	let mut work = team::Work::default();
	work.handoff(&doc, "first").unwrap();
	work.bind_node("a", first).unwrap();
	work.handoff(&doc, "second").unwrap();
	work.bind_node("a", second).unwrap();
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
			messages: vec!["second result".into(), "first result".into()]
		}]
	);
}

fn queued(item: Value) -> Value {
	json!({"participants":[agent("ocr")],
		"shape":{"parallel":{"queue":"books","body":{"one":"ocr","why":"standard"}},"why":"standard"},
		"threads":[],"entry_points":["ocr"],"exit_points":["ocr"],"why_entry_exit":"standard",
		"load_balancing":[{"queue":"books","why":"standard","completion_criteria":"standard",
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

#[test]
fn unknown_fields_list_what_the_object_accepts() {
	let e = errors(&queued(
		json!({"item_id":"growth","payload":"x","instruction":"y"}),
	));
	let message = e
		.iter()
		.find(|v| v.code == "unknown_field")
		.map(|v| v.message.as_str())
		.unwrap();
	assert_eq!(
		message,
		"Remove the unrecognised field \"payload\". This object accepts: item_id, instruction, completion_criteria, inputs."
	);
	let e = errors(
		&json!({"participants":[agent("a")],"threads":[],"shape":{"one":"a","why":"standard"},
		"entry_points":["a"],"exit_points":["a"],"why_entry_exit":"standard","extra":1}),
	);
	let message = e.iter().find(|v| v.code == "unknown_field").unwrap();
	assert_eq!(message.path, "/extra");
	assert!(
		message.message.contains("accepts: ") && message.message.contains("participants"),
		"{message:#?}"
	);
}

#[test]
fn task_plans_name_missing_and_unknown_fields_outside_the_topology() {
	let e = task_plan::decode(r#"{"tasks":[{"id":"t","completion_criteria":"c","extra":1}]}"#)
		.unwrap_err();
	has(&e, Rule::Form, "missing_field", "/tasks/0/deliverable");
	has(&e, Rule::Form, "unknown_field", "/tasks/0/extra");
	let e = task_plan::decode(r#"{"tasks":[],"extra":1}"#).unwrap_err();
	has(&e, Rule::Form, "unknown_field", "/extra");
	// serde's own message remains when the schema finds nothing to name.
	let e = task_plan::decode(
		r#"{"tasks":[{"id":"t","deliverable":"d","completion_criteria":"c","approvals":["nope"]}]}"#,
	)
	.unwrap_err();
	has(&e, Rule::Form, "task_plan_document", "");
}

#[test]
fn the_derived_schemas_accept_what_serde_accepts() {
	let plan = json!({"tasks":[{"id":"t","deliverable":"d","completion_criteria":"c",
		"topology":queued(json!("one")),"dependencies":[{"producer":"p","result":"r","confirmed_by":"conductor"}]}]});
	let change = json!({"revision":0,"operations":[
		{"operation":"append","task":plan["tasks"][0]},
		{"operation":"stop","id":"t","reason":"r"}]});
	for (schema, document, ok) in [
		(schema(), queued(json!("one")), true),
		(task_plan::schema(), plan.clone(), true),
		(task_plan::change_schema(), change.clone(), true),
		(
			task_plan::change_schema(),
			json!({"revision":0,"operations":[{"operation":"stop","id":"t","reason":"r","x":1}]}),
			false,
		),
	] {
		let validator = jsonschema::validator_for(schema).unwrap();
		assert_eq!(validator.is_valid(&document), ok, "{document}");
	}
	task_plan::decode(&plan.to_string()).unwrap();
	serde_json::from_value::<task_plan::Change>(change).unwrap();
	assert!(
		serde_json::from_str::<task_plan::Change>(
			r#"{"revision":0,"operations":[{"operation":"stop","id":"t","reason":"r","x":1}]}"#
		)
		.is_err()
	);
}
