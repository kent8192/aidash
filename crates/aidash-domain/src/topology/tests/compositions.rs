mod nested;
use super::{
	agent, one,
	simulator::{run, simulate},
};
use crate::topology::{
	Rule, STAGE_THREE, Topology, decode, parse, validate,
	validation::{
		Check,
		expansion::{Class, Traffic, expand},
	},
};
use proptest::prelude::*;
use serde_json::{Value, json};
use std::collections::BTreeSet;

fn s(key: &str, value: Value) -> Value {
	json!({key:value,"why":"standard"})
}
fn one_at(id: &str) -> Value {
	s("one", json!(id))
}
fn doc(shape: Value, ids: &[&str], entries: &[&str], exits: &[&str]) -> Topology {
	let mut v = one();
	v["shape"] = shape;
	v["participants"] = json!(ids.iter().map(|id| agent(id)).collect::<Vec<_>>());
	v["entry_points"] = json!(entries);
	v["exit_points"] = json!(exits);
	decode(&v.to_string()).unwrap()
}
fn wire(d: &mut Topology) {
	let kinds = d.participants.iter().map(|p| (p.id(), p.kind())).collect();
	let e = expand(
		d,
		&mut Check {
			kinds,
			..Check::default()
		},
	);
	d.threads = e.threads();
}
fn checked(mut d: Topology) -> Topology {
	wire(&mut d);
	parse(&serde_json::to_string(&d).unwrap(), &STAGE_THREE).unwrap()
}
fn chain(ids: &[&str]) -> Value {
	s("chain", json!(ids))
}
fn star(h: &str, b: &str) -> Value {
	s("star", json!({"hub":h,"spokes":[b]}))
}
fn ring(ids: &[&str], n: u64) -> Value {
	s("ring", json!({"order":ids,"rounds":n}))
}
fn lp(body: Value, n: u64) -> Value {
	s("loop", json!({"body":body,"rounds":n}))
}

#[test]
fn leaf_shapes_and_compositions_expand_the_specified_directions() {
	let a = one_at("a");
	let b = one_at("b");
	let cases = [
		(
			s("tree", json!({"root":"a","children":{"a":["b"],"b":["c"]}})),
			vec!["a", "b", "c"],
			vec!["a"],
			vec!["a"],
			vec![("a", "b"), ("b", "c")],
			vec![],
		),
		(
			ring(&["a", "b"], 2),
			vec!["a", "b"],
			vec!["a"],
			vec!["a"],
			vec![],
			vec![("a", "b"), ("b", "a")],
		),
		(
			s("mesh", json!({"members":["a","b"]})),
			vec!["a", "b"],
			vec!["a"],
			vec!["a"],
			vec![("a", "b"), ("b", "a")],
			vec![],
		),
		(
			s("series", json!([a, b, one_at("c")])),
			vec!["a", "b", "c"],
			vec!["a"],
			vec!["c"],
			vec![],
			vec![("a", "b"), ("b", "c")],
		),
		(
			s("parallel", json!([a, b])),
			vec!["a", "b"],
			vec!["a", "b"],
			vec!["a", "b"],
			vec![],
			vec![],
		),
		(
			lp(chain(&["a", "b"]), 2),
			vec!["a", "b"],
			vec!["a"],
			vec!["b"],
			vec![],
			vec![("a", "b"), ("b", "a")],
		),
		(
			s("overlay", json!([chain(&["a", "b"]), star("a", "b")])),
			vec!["a", "b"],
			vec!["a"],
			vec!["b"],
			vec![("a", "b")],
			vec![("a", "b")],
		),
		(
			s(
				"substitute",
				json!({"in":star("a","b"),"replace":"b","with":chain(&["b","c"])}),
			),
			vec!["a", "b", "c"],
			vec!["a"],
			vec!["a"],
			vec![("a", "b")],
			vec![("b", "c")],
		),
	];
	for (shape, ids, entry, exit, ask, pass) in cases {
		let d = checked(doc(shape, &ids, &entry, &exit));
		let pairs = |asking: bool| {
			d.threads
				.iter()
				.flat_map(move |t| if asking { &t.ask } else { &t.pass })
				.map(|[a, b]| (a.as_str(), b.as_str()))
				.collect::<BTreeSet<_>>()
		};
		assert_eq!(pairs(true), ask.into_iter().collect());
		assert_eq!(pairs(false), pass.into_iter().collect());
		let outcome = simulate(&d);
		assert!(
			outcome.all_returned && outcome.waiting.is_empty(),
			"{outcome:?} on {:?}",
			d.shape
		);
	}
}

