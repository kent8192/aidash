use super::*;
use crate::{intervention, run_state::WaitResolverSummary};

fn seat(name: &str) -> WaitNode {
	WaitNode::team(name)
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
		WaitNode::request("pending"),
		WaitKind::Ask,
		"pending",
	);
	let cycles = graph.find_actual_work_cycles();
	assert_eq!(cycles.len(), 1);
	assert!(graph.find_unresolvable_waits().is_empty());
	graph.register_node(seat("a"), ProgressOwner::Runnable);
	let waits = graph.find_unresolvable_waits();
	assert_eq!(waits.len(), 3);
	assert_eq!(waits[0].path, graph.edges()[2..4]);
	assert_eq!(waits[0].reason, UnresolvableReason::UnregisteredLeaf);
	assert_eq!(graph.find_actual_work_cycles(), cycles);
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
	let cycles = graph.find_actual_work_cycles();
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
	assert_eq!(graph.find_actual_work_cycles(), cycles);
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

mod card_wide {
	use super::*;
	use crate::conductor_request::{
		ConductorRequestKind, ConductorSeat, ItemScope, JournalLink, LedgerCommand, OpenRequest,
		Reply, RequestOrigin,
	};
	use crate::external_agent::ProfileHoldKind;
	use crate::run_state::{HumanWaitKind, TimerWaitKind};
	use crate::topology::work_queue::execution::ItemSource;
	use chrono::{TimeZone, Utc};

	const CARD: Uuid = Uuid::from_u128(0xca7d);
	const FIRST: Uuid = Uuid::from_u128(0x51);
	const SECOND: Uuid = Uuid::from_u128(0x52);

	fn scoped(subnode: Uuid, name: &str) -> WaitNode {
		WaitNode::TeamParticipant {
			subnode: Some(subnode),
			participant: name.into(),
		}
	}

	fn open(key: &str, origin: RequestOrigin) -> LedgerCommand {
		LedgerCommand::Open(OpenRequest {
			admission_key: key.into(),
			kind: ConductorRequestKind::ConductorQuestion,
			journal: origin.subnode().map(|subnode| JournalLink {
				subnode,
				sequence: 1,
			}),
			origin,
			proposal: None,
			text: "Which fixture?".into(),
		})
	}

	fn member(subnode: Uuid, participant: &str) -> RequestOrigin {
		RequestOrigin::TeamMember {
			subnode,
			participant: participant.into(),
			task: Uuid::from_u128(0xa0),
			run: Uuid::from_u128(0xa1),
		}
	}

	fn item_member(subnode: Uuid, attempt: u32) -> RequestOrigin {
		let (task, run) = (Uuid::from_u128(0xd0), Uuid::from_u128(0xd1));
		RequestOrigin::WorkQueueParticipant {
			subnode,
			queue: "q".into(),
			item_id: "i".into(),
			attempt,
			source: ItemSource {
				task,
				run,
				attempt: 1,
			},
			participant: "reader".into(),
			task,
			run,
		}
	}

	fn at() -> chrono::DateTime<Utc> {
		Utc.with_ymd_and_hms(2026, 12, 22, 0, 0, 0).unwrap()
	}

	#[test]
	fn unscoped_nodes_keep_their_wire_shape_and_labels() {
		let team = WaitNode::team("a");
		assert_eq!(
			serde_json::to_value(&team).unwrap(),
			serde_json::json!({"kind": "team_participant", "participant": "a"})
		);
		let legacy: WaitNode = serde_json::from_value(serde_json::json!({
			"kind": "item_participant", "queue": "q", "item_id": "i", "participant": "p"
		}))
		.unwrap();
		assert_eq!(legacy, WaitNode::item_participant("q", "i", "p"));
		assert_eq!(legacy.label(), "item q/i participant p");
		assert_eq!(WaitNode::request("r").label(), "request r");

		let seat = WaitNode::seat(&crate::conductor_request::RecipientSeat {
			subnode: FIRST,
			participant: "p".into(),
			item: Some(ItemScope {
				queue: "q".into(),
				item: "i".into(),
				attempt: 2,
			}),
		});
		let wire = serde_json::to_value(&seat).unwrap();
		assert_eq!(wire["subnode"], serde_json::json!(FIRST));
		assert_eq!(wire["attempt"], serde_json::json!(2));
		assert_eq!(serde_json::from_value::<WaitNode>(wire).unwrap(), seat);
		assert_eq!(
			seat.label(),
			format!("item q/i attempt 2 participant p in subnode {FIRST}")
		);
		assert_ne!(scoped(FIRST, "a"), scoped(SECOND, "a"));
		assert_ne!(scoped(FIRST, "a"), WaitNode::team("a"));
	}

