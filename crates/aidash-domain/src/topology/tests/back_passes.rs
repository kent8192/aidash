use super::*;
use crate::agent_result::NoticeText;
use team::{LoopChoice, Work};

fn loop_document() -> Value {
	let doc = flow(
		&["a", "b", "c"],
		&["a"],
		&["c"],
		&[],
		&[("a", "b"), ("b", "a"), ("b", "c")],
	);
	serde_json::to_value(doc).unwrap()
}

fn declared_loop(back: Value) -> Topology {
	let mut doc = loop_document();
	doc["threads"][1]["back"] = json!([back]);
	parse(&doc.to_string(), &ALL_PARTICIPANTS).unwrap()
}

#[test]
fn legacy_shape_reports_the_rewrite_needed() {
	let mut doc = one();
	doc["shape"] = json!({"one":"a","why":"standard"});
	let problems = decode(&doc.to_string()).unwrap_err();
	has(&problems, Rule::Form, "shape_removed", "/shape");
	assert!(problems[0].message.contains("load_balancing[].members"));
}

#[test]
fn asymmetric_free_form_graph_can_fork_join_and_ask() {
	let graph = flow(
		&["a", "b", "c", "d", "e", "f"],
		&["a"],
		&["e"],
		&[("c", "f")],
		&[
			("a", "b"),
			("a", "c"),
			("a", "d"),
			("b", "c"),
			("b", "e"),
			("c", "e"),
			("d", "e"),
		],
	);
	assert!(parse(&serde_json::to_string(&graph).unwrap(), &ALL_PARTICIPANTS).is_ok());
}

#[test]
fn back_declarations_are_thread_local_unique_and_cover_every_cycle() {
	let mut doc = loop_document();
	assert!(errors(&doc).iter().any(|e| e.code == "undeclared_cycle"));
	doc["threads"][0]["back"] = json!([{"pair":["b","a"],"rounds":1}]);
	has(
		&errors(&doc),
		Rule::Cycles,
		"back_not_a_pass",
		"/threads/0/back/0/pair",
	);
	doc["threads"][1]["back"] = json!([{"pair":["b","a"],"rounds":1}]);
	has(
		&errors(&doc),
		Rule::Cycles,
		"duplicate_back",
		"/threads/1/back/0/pair",
	);
	doc["threads"][0].as_object_mut().unwrap().remove("back");
	doc["threads"][2]["pass"] = json!([["b", "c"], ["c", "b"]]);
	assert!(errors(&doc).iter().any(|e| e.code == "undeclared_cycle"));
}

#[test]
fn unbounded_back_pass_requires_control_and_a_path_leaving_the_component() {
	let mut doc = loop_document();
	doc["threads"][1]["back"] = json!([{"pair":["b","a"],"control":"fixed"}]);
	has(
		&errors(&doc),
		Rule::Cycles,
		"unbounded_without_break",
		"/threads/1/back/0/control",
	);
	doc["threads"][1]["back"][0]
		.as_object_mut()
		.unwrap()
		.remove("control");
	doc["exit_points"] = json!(["a"]);
	has(
		&errors(&doc),
		Rule::Cycles,
		"no_break_path",
		"/threads/1/back/0",
	);
	doc["exit_points"] = json!(["c"]);
	assert!(errors(&doc).is_empty());
}

#[test]
fn controlled_back_pass_requires_a_route_at_its_holder() {
	let mut doc = serde_json::to_value(flow(
		&["a", "b", "c"],
		&["a"],
		&["c"],
		&[],
		&[("a", "b"), ("b", "a"), ("a", "c")],
	))
	.unwrap();
	for back in [
		json!({"pair":["b","a"],"rounds":1,"control":"break_continue"}),
		json!({"pair":["b","a"]}),
	] {
		doc["threads"][1]["back"] = json!([back]);
		doc["exit_points"] = json!(["c"]);
		let problems = errors(&doc);
		has(
			&problems,
			Rule::Cycles,
			"no_break_route",
			"/threads/1/back/0",
		);
		assert_eq!(problems.len(), 1, "{problems:?}");
		assert_eq!(
			problems[0].message,
			"b closes a break/continue loop but has nowhere to go on break. Give it a pass pair that is not a Back Pass, or make it an Exit Point."
		);
		doc["exit_points"] = json!(["b", "c"]);
		assert!(errors(&doc).is_empty());
	}
}