#[test]
fn boards_deliver_notes_to_the_named_members_everyone_or_the_moderator() {
	for wake in [json!("named"), json!("all"), json!({"moderator":"b"})] {
		let d = checked(doc(
			s("board", json!({"members":["a","b","c"],"wake":wake})),
			&["a", "b", "c"],
			&["a"],
			&["a"],
		));
		assert_eq!(d.threads.len(), 1);
		assert_eq!(d.threads[0].writers.len(), 3);
		assert_eq!(d.threads[0].ask.len(), 6);
		let result = simulate(&d);
		assert!(result.all_returned && result.waiting.is_empty());
		let expected = if wake == "named" {
			vec![("a", 2), ("b", 2), ("c", 2)]
		} else if wake == "all" {
			vec![("a", 6), ("b", 6), ("c", 6)]
		} else {
			vec![("b", 6)]
		};
		assert_eq!(
			result.notices,
			expected
				.into_iter()
				.map(|(id, n)| (id.to_owned(), n))
				.collect()
		);
	}
}

#[test]
fn rounds_can_end_early_and_never_exceed_the_declaration() {
	for (shape, entries, exits) in [
		(ring(&["a", "b"], 3), vec!["a"], vec!["a"]),
		(lp(chain(&["a", "b"]), 3), vec!["a"], vec!["b"]),
		(ring(&["a"], 3), vec!["a"], vec!["a"]),
	] {
		let ids = if shape["ring"]["order"]
			.as_array()
			.is_some_and(|v| v.len() == 1)
		{
			vec!["a"]
		} else {
			vec!["a", "b"]
		};
		let d = checked(doc(shape, &ids, &entries, &exits));
		for budget in [0, 1, 3, 9] {
			let r = run(&d, budget, 1);
			assert!(r.all_returned && r.waiting.is_empty(), "{r:?}");
			assert_eq!(r.back_uses.values().sum::<u64>(), budget.min(3));
		}
	}
}

#[test]
fn invalid_composition_and_board_boundaries_name_their_source() {
	let parallel = s("parallel", json!([one_at("a"), one_at("b")]));
	for (mut d, rule, code) in [
		(
			doc(
				lp(parallel.clone(), 1),
				&["a", "b"],
				&["a", "b"],
				&["a", "b"],
			),
			Rule::SimplePassing,
			"loop_interface",
		),
		(
			doc(
				s("overlay", json!([parallel, chain(&["a", "b"])])),
				&["a", "b"],
				&["a", "b"],
				&["a", "b"],
			),
			Rule::SimplePassing,
			"overlay_pass",
		),
		(
			doc(
				s("overlay", json!([one_at("a"), one_at("b")])),
				&["a", "b"],
				&["a"],
				&["a"],
			),
			Rule::SimplePassing,
			"overlay_member",
		),
		(
			doc(
				s("parallel", json!([one_at("a"), one_at("a")])),
				&["a"],
				&["a"],
				&["a"],
			),
			Rule::Form,
			"parallel_overlap",
		),
		(
			doc(
				s(
					"substitute",
					json!({"in":ring(&["a","b"],1),"replace":"a","with":s("parallel",json!([one_at("a"),one_at("c")]))}),
				),
				&["a", "b", "c"],
				&["a", "c"],
				&["a", "c"],
			),
			Rule::SimplePassing,
			"back_pair_count",
		),
		(
			doc(
				s(
					"board",
					json!({"members":["a","b","c","d","e","f","g","h","i"],"wake":"all"}),
				),
				&["a", "b", "c", "d", "e", "f", "g", "h", "i"],
				&["a"],
				&["a"],
			),
			Rule::Boards,
			"wake_all_limit",
		),
	] {
		wire(&mut d);
		let e = validate(&d, &STAGE_THREE);
		assert!(e.iter().any(|v| v.code == code && v.rule == rule), "{e:?}");
	}
}