	#[test]
	fn keyed_asks_and_conductor_requests_never_share_a_node() {
		let request = ConductorRequestId::mint(CARD, "ask");
		let mut graph = WaitGraph::default();
		// A Keyed Ask whose key spells the Conductor Request's ID.
		graph.add_request_wait(
			scoped(FIRST, "a"),
			request.to_string(),
			scoped(FIRST, "b"),
			"a asks b",
		);
		graph.add_edge(
			scoped(FIRST, "b"),
			scoped(FIRST, "a"),
			WaitKind::Ask,
			"b asks a",
		);
		graph.add_conductor_request_wait(Some(scoped(FIRST, "a")), request);
		let keyed = WaitNode::Request {
			subnode: Some(FIRST),
			request_id: request.to_string(),
		};
		let escalated = WaitNode::ConductorRequest {
			request_id: request,
		};
		assert_ne!(keyed, escalated);
		assert!(graph.edges().iter().any(|e| e.blocker == keyed));
		assert!(graph.edges().iter().any(|e| e.blocker == escalated));
		// The Keyed Ask cycle is work; the escalation is not.
		let cycles = graph.find_actual_work_cycles();
		assert_eq!(cycles.len(), 1);
		assert!(cycles[0].iter().any(|e| e.blocker == keyed));
		assert!(
			cycles[0]
				.iter()
				.all(|e| e.kind != WaitKind::EscalationDecision
					&& e.blocker != escalated
					&& e.blocker != WaitNode::Conductor)
		);
		// The same Keyed Ask key in another Subnode is another request.
		graph.add_request_wait(
			scoped(SECOND, "a"),
			request.to_string(),
			scoped(SECOND, "b"),
			"",
		);
		assert!(graph.edges().iter().any(|e| e.blocker
			== WaitNode::Request {
				subnode: Some(SECOND),
				request_id: request.to_string(),
			}));
	}

	#[test]
	fn a_hypothetical_conductor_wait_never_becomes_an_actual_cycle() {
		let request = ConductorRequestId::mint(CARD, "q");
		let mut graph = WaitGraph::default();
		graph.add_downstream_wait(scoped(FIRST, "lead"), scoped(FIRST, "a"), "result");
		graph.add_conductor_request_wait(Some(scoped(FIRST, "a")), request);
		let before = graph.clone();

		let cycle = graph
			.check_hypothetical_conductor_wait(&[scoped(FIRST, "other"), scoped(FIRST, "lead")])
			.expect("the Conductor would wait on its own decision");
		assert_eq!(
			graph, before,
			"the hypothetical check must not change the graph"
		);
		let edges = cycle.edges();
		assert_eq!(edges[0].waiter, WaitNode::Conductor);
		assert_eq!(edges[0].blocker, scoped(FIRST, "lead"));
		assert_eq!(edges.last().unwrap().blocker, WaitNode::Conductor);
		for pair in edges.windows(2) {
			assert_eq!(pair[0].blocker, pair[1].waiter);
		}
		assert!(
			graph
				.check_hypothetical_conductor_wait(&[scoped(SECOND, "lead")])
				.is_none()
		);
		assert!(graph.find_actual_work_cycles().is_empty());
		assert!(affected_items(&graph.find_actual_work_cycles()).is_empty());
	}