#[test]
fn an_exit_point_returns_work_when_its_only_pass_is_back() {
	use LoopChoice::{Break, Continue};
	let mut doc = flow(&["a", "b"], &["a"], &["b"], &[], &[("a", "b"), ("b", "a")]);
	doc.threads[1].back.push(BackPass {
		pair: ["b".into(), "a".into()],
		rounds: Some(1),
		control: Some(LoopControl::BreakContinue),
	});
	assert!(validate(&doc, &ALL_PARTICIPANTS).is_empty());
	let mut work = Work::default();
	work.handoff(&doc, "start").unwrap();
	work.pass(&doc, "a", "review", None, 32).unwrap();
	let mut early = work.clone();
	let explicit = early.pass(&doc, "b", "done", Some(Break), 32).unwrap();
	work.pass(&doc, "b", "revise", Some(Continue), 32).unwrap();
	work.pass(&doc, "a", "review again", None, 32).unwrap();
	let exhausted = work.pass(&doc, "b", "done", None, 32).unwrap();
	for (result, work) in [(explicit, early), (exhausted, work)] {
		assert_eq!(
			result.notices,
			[team::Notice {
				recipient: None,
				messages: vec![NoticeText::agent("done")],
				pieces: Vec::new(),
			}]
		);
		assert!(result.destinations.is_empty());
		assert_eq!(result.returned_links, Some(Default::default()));
		assert!(!work.unfinished("b"));
	}
}

#[test]
fn breaking_at_an_exit_point_returns_an_ask_on_its_original_thread() {
	let mut doc = flow(
		&["asker", "a", "b"],
		&["asker"],
		&["asker", "b"],
		&[("asker", "a")],
		&[("a", "b"), ("b", "a")],
	);
	doc.threads[2].back.push(BackPass {
		pair: ["b".into(), "a".into()],
		rounds: Some(1),
		control: Some(LoopControl::BreakContinue),
	});
	assert!(validate(&doc, &ALL_PARTICIPANTS).is_empty());
	let mut work = Work::default();
	work.handoff(&doc, "start").unwrap();
	work.ask(&doc, "asker", "link-0", "a", "check this")
		.unwrap();
	work.pass(&doc, "a", "review", None, 32).unwrap();
	let returned = work
		.pass(&doc, "b", "checked", Some(LoopChoice::Break), 32)
		.unwrap();
	assert_eq!(
		returned.notices,
		[team::Notice {
			recipient: Some("asker".into()),
			messages: vec![NoticeText::agent("checked")],
			pieces: Vec::new(),
		}]
	);
	assert_eq!(
		returned.returned_links,
		Some([("link-0".into(), ["asker".into()].into())].into())
	);
	assert!(!work.unfinished("b"));
	assert!(work.answer(&doc, "asker", "done").is_ok());
}

#[test]
fn fixed_back_pass_fans_out_until_its_rounds_are_used_up() {
	let doc = declared_loop(json!({"pair":["b","a"],"rounds":1}));
	let mut work = Work::default();
	work.handoff(&doc, "start").unwrap();
	work.pass(&doc, "a", "review", None, 32).unwrap();
	let first = work.pass(&doc, "b", "first pass", None, 32).unwrap();
	assert_eq!(
		first.destinations.into_keys().collect::<Vec<_>>(),
		["link-1", "link-2"]
	);
	assert!(first.ceilings_reached.is_empty());
	work.pass(&doc, "a", "review again", None, 32).unwrap();
	let second = work.pass(&doc, "b", "done", None, 32).unwrap();
	assert_eq!(
		second.destinations.into_keys().collect::<Vec<_>>(),
		["link-2"]
	);
}