#[test]
fn a_stage_three_expansion_with_two_back_pairs_is_refused_and_a_ring_is_accepted() {
	// Neighbouring fixture: a ring expands to exactly one back pair.
	let accepted = checked(doc(
		ring(&["a", "b", "c"], 2),
		&["a", "b", "c"],
		&["a"],
		&["a"],
	));
	assert!(
		!validate(&accepted, &STAGE_THREE)
			.iter()
			.any(|v| v.rule == Rule::SimplePassing),
		"a ring has exactly one back pair"
	);
	// Rule 9 negative fixture: substitution gives the stored round two
	// possible back pairs, which no round count bound.
	let mut refused = doc(
		s(
			"substitute",
			json!({"in":ring(&["a","b"],1),"replace":"a","with":s("parallel",json!([one_at("a"),one_at("c")]))}),
		),
		&["a", "b", "c"],
		&["a", "c"],
		&["a", "c"],
	);
	wire(&mut refused);
	let errors = validate(&refused, &STAGE_THREE);
	assert!(
		errors
			.iter()
			.any(|v| v.rule == Rule::SimplePassing && v.code == "back_pair_count"),
		"{errors:?}"
	);
}

#[test]
fn multiple_entries_wake_the_critic_once_after_every_piece_arrives() {
	let parts = s(
		"parallel",
		json!([one_at("a"), chain(&["b", "c"]), one_at("d")]),
	);
	let d = checked(doc(
		s("series", json!([parts, one_at("j")])),
		&["a", "b", "c", "d", "j"],
		&["a", "b", "d"],
		&["j"],
	));
	let r = simulate(&d);
	assert_eq!(r.wakes["j"], 1);
	assert!(r.all_returned && r.waiting.is_empty());
}

#[test]
fn substituted_edges_keep_the_original_region_and_the_rewrite_path() {
	let d = checked(doc(
		s(
			"substitute",
			json!({"in":ring(&["a","b"],2),"replace":"a","with":chain(&["a","c"])}),
		),
		&["a", "b", "c"],
		&["a"],
		&["c"],
	));
	let e = expand(&d, &mut Check::default());
	let back = e
		.edges()
		.find(|e| matches!(e.class, Class::Back(2)))
		.unwrap();
	assert_eq!(
		(back.traffic, back.pair, back.source.as_ref()),
		(Traffic::Pass, ["b", "a"], "/shape/substitute/in/ring")
	);
	assert_eq!(back.via[0].as_ref(), "/shape/substitute");
	assert!(simulate(&d).all_returned);
}

#[test]
fn overlay_that_creates_an_ordinary_ask_cycle_is_refused() {
	let d1 = checked(doc(star("a", "b"), &["a", "b"], &["a"], &["a"]));
	let d2 = checked(doc(star("b", "a"), &["a", "b"], &["b"], &["b"]));
	let mut d = doc(
		s("overlay", json!([d1.shape, d2.shape])),
		&["a", "b"],
		&["a"],
		&["a"],
	);
	wire(&mut d);
	let errors = validate(&d, &STAGE_THREE);
	assert_eq!(errors.len(), 1);
	assert_eq!(errors[0].rule, Rule::Cycles);
}

#[test]
fn conductor_joins_copies_returned_from_separate_exits() {
	let ends = s("parallel", json!([one_at("b"), one_at("c")]));
	let d = checked(doc(
		s("series", json!([one_at("a"), ends])),
		&["a", "b", "c"],
		&["a"],
		&["b", "c"],
	));
	let r = simulate(&d);
	assert!(r.all_returned && r.waiting.is_empty());
	assert_eq!(r.unjoined_forks, 1);
}

