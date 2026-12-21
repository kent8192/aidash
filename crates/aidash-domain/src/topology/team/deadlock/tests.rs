use super::*;
use crate::{intervention, run_state::WaitResolverSummary};

fn seat(name: &str) -> WaitNode {
	WaitNode::TeamParticipant {
		participant: name.into(),
	}
}

#[test]
fn isolated_missing_owner_has_an_empty_witness() {
	let mut graph = WaitGraph::default();
	graph.register_node(seat("idle"), ProgressOwner::Missing);
	let waits = graph.find_unresolvable_waits();
	assert_eq!(
		waits,
		[UnresolvableWait {
			node: seat("idle"),
			terminal_blocker: seat("idle"),
			path: vec![],
			reason: UnresolvableReason::MissingOwner
		}]
	);
	assert_eq!(
		format_unresolvable_wait(&waits[0]),
		"participant idle: missing progress owner"
	);
}

#[test]
fn join_requires_even_the_branch_behind_a_request() {
	let mut graph = WaitGraph::default();
	for name in ["join", "healthy", "worker"] {
		graph.register_node(seat(name), ProgressOwner::Runnable);
	}
	graph.register_node(seat("lost"), ProgressOwner::Missing);
	graph.add_edge(seat("join"), seat("healthy"), WaitKind::Join, "first");
	graph.add_edge(seat("join"), seat("worker"), WaitKind::Join, "second");
	graph.add_request_wait(seat("worker"), "query", seat("lost"), "ask");
	let waits = graph.find_unresolvable_waits();
	let join = waits.iter().find(|w| w.node == seat("join")).unwrap();
	assert_eq!(join.path, graph.edges()[1..]);
	assert_eq!(join.terminal_blocker, seat("lost"));
	assert!(!waits.iter().any(|w| w.node == seat("healthy")));
	graph.register_node(seat("lost"), ProgressOwner::Runnable);
	assert!(graph.find_unresolvable_waits().is_empty());
}

#[test]
fn valid_leaf_owners_resolve_the_chain() {
	for owner in [
		ProgressOwner::HumanProtectedStop,
		ProgressOwner::DeferredBusyRetry,
		ProgressOwner::AwaitingRunEndConfirmation,
		ProgressOwner::Runnable,
		ProgressOwner::Terminal,
		ProgressOwner::RemoteUnconfirmed,
		ProgressOwner::Resolver(WaitResolverSummary::Intervention {
			intervention: intervention::Kind::ManualPause,
		}),
	] {
		let mut graph = WaitGraph::default();
		graph.add_downstream_wait(seat("parent"), seat("child"), "result");
		graph.register_node(seat("child"), owner.clone());
		assert!(graph.find_unresolvable_waits().is_empty(), "{owner:?}");
	}
}

#[test]
fn retained_ask_does_not_turn_a_protected_stop_into_a_deadlock() {
	let mut graph = WaitGraph::default();
	graph.register_node(seat("protected"), ProgressOwner::HumanProtectedStop);
	graph.add_downstream_wait(seat("parent"), seat("protected"), "settle");
	graph.add_edge(seat("protected"), seat("lost"), WaitKind::Ask, "retained");
	let waits = graph.find_unresolvable_waits();
	assert_eq!(waits.len(), 1);
	assert_eq!(waits[0].node, seat("lost"));
}

#[test]
fn cycles_coexist_with_a_noncyclic_unregistered_leaf() {
	let mut graph = WaitGraph::default();
	graph.add_task_dependency("x", "y");
	graph.add_task_dependency("y", "x");
	graph.add_edge(seat("a"), seat("b"), WaitKind::Ask, "first");
	graph.add_edge(seat("b"), seat("c"), WaitKind::Join, "second");
	graph.add_edge(
		seat("a"),
		WaitNode::Request {
			request_id: "pending".into(),
		},
		WaitKind::Ask,
		"pending",
	);
	let cycles = graph.find_cycles();
	assert_eq!(cycles.len(), 1);
	assert!(graph.find_unresolvable_waits().is_empty());
	graph.register_node(seat("a"), ProgressOwner::Runnable);
	let waits = graph.find_unresolvable_waits();
	assert_eq!(waits.len(), 3);
	assert_eq!(waits[0].path, graph.edges()[2..4]);
	assert_eq!(waits[0].reason, UnresolvableReason::UnregisteredLeaf);
	assert_eq!(graph.find_cycles(), cycles);
}

/// downstream -Ask-> A -Ask-> runnable B, built from real Topology Work.
fn retained_ask_chain() -> WaitGraph {
	let thread = |from: &str, to: &str| {
		serde_json::json!({
			"id": format!("{from}-{to}"), "participants": [from, to], "writers": [from, to],
			"pass": [], "ask": [[from, to]], "why": "Ask for help"
		})
	};
	let participants = ["downstream", "a", "b"]
		.map(|id| serde_json::json!({"id": id, "agent": "worker@1.0.0", "why": "Handle work"}));
	let raw = serde_json::json!({
		"participants": participants,
		"threads": [thread("downstream", "a"), thread("a", "b")],
		"entry_points": ["downstream"], "exit_points": ["downstream"],
		"why_entry_exit": "Answer the Conductor"
	});
	let doc = crate::topology::parse(&raw.to_string(), &crate::topology::ALL_PARTICIPANTS).unwrap();
	let mut work = Work::default();
	work.handoff(&doc, "Start").unwrap();
	work.ask_request(&doc, "downstream", "downstream-a", "a", "Help", "r1")
		.unwrap();
	work.ask_request(&doc, "a", "a-b", "b", "Help", "r2")
		.unwrap();
	let mut graph = WaitGraph::default();
	graph.add_team_work(&doc, &work);
	for name in ["downstream", "b"] {
		graph.register_node(seat(name), ProgressOwner::Runnable);
	}
	graph
}

#[test]
fn retained_ask_cannot_substitute_for_a_lost_run() {
	let mut graph = retained_ask_chain();
	let cycles = graph.find_cycles();
	assert!(cycles.is_empty());
	graph.register_node(seat("a"), ProgressOwner::Missing);
	let waits = graph.find_unresolvable_waits();
	let reported: BTreeSet<_> = waits.iter().map(|w| w.node.clone()).collect();
	assert!(reported.contains(&seat("a")), "{waits:?}");
	assert!(reported.contains(&seat("downstream")), "{waits:?}");
	assert!(!reported.contains(&seat("b")), "{waits:?}");
	assert!(
		waits.iter().all(
			|w| w.terminal_blocker == seat("a") && w.reason == UnresolvableReason::MissingOwner
		)
	);
	// Diagnostics never become cycle cancellation.
	assert_eq!(graph.find_cycles(), cycles);
	graph.register_node(seat("a"), ProgressOwner::Runnable);
	assert!(graph.find_unresolvable_waits().is_empty());
}

#[test]
fn an_unbound_waiter_is_owned_by_its_blockers() {
	let mut graph = retained_ask_chain();
	graph.register_node(seat("a"), ProgressOwner::Unbound);
	assert!(graph.find_unresolvable_waits().is_empty());
	graph.register_node(seat("b"), ProgressOwner::Unbound);
	let waits = graph.find_unresolvable_waits();
	for name in ["downstream", "a", "b"] {
		assert!(waits.iter().any(|w| w.node == seat(name)), "{waits:?}");
	}
	assert!(waits.iter().all(|w| w.terminal_blocker == seat("b")));
}
