use super::{flow, simulator::simulate};
use crate::topology::{
	ALL_PARTICIPANTS, Rule, Topology, parse, relations, validate, validation::Check,
};
use proptest::prelude::*;

// Each solver gets its own helper. The added ask targets another solver
// that carries work or that solver's helper who can answer directly.
fn team(solvers: usize, target: Option<(&str, usize)>) -> Topology {
	let names: Vec<_> = (0..solvers)
		.flat_map(|i| [format!("s{i}"), format!("h{i}")])
		.collect();
	let mut participants: Vec<_> = names.iter().map(String::as_str).collect();
	participants.push("critic");
	let entries: Vec<_> = names.iter().step_by(2).map(String::as_str).collect();
	let pass: Vec<_> = entries.iter().map(|&s| (s, "critic")).collect();
	let mut asks: Vec<_> = names
		.chunks_exact(2)
		.map(|p| (p[0].as_str(), p[1].as_str()))
		.collect();
	if let Some((kind, i)) = target {
		let y = &names[2 * i + usize::from(kind == "helper")];
		asks.push(("s0", y));
	}
	flow(&participants, &entries, &["critic"], &asks, &pass)
}

#[test]
fn join_refusal_and_both_repairs_match_live_pieces() {
	let stall = team(2, Some(("solver", 1)));
	let errors = parse(&serde_json::to_string(&stall).unwrap(), &ALL_PARTICIPANTS).unwrap_err();
	// Without the new clause the unmodified document passes every other check.
	assert_eq!(errors.len(), 1);
	assert_eq!(
		(errors[0].rule, errors[0].code),
		(Rule::Carriers, "ask_join_stall")
	);
	for name in ["s0", "s1", "critic"] {
		assert!(errors[0].message.contains(name));
	}
	let outcome = simulate(&stall);
	assert!(!outcome.all_returned && outcome.waiting.contains("critic"));
	for repaired in [team(2, None), team(2, Some(("helper", 1)))] {
		assert!(validate(&repaired, &ALL_PARTICIPANTS).is_empty());
		let outcome = simulate(&repaired);
		assert!(outcome.all_returned && outcome.waiting.is_empty());
		assert_eq!(outcome.wakes["critic"], 1);
	}
}

fn check_flow(doc: &Topology) -> bool {
	let mut check = Check::default();
	let pass = doc
		.threads
		.iter()
		.flat_map(|t| &t.pass)
		.map(|[a, b]| [a.as_str(), b.as_str()]);
	let asks = doc
		.threads
		.iter()
		.flat_map(|t| &t.ask)
		.map(|[a, b]| ([a.as_str(), b.as_str()], "/threads"));
	relations::ask_joins(doc, pass, std::iter::empty(), asks, &mut check);
	check.errors.is_empty()
}

#[test]
fn indirect_join_waits_and_crossed_joins_escape_the_direct_pair_clause() {
	for doc in [
		flow(
			&["x", "p", "y", "j"],
			&["x", "p"],
			&["j"],
			&[("x", "y"), ("y", "j")],
			&[("x", "j"), ("p", "j")],
		),
		flow(
			&["a", "x", "y", "j", "k"],
			&["a", "x", "y"],
			&["j", "k"],
			&[("x", "k"), ("y", "j")],
			&[("a", "j"), ("a", "k"), ("x", "j"), ("y", "k")],
		),
	] {
		assert!(!check_flow(&doc));
		let r = simulate(&doc);
		assert!(!r.all_returned && !r.waiting.is_empty());
	}
}

proptest! {
	#[test]
	fn generated_graphs_agree_with_the_simulator(n in 2usize..12,case in 0..3usize,offset in any::<usize>()){
		let index=1+offset%(n-1);
		let target=match case {0=>None,1=>Some(("helper",index)),_=>Some(("solver",index))};
		let doc=team(n,target);
		let errors=validate(&doc,&ALL_PARTICIPANTS);
		let r=simulate(&doc);
		prop_assert_eq!(errors.is_empty(),r.all_returned && r.waiting.is_empty());
		prop_assert_eq!(errors.is_empty(),case!=2);
		prop_assert!(errors.iter().all(|e|e.code=="ask_join_stall"));
	}
}

#[test]
fn every_four_vertex_forward_wiring_agrees_in_both_directions() {
	let ids = ["a", "b", "c", "d"];
	let edges: Vec<_> = (0..4)
		.flat_map(|a| (a + 1..4).map(move |b| (ids[a], ids[b])))
		.collect();
	for p in 0..64 {
		let pass: Vec<_> = edges
			.iter()
			.enumerate()
			.filter_map(|(i, &edge)| (p & (1 << i) != 0).then_some(edge))
			.collect();
		if !ids
			.iter()
			.any(|v| pass.iter().filter(|(_, b)| b == v).count() >= 2)
		{
			continue;
		}
		for a in 0..64 {
			let asks: Vec<_> = edges
				.iter()
				.enumerate()
				.filter_map(|(i, &edge)| (a & (1 << i) != 0).then_some(edge))
				.collect();
			let entries: Vec<_> = ids
				.iter()
				.copied()
				.filter(|v| !pass.iter().chain(&asks).any(|(_, b)| b == v))
				.collect();
			let exits: Vec<_> = ids
				.iter()
				.copied()
				.filter(|v| !pass.iter().any(|(a, _)| a == v))
				.collect();
			let doc = flow(&ids, &entries, &exits, &asks, &pass);
			let result = simulate(&doc);
			assert_eq!(
				check_flow(&doc),
				result.all_returned && result.waiting.is_empty(),
				"ask {asks:?}, pass {pass:?}"
			);
		}
	}
}