#[test]
fn a_fully_replaced_slot_is_not_a_participant() {
	let mut d = doc(
		s(
			"substitute",
			json!({"in":one_at("a"),"replace":"a","with":one_at("b")}),
		),
		&["a", "b"],
		&["b"],
		&["b"],
	);
	wire(&mut d);
	let errors = validate(&d, &STAGE_THREE);
	assert_eq!(errors.len(), 1);
	assert_eq!(
		(errors[0].rule, errors[0].code, errors[0].path.as_str()),
		(Rule::Form, "replaced_slot_declared", "/participants/0/id")
	);
	assert!(errors[0].message.contains("Remove"));
	d.participants.remove(0);
	assert!(parse(&serde_json::to_string(&d).unwrap(), &STAGE_THREE).is_ok());
	d.participants.clear();
	assert!(
		validate(&d, &STAGE_THREE)
			.iter()
			.any(|e| e.path == "/shape/substitute/with/one" && e.code == "unknown_participant")
	);
}

#[test]
fn the_participant_join_receives_every_copy_of_a_split() {
	let lanes = s("parallel", json!([chain(&["b", "d"]), one_at("c")]));
	let d = checked(doc(
		s("series", json!([one_at("a"), lanes, one_at("j")])),
		&["a", "b", "c", "d", "j"],
		&["a"],
		&["j"],
	));
	let r = simulate(&d);
	assert!(r.all_returned && r.waiting.is_empty());
	assert_eq!((r.wakes["j"], r.unjoined_forks), (1, 0));
}

#[test]
fn an_ordinary_edge_survives_a_peer_exemption_with_the_same_endpoints() {
	let base = s(
		"overlay",
		json!([star("a", "b"), s("mesh", json!({"members":["a","b"]}))]),
	);
	let good = checked(doc(base.clone(), &["a", "b"], &["a"], &["a"]));
	assert!(simulate(&good).all_returned);
	let mut d = doc(
		s("overlay", json!([base, star("b", "a")])),
		&["a", "b"],
		&["a"],
		&["a"],
	);
	wire(&mut d);
	assert!(
		validate(&d, &STAGE_THREE)
			.iter()
			.any(|v| v.rule == Rule::Cycles)
	);
}

#[test]
fn people_receive_notes_and_nodes_stay_in_two_party_threads() {
	let mut d = doc(
		s("tree", json!({"root":"a","children":{"a":["b","c"]}})),
		&["a", "b", "c"],
		&["a"],
		&["a"],
	);
	d.participants[1] =
		serde_json::from_value(json!({"id":"b","person":"requester","why":"standard"})).unwrap();
	d.participants[2] =
		serde_json::from_value(json!({"id":"c","node":"remote","why":"standard"})).unwrap();
	let d = checked(d);
	assert!(
		d.threads
			.iter()
			.filter(|t| t.participants.iter().any(|id| id == "b"))
			.all(|t| t.ask.is_empty() && t.pass.is_empty())
	);
	let mut board = d.clone();
	board.shape = serde_json::from_value(s(
		"board",
		json!({"members":["a","b","c"],"wake":{"moderator":"outside"}}),
	))
	.unwrap();
	wire(&mut board);
	let e = validate(&board, &STAGE_THREE);
	assert!(e.iter().any(|v| v.code == "node_thread"));
	assert!(e.iter().any(|v| v.code == "board_moderator"));
}

#[test]
fn asked_work_cannot_pass_around_a_ring_to_its_asker() {
	let mut d = doc(
		s("overlay", json!([ring(&["a", "b"], 1), star("a", "b")])),
		&["a", "b"],
		&["a"],
		&["a"],
	);
	wire(&mut d);
	let errors = validate(&d, &STAGE_THREE);
	assert_eq!(errors.len(), 1);
	assert_eq!(errors[0].code, "ask_passes_to_asker");
	assert!(errors[0].message.contains("b → a"));
	let r = run(&d, 1, 1);
	assert!(!r.all_returned);
	assert!(r.recursive_asks.contains(&("a".to_owned(), "b".to_owned())));
}