	#[test]
	fn conductor_request_edges_follow_the_ledger_once() {
		let mut ledger = ConductorRequestLedger::new(
			CARD,
			ConductorSeat::Accepting {
				run: Uuid::from_u128(0xc1),
			},
		);
		ledger.apply(open("team", member(FIRST, "a"))).unwrap();
		ledger.apply(open("item", item_member(SECOND, 3))).unwrap();
		ledger
			.apply(LedgerCommand::Open(OpenRequest {
				admission_key: "person".into(),
				kind: ConductorRequestKind::TopologyRequest,
				journal: None,
				origin: RequestOrigin::Person {
					message: Uuid::from_u128(0x3e55),
				},
				proposal: None,
				text: "Split the review lane".into(),
			}))
			.unwrap();
		ledger.apply(open("answered", member(FIRST, "b"))).unwrap();
		ledger
			.apply(LedgerCommand::Reply {
				request: ConductorRequestId::mint(CARD, "answered"),
				reply: Reply::Answer("Use the shared one".into()),
			})
			.unwrap();

		let mut graph = WaitGraph::default();
		graph.add_conductor_requests(&ledger);
		graph.add_conductor_requests(&ledger);
		let node = |key: &str| WaitNode::ConductorRequest {
			request_id: ConductorRequestId::mint(CARD, key),
		};
		let edge = |waiter: WaitNode, blocker: WaitNode| {
			graph
				.edges()
				.iter()
				.filter(|e| e.waiter == waiter && e.blocker == blocker)
				.count()
		};
		assert_eq!(edge(scoped(FIRST, "a"), node("team")), 1);
		let reader = WaitNode::ItemParticipant {
			subnode: Some(SECOND),
			queue: "q".into(),
			item_id: "i".into(),
			attempt: Some(3),
			participant: "reader".into(),
		};
		assert_eq!(edge(reader, node("item")), 1);
		for key in ["team", "item", "person"] {
			assert_eq!(edge(node(key), WaitNode::Conductor), 1, "{key}");
		}
		// A decided reply still on its way is the host's, not the Conductor's.
		assert_eq!(edge(scoped(FIRST, "b"), node("answered")), 1);
		assert_eq!(edge(node("answered"), WaitNode::Conductor), 0);
		assert_eq!(
			graph.owner(&node("answered")),
			Some(&ProgressOwner::HostDelivery)
		);
		assert_eq!(graph.edges().len(), 6);
		assert!(
			graph
				.edges()
				.iter()
				.all(|e| e.kind == WaitKind::EscalationDecision)
		);
	}

	#[test]
	fn an_open_request_is_ownerless_only_while_no_conductor_run_can_answer() {
		let mut ledger = ConductorRequestLedger::new(
			CARD,
			ConductorSeat::Accepting {
				run: Uuid::from_u128(0xc1),
			},
		);
		ledger.apply(open("team", member(FIRST, "a"))).unwrap();
		for (owner, reported) in [
			(ProgressOwner::Runnable, false),
			(ProgressOwner::HumanProtectedStop, false),
			(ProgressOwner::Missing, true),
		] {
			let mut graph = WaitGraph::default();
			graph.register_node(
				scoped(FIRST, "a"),
				ProgressOwner::Resolver(WaitResolverSummary::AwaitingConductorDecision),
			);
			graph.register_node(WaitNode::Conductor, owner.clone());
			graph.add_conductor_requests(&ledger);
			assert_eq!(
				!graph.find_unresolvable_waits().is_empty(),
				reported,
				"{owner:?}"
			);
			// A Conductor about to sleep never counts as its own proof.
			let gaps = graph.find_unresolvable_for_conductor_wait(&[scoped(FIRST, "a")]);
			assert_eq!(gaps.missing_progress[0].gap, ProgressGap::ConductorOnly);
		}
	}

	#[test]
	fn a_dispatch_seat_is_owned_for_diagnostics_but_not_for_a_sleeping_conductor() {
		let mut graph = WaitGraph::default();
		graph.add_downstream_wait(scoped(FIRST, "lead"), scoped(FIRST, "seat"), "result");
		graph.register_node(scoped(FIRST, "lead"), ProgressOwner::WorkQueueWait);
		graph.register_node(scoped(FIRST, "seat"), ProgressOwner::ConductorDispatch);
		assert!(graph.find_unresolvable_waits().is_empty());
		let gaps = graph.find_unresolvable_for_conductor_wait(&[scoped(FIRST, "lead")]);
		assert!(!gaps.progress_proven);
		assert_eq!(gaps.missing_progress.len(), 1);
		let wait = &gaps.missing_progress[0];
		assert_eq!(wait.gap, ProgressGap::ConductorOnly);
		assert_eq!(wait.terminal_blocker, scoped(FIRST, "seat"));
		assert_eq!(wait.path, graph.edges());

		graph.register_node(scoped(FIRST, "seat"), ProgressOwner::Runnable);
		let gaps = graph.find_unresolvable_for_conductor_wait(&[scoped(FIRST, "lead")]);
		assert!(gaps.progress_proven && gaps.missing_progress.is_empty());
	}