#[test]
fn controlled_back_pass_requires_a_choice_until_exhausted() {
	use LoopChoice::{Break, Continue};
	let doc = declared_loop(json!({"pair":["b","a"],"rounds":1,"control":"break_continue"}));
	let mut work = Work::default();
	work.handoff(&doc, "start").unwrap();
	assert_eq!(
		work.pass(&doc, "a", "review", Some(Break), 32).unwrap_err(),
		"loop applies only to a participant that closes a break/continue loop"
	);
	work.pass(&doc, "a", "review", None, 32).unwrap();
	let error = work
		.pass(&doc, "b", "missing choice", None, 32)
		.unwrap_err();
	assert_eq!(
		error,
		"This participant closes a loop. Call pass with loop: \"continue\" to go round again or loop: \"break\" to leave it."
	);
	let mut early = work.clone();
	assert_eq!(
		early
			.pass(&doc, "b", "done", Some(Break), 32)
			.unwrap()
			.destinations
			.into_keys()
			.collect::<Vec<_>>(),
		["link-2"]
	);
	let next = work.pass(&doc, "b", "revise", Some(Continue), 32).unwrap();
	assert_eq!(
		next.destinations.into_keys().collect::<Vec<_>>(),
		["link-1"]
	);
	work.pass(&doc, "a", "review again", None, 32).unwrap();
	assert!(
		work.pass(&doc, "b", "too many rounds", Some(Continue), 32)
			.unwrap_err()
			.contains("rounds are used up")
	);
	assert_eq!(
		work.pass(&doc, "b", "done", None, 32)
			.unwrap()
			.destinations
			.into_keys()
			.collect::<Vec<_>>(),
		["link-2"]
	);
}

#[test]
fn unbounded_back_pass_reports_the_tenant_ceiling_and_then_breaks() {
	let doc = declared_loop(json!({"pair":["b","a"]}));
	let mut work = Work::default();
	work.handoff(&doc, "start").unwrap();
	for round in 1..=2 {
		work.pass(&doc, "a", "review", None, 2).unwrap();
		let pass = work
			.pass(&doc, "b", "revise", Some(LoopChoice::Continue), 2)
			.unwrap();
		if round == 1 {
			assert!(pass.ceilings_reached.is_empty());
		} else {
			assert_eq!(
				pass.ceilings_reached.into_iter().collect::<Vec<_>>(),
				[team::RoundCeilingReached {
					thread: "link-1".into(),
					pair: ["b".into(), "a".into()],
					ceiling: 2,
				}]
			);
		}
	}
	work.pass(&doc, "a", "final review", None, 2).unwrap();
	let pass = work.pass(&doc, "b", "done", None, 2).unwrap();
	assert_eq!(
		pass.destinations.into_keys().collect::<Vec<_>>(),
		["link-2"]
	);
	assert!(pass.ceilings_reached.is_empty());
}

#[test]
fn a_back_pass_preserves_ask_return_guards() {
	let mut doc = flow(
		&["a", "b", "c"],
		&["a"],
		&["a"],
		&[("a", "b")],
		&[("a", "b"), ("b", "c"), ("c", "a")],
	);
	doc.threads[3].back.push(BackPass {
		pair: ["c".into(), "a".into()],
		rounds: Some(1),
		control: None,
	});
	assert!(
		validate(&doc, &ALL_PARTICIPANTS)
			.iter()
			.any(|v| v.code == "ask_passes_to_asker" && v.message.contains("b → c → a"))
	);
	let simulated = super::simulator::simulate(&doc);
	assert!(!simulated.passed_to_asker.is_empty());

	let mut doc = flow(
		&["a", "b", "c"],
		&["a"],
		&["c"],
		&[("a", "b"), ("b", "c")],
		&[("a", "c"), ("c", "a")],
	);
	doc.threads[3].back.push(BackPass {
		pair: ["c".into(), "a".into()],
		rounds: Some(1),
		control: None,
	});
	assert!(
		validate(&doc, &ALL_PARTICIPANTS)
			.iter()
			.any(|v| v.code == "recursive_round_ask")
	);
	assert!(!super::simulator::simulate(&doc).recursive_asks.is_empty());
}