#[test]
fn a_hidden_interface_in_series_retains_its_local_entry_and_exit() {
	let middle = s(
		"mesh",
		json!({"members":["b","c"],"entry_points":["b"],"exit_points":["b"]}),
	);
	let d = checked(doc(
		s("series", json!([one_at("a"), middle, one_at("d")])),
		&["a", "b", "c", "d"],
		&["a"],
		&["d"],
	));
	let passes: BTreeSet<_> = d
		.threads
		.iter()
		.flat_map(|t| t.pass.iter())
		.map(|[a, b]| (a.as_str(), b.as_str()))
		.collect();
	assert_eq!(passes, [("a", "b"), ("b", "d")].into());
}

#[test]
fn explicitly_declared_mesh_entry_must_be_a_local_exit() {
	let mut d = doc(
		s(
			"mesh",
			json!({"members":["a","b"],"entry_points":["a"],"exit_points":["b"]}),
		),
		&["a", "b"],
		&["a"],
		&["b"],
	);
	wire(&mut d);
	assert!(
		validate(&d, &STAGE_THREE)
			.iter()
			.any(|v| v.code == "local_entry_without_exit")
	);
}

#[test]
fn parse_reports_the_first_failing_stage_when_expansion_finds_errors_for_several_stages() {
	let d = doc(
		s(
			"loop",
			json!({"body":s("parallel",json!([one_at("a"),one_at("a")])),"rounds":1}),
		),
		&["a"],
		&[],
		&[],
	);
	let all = validate(&d, &STAGE_THREE);
	for rule in [
		Rule::Form,
		Rule::Expansion,
		Rule::SimplePassing,
		Rule::EntryExit,
	] {
		assert!(all.iter().any(|v| v.rule == rule));
	}
	let first = parse(&serde_json::to_string(&d).unwrap(), &STAGE_THREE).unwrap_err();
	assert_eq!(first.len(), 1);
	assert_eq!(first[0].code, "parallel_overlap");
}

#[test]
fn conductor_joins_copies_from_a_loop_continuation() {
	// Shrunk by the nested generator. Replacing the first stage makes the
	// loop exit both pass back and pass to c on each enabled traversal.
	let shape = s(
		"substitute",
		json!({
			"in":s("series",json!([one_at("a"),one_at("c")])),
			"replace":"a","with":lp(chain(&["a","b"]),2)
		}),
	);
	let d = checked(doc(shape, &["a", "b", "c"], &["a"], &["c"]));
	let r = run(&d, 2, 1);
	assert!(r.all_returned && r.waiting.is_empty());
	assert_eq!(r.unjoined_forks, 2);
}

#[test]
fn asked_work_cannot_pass_around_a_loop_to_its_asker() {
	// Shrunk by the nested generator. Asked work passes from b back to
	// a, which starts another ask while the original invocation waits.
	let shape = lp(s("overlay", json!([chain(&["a", "b"]), star("a", "b")])), 2);
	let mut d = doc(shape, &["a", "b"], &["a"], &["b"]);
	wire(&mut d);
	assert!(
		validate(&d, &STAGE_THREE)
			.iter()
			.any(|e| e.code == "ask_passes_to_asker")
	);
	let early = run(&d, 0, 1);
	assert!(early.all_returned && early.waiting.is_empty());
	let r = run(&d, 2, 1);
	assert!(!r.all_returned && r.waiting.contains("a"));
	assert!(r.recursive_asks.contains(&("a".to_owned(), "b".to_owned())));
}

fn expanded_agent_document(shape: Value) -> Topology {
	let mut d = doc(shape, &[], &[], &[]);
	let e = expand(&d, &mut Check::default());
	let participants = e
		.members
		.iter()
		.map(|id| serde_json::from_value(agent(id)).unwrap())
		.collect();
	let entries = e.entries.iter().map(|id| id.to_string()).collect();
	let exits = e.exits.iter().map(|id| id.to_string()).collect();
	d.threads = e.threads();
	d.participants = participants;
	d.entry_points = entries;
	d.exit_points = exits;
	d
}

