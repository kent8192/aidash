use super::simulator::simulate;
use super::{agent, has, one};
use crate::topology::{Rule, STAGE_ONE, STAGE_TWO, Topology, decode, parse, validate};
use proptest::prelude::*;
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy)]
enum Kind {
	Star,
	Chain,
}

fn thread(a: &str, b: &str, ask: bool, i: usize) -> Value {
	let mut t = json!({"id":format!("link-{i}"),"participants":[b,a],"writers":[a,b],"pass":[],"ask":[],"why":"standard"});
	t[if ask { "ask" } else { "pass" }] = json!([[a, b]]);
	t
}

// Write fixtures independently of the production shape expander.
fn document(kind: Kind, names: &[String]) -> Value {
	let first = &names[0];
	let mut doc = one();
	doc["participants"] = json!(names.iter().rev().map(|s| agent(s)).collect::<Vec<_>>());
	let (shape, exit) = match kind {
		Kind::Star => (
			json!({"star":{"hub":first,"spokes":&names[1..]},"why":"split"}),
			first,
		),
		Kind::Chain => (
			json!({"chain":names,"why":"ordered stages"}),
			names.last().unwrap(),
		),
	};
	doc["shape"] = shape;
	doc["entry_points"] = json!([first]);
	doc["exit_points"] = json!([exit]);
	doc["threads"] = json!(
		names
			.windows(2)
			.enumerate()
			.rev()
			.map(|(i, pair)| match kind {
				Kind::Star => thread(first, &pair[1], true, i),
				Kind::Chain => thread(&pair[0], &pair[1], false, i),
			})
			.collect::<Vec<_>>()
	);
	doc
}

fn admitted(v: &Value) -> Topology {
	parse(&v.to_string(), &STAGE_TWO).unwrap()
}

fn violations(v: &Value) -> Vec<crate::topology::Violation> {
	validate(&decode(&v.to_string()).unwrap(), &STAGE_TWO)
}

fn fixture(kind: Kind) -> Value {
	document(kind, &["a".to_owned(), "b".to_owned(), "c".to_owned()])
}

#[test]
fn both_shapes_pass_every_static_rule_and_remain_unavailable_in_stage_one() {
	for kind in [Kind::Star, Kind::Chain] {
		let v = fixture(kind);
		assert!(violations(&v).is_empty());
		has(
			&parse(&v.to_string(), &STAGE_ONE).unwrap_err(),
			Rule::Form,
			"not_supported_yet",
			"/shape",
		);
		let result = simulate(&admitted(&v));
		assert!(result.all_returned && result.waiting.is_empty());
		assert_eq!(result.wakes.len(), 3);
		assert!(result.wakes.values().all(|&count| count == 1));
	}
}

#[test]
fn both_shapes_report_each_applicable_rule_on_broken_wiring() {
	for kind in [Kind::Star, Kind::Chain] {
		let base = fixture(kind);
		let mut v = base.clone();
		v["shape"]["why"] = json!(" ");
		has(&violations(&v), Rule::Form, "why_length", "/shape/why");
		let mut v = base.clone();
		v["entry_points"] = json!([]);
		has(
			&violations(&v),
			Rule::EntryExit,
			"empty_points",
			"/entry_points",
		);
		let mut v = base.clone();
		v["participants"]
			.as_array_mut()
			.unwrap()
			.push(agent("orphan"));
		has(
			&violations(&v),
			Rule::Reachability,
			"unreachable",
			"/participants/3",
		);
		let mut v = base.clone();
		v["exit_points"] = json!([]);
		assert!(violations(&v).iter().any(|e| e.rule == Rule::Carriers));
		let mut v = base.clone();
		v["threads"][1]["ask"] = json!([["a", "b"], ["b", "a"]]);
		assert!(violations(&v).iter().any(|e| e.rule == Rule::Cycles));
		let mut v = base.clone();
		v["threads"] = json!([]);
		let missing: Vec<_> = violations(&v)
			.into_iter()
			.filter(|e| e.code == "missing_thread")
			.collect();
		assert_eq!(missing.len(), 2);
		for t in base["threads"].as_array().unwrap() {
			// The repair text supplies the complete structural fields of each link.
			let expected_members = &t["participants"];
			assert!(missing.iter().any(|e| {
				let fields: Value =
					serde_json::from_str(e.message.split_once(": ").unwrap().1).unwrap();
				expected_members
					.as_array()
					.unwrap()
					.iter()
					.all(|m| fields["participants"].as_array().unwrap().contains(m))
					&& fields["ask"] == t["ask"]
					&& fields["pass"] == t["pass"]
					&& fields["writers"].as_array().unwrap().len() == 2
					&& fields.get("wake").is_none()
			}));
		}
		let mut v = base.clone();
		let target = &mut v["participants"][0]; // c, the last recipient
		target.as_object_mut().unwrap().remove("agent");
		target["person"] = json!("requester");
		assert!(
			violations(&v)
				.iter()
				.any(|e| e.rule == Rule::PeopleAndNodes)
		);
		let mut v = base;
		v["threads"][0]["wake"] = json!("all");
		has(
			&violations(&v),
			Rule::Boards,
			"board_size",
			"/threads/0/participants",
		);
	}
}

#[test]
fn a_star_written_as_a_chain_must_supply_the_missing_asks() {
	let mut doc = fixture(Kind::Chain);
	doc["shape"] = fixture(Kind::Star)["shape"].clone();
	let e = parse(&doc.to_string(), &STAGE_TWO).unwrap_err();
	assert_eq!(e.iter().filter(|e| e.code == "missing_thread").count(), 2);
	assert_eq!(
		e.iter().filter(|e| e.code == "unexpected_thread").count(),
		2
	);
	has(&e, Rule::Expansion, "different_points", "/exit_points");
}