	#[test]
	fn a_runnable_queue_item_does_not_mask_its_participants() {
		let item = WaitNode::QueueItem {
			subnode: Some(FIRST),
			queue: "q".into(),
			item_id: "i".into(),
		};
		let participant = |name: &str| WaitNode::ItemParticipant {
			subnode: Some(FIRST),
			queue: "q".into(),
			item_id: "i".into(),
			attempt: Some(1),
			participant: name.into(),
		};
		for (owner, gap) in [
			(ProgressOwner::ConductorDispatch, ProgressGap::ConductorOnly),
			(ProgressOwner::Missing, ProgressGap::MissingOwner),
			(
				ProgressOwner::Resolver(WaitResolverSummary::AwaitingConductorDecision),
				ProgressGap::ConductorOnly,
			),
		] {
			let mut graph = WaitGraph::default();
			graph.register_node(item.clone(), ProgressOwner::Runnable);
			graph.register_node(participant("done"), ProgressOwner::Terminal);
			graph.register_node(participant("ok"), ProgressOwner::Runnable);
			graph.register_node(participant("stuck"), owner.clone());
			for name in ["done", "ok", "stuck"] {
				graph.add_edge(
					item.clone(),
					participant(name),
					WaitKind::ItemCompletion,
					name,
				);
			}
			let gaps = graph.find_unresolvable_for_conductor_wait(std::slice::from_ref(&item));
			assert_eq!(gaps.missing_progress.len(), 1, "{owner:?}");
			assert_eq!(gaps.missing_progress[0].gap, gap, "{owner:?}");
			assert_eq!(
				gaps.missing_progress[0].terminal_blocker,
				participant("stuck")
			);
			assert!(!gaps.progress_proven);
		}
	}

	#[test]
	fn only_independent_resolvers_prove_progress() {
		let proofs = [
			ProgressOwner::Runnable,
			ProgressOwner::HumanProtectedStop,
			ProgressOwner::DeferredBusyRetry,
			ProgressOwner::AwaitingRunEndConfirmation,
			ProgressOwner::Resolver(WaitResolverSummary::HumanRequest {
				answer_by: None,
				human: HumanWaitKind::Question,
			}),
			ProgressOwner::Resolver(WaitResolverSummary::CompletionReview),
			ProgressOwner::Resolver(WaitResolverSummary::CapabilityApproval),
			ProgressOwner::Resolver(WaitResolverSummary::Operation { wake_at: at() }),
			ProgressOwner::Resolver(WaitResolverSummary::Timer {
				wake_at: at(),
				timer: TimerWaitKind::ExternalAgentAllowance,
			}),
			ProgressOwner::Resolver(WaitResolverSummary::Timer {
				wake_at: at(),
				timer: TimerWaitKind::Outage,
			}),
			ProgressOwner::Resolver(WaitResolverSummary::Intervention {
				intervention: intervention::Kind::ManualPause,
			}),
			ProgressOwner::Resolver(WaitResolverSummary::TenantDeletion),
			ProgressOwner::Resolver(WaitResolverSummary::ProfileHold {
				hold: ProfileHoldKind::SignIn,
			}),
			ProgressOwner::Resolver(WaitResolverSummary::ProfileHold {
				hold: ProfileHoldKind::AllowanceOutage,
			}),
			ProgressOwner::Resolver(WaitResolverSummary::CardSettle),
			ProgressOwner::HostDelivery,
			ProgressOwner::Resolver(WaitResolverSummary::DutyObservation { wake_at: at() }),
		];
		for owner in proofs {
			let mut graph = WaitGraph::default();
			graph.register_node(scoped(FIRST, "a"), owner.clone());
			let gaps = graph.find_unresolvable_for_conductor_wait(&[scoped(FIRST, "a")]);
			assert!(gaps.progress_proven, "{owner:?}");
			assert!(gaps.missing_progress.is_empty(), "{owner:?}");
		}
		for (owner, gap) in [
			(
				ProgressOwner::Resolver(WaitResolverSummary::ActivationWatch {
					wake_at: at(),
					team_wait: true,
				}),
				ProgressGap::NoIndependentProof,
			),
			(
				ProgressOwner::Resolver(WaitResolverSummary::ActivationWatch {
					wake_at: at(),
					team_wait: false,
				}),
				ProgressGap::NoIndependentProof,
			),
			(
				ProgressOwner::Resolver(WaitResolverSummary::PendingConductorDelivery),
				ProgressGap::NoIndependentProof,
			),
			(
				ProgressOwner::Resolver(WaitResolverSummary::AwaitingConductorDecision),
				ProgressGap::ConductorOnly,
			),
			(ProgressOwner::ConductorDispatch, ProgressGap::ConductorOnly),
			(
				ProgressOwner::WorkQueueWait,
				ProgressGap::NoIndependentProof,
			),
			(ProgressOwner::Unbound, ProgressGap::MissingOwner),
			(ProgressOwner::Missing, ProgressGap::MissingOwner),
		] {
			let mut graph = WaitGraph::default();
			graph.register_node(scoped(FIRST, "a"), owner.clone());
			let gaps = graph.find_unresolvable_for_conductor_wait(&[scoped(FIRST, "a")]);
			assert!(!gaps.progress_proven, "{owner:?}");
			assert_eq!(gaps.missing_progress[0].gap, gap, "{owner:?}");
		}
		// A watch is as good as what it waits on.
		let mut graph = WaitGraph::default();
		graph.register_node(
			scoped(FIRST, "a"),
			ProgressOwner::Resolver(WaitResolverSummary::ActivationWatch {
				wake_at: at(),
				team_wait: true,
			}),
		);
		graph.add_downstream_wait(scoped(FIRST, "a"), scoped(FIRST, "b"), "result");
		graph.register_node(scoped(FIRST, "b"), ProgressOwner::Runnable);
		let gaps = graph.find_unresolvable_for_conductor_wait(&[scoped(FIRST, "a")]);
		assert!(gaps.progress_proven && gaps.missing_progress.is_empty());
		// Ended work proves nothing, and an unknown node is a missing leaf.
		graph.register_node(scoped(FIRST, "b"), ProgressOwner::Terminal);
		let gaps = graph.find_unresolvable_for_conductor_wait(&[scoped(FIRST, "a")]);
		assert_eq!(
			gaps.missing_progress[0].gap,
			ProgressGap::NoIndependentProof
		);
		let gaps = graph.find_unresolvable_for_conductor_wait(&[scoped(SECOND, "ghost")]);
		assert_eq!(gaps.missing_progress[0].gap, ProgressGap::UnregisteredLeaf);
	}

