use super::*;
use crate::{
	BoundedWaitSeconds, TeamWaitCause, ToolContinuation,
	agent_result::{AgentStatus, Quote, QuoteAuthor, SameCall},
	conductor_request::{
		ConductorRequestId, ConductorRequestKind, ConductorRequestLedger, ConductorSeat,
		JournalLink, LedgerCommand, OpenRequest, RecipientSeat, Reply, RequestOrigin,
	},
	coordination::plan::PlanRefusal,
	external_agent::ProfileHoldKind,
	intervention,
	run_state::{
		FailureTarget, HumanWaitKind, IdentityAutoRecoveryKind, PauseOwner, TimerWaitKind,
		WaitResolver, WaitResolverSummary,
	},
	topology::{
		Topology,
		team::deadlock::{
			ProgressGap, ProgressOwner, WaitGraph, WaitKind, WaitNode, affected_items,
		},
		work_queue::{BreakerHold, QueueItemStatus, QueueOutlook, WorkQueueState},
	},
};
use chrono::{DateTime, TimeZone, Utc};
use rstest::rstest;
use serde_json::{from_value, json};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

const CARD: Uuid = Uuid::from_u128(0xca7d);
const FIRST: Uuid = Uuid::from_u128(0x51);
const SECOND: Uuid = Uuid::from_u128(0x52);

/// Fails to compile when `$ty` implements the trait: both blanket impls then
/// apply and the item lookup is ambiguous.
macro_rules! assert_not_impl {
	($ty:ty: $($bound:tt)+) => {
		const _: fn() = || {
			trait AmbiguousIfImpl<A> {
				fn some_item() {}
			}
			impl<T: ?Sized> AmbiguousIfImpl<()> for T {}
			#[allow(dead_code)]
			struct Invalid;
			impl<T: ?Sized + $($bound)+> AmbiguousIfImpl<Invalid> for T {}
			let _ = <$ty as AmbiguousIfImpl<_>>::some_item;
		};
	};
}