#[test]
fn non_writer_cannot_add_an_outgoing_pair_or_publish_by_passing() {
	let mut old = flow(&["a", "b"], &["a", "b"], &["a", "b"], &[], &[("b", "a")]);
	old.threads[0].writers = vec!["b".into()];
	assert!(validate(&old, &ALL_PARTICIPANTS).is_empty());
	let mut doc = old.clone();
	doc.threads[0].pass = vec![["a".into(), "b".into()]];
	doc.threads[0].why = "Relay to b".into();
	assert!(team::widened_writers(&old, &doc).is_empty());
	let mut work = Work::default();
	work.handoff(&doc, "start").unwrap();
	let before = serde_json::to_value(&work).unwrap();
	assert!(work.pass(&doc, "a", "unauthorized", None, 32).is_err());
	assert_eq!(serde_json::to_value(work).unwrap(), before);
	assert!(!team::tools(&doc, "a").contains(&"pass"));
	doc.threads[0].ask = doc.threads[0].pass.clone();
	assert!(!team::tools(&doc, "a").contains(&"ask"));
	for key in ["ask", "pass"] {
		has(
			&validate(&doc, &ALL_PARTICIPANTS),
			Rule::Authority,
			"writer_required",
			&format!("/threads/0/{key}/0/0"),
		);
	}
}

#[test]
fn fixed_ring_keeps_only_the_exit_fork_after_the_last_lap() {
	let mut doc = flow(
		&["a", "b", "c"],
		&["a"],
		&["c"],
		&[],
		&[("a", "b"), ("b", "a"), ("a", "c")],
	);
	doc.threads[1].back.push(BackPass {
		pair: ["b".into(), "a".into()],
		rounds: Some(1),
		control: None,
	});
	assert!(validate(&doc, &ALL_PARTICIPANTS).is_empty());
	let mut work = Work::default();
	work.handoff(&doc, "start").unwrap();
	assert_eq!(
		work.pass(&doc, "a", "first", None, 32)
			.unwrap()
			.destinations
			.len(),
		2
	);
	assert!(work.answer(&doc, "c", "first result").unwrap().is_empty());
	work.pass(&doc, "b", "lap", None, 32).unwrap();
	assert_eq!(
		work.pass(&doc, "a", "last", None, 32)
			.unwrap()
			.destinations
			.into_keys()
			.collect::<Vec<_>>(),
		["link-2"]
	);
	assert_eq!(
		work.answer(&doc, "c", "final result").unwrap(),
		[team::Notice {
			recipient: None,
			messages: vec![
				NoticeText::agent("first result"),
				NoticeText::agent("final result")
			],
			pieces: Vec::new(),
		}]
	);
}

#[test]
fn one_holder_cannot_mix_fixed_and_controlled_back_passes() {
	let mut doc = serde_json::to_value(flow(
		&["a", "b", "c", "d"],
		&["a"],
		&["d"],
		&[],
		&[("a", "b"), ("b", "a"), ("b", "c"), ("c", "b"), ("b", "d")],
	))
	.unwrap();
	doc["threads"][1]["back"] = json!([{"pair":["b","a"],"control":"break_continue","rounds":1}]);
	doc["threads"][2]["back"] = json!([{"pair":["b","c"],"rounds":1}]);
	has(
		&errors(&doc),
		Rule::SimplePassing,
		"mixed_back_controls",
		"/threads/2/back/0",
	);
}

#[test]
fn slashes_in_identifiers_do_not_share_lap_counts() {
	let mut doc = flow(
		&["A", "B/C", "B", "C", "end"],
		&["A"],
		&["end"],
		&[],
		&[
			("A", "B/C"),
			("B", "C"),
			("B/C", "A"),
			("B/C", "B"),
			("C", "B"),
			("A", "end"),
			("B", "end"),
		],
	);
	for (thread, name) in doc.threads.iter_mut().zip(["t", "t/A"]) {
		thread.id = name.into();
		thread.back.push(BackPass {
			pair: thread.pass[0].clone(),
			rounds: Some(1),
			control: None,
		});
	}
	assert!(validate(&doc, &ALL_PARTICIPANTS).is_empty());
	let mut work = Work::default();
	work.handoff(&doc, "start").unwrap();
	work.pass(&doc, "A", "first", None, 32).unwrap();
	work.pass(&doc, "B/C", "forward", None, 32).unwrap();
	let mut work: Work = serde_json::from_value(serde_json::to_value(work).unwrap()).unwrap();
	let pass = work.pass(&doc, "B", "second", None, 32).unwrap();
	assert!(pass.destinations.contains_key("t/A"), "{pass:?}");
}