#[test]
fn all_saved_round_stalls_are_rejected_and_the_simulator_reproduces_them() {
	let saved = include_str!("compositions/ask-return-wirings.jsonl");
	assert_eq!(saved.lines().count(), 21);
	for line in saved.lines() {
		let d = expanded_agent_document(serde_json::from_str(line).unwrap());
		let v = validate(&d, &STAGE_THREE);
		assert!(
			v.iter().any(|v| v.code == "ask_passes_to_asker"),
			"{v:?} {line}"
		);
		let r = run(&d, 2, 1);
		assert!(
			!r.all_returned && !r.waiting.is_empty() && !r.passed_to_asker.is_empty(),
			"{r:?} {line}"
		);
	}
}

#[test]
fn a_round_can_take_asked_work_to_a_join_waiting_for_the_asker() {
	let base = s(
		"series",
		json!([
			s("parallel", json!([ring(&["a", "d"], 1), one_at("b")])),
			one_at("c")
		]),
	);
	let d = expanded_agent_document(s("overlay", json!([base, star("b", "d")])));
	let errors = validate(&d, &STAGE_THREE);
	assert_eq!(errors.len(), 1, "{errors:?}");
	assert_eq!(errors[0].code, "ask_round_join_stall");
	for name in ["\"b\"", "\"d\"", "\"c\""] {
		assert!(errors[0].message.contains(name));
	}
	let r = run(&d, 1, 1);
	assert!(!r.all_returned && r.waiting.contains("c") && r.passed_to_asker.is_empty());
}

#[test]
fn a_round_can_repeat_an_ancestor_ask_without_passing_to_the_immediate_asker() {
	let base = s(
		"substitute",
		json!({"in":ring(&["a","c"],1),"replace":"a","with":star("a","b")}),
	);
	let d = expanded_agent_document(s("overlay", json!([base, star("b", "c")])));
	let errors = validate(&d, &STAGE_THREE);
	assert!(
		errors.iter().all(|v| v.code == "recursive_round_ask"),
		"{errors:?}"
	);
	assert!(
		errors
			.iter()
			.any(|v| v.message.contains("b asks c passes back to a"))
	);
	let r = run(&d, 1, 1);
	assert!(!r.all_returned && !r.recursive_asks.is_empty() && r.passed_to_asker.is_empty());
}

#[test]
fn the_pass_witness_names_each_hop_even_through_a_bounded_back_pair() {
	let d = expanded_agent_document(s(
		"overlay",
		json!([ring(&["x", "y", "p"], 1), star("x", "y")]),
	));
	let errors = validate(&d, &STAGE_THREE);
	assert!(
		errors
			.iter()
			.any(|v| v.code == "ask_passes_to_asker" && v.message.contains("y → p → x"))
	);
}

#[test]
fn a_peer_can_finish_after_passing_to_its_asker_but_the_handoff_is_forbidden() {
	let d = expanded_agent_document(s(
		"overlay",
		json!([
			ring(&["a", "b"], 1),
			s("mesh", json!({"members":["a","b"]}))
		]),
	));
	let errors = validate(&d, &STAGE_THREE);
	assert!(errors.iter().any(|v| v.code == "ask_passes_to_asker"));
	let r = run(&d, 1, 1);
	assert!(r.all_returned && r.waiting.is_empty() && !r.passed_to_asker.is_empty());
}

#[test]
fn substitution_places_are_scoped_to_the_input_and_live_replacements_require_declaration() {
	let inner = s(
		"substitute",
		json!({"in":chain(&["a","b"]),"replace":"a","with":one_at("c")}),
	);
	let outer = s(
		"substitute",
		json!({"in":inner,"replace":"c","with":one_at("d")}),
	);
	let d = expanded_agent_document(outer);
	assert_eq!(
		d.participants.iter().map(|p| p.id()).collect::<Vec<_>>(),
		["b", "d"]
	);
	assert!(parse(&serde_json::to_string(&d).unwrap(), &STAGE_THREE).is_ok());
	let mut kept = expanded_agent_document(s(
		"substitute",
		json!({"in":one_at("a"),"replace":"a","with":one_at("a")}),
	));
	assert!(validate(&kept, &STAGE_THREE).is_empty());
	kept.participants.clear();
	assert!(
		validate(&kept, &STAGE_THREE)
			.iter()
			.any(|v| v.code == "unknown_participant" && v.path == "/shape/substitute/with/one")
	);
}