// The permit is single-use and never leaves the transaction that judged it.
assert_not_impl!(ConductorWaitPermit<'static>: Clone);
assert_not_impl!(ConductorWaitPermit<'static>: Copy);
assert_not_impl!(ConductorWaitPermit<'static>: serde::Serialize);
assert_not_impl!(ConductorWaitPermit<'static>: serde::de::DeserializeOwned);
assert_not_impl!(AllowedWait: Clone);
assert_not_impl!(AllowedWait: serde::Serialize);

fn at() -> DateTime<Utc> {
	Utc.with_ymd_and_hms(2026, 12, 22, 0, 0, 0).unwrap()
}

fn id(key: &str) -> ConductorRequestId {
	ConductorRequestId::mint(CARD, key)
}

fn seat(subnode: Uuid, name: &str) -> WaitNode {
	WaitNode::TeamParticipant {
		subnode: Some(subnode),
		participant: name.into(),
	}
}

fn item_seat(subnode: Uuid, attempt: u32, name: &str) -> WaitNode {
	WaitNode::ItemParticipant {
		subnode: Some(subnode),
		queue: "pages".into(),
		item_id: "p1".into(),
		attempt: Some(attempt),
		participant: name.into(),
	}
}

fn ledger() -> ConductorRequestLedger {
	ConductorRequestLedger::new(
		CARD,
		ConductorSeat::Accepting {
			run: Uuid::from_u128(0xc1),
		},
	)
}

fn open(ledger: &mut ConductorRequestLedger, key: &str, subnode: Uuid, participant: &str) {
	ledger
		.apply(LedgerCommand::Open(OpenRequest {
			admission_key: key.into(),
			kind: ConductorRequestKind::ConductorQuestion,
			origin: RequestOrigin::TeamMember {
				subnode,
				participant: participant.into(),
				task: Uuid::from_u128(0xa0),
				run: Uuid::from_u128(0xa1),
			},
			proposal: None,
			text: "Which fixture should I use?".into(),
			journal: Some(JournalLink {
				subnode,
				sequence: 1,
			}),
		}))
		.unwrap();
}

fn awaiting_decision() -> ProgressOwner {
	ProgressOwner::Resolver(WaitResolverSummary::AwaitingConductorDecision)
}

fn abandon(wait: AbandoningWait, awaits: &[WaitNode]) -> ConductorWaitIntent {
	ConductorWaitIntent::Abandon {
		wait,
		awaits: awaits.to_vec(),
	}
}

fn resolutions() -> Vec<ResolutionWait> {
	vec![
		ResolutionWait::Approval {
			approval_id: Uuid::from_u128(1),
		},
		ResolutionWait::HomeApproval {
			request_id: Uuid::from_u128(2),
			expires_at: at(),
		},
		ResolutionWait::HumanQuestion {
			request_id: Uuid::from_u128(3),
			answer_by: None,
		},
		ResolutionWait::Operation {
			operation_id: Uuid::from_u128(4),
			wake_at: at(),
		},
		ResolutionWait::Pause(PauseOwner::Intervention {
			kind: intervention::Kind::ManualPause,
		}),
		ResolutionWait::Pause(PauseOwner::IdentityAutoRecovery {
			kind: IdentityAutoRecoveryKind::IdentityRefresh,
		}),
		ResolutionWait::Pause(PauseOwner::TenantDeletion {
			deletion_id: Uuid::from_u128(5),
		}),
		ResolutionWait::AllowanceReset { resets_at: at() },
	]
}

const ABANDONING: [AbandoningWait; 3] = [
	AbandoningWait::TaskWait,
	AbandoningWait::TeamWait,
	AbandoningWait::HandoffWait,
];

fn assert_wait_refusal_without_requests(denial: &ConductorWaitDenial, code: &str) {
	assert!(denial.open_requests().is_empty());
	let refusal = PlanRefusal::wait_denied(denial, &serde_json::json!([])).refused();
	let result = refusal.nothing_ran();
	assert_eq!(result.status(), AgentStatus::Rejected);
	let reason = result.explanation().unwrap();
	assert_eq!(reason.code().as_str(), code);
	assert_eq!(reason.may_have_run(), Some(false));
	assert_eq!(reason.same_call(), SameCall::MaySucceed);
	assert_eq!(
		reason.quotes(),
		[Quote::new(QuoteAuthor::Node, denial.message())]
	);
}

#[test]
fn a_wait_cycle_without_an_open_request_names_the_cycle() {
	let ledger = ledger();
	let mut graph = WaitGraph::default();
	let writer = seat(FIRST, "writer");
	graph.add_downstream_wait(writer.clone(), WaitNode::Conductor, "result");
	let denial = CardWaitSnapshot::new(&ledger, graph)
		.evaluate(abandon(AbandoningWait::TeamWait, &[writer]))
		.unwrap_err();
	assert!(denial.cycle().is_some());
	assert_wait_refusal_without_requests(&denial, "plan_wait_cycle");
}

#[test]
fn the_conductor_never_sleeps_on_its_own_pending_decision() {
	// #2098: a Participant waits on its open request; the Conductor waiting
	// on that Participant would close a cycle through its own decision.
	let mut ledger = ledger();
	open(&mut ledger, "q", FIRST, "writer");
	let mut graph = WaitGraph::default();
	graph.register_node(seat(FIRST, "writer"), awaiting_decision());
	let snapshot = CardWaitSnapshot::new(&ledger, graph);
	let before = snapshot.graph().clone();
	assert!(
		before
			.edges()
			.iter()
			.any(|edge| edge.kind == WaitKind::EscalationDecision)
	);

	let denial = snapshot
		.evaluate(abandon(AbandoningWait::TeamWait, &[seat(FIRST, "writer")]))
		.unwrap_err();
	assert_eq!(denial.card(), CARD);
	assert_eq!(
		denial.denied(),
		DeniedWait::Abandon(AbandoningWait::TeamWait)
	);
	assert_eq!(denial.open_requests(), [id("q")]);
	let cycle = denial.cycle().expect("the wait closes a cycle");
	let path: Vec<_> = cycle
		.edges()
		.iter()
		.map(|edge| (edge.waiter.clone(), edge.blocker.clone()))
		.collect();
	let request = WaitNode::ConductorRequest {
		request_id: id("q"),
	};
	assert_eq!(
		path,
		[
			(WaitNode::Conductor, seat(FIRST, "writer")),
			(seat(FIRST, "writer"), request.clone()),
			(request, WaitNode::Conductor),
		]
	);
	assert_eq!(denial.missing_progress().len(), 1);
	assert_eq!(denial.missing_progress()[0].gap, ProgressGap::ConductorOnly);
	assert!(denial.awaits_nothing());
	assert!(denial.missing_join_branches().is_empty());

	// Nothing of the evaluation reaches the graph or destructive handling.
	assert_eq!(snapshot.graph(), &before);
	assert!(snapshot.graph().find_actual_work_cycles().is_empty());
	assert!(affected_items(&snapshot.graph().find_actual_work_cycles()).is_empty());

	let message = denial.to_string();
	assert_eq!(message, denial.message());
	assert!(message.contains(&id("q").to_string()), "{message}");
	assert!(message.contains("request_reply"), "{message}");
	assert!(message.contains("close a cycle"), "{message}");
	assert!(message.contains("conductor request"), "{message}");
	assert_eq!(
		denial.goal_feedback(),
		crate::agent_result::GoalNotice::ConductorRefused { findings: message }
	);
}

#[test]
fn an_open_request_denies_abandoning_and_completion_but_not_resolution() {
	let mut ledger = ledger();
	open(&mut ledger, "q", FIRST, "a");
	let mut graph = WaitGraph::default();
	graph.register_node(seat(SECOND, "busy"), ProgressOwner::Runnable);
	let snapshot = CardWaitSnapshot::new(&ledger, graph.clone());
	for wait in ABANDONING {
		let denial = snapshot
			.evaluate(abandon(wait, &[seat(SECOND, "busy")]))
			.unwrap_err();
		assert_eq!(denial.denied(), DeniedWait::Abandon(wait));
		assert_eq!(denial.open_requests(), [id("q")]);
		assert!(denial.cycle().is_none());
		assert!(denial.missing_progress().is_empty());
		assert!(!denial.awaits_nothing());
	}
	let denial = snapshot
		.evaluate(ConductorWaitIntent::Complete)
		.unwrap_err();
	assert_eq!(denial.denied(), DeniedWait::Complete);
	assert_eq!(denial.open_requests(), [id("q")]);
	assert!(denial.message().contains("complete the Card"));

	for wait in resolutions() {
		let resolver = wait.resolver();
		let permit = snapshot
			.evaluate(ConductorWaitIntent::Resolve(wait))
			.expect("a resolution wait is permitted while a request is open");
		assert_eq!(permit.card(), CARD);
		assert_eq!(permit.redeem(), AllowedWait::Resolve(resolver));
	}

	// Once decided, the same waits are permitted.
	ledger
		.apply(LedgerCommand::Reply {
			request: id("q"),
			reply: Reply::Answer("Use the shared fixture".into()),
		})
		.unwrap();
	let snapshot = CardWaitSnapshot::new(&ledger, graph);
	for wait in ABANDONING {
		let permit = snapshot
			.evaluate(abandon(wait, &[seat(SECOND, "busy")]))
			.unwrap();
		assert_eq!(
			permit.redeem(),
			AllowedWait::Abandon {
				wait,
				awaits: vec![seat(SECOND, "busy")],
			}
		);
	}
	assert_eq!(
		snapshot
			.evaluate(ConductorWaitIntent::Complete)
			.unwrap()
			.redeem(),
		AllowedWait::Complete
	);
}

#[test]
fn every_resolution_wait_carries_its_own_resolver() {
	let expected = [
		WaitResolver::CapabilityApproval {
			approval_id: Uuid::from_u128(1),
		},
		WaitResolver::HumanRequest {
			request_id: Uuid::from_u128(2),
			answer_by: Some(at()),
			human: HumanWaitKind::HomeApproval,
		},
		WaitResolver::HumanRequest {
			request_id: Uuid::from_u128(3),
			answer_by: None,
			human: HumanWaitKind::Question,
		},
		WaitResolver::Operation {
			operation_id: Uuid::from_u128(4),
			wake_at: at(),
		},
		WaitResolver::Intervention {
			intervention: intervention::Kind::ManualPause,
		},
		WaitResolver::IdentityAutoRecovery {
			recovery: IdentityAutoRecoveryKind::IdentityRefresh,
		},
		WaitResolver::TenantDeletion {
			deletion_id: Uuid::from_u128(5),
		},
		WaitResolver::Timer {
			wake_at: at(),
			timer: TimerWaitKind::ExternalAgentAllowance,
		},
	];
	let actual: Vec<_> = resolutions().iter().map(ResolutionWait::resolver).collect();
	assert_eq!(actual, expected);
	// None of them waits on the Conductor.
	assert!(
		actual
			.iter()
			.all(|resolver| !matches!(resolver, WaitResolver::AwaitingConductorDecision { .. }))
	);
}

#[test]
fn a_dispatch_seat_denies_and_a_runnable_seat_permits() {
	let ledger = ledger();
	let mut graph = WaitGraph::default();
	graph.register_node(seat(FIRST, "b"), ProgressOwner::ConductorDispatch);
	let denial = CardWaitSnapshot::new(&ledger, graph.clone())
		.evaluate(abandon(AbandoningWait::HandoffWait, &[seat(FIRST, "b")]))
		.unwrap_err();
	assert!(denial.open_requests().is_empty());
	assert!(denial.cycle().is_none());
	assert_eq!(denial.missing_progress()[0].gap, ProgressGap::ConductorOnly);
	assert!(denial.awaits_nothing());
	assert!(denial.message().contains("only the Conductor can move it"));
	assert_wait_refusal_without_requests(&denial, "plan_wait_missing_progress_owner");

	graph.register_node(seat(FIRST, "b"), ProgressOwner::Runnable);
	let snapshot = CardWaitSnapshot::new(&ledger, graph);
	let permit = snapshot
		.evaluate(abandon(AbandoningWait::HandoffWait, &[seat(FIRST, "b")]))
		.unwrap();
	assert_eq!(
		permit.allowed(),
		&AllowedWait::Abandon {
			wait: AbandoningWait::HandoffWait,
			awaits: vec![seat(FIRST, "b")],
		}
	);
}

#[test]
fn external_resolvers_permit_without_any_runnable_seat() {
	let proofs = [
		ProgressOwner::Resolver(WaitResolverSummary::HumanRequest {
			answer_by: Some(at()),
			human: HumanWaitKind::Question,
		}),
		ProgressOwner::Resolver(WaitResolverSummary::CapabilityApproval),
		ProgressOwner::Resolver(WaitResolverSummary::Operation { wake_at: at() }),
		ProgressOwner::Resolver(WaitResolverSummary::Timer {
			wake_at: at(),
			timer: TimerWaitKind::Timer,
		}),
		ProgressOwner::Resolver(WaitResolverSummary::Timer {
			wake_at: at(),
			timer: TimerWaitKind::Retry,
		}),
		ProgressOwner::Resolver(WaitResolverSummary::Timer {
			wake_at: at(),
			timer: TimerWaitKind::PlacementCapacity,
		}),
		ProgressOwner::Resolver(WaitResolverSummary::Intervention {
			intervention: intervention::Kind::ManualPause,
		}),
		ProgressOwner::Resolver(WaitResolverSummary::IdentityAutoRecovery {
			recovery: IdentityAutoRecoveryKind::AccountRecovery,
		}),
		ProgressOwner::Resolver(WaitResolverSummary::TenantDeletion),
		ProgressOwner::Resolver(WaitResolverSummary::ProfileHold {
			hold: ProfileHoldKind::AllowanceOutage,
		}),
		ProgressOwner::Resolver(WaitResolverSummary::CardSettle),
		ProgressOwner::Resolver(WaitResolverSummary::DutyObservation { wake_at: at() }),
		ProgressOwner::HumanProtectedStop,
		ProgressOwner::DeferredBusyRetry,
		ProgressOwner::AwaitingRunEndConfirmation,
	];
	let watch = |team_wait| {
		ProgressOwner::Resolver(WaitResolverSummary::ActivationWatch {
			wake_at: at(),
			team_wait,
		})
	};
	let graph_with = |worker: ProgressOwner| {
		let mut graph = WaitGraph::default();
		graph.register_node(seat(FIRST, "lead"), watch(true));
		graph.add_downstream_wait(seat(FIRST, "lead"), seat(FIRST, "worker"), "result");
		graph.register_node(seat(FIRST, "worker"), worker);
		graph
	};
	let ledger = ledger();
	for owner in proofs {
		let graph = graph_with(owner.clone());
		assert!(
			!graph
				.nodes()
				.values()
				.any(|owner| *owner == ProgressOwner::Runnable)
		);
		let snapshot = CardWaitSnapshot::new(&ledger, graph);
		assert!(
			snapshot
				.evaluate(abandon(AbandoningWait::TaskWait, &[seat(FIRST, "lead")]))
				.is_ok(),
			"{owner:?}"
		);
	}
	// A generic watch, the 1-hour ceiling included, proves nothing. Neither
	// does a Run's own claim that a reply is coming when the Card's ledger
	// holds no such delivery.
	for owner in [
		watch(true),
		watch(false),
		ProgressOwner::Resolver(WaitResolverSummary::PendingConductorDelivery),
	] {
		let denial = CardWaitSnapshot::new(&ledger, graph_with(owner.clone()))
			.evaluate(abandon(AbandoningWait::TaskWait, &[seat(FIRST, "lead")]))
			.unwrap_err();
		assert_eq!(
			denial.missing_progress()[0].gap,
			ProgressGap::NoIndependentProof,
			"{owner:?}"
		);
		assert_eq!(
			denial.missing_progress()[0].terminal_blocker,
			seat(FIRST, "worker")
		);
		assert!(denial.awaits_nothing());
	}
}

#[test]
fn only_the_ledgers_own_delivery_backs_a_wait_for_a_reply() {
	let asker = seat(FIRST, "writer");
	let evaluate = |ledger: &ConductorRequestLedger| {
		let mut graph = WaitGraph::default();
		graph.register_node(
			asker.clone(),
			ProgressOwner::Resolver(WaitResolverSummary::PendingConductorDelivery),
		);
		CardWaitSnapshot::new(ledger, graph)
			.evaluate(abandon(
				AbandoningWait::TeamWait,
				std::slice::from_ref(&asker),
			))
			.map(|_| ())
			.map_err(|denial| denial.missing_progress()[0].gap)
	};
	let mut ledger = ledger();
	open(&mut ledger, "q", FIRST, "writer");
	ledger
		.apply(LedgerCommand::Reply {
			request: id("q"),
			reply: Reply::Answer("The shared one".into()),
		})
		.unwrap();
	assert_eq!(evaluate(&ledger), Ok(()));
	// Once the Run read the reply, nothing is on its way to it any more.
	let run = Uuid::from_u128(0xa1);
	ledger
		.apply(LedgerCommand::ReplyObserved {
			request: id("q"),
			run,
			input: id("q").resolution_input(run),
		})
		.unwrap();
	assert_eq!(evaluate(&ledger), Err(ProgressGap::NoIndependentProof));
}

#[test]
fn a_reply_without_a_run_to_take_it_proves_no_progress() {
	let mut ledger = ledger();
	open(&mut ledger, "q", FIRST, "writer");
	ledger
		.apply(LedgerCommand::Reply {
			request: id("q"),
			reply: Reply::Answer("The shared one".into()),
		})
		.unwrap();
	// The only holder of the work ends before it reads the reply. The host
	// owes the reply, but nothing starts the Run that could take it.
	let seat_run = RecipientSeat {
		subnode: FIRST,
		participant: "writer".into(),
		item: None,
	};
	ledger
		.apply(LedgerCommand::RecipientRunEnded {
			seat: seat_run,
			task: Uuid::from_u128(0xa0),
			run: Uuid::from_u128(0xa1),
			generation: 0,
		})
		.unwrap();
	let writer = seat(FIRST, "writer");
	let evaluate = |owner: Option<ProgressOwner>| {
		let mut graph = WaitGraph::default();
		if let Some(owner) = owner {
			graph.register_node(writer.clone(), owner);
		}
		CardWaitSnapshot::new(&ledger, graph)
			.evaluate(abandon(
				AbandoningWait::TeamWait,
				std::slice::from_ref(&writer),
			))
			.map(|_| ())
			.map_err(|denial| denial.missing_progress()[0].gap)
	};
	for owner in [
		None,
		Some(ProgressOwner::Unbound),
		Some(ProgressOwner::ConductorDispatch),
		Some(ProgressOwner::Resolver(
			WaitResolverSummary::PendingConductorDelivery,
		)),
	] {
		assert_eq!(
			evaluate(owner.clone()),
			Err(ProgressGap::ConductorOnly),
			"{owner:?}"
		);
	}
	// A seat whose next Run the host starts by itself needs no Conductor.
	assert_eq!(evaluate(Some(ProgressOwner::Runnable)), Ok(()));
}

#[test]
fn a_refusal_names_the_tools_that_settle_each_kind_of_request() {
	let mut ledger = ledger();
	let proposal = Uuid::from_u128(0x9409);
	ledger
		.apply(LedgerCommand::Open(OpenRequest {
			admission_key: "plan".into(),
			kind: ConductorRequestKind::TopologyRequest,
			origin: RequestOrigin::Person {
				message: Uuid::from_u128(0x3e55),
			},
			proposal: Some(proposal),
			text: "Split the review".into(),
			journal: None,
		}))
		.unwrap();
	let message = |ledger: &ConductorRequestLedger| {
		CardWaitSnapshot::new(ledger, WaitGraph::default())
			.evaluate(ConductorWaitIntent::Complete)
			.unwrap_err()
			.message()
	};
	let only = message(&ledger);
	assert!(only.contains(&format!("task_plan_apply(proposal=\"{proposal}\")")));
	assert!(only.contains(&format!(
		"task_plan_reject(proposal=\"{proposal}\", reason)"
	)));
	assert!(!only.contains("request_reply"), "{only}");
	open(&mut ledger, "q", FIRST, "writer");
	let both = message(&ledger);
	assert!(
		both.contains(&format!("request_reply answers or declines {}", id("q"))),
		"{both}"
	);
	assert!(both.contains("task_plan_apply(proposal="), "{both}");
}

#[test]
fn a_mandatory_join_without_a_branch_denies_completion_and_waits() {
	let ledger = ledger();
	let mut graph = WaitGraph::default();
	graph.register_node(seat(SECOND, "join"), ProgressOwner::WorkQueueWait);
	graph.register_node(seat(SECOND, "left"), ProgressOwner::Runnable);
	graph.add_edge(
		seat(SECOND, "join"),
		seat(SECOND, "left"),
		WaitKind::Join,
		"left",
	);
	graph.add_edge(
		seat(SECOND, "join"),
		seat(SECOND, "right"),
		WaitKind::Join,
		"right",
	);
	graph.register_node(seat(FIRST, "busy"), ProgressOwner::Runnable);
	let snapshot = CardWaitSnapshot::new(&ledger, graph.clone());
	let denial = snapshot
		.evaluate(ConductorWaitIntent::Complete)
		.unwrap_err();
	assert!(denial.open_requests().is_empty());
	assert_eq!(denial.missing_join_branches().len(), 1);
	let join = &denial.missing_join_branches()[0];
	assert_eq!(join.node, seat(SECOND, "join"));
	assert_eq!(join.terminal_blocker, seat(SECOND, "right"));
	assert_eq!(join.gap, ProgressGap::UnregisteredLeaf);
	assert!(
		denial
			.message()
			.contains("A Join is missing a mandatory branch")
	);
	// Waiting on unrelated live work does not excuse the Join either.
	let denial = snapshot
		.evaluate(abandon(AbandoningWait::TeamWait, &[seat(FIRST, "busy")]))
		.unwrap_err();
	assert!(denial.missing_progress().is_empty() && !denial.awaits_nothing());
	assert_eq!(denial.missing_join_branches().len(), 1);
	assert_wait_refusal_without_requests(&denial, "plan_wait_missing_join_branch");

	graph.register_node(seat(SECOND, "right"), ProgressOwner::Missing);
	let denial = CardWaitSnapshot::new(&ledger, graph.clone())
		.evaluate(ConductorWaitIntent::Complete)
		.unwrap_err();
	assert_eq!(
		denial.missing_join_branches()[0].gap,
		ProgressGap::MissingOwner
	);

	// A branch whose Run ended with its piece unfinished never arrives.
	graph.register_node(seat(SECOND, "right"), ProgressOwner::Terminal);
	let denial = CardWaitSnapshot::new(&ledger, graph.clone())
		.evaluate(ConductorWaitIntent::Complete)
		.unwrap_err();
	assert_eq!(
		denial.missing_join_branches()[0].gap,
		ProgressGap::NoIndependentProof
	);
	assert_eq!(
		denial.missing_join_branches()[0].terminal_blocker,
		seat(SECOND, "right")
	);

	graph.register_node(seat(SECOND, "right"), ProgressOwner::Runnable);
	assert!(
		CardWaitSnapshot::new(&ledger, graph)
			.evaluate(ConductorWaitIntent::Complete)
			.is_ok()
	);
}

#[test]
fn awaiting_nothing_is_woken_only_by_the_ceiling() {
	let ledger = ledger();
	let mut graph = WaitGraph::default();
	graph.register_node(seat(FIRST, "done"), ProgressOwner::Terminal);
	let snapshot = CardWaitSnapshot::new(&ledger, graph);
	for awaits in [vec![], vec![seat(FIRST, "done")]] {
		let denial = snapshot
			.evaluate(abandon(AbandoningWait::TaskWait, &awaits))
			.unwrap_err();
		assert!(denial.awaits_nothing(), "{awaits:?}");
		assert!(denial.missing_progress().is_empty(), "{awaits:?}");
		assert!(denial.message().contains("wait ceiling"));
		assert_wait_refusal_without_requests(&denial, "plan_wait_no_progress");
	}
	// Completion waits on nothing by definition.
	assert!(snapshot.evaluate(ConductorWaitIntent::Complete).is_ok());
}

/// A seat whose Run sleeps until its next input or the wait ceiling.
fn asleep() -> ProgressOwner {
	ProgressOwner::Resolver(WaitResolverSummary::ActivationWatch {
		wake_at: at(),
		team_wait: true,
	})
}

/// Item `item_id` of the first Subnode, read by a seat of this owner.
fn queue_item(graph: &mut WaitGraph, item_id: &str, reader: ProgressOwner) -> WaitNode {
	let item = WaitNode::QueueItem {
		subnode: Some(FIRST),
		queue: "pages".into(),
		item_id: item_id.into(),
	};
	let seat = WaitNode::ItemParticipant {
		subnode: Some(FIRST),
		queue: "pages".into(),
		item_id: item_id.into(),
		attempt: Some(1),
		participant: "reader".into(),
	};
	graph.register_node(item.clone(), ProgressOwner::Runnable);
	graph.register_node(seat.clone(), reader);
	graph.add_edge(item.clone(), seat, WaitKind::ItemCompletion, "reading");
	item
}

/// A team whose Threads hand work on along `passes`. `reader` works in the queue
/// `pages` and `checker` in the queue `checks`.
fn team(passes: &[[&str; 2]]) -> Topology {
	let threads: Vec<_> = passes
		.iter()
		.map(|[from, to]| {
			json!({
				"id": format!("{from}-{to}"), "participants": [from, to], "writers": [from],
				"ask": [], "pass": [[from, to]], "why": "Hand on"
			})
		})
		.collect();
	let queues = [("pages", "reader"), ("checks", "checker")].map(|(queue, member)| {
		json!({
			"queue": queue, "members": [member], "completion_criteria": "Done", "why": "Share"
		})
	});
	from_value(json!({
		"participants": [], "threads": threads, "entry_points": [], "exit_points": [],
		"why_entry_exit": "One batch", "load_balancing": queues
	}))
	.unwrap()
}

/// The outlook of `queue` in the first Subnode, whose team is `team`.
fn outlook(team: &Topology, queue: &WorkQueueState) -> QueueOutlook {
	QueueOutlook::new(Some(FIRST), team, queue, &BTreeMap::new(), at())
}

/// The awaited queue `pages` of `team` with these items under way.
fn pages(team: &Topology, under_way: &[&WaitNode]) -> QueueOutlook {
	QueueOutlook {
		awaited: true,
		under_way: under_way.iter().copied().cloned().collect(),
		..outlook(team, &WorkQueueState::new("pages", None))
	}
}

#[test]
fn a_wait_rests_on_one_item_that_goes_on_without_the_conductor() {
	let ledger = ledger();
	let mut graph = WaitGraph::default();
	graph.register_node(seat(FIRST, "lost"), ProgressOwner::Missing);
	let reading = queue_item(&mut graph, "p1", ProgressOwner::Runnable);
	let asking = queue_item(&mut graph, "p2", awaiting_decision());
	let held = queue_item(&mut graph, "p3", ProgressOwner::Runnable);
	let judge = |queues: QueueOutlook, awaits: &[WaitNode]| {
		CardWaitSnapshot::new(&ledger, graph.clone())
			.with_queues(vec![queues])
			.evaluate(abandon(AbandoningWait::TeamWait, awaits))
			.map(|_| ())
	};
	let under_way = |items: &[&WaitNode]| QueueOutlook {
		awaited: true,
		under_way: items.iter().copied().cloned().collect(),
		held: vec![held.clone()],
		..Default::default()
	};

	assert!(judge(under_way(&[&asking, &reading]), &[]).is_ok());
	let starts = QueueOutlook {
		starts: true,
		..under_way(&[&asking])
	};
	assert!(judge(starts, &[]).is_ok());

	// Nothing goes on, so the refusal names each item that stands still.
	let denial = judge(under_way(&[&asking]), &[]).unwrap_err();
	let stuck: Vec<_> = denial
		.missing_progress()
		.iter()
		.map(|wait| (&wait.node, wait.gap))
		.collect();
	assert_eq!(
		stuck,
		[
			(&asking, ProgressGap::ConductorOnly),
			(&held, ProgressGap::ConductorOnly)
		]
	);
	assert!(denial.awaits_nothing() && !denial.nothing_out());
	assert_wait_refusal_without_requests(&denial, "plan_wait_missing_progress_owner");

	// An awaited seat still needs an owner of its own.
	let denial = judge(under_way(&[&reading]), &[seat(FIRST, "lost")]).unwrap_err();
	assert_eq!(denial.missing_progress().len(), 1);
	assert_eq!(denial.missing_progress()[0].gap, ProgressGap::MissingOwner);
}

#[test]
fn a_seat_that_waits_for_a_queue_goes_on_with_the_queue() {
	let ledger = ledger();
	let mut graph = WaitGraph::default();
	let seats = ["collector", "feeder", "idle", "asker"].map(|name| seat(FIRST, name));
	for seat in &seats {
		graph.register_node(seat.clone(), asleep());
	}
	let [collector, feeder, idle, asker] = seats;
	let reading = queue_item(&mut graph, "p1", ProgressOwner::Runnable);
	let asking = queue_item(&mut graph, "p2", awaiting_decision());
	for (feeder, item) in [(&feeder, &reading), (&feeder, &asking), (&asker, &asking)] {
		graph.add_downstream_wait(feeder.clone(), item.clone(), "the feeder's wave");
	}
	let lost = seat(FIRST, "lost");
	graph.register_node(lost.clone(), ProgressOwner::Unbound);
	graph.add_edge(asker.clone(), lost, WaitKind::Ask, "a lost seat's answer");
	let team = team(&[["reader", "collector"]]);
	let judge = |under_way: &[&WaitNode], awaits: &[&WaitNode]| {
		let awaits: Vec<_> = awaits.iter().copied().cloned().collect();
		CardWaitSnapshot::new(&ledger, graph.clone())
			.with_queues(vec![pages(&team, under_way)])
			.evaluate(abandon(AbandoningWait::TeamWait, &awaits))
			.map(|_| ())
			.map_err(|denial| {
				let gaps = denial.missing_progress().iter();
				gaps.map(|wait| (wait.node.clone(), wait.gap))
					.collect::<Vec<_>>()
			})
	};
	use ProgressGap::{ConductorOnly, MissingOwner, NoIndependentProof};

	// The collector holds one result and sleeps until the next, and the feeder
	// until its whole wave is over.
	assert_eq!(judge(&[&reading, &asking], &[&collector, &feeder]), Ok(()));
	// A seat no result reaches sleeps for something else, and a feeder may wait
	// for more than its wave.
	assert_eq!(
		judge(&[&reading, &asking], &[&collector, &idle, &asker]),
		Err(vec![
			(idle.clone(), NoIndependentProof),
			(asker.clone(), MissingOwner)
		])
	);
	// No result comes any more before the Conductor decides.
	assert_eq!(
		judge(&[&asking], &[&collector, &feeder]),
		Err(vec![
			(collector.clone(), NoIndependentProof),
			(feeder.clone(), ConductorOnly),
			(asking.clone(), ConductorOnly),
		])
	);
}

/// A sleeping seat of the first Subnode that joins the piece of its collector.
fn join_on_collector(graph: &mut WaitGraph, collector_owner: ProgressOwner) {
	let [join, collector] = ["join", "collector"].map(|name| seat(FIRST, name));
	graph.register_node(join.clone(), asleep());
	graph.register_node(collector.clone(), collector_owner);
	graph.add_edge(join, collector, WaitKind::Join, "the collector's piece");
}

#[test]
fn a_moving_queue_does_not_stand_in_for_a_join_branch_that_takes_no_result() {
	let ledger = ledger();
	let team = team(&[["reader", "collector"], ["collector", "join"]]);
	let judge = |branch: ProgressOwner, awaits: &[WaitNode]| {
		let mut graph = WaitGraph::default();
		join_on_collector(&mut graph, branch);
		let reading = queue_item(&mut graph, "p1", ProgressOwner::Runnable);
		CardWaitSnapshot::new(&ledger, graph)
			.with_queues(vec![pages(&team, &[&reading])])
			.evaluate(abandon(AbandoningWait::TeamWait, awaits))
			.map(|_| ())
	};
	let ended = ProgressOwner::Terminal;
	let parked = ProgressOwner::Resolver(WaitResolverSummary::PendingConductorDelivery);

	for awaits in [vec![], vec![seat(FIRST, "join")]] {
		// The next result wakes a branch that sleeps.
		assert!(judge(asleep(), &awaits).is_ok(), "{awaits:?}");
		// One whose Run ended takes none. One parked for a reply wakes only for that.
		for branch in [&ended, &parked] {
			let denial = judge(branch.clone(), &awaits).expect_err("the branch never arrives");
			let missing = denial.missing_join_branches().iter();
			let missing: Vec<_> = missing.map(|wait| &wait.terminal_blocker).collect();
			assert_eq!(missing, [&seat(FIRST, "collector")]);
			let stuck = denial.missing_progress().iter().map(|wait| &wait.node);
			assert!(stuck.eq(&awaits), "{denial:?}");
		}
	}
}

/// The seats a refusal ends at: of the awaited seats, then of the Join branches.
fn blockers(denial: &ConductorWaitDenial) -> [Vec<WaitNode>; 2] {
	[denial.missing_progress(), denial.missing_join_branches()].map(|gaps| {
		let blockers = gaps.iter().map(|gap| gap.terminal_blocker.clone());
		blockers.collect()
	})
}

#[test]
fn a_result_goes_further_only_through_seats_that_hand_it_on() {
	let ledger = ledger();
	let [writer, join] = ["writer", "join"].map(|name| seat(FIRST, name));
	// Each of `between` is on a route of its own from the queue to the writer.
	let judge = |between: &[ProgressOwner]| {
		let mut graph = WaitGraph::default();
		let names: Vec<_> = (1..=between.len()).map(|n| format!("editor-{n}")).collect();
		for (name, owner) in names.iter().zip(between) {
			graph.register_node(seat(FIRST, name), owner.clone());
		}
		for seat in [&writer, &join] {
			graph.register_node(seat.clone(), asleep());
		}
		graph.add_edge(
			join.clone(),
			writer.clone(),
			WaitKind::Join,
			"the writer's piece",
		);
		let reading = queue_item(&mut graph, "p1", ProgressOwner::Runnable);
		let passes: Vec<_> = names
			.iter()
			.flat_map(|name| [["reader", name], [name, "writer"]])
			.collect();
		CardWaitSnapshot::new(&ledger, graph)
			.with_queues(vec![pages(&team(&passes), &[&reading])])
			.evaluate(abandon(
				AbandoningWait::TeamWait,
				std::slice::from_ref(&writer),
			))
			.map(|_| ())
			.map_err(|denial| blockers(&denial))
	};
	let waits_for = ProgressOwner::Resolver;
	let answer = waits_for(WaitResolverSummary::HumanRequest {
		answer_by: None,
		human: HumanWaitKind::Question,
	});
	for owner in [ProgressOwner::Runnable, asleep(), answer] {
		assert_eq!(judge(std::slice::from_ref(&owner)), Ok(()), "{owner:?}");
	}

	// The Run of these ended or is about to, or they never go on by themselves.
	let ended = ProgressOwner::Terminal;
	let failing = waits_for(WaitResolverSummary::Timer {
		wake_at: at(),
		timer: TimerWaitKind::FailureDelivery(FailureTarget::Failed),
	});
	let parked = waits_for(WaitResolverSummary::PendingConductorDelivery);
	let stuck = Err([vec![writer.clone()], vec![writer.clone()]]);
	for owner in [
		ended.clone(),
		failing,
		ProgressOwner::HumanProtectedStop,
		ProgressOwner::Missing,
		ProgressOwner::ConductorDispatch,
		ProgressOwner::Unbound,
		parked,
	] {
		assert_eq!(judge(std::slice::from_ref(&owner)), stuck, "{owner:?}");
	}

	// One route that still works is enough.
	assert_eq!(judge(&[ended.clone(), asleep()]), Ok(()));
	assert_eq!(judge(&[ended.clone(), ended]), stuck);
}

/// Give `checks` one more item.
fn enqueue(checks: &mut WorkQueueState, item_id: &str) {
	let item = from_value(json!({"item_id": item_id, "instruction": "Check"})).unwrap();
	checks.enqueue_wave("checker", None, vec![item]).unwrap();
}

/// The item `c1` of `checks` holds a slot and stands still.
fn one_stands_still(checks: &mut WorkQueueState) {
	enqueue(checks, "c1");
	checks.items.get_mut("c1").unwrap().status = QueueItemStatus::Running;
}

/// Nothing in `checks` starts before the Conductor resumes it.
fn conductor_holds(checks: &mut WorkQueueState) {
	checks.circuit_breaker.hold = Some(BreakerHold {
		reason: "five failures".into(),
		failed_items: BTreeSet::from(["c0".into()]),
	});
}

#[rstest]
#[case::with_a_free_slot(1, |_: &mut WorkQueueState| {}, true)]
#[case::whose_full_window_still_grows(2, one_stands_still, true)]
#[case::full_of_items_that_stand_still(1, one_stands_still, false)]
#[case::that_the_conductor_holds(1, conductor_holds, false)]
#[case::that_the_conductor_holds_while_a_sign_in_is_missing(1, |checks: &mut WorkQueueState| {
	conductor_holds(checks);
	if let Some(next) = checks.items.get_mut("c2") {
		next.status = QueueItemStatus::WaitingSignIn;
	}
}, false)]
#[case::that_a_person_closed(1, |checks: &mut WorkQueueState| checks.stopped = true, false)]
fn a_queue_carries_others_along_only_while_it_starts_items(
	#[case] limit: u32,
	#[case] change: fn(&mut WorkQueueState),
	#[case] starts: bool,
) {
	let ledger = ledger();
	let team = team(&[["reader", "checker"], ["checker", "writer"]]);
	let [feeder, writer] = ["feeder", "writer"].map(|name| seat(FIRST, name));
	let next = WaitNode::QueueItem {
		subnode: Some(FIRST),
		queue: "checks".into(),
		item_id: "c2".into(),
	};
	let mut graph = WaitGraph::default();
	for seat in [&feeder, &writer] {
		graph.register_node(seat.clone(), asleep());
	}
	let reading = queue_item(&mut graph, "p1", ProgressOwner::Runnable);
	graph.register_node(next.clone(), ProgressOwner::Runnable);
	graph.add_downstream_wait(feeder.clone(), next.clone(), "the feeder's wave");
	let judge = |queues: Vec<QueueOutlook>, awaited: &WaitNode| {
		CardWaitSnapshot::new(&ledger, graph.clone())
			.with_queues(queues)
			.evaluate(abandon(
				AbandoningWait::TeamWait,
				std::slice::from_ref(awaited),
			))
			.err()
			.map(|denial| denial.missing_progress()[0].terminal_blocker.clone())
	};

	// The writer waits for results of `pages` that go through `checks`.
	let mut checks = WorkQueueState::new("checks", Some(limit));
	change(&mut checks);
	let queues = vec![pages(&team, &[&reading]), outlook(&team, &checks)];
	let behind = judge(queues, &writer);
	// The feeder waits for an item of `checks` that has no slot yet.
	let mut checks = WorkQueueState::new("checks", Some(limit));
	enqueue(&mut checks, "c2");
	change(&mut checks);
	let in_front = judge(vec![outlook(&team, &checks)], &feeder);

	let stuck = |node| (!starts).then_some(node);
	assert_eq!([behind, in_front], [stuck(writer), stuck(next)]);
}

#[test]
fn an_item_waits_for_its_correction_with_the_queue_that_makes_it() {
	let ledger = ledger();
	let team = team(&[["reader", "checker"]]);
	// `checks` gave the result of `pages` back, and `p1` corrects it.
	let mut checks = WorkQueueState::new("checks", Some(1));
	enqueue(&mut checks, "c1");
	checks.items.get_mut("c1").unwrap().awaiting_correction = true;
	let given_back = WaitNode::QueueItem {
		subnode: Some(FIRST),
		queue: "checks".into(),
		item_id: "c1".into(),
	};
	let judge = |reader| {
		let mut graph = WaitGraph::default();
		graph.register_node(given_back.clone(), ProgressOwner::Runnable);
		let correction = queue_item(&mut graph, "p1", reader);
		let queues = vec![outlook(&team, &checks), pages(&team, &[&correction])];
		CardWaitSnapshot::new(&ledger, graph)
			.with_queues(queues)
			.evaluate(abandon(
				AbandoningWait::TeamWait,
				std::slice::from_ref(&given_back),
			))
			.map(|_| correction)
	};
	let correction = judge(ProgressOwner::Runnable).expect("the correction is under way");
	let denial = judge(awaiting_decision()).expect_err("the correction waits for the Conductor");
	let stuck: Vec<_> = denial
		.missing_progress()
		.iter()
		.map(|wait| &wait.node)
		.collect();
	assert_eq!(stuck, [&given_back, &correction]);
}

#[test]
fn a_queue_of_another_team_backs_no_wait_but_keeps_its_own_seats_going() {
	let ledger = ledger();
	let mut graph = WaitGraph::default();
	graph.register_node(seat(SECOND, "busy"), ProgressOwner::Runnable);
	join_on_collector(&mut graph, asleep());
	let reading = queue_item(&mut graph, "p1", ProgressOwner::Runnable);
	let asking = queue_item(&mut graph, "p2", awaiting_decision());
	let team = team(&[["reader", "collector"], ["collector", "join"]]);
	let judge = |awaited, item: &WaitNode, awaits: &[WaitNode]| {
		let queue = QueueOutlook {
			awaited,
			..pages(&team, &[item])
		};
		CardWaitSnapshot::new(&ledger, graph.clone())
			.with_queues(vec![queue])
			.evaluate(abandon(AbandoningWait::TeamWait, awaits))
			.map(|_| ())
	};

	// The awaited team has nothing out, so nothing would wake the Conductor.
	assert!(judge(true, &reading, &[]).is_ok());
	let denial = judge(false, &reading, &[]).expect_err("no awaited work is out");
	assert!(denial.nothing_out(), "{denial:?}");
	assert_wait_refusal_without_requests(&denial, "plan_wait_no_progress");
	// The next result still wakes the collector, so no branch is missing.
	let busy = [seat(SECOND, "busy")];
	assert!(judge(false, &reading, &busy).is_ok());
	let denial = judge(false, &asking, &busy).expect_err("the collector sleeps on");
	assert_eq!(denial.missing_join_branches().len(), 1);
	// What stands still in a queue nobody waits for is no reason of its own.
	let denial = judge(false, &asking, &[]).expect_err("no awaited work is out");
	assert!(denial.missing_progress().is_empty(), "{denial:?}");
}

#[test]
fn same_names_in_other_subnodes_and_attempts_prove_nothing_for_each_other() {
	let ledger = ledger();
	let mut graph = WaitGraph::default();
	graph.register_node(seat(FIRST, "a"), ProgressOwner::ConductorDispatch);
	graph.register_node(seat(SECOND, "a"), ProgressOwner::Runnable);
	graph.register_node(item_seat(FIRST, 1, "reader"), ProgressOwner::Missing);
	graph.register_node(item_seat(FIRST, 2, "reader"), ProgressOwner::Runnable);
	let snapshot = CardWaitSnapshot::new(&ledger, graph);
	let verdict = |node: WaitNode| {
		snapshot
			.evaluate(abandon(AbandoningWait::TeamWait, &[node]))
			.map(|_| ())
			.map_err(|denial| denial.missing_progress()[0].gap)
	};
	assert_eq!(verdict(seat(SECOND, "a")), Ok(()));
	assert_eq!(verdict(seat(FIRST, "a")), Err(ProgressGap::ConductorOnly));
	assert_eq!(verdict(item_seat(FIRST, 2, "reader")), Ok(()));
	assert_eq!(
		verdict(item_seat(FIRST, 1, "reader")),
		Err(ProgressGap::MissingOwner)
	);
	assert_eq!(
		verdict(WaitNode::team("a")),
		Err(ProgressGap::UnregisteredLeaf)
	);
	assert_eq!(
		verdict(item_seat(SECOND, 2, "reader")),
		Err(ProgressGap::UnregisteredLeaf)
	);
}

#[test]
fn a_shared_expert_ask_carries_progress_and_keeps_its_own_id_space() {
	let key = id("expert").to_string();
	let build = |expert: ProgressOwner| {
		let mut graph = WaitGraph::default();
		graph.register_node(item_seat(FIRST, 1, "writer"), ProgressOwner::WorkQueueWait);
		graph.add_request_wait(
			item_seat(FIRST, 1, "writer"),
			key.clone(),
			seat(SECOND, "expert"),
			"writer asks the shared expert",
		);
		graph.register_node(seat(SECOND, "expert"), expert);
		graph
	};
	// A Conductor Request whose ID spells the Keyed Ask's key, sent by
	// someone else, does not stand in for the ask.
	let mut ledger = ledger();
	open(&mut ledger, "expert", SECOND, "bystander");
	let awaits = [item_seat(FIRST, 1, "writer")];

	let snapshot = CardWaitSnapshot::new(&ledger, build(ProgressOwner::Runnable));
	let denial = snapshot
		.evaluate(abandon(AbandoningWait::TeamWait, &awaits))
		.unwrap_err();
	assert_eq!(denial.open_requests(), [id("expert")]);
	assert!(denial.cycle().is_none() && denial.missing_progress().is_empty());

	let mut decided = ledger.clone();
	decided
		.apply(LedgerCommand::Reply {
			request: id("expert"),
			reply: Reply::Answer("Done".into()),
		})
		.unwrap();
	assert!(
		CardWaitSnapshot::new(&decided, build(ProgressOwner::Runnable))
			.evaluate(abandon(AbandoningWait::TeamWait, &awaits))
			.is_ok()
	);
	let denial = CardWaitSnapshot::new(&decided, build(ProgressOwner::ConductorDispatch))
		.evaluate(abandon(AbandoningWait::TeamWait, &awaits))
		.unwrap_err();
	let wait = &denial.missing_progress()[0];
	assert_eq!(wait.gap, ProgressGap::ConductorOnly);
	assert_eq!(wait.terminal_blocker, seat(SECOND, "expert"));
	assert_eq!(
		wait.path[0].blocker,
		WaitNode::Request {
			subnode: Some(FIRST),
			request_id: key,
		}
	);
}

#[test]
fn a_denial_reports_every_finding_at_once() {
	let mut ledger = ledger();
	open(&mut ledger, "q", FIRST, "writer");
	let mut graph = WaitGraph::default();
	graph.register_node(seat(FIRST, "writer"), awaiting_decision());
	graph.register_node(seat(FIRST, "idle"), ProgressOwner::ConductorDispatch);
	graph.add_edge(
		seat(SECOND, "join"),
		seat(SECOND, "lost"),
		WaitKind::Join,
		"lost",
	);
	graph.register_node(seat(SECOND, "lost"), ProgressOwner::Missing);
	let denial = CardWaitSnapshot::new(&ledger, graph)
		.evaluate(abandon(
			AbandoningWait::TaskWait,
			&[
				seat(FIRST, "writer"),
				seat(FIRST, "idle"),
				seat(FIRST, "writer"),
			],
		))
		.unwrap_err();
	assert_eq!(denial.open_requests(), [id("q")]);
	assert!(denial.cycle().is_some());
	let missing: Vec<_> = denial
		.missing_progress()
		.iter()
		.map(|wait| wait.node.clone())
		.collect();
	assert_eq!(missing, [seat(FIRST, "writer"), seat(FIRST, "idle")]);
	assert_eq!(denial.missing_join_branches().len(), 1);
	assert!(denial.awaits_nothing());
	let message = denial.message();
	for part in [
		"Conductor Requests still need a decision",
		"Waiting would close a cycle",
		"Awaited work cannot move without the Conductor",
		"A Join is missing a mandatory branch",
		"wait ceiling",
	] {
		assert!(message.contains(part), "{part}: {message}");
	}
	let requests = serde_json::json!([{"request_id":id("q"),"text":"Which totals?"}]);
	let refusal = PlanRefusal::wait_denied(&denial, &requests).refused();
	let result = refusal.nothing_ran();
	let reason = result.explanation().unwrap();
	assert_eq!(reason.code().as_str(), "plan_open_conductor_requests");
	assert_eq!(reason.quotes()[0].text(), format!("{message} {requests}"));
}

#[test]
fn every_suspending_tool_continuation_has_an_intent() {
	let awaits = vec![seat(FIRST, "a")];
	let intent = |continuation: ToolContinuation| {
		ConductorWaitIntent::for_continuation(&continuation, awaits.clone(), at())
	};
	let abandoned = |wait| {
		Some(ConductorWaitIntent::Abandon {
			wait,
			awaits: awaits.clone(),
		})
	};
	assert_eq!(intent(ToolContinuation::Continue), None);
	assert_eq!(
		intent(ToolContinuation::AwaitApproval {
			approval_id: Uuid::from_u128(1)
		}),
		Some(ConductorWaitIntent::Resolve(ResolutionWait::Approval {
			approval_id: Uuid::from_u128(1)
		}))
	);
	assert_eq!(
		intent(ToolContinuation::AwaitHuman {
			request_id: Uuid::from_u128(2)
		}),
		Some(ConductorWaitIntent::Resolve(
			ResolutionWait::HumanQuestion {
				request_id: Uuid::from_u128(2),
				answer_by: None,
			}
		))
	);
	assert_eq!(
		intent(ToolContinuation::AwaitOperation {
			operation_id: Uuid::from_u128(3),
			poll_after: BoundedWaitSeconds::clamped(30),
		}),
		Some(ConductorWaitIntent::Resolve(ResolutionWait::Operation {
			operation_id: Uuid::from_u128(3),
			wake_at: at() + chrono::Duration::seconds(30),
		}))
	);
	assert_eq!(
		intent(ToolContinuation::AwaitTaskWait {
			duration: BoundedWaitSeconds::TASK_WAIT_DEFAULT
		}),
		abandoned(AbandoningWait::TaskWait)
	);
	assert_eq!(
		intent(ToolContinuation::AwaitSingleHandoff {
			task_id: Uuid::from_u128(4)
		}),
		abandoned(AbandoningWait::HandoffWait)
	);
	for cause in [
		TeamWaitCause::Participant,
		TeamWaitCause::Handoff {
			tasks: vec![Uuid::from_u128(5)],
			wait_tasks: None,
		},
		TeamWaitCause::ReadingPeers {
			duration: BoundedWaitSeconds::TEAM_CEILING,
		},
	] {
		assert_eq!(
			intent(ToolContinuation::AwaitTeam(cause)),
			abandoned(AbandoningWait::TeamWait)
		);
	}
}