#[test]
fn explicit_invalid_unbounded_control_has_a_specific_diagnostic() {
	let mut raw = loop_document();
	let schema = schemars::schema_for!(Topology);
	let validator = jsonschema::validator_for(schema.as_value()).unwrap();
	for control in [
		Value::Null,
		json!("unknown"),
		json!(false),
		json!(1),
		json!({}),
		json!([]),
		json!("fixed"),
	] {
		raw["threads"][1]["back"] = json!([{"pair":["b","a"], "control":control}]);
		has(
			&errors(&raw),
			Rule::Cycles,
			"unbounded_without_break",
			"/threads/1/back/0/control",
		);
		assert!(!validator.is_valid(&raw), "{control}");
	}
}

#[test]
fn schema_accepts_omitted_control_and_limits_fixed_to_counted_rounds() {
	let schema = schemars::schema_for!(Topology);
	let validator = jsonschema::validator_for(schema.as_value()).unwrap();
	let mut raw = loop_document();
	for back in [
		json!({"pair":["b","a"]}),
		json!({"pair":["b","a"],"control":"break_continue"}),
		json!({"pair":["b","a"],"rounds":2}),
		json!({"pair":["b","a"],"rounds":2,"control":"fixed"}),
	] {
		raw["threads"][1]["back"] = json!([back]);
		assert!(validator.is_valid(&raw), "{back}");
	}
}

#[test]
fn team_tool_shape_derives_role_capabilities_from_topology() {
	// Plain worker with no Ask, no Node Participant, no Exit Point, no controlled loop.
	let mut doc = flow(
		&["a", "b", "c"],
		&["a"],
		&["c"],
		&[],
		&[("a", "b"), ("b", "a"), ("b", "c")],
	);
	// Add a controlled back pass b -> a and a Node Participant `ext` reachable by c.
	doc.threads[1].back.push(BackPass {
		pair: ["b".into(), "a".into()],
		rounds: Some(2),
		control: Some(LoopControl::BreakContinue),
	});
	doc.participants.push(Participant::Node {
		id: "ext".into(),
		node: "other-node".into(),
		agent: None,
		model: None,
		why: "External review node.".into(),
	});
	doc.threads.push(Thread {
		id: "ask_b".into(),
		participants: vec!["a".into(), "b".into()],
		writers: vec!["a".into()],
		ask: vec![["a".into(), "b".into()]],
		pass: vec![],
		back: vec![],
		wake: None,
		why: "a asks b.".into(),
	});
	doc.threads.push(Thread {
		id: "to_node".into(),
		participants: vec!["c".into(), "ext".into()],
		writers: vec!["c".into()],
		ask: vec![["c".into(), "ext".into()]],
		pass: vec![],
		back: vec![],
		wake: None,
		why: "c consults ext.".into(),
	});

	let a = team::tool_shape(&doc, "a", true);
	// a receives a Pass from b (which can be asked), so a inherits `can_be_asked`.
	assert!(a.can_be_asked);
	assert!(!a.can_reach_node);
	assert!(!a.confirms_named_result);
	assert!(!a.closes_controlled_loop);

	let b = team::tool_shape(&doc, "b", true);
	assert!(b.can_be_asked);
	assert!(!b.can_reach_node);
	assert!(!b.confirms_named_result);
	assert!(b.closes_controlled_loop);

	let c_planned = team::tool_shape(&doc, "c", true);
	assert!(c_planned.can_be_asked);
	assert!(c_planned.can_reach_node);
	assert!(c_planned.confirms_named_result);
	assert!(!c_planned.closes_controlled_loop);

	let c_unplanned = team::tool_shape(&doc, "c", false);
	assert!(!c_unplanned.confirms_named_result);

	// Switching the back pass to fixed clears closes_controlled_loop.
	doc.threads[1].back[0].control = Some(LoopControl::Fixed);
	assert!(!team::tool_shape(&doc, "b", false).closes_controlled_loop);

	// Removing the Ask leaves a plain worker with all flags false.
	let plain = flow(
		&["entry", "exit"],
		&["entry"],
		&["exit"],
		&[],
		&[("entry", "exit")],
	);
	let entry = team::tool_shape(&plain, "entry", false);
	assert_eq!(entry, team::TeamToolShape::default());
}