proptest! {
	#[test]
	fn generated_teams_return_every_piece_and_explain_broken_wiring(
		ids in prop::collection::btree_set("[a-z]{1,5}",2..18),
		rotation in any::<usize>(), location in any::<usize>()
	) {
		let mut names:Vec<_>=ids.into_iter().collect();
		let n=names.len();
		names.rotate_left(rotation%n);
		for kind in [Kind::Star,Kind::Chain] {
			let base=document(kind,&names);
			let result=simulate(&admitted(&base));
			prop_assert!(result.all_returned && result.waiting.is_empty(),"{result:?}");
			prop_assert_eq!(result.wakes.len(),n);
			prop_assert!(result.wakes.values().all(|&w|w==1));
			let j=location%(n-1);
			let mut v=base.clone();
			v["entry_points"]=json!([]);
			prop_assert!(parse(&v.to_string(), &STAGE_TWO).is_err());
			prop_assert!(violations(&v).iter().any(|e|e.rule==Rule::EntryExit));
			let mut v=base.clone();
			v["threads"].as_array_mut().unwrap().remove(j);
			prop_assert!(parse(&v.to_string(), &STAGE_TWO).is_err());
			prop_assert!(violations(&v).iter().any(|e|e.code=="missing_thread"));
			let mut v=base;
			match kind {
				Kind::Chain => {
					v["threads"][j]["pass"][0].as_array_mut().unwrap().reverse();
					let e=violations(&v);
					prop_assert!(e.iter().any(|e|e.rule==Rule::Carriers));
					prop_assert!(e.iter().any(|e|e.rule==Rule::Expansion));
				}
				Kind::Star => {
					v["threads"][j]["ask"]=json!([]);
					prop_assert!(violations(&v).iter().any(|e|e.rule==Rule::Reachability));
				}
			}
			prop_assert!(parse(&v.to_string(), &STAGE_TWO).is_err());
		}
	}
}

// Exercise decision 26 on relations a future composition can produce.
// These are simulator fixtures, independent of the supported shape grammar.
pub(super) fn flow(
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
			.map(|(i, (&(a, b), is_ask))| thread(a, b, is_ask, i))
			.collect::<Vec<_>>()
	);
	decode(&doc.to_string()).unwrap()
}

#[test]
fn a_join_returns_all_copies_to_the_asker_and_waits_for_the_longer_path() {
	let doc = flow(
		&[
			"join", "short", "root", "peer", "split", "long", "extra", "exit",
		],
		&["root", "peer"],
		&["exit"],
		&[("root", "split")],
		&[
			("root", "exit"),
			("peer", "exit"),
			("split", "short"),
			("split", "long"),
			("short", "join"),
			("long", "extra"),
			("extra", "join"),
		],
	);
	let result = simulate(&doc);
	assert!(
		result.all_returned && result.waiting.is_empty(),
		"{result:?}"
	);
	assert_eq!(result.wakes["join"], 1);
	assert_eq!(result.wakes["exit"], 1);
}

#[test]
fn one_returned_copy_does_not_finish_a_stranded_handover() {
	let doc = flow(
		&["root", "exit", "stranded"],
		&["root"],
		&["exit"],
		&[],
		&[("root", "exit"), ("root", "stranded")],
	);
	let result = simulate(&doc);
	assert!(!result.all_returned);
	assert_eq!(result.waiting, ["stranded".to_owned()].into());
}

#[test]
fn a_join_waiting_for_its_own_asker_cannot_progress() {
	let doc = flow(
		&["asker", "worker", "join"],
		&["asker"],
		&["join"],
		&[("asker", "worker")],
		&[("asker", "join"), ("worker", "join")],
	);
	let result = simulate(&doc);
	assert!(!result.all_returned);
	assert_eq!(
		result.waiting,
		["asker".to_owned(), "join".to_owned()].into()
	);
}

#[test]
fn a_chain_needs_endpoints_but_no_artificial_minimum_edge_count() {
	let mut doc = one();
	doc["shape"] = json!({"chain":[],"why":"x"});
	has(
		&parse(&doc.to_string(), &STAGE_TWO).unwrap_err(),
		Rule::Form,
		"empty_chain",
		"/shape/chain",
	);
	for shape in [
		json!({"chain":["a"],"why":"x"}),
		json!({"star":{"hub":"a","spokes":[]},"why":"x"}),
	] {
		doc["shape"] = shape;
		let result = simulate(&admitted(&doc));
		assert!(result.all_returned && result.waiting.is_empty());
	}
}

#[test]
fn person_spokes_receive_notes_and_remote_nodes_cannot_forward_a_chain() {
	let mut star = fixture(Kind::Star);
	let person = &mut star["participants"][0]; // c
	person.as_object_mut().unwrap().remove("agent");
	person["person"] = json!("requester");
	star["threads"][0]["ask"] = json!([]);
	let e = violations(&star);
	assert_eq!(e.len(), 1);
	has(&e, Rule::Form, "not_supported_yet", "/participants/0");

	let mut chain = fixture(Kind::Chain);
	let remote = &mut chain["participants"][1]; // b, an intermediate stage
	remote.as_object_mut().unwrap().remove("agent");
	remote["node"] = json!("aidash://acme/finance");
	let e = violations(&chain);
	has(
		&e,
		Rule::PeopleAndNodes,
		"node_giver",
		"/threads/0/pass/0/0",
	);
	has(
		&e,
		Rule::PeopleAndNodes,
		"node_pass_target",
		"/threads/1/pass/0/1",
	);
}