// The same forward pass/ask masks as the join enumeration. Give each
// wiring one declared last-to-first pass with a one-traversal budget.
// This isolates the relation clauses independently of Rule 6.
#[test]
fn enumerate_four_and_five_vertex_wirings_with_a_bounded_return() {
	use crate::topology::BackPass;
	use std::collections::BTreeMap;
	for ids in [&["a", "b", "c", "d"][..], &["a", "b", "c", "d", "e"][..]] {
		let last = *ids.last().unwrap();
		let edges: Vec<_> = ids
			.iter()
			.enumerate()
			.flat_map(|(i, &a)| ids[i + 1..].iter().map(move |&b| (a, b)))
			.collect();
		let limit = 1usize << edges.len();
		let masks: Vec<Vec<_>> = (0..limit)
			.map(|m| {
				edges
					.iter()
					.enumerate()
					.filter_map(|(i, &e)| (m & (1 << i) != 0).then_some(e))
					.collect()
			})
			.collect();
		let back = (last, ids[0]);
		let pass_threads = flow(ids, &[], &[], &[], &edges).threads;
		let ask_threads = flow(ids, &[], &[], &edges, &[]).threads;
		let mut back_thread = flow(ids, &[], &[], &[], &[back]).threads.pop().unwrap();
		back_thread.back.push(BackPass {
			pair: [back.0.into(), back.1.into()],
			rounds: Some(1),
			control: None,
		});
		let mut doc = flow(ids, &[], &[], &[], &[]);

		let indices: BTreeMap<_, _> = ids.iter().enumerate().map(|(i, &p)| (p, i)).collect();
		let (mut total, mut accepted_stalled, mut refused_completed) = (0, 0, 0);
		for (pm, pass) in masks.iter().enumerate() {
			if !ids
				.iter()
				.any(|v| pass.iter().filter(|(_, b)| b == v).count() >= 2)
			{
				continue;
			}
			doc.exit_points = ids
				.iter()
				.filter(|v| !pass.iter().any(|(a, _)| a == *v))
				.map(|v| v.to_string())
				.collect();
			for (am, ask) in masks.iter().enumerate() {
				if ids.len() == 5 && ask.len() > 2 {
					continue;
				}
				doc.entry_points = ids
					.iter()
					.filter(|v| !pass.iter().chain(ask).any(|(_, b)| b == *v))
					.map(|v| v.to_string())
					.collect();
				doc.threads = pass_threads
					.iter()
					.enumerate()
					.filter(|(i, _)| pm & (1 << i) != 0)
					.chain(
						ask_threads
							.iter()
							.enumerate()
							.filter(|(i, _)| am & (1 << i) != 0),
					)
					.map(|(_, t)| t.clone())
					.chain(std::iter::once(back_thread.clone()))
					.collect();
				let mut c = Check::default();
				relations::ask_joins(
					&doc,
					pass.iter().map(|&(a, b)| [a, b]),
					std::iter::once([back.0, back.1]),
					ask.iter().map(|&(a, b)| ([a, b], "/threads")),
					&mut c,
				);
				relations::ask_returns(
					&doc,
					&pass.iter().map(|&(a, b)| [a, b]).collect::<Vec<_>>(),
					&[[back.0, back.1]],
					&ask.iter()
						.map(|&(a, b)| ([a, b], "/threads".to_owned(), true))
						.collect::<Vec<_>>(),
					&indices,
					&mut c,
				);
				let outcome = super::simulator::run(&doc, 1, 1);
				let complete = outcome.all_returned && outcome.waiting.is_empty();
				let accepted = c.errors.is_empty();
				total += 1;
				if accepted != complete {
					accepted_stalled += usize::from(accepted);
					refused_completed += usize::from(!accepted);
					eprintln!(
						"ROUND_COMPARISON {} {} {} {}",
						ids.len(),
						pm,
						am,
						if accepted {
							"accepted_stalled"
						} else {
							"refused_complete"
						}
					);
				}
			}
		}
		eprintln!(
			"Round enumeration n={} total={total} accepted_stalled={accepted_stalled} refused_complete={refused_completed}",
			ids.len()
		);
		assert_eq!((accepted_stalled, refused_completed), (0, 0));
		assert_eq!(total, if ids.len() == 4 { 2560 } else { 50624 });
	}
}