	#[test]
	fn a_wait_cycle_proves_nothing() {
		let mut graph = WaitGraph::default();
		graph.add_edge(
			scoped(FIRST, "a"),
			scoped(FIRST, "b"),
			WaitKind::Ask,
			"a asks b",
		);
		graph.add_edge(
			scoped(FIRST, "b"),
			scoped(FIRST, "a"),
			WaitKind::Ask,
			"b asks a",
		);
		for name in ["a", "b"] {
			graph.register_node(scoped(FIRST, name), ProgressOwner::WorkQueueWait);
		}
		let gaps = graph.find_unresolvable_for_conductor_wait(&[scoped(FIRST, "a")]);
		assert_eq!(gaps.missing_progress[0].gap, ProgressGap::Cycle);
		assert!(!gaps.missing_progress[0].path.is_empty());
	}

	#[test]
	fn a_join_missing_or_without_a_branch_owner_is_reported_wherever_it_is() {
		for (branch, gap) in [
			(None, ProgressGap::UnregisteredLeaf),
			(Some(ProgressOwner::Missing), ProgressGap::MissingOwner),
			(
				Some(ProgressOwner::Terminal),
				ProgressGap::NoIndependentProof,
			),
			(
				Some(ProgressOwner::ConductorDispatch),
				ProgressGap::ConductorOnly,
			),
		] {
			let mut graph = WaitGraph::default();
			graph.register_node(scoped(SECOND, "join"), ProgressOwner::WorkQueueWait);
			graph.register_node(scoped(SECOND, "ok"), ProgressOwner::Runnable);
			graph.add_edge(
				scoped(SECOND, "join"),
				scoped(SECOND, "ok"),
				WaitKind::Join,
				"ok",
			);
			graph.add_edge(
				scoped(SECOND, "join"),
				scoped(SECOND, "branch"),
				WaitKind::Join,
				"branch",
			);
			if let Some(owner) = branch.clone() {
				graph.register_node(scoped(SECOND, "branch"), owner);
			}
			graph.register_node(scoped(FIRST, "busy"), ProgressOwner::Runnable);
			let gaps = graph.find_unresolvable_for_conductor_wait(&[scoped(FIRST, "busy")]);
			assert!(gaps.progress_proven && gaps.missing_progress.is_empty());
			assert_eq!(gaps.missing_join_branches.len(), 1, "{branch:?}");
			let join = &gaps.missing_join_branches[0];
			assert_eq!(join.node, scoped(SECOND, "join"));
			assert_eq!(join.terminal_blocker, scoped(SECOND, "branch"));
			assert_eq!(join.path[0].kind, WaitKind::Join);
			assert_eq!(join.gap, gap, "{branch:?}");
		}
	}
}
