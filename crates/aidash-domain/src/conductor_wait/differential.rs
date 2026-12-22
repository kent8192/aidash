//! Differential test of Conductor wait eligibility (ADR 0240 §6).
//!
//! A random sequence of graph registrations, work edges, Keyed Asks and
//! Conductor Request openings and decisions builds one Card. At every
//! evaluation the domain's [`CardWaitSnapshot`] is compared with an
//! independent oracle that keeps its own keys, owner classes and edges and
//! answers with a memoized depth-first search and plain reachability. The
//! oracle never calls [`WaitGraph`] or the ledger.
use super::*;
use crate::{
	conductor_request::{
		ConductorRequestId, ConductorRequestKind, ConductorRequestLedger, ConductorSeat,
		JournalLink, LedgerCommand, OpenRequest, Reply, RequestOrigin,
	},
	external_agent::ProfileHoldKind,
	intervention,
	run_state::{
		HumanWaitKind, IdentityAutoRecoveryKind, PauseOwner, TimerWaitKind, WaitResolverSummary,
	},
	topology::team::deadlock::{ProgressGap, ProgressOwner, WaitGraph, WaitKind, WaitNode},
	topology::work_queue::execution::ItemSource,
};
use chrono::{DateTime, TimeZone, Utc};
use proptest::prelude::*;
use proptest_state_machine::{ReferenceStateMachine, StateMachineTest, prop_state_machine};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use uuid::Uuid;

const CARD: Uuid = Uuid::from_u128(0xca7d);
const SUBNODES: [Uuid; 2] = [Uuid::from_u128(0x51), Uuid::from_u128(0x52)];
const NAMES: [&str; 2] = ["a", "b"];
const QUEUES: [&str; 2] = ["q", "r"];

fn at() -> DateTime<Utc> {
	Utc.with_ymd_and_hms(2026, 12, 22, 0, 0, 0).unwrap()
}

/// The oracle's own node identity. Every Subnode node may also appear
/// unqualified, as a single-Subnode graph builds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Key {
	Team {
		subnode: Option<u8>,
		name: u8,
	},
	Item {
		subnode: Option<u8>,
		queue: u8,
		attempt: Option<u8>,
		name: u8,
	},
	QueueItem {
		subnode: Option<u8>,
		queue: u8,
	},
	/// A Keyed Ask. Its key spells Conductor Request `key`'s ID on purpose.
	Ask {
		subnode: Option<u8>,
		key: u8,
	},
	Request(u8),
	Conductor,
}

impl Key {
	fn subnode(self) -> Option<u8> {
		match self {
			Self::Team { subnode, .. }
			| Self::Item { subnode, .. }
			| Self::QueueItem { subnode, .. }
			| Self::Ask { subnode, .. } => subnode,
			Self::Request(_) | Self::Conductor => None,
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owner {
	Runnable,
	Dispatch,
	Human,
	Approval,
	Operation,
	Outage,
	Retry,
	Allowance,
	ProfileHold,
	Intervention,
	AutoRecovery,
	Deletion,
	Settle,
	PendingDelivery,
	Duty,
	ProtectedStop,
	BusyRetry,
	RunEndConfirm,
	TaskWatch,
	PlanWatch,
	AwaitingDecision,
	QueueWait,
	Unbound,
	Remote,
	Terminal,
	Missing,
}

const OWNERS: [Owner; 26] = [
	Owner::Runnable,
	Owner::Dispatch,
	Owner::Human,
	Owner::Approval,
	Owner::Operation,
	Owner::Outage,
	Owner::Retry,
	Owner::Allowance,
	Owner::ProfileHold,
	Owner::Intervention,
	Owner::AutoRecovery,
	Owner::Deletion,
	Owner::Settle,
	Owner::PendingDelivery,
	Owner::Duty,
	Owner::ProtectedStop,
	Owner::BusyRetry,
	Owner::RunEndConfirm,
	Owner::TaskWatch,
	Owner::PlanWatch,
	Owner::AwaitingDecision,
	Owner::QueueWait,
	Owner::Unbound,
	Owner::Remote,
	Owner::Terminal,
	Owner::Missing,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkKind {
	Ask,
	Join,
	Downstream,
	ItemCompletion,
}

#[derive(Clone, Debug)]
enum Intent {
	Abandon(AbandoningWait, Vec<Key>),
	Complete,
	Resolve(usize),
}

#[derive(Clone, Debug)]
enum Step {
	Register(Key, Owner),
	Work(Key, Key, WorkKind),
	KeyedAsk(Key, u8, Key),
	Open(Option<Key>),
	Decide(usize),
	Evaluate(Intent),
}

#[derive(Clone, Debug, Default)]
struct Model {
	owners: BTreeMap<Key, Owner>,
	edges: Vec<(Key, Key, WorkKind)>,
	/// Recipient seat and whether the request is still open, by index.
	requests: Vec<(Option<Key>, bool)>,
}

// ---- The oracle -----------------------------------------------------------

/// How an owner stands while the Conductor sleeps, from ADR 0240 §6: proofs
/// are Runnable, the external resolvers and an explicit Duty observation;
/// stops settle on their own; generic watches and queue waits only follow
/// what they wait on, and so does a Run's own claim that a reply is coming; a
/// dispatch seat or a pending decision needs the Conductor.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Class {
	Proves,
	Settles,
	Follows,
	ConductorOnly,
	Done,
	Lost,
}

fn class(owner: Owner) -> Class {
	match owner {
		Owner::Runnable
		| Owner::Human
		| Owner::Approval
		| Owner::Operation
		| Owner::Outage
		| Owner::Retry
		| Owner::Allowance
		| Owner::ProfileHold
		| Owner::Intervention
		| Owner::AutoRecovery
		| Owner::Deletion
		| Owner::Settle
		| Owner::Duty => Class::Proves,
		Owner::ProtectedStop | Owner::BusyRetry | Owner::RunEndConfirm => Class::Settles,
		Owner::TaskWatch
		| Owner::PlanWatch
		| Owner::PendingDelivery
		| Owner::QueueWait
		| Owner::Unbound
		| Owner::Remote => Class::Follows,
		Owner::Dispatch | Owner::AwaitingDecision => Class::ConductorOnly,
		Owner::Terminal => Class::Done,
		Owner::Missing => Class::Lost,
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Liveness {
	Live,
	Done,
	Dead,
}

struct Oracle<'m> {
	model: &'m Model,
	/// Work edges plus every open request's escalation and every decided
	/// request's reply, which this test never lets anyone read.
	edges: Vec<(Key, Key, Option<WorkKind>)>,
	memo: BTreeMap<Key, Liveness>,
}

impl<'m> Oracle<'m> {
	fn new(model: &'m Model) -> Self {
		let mut edges: Vec<_> = model
			.edges
			.iter()
			.map(|&(waiter, blocker, kind)| (waiter, blocker, Some(kind)))
			.collect();
		for (index, (seat, open)) in model.requests.iter().enumerate() {
			let request = Key::Request(u8::try_from(index).unwrap());
			if let Some(seat) = seat {
				edges.push((*seat, request, None));
			}
			if *open {
				edges.push((request, Key::Conductor, None));
			}
		}
		Self {
			model,
			edges,
			memo: BTreeMap::new(),
		}
	}

	fn class_of(&self, key: Key) -> Class {
		match key {
			Key::Conductor => Class::ConductorOnly,
			Key::Ask { .. } => Class::Follows,
			// The host delivers a Participant's decided reply by itself.
			Key::Request(index) => match self.model.requests.get(usize::from(index)) {
				Some((Some(_), false)) => Class::Proves,
				_ => Class::Follows,
			},
			_ => self
				.model
				.owners
				.get(&key)
				.map_or(Class::Follows, |owner| class(*owner)),
		}
	}

	/// Depth-first: a node reaching one on the stack waits in a cycle.
	fn liveness(&mut self, key: Key, stack: &mut Vec<Key>) -> Liveness {
		if let Some(&known) = self.memo.get(&key) {
			return known;
		}
		let answer = match self.class_of(key) {
			Class::Settles => Liveness::Live,
			Class::Done => Liveness::Done,
			Class::ConductorOnly | Class::Lost => Liveness::Dead,
			Class::Proves | Class::Follows if stack.contains(&key) => return Liveness::Dead,
			own @ (Class::Proves | Class::Follows) => {
				let blockers: Vec<(Key, Option<WorkKind>)> = self
					.edges
					.iter()
					.filter(|edge| edge.0 == key)
					.map(|edge| (edge.1, edge.2))
					.collect();
				stack.push(key);
				let found: Vec<Liveness> = blockers
					.into_iter()
					.map(
						|(blocker, kind)| match (self.liveness(blocker, stack), kind) {
							// A Join branch that ended never delivers its piece.
							(Liveness::Done, Some(WorkKind::Join)) => Liveness::Dead,
							(found, _) => found,
						},
					)
					.collect();
				stack.pop();
				if found.contains(&Liveness::Dead) {
					Liveness::Dead
				} else if own == Class::Proves || found.contains(&Liveness::Live) {
					Liveness::Live
				} else {
					Liveness::Dead
				}
			}
		};
		self.memo.insert(key, answer);
		answer
	}

	fn reaches_conductor(&self, from: Key) -> bool {
		let mut seen = BTreeSet::from([from]);
		let mut todo = VecDeque::from([from]);
		while let Some(key) = todo.pop_front() {
			if key == Key::Conductor {
				return true;
			}
			for edge in self.edges.iter().filter(|edge| edge.0 == key) {
				if seen.insert(edge.1) {
					todo.push_back(edge.1);
				}
			}
		}
		false
	}

	/// The number of strongly connected groups of work edges holding a cycle.
	fn work_cycle_groups(&self) -> usize {
		let work: Vec<(Key, Key)> = self.model.edges.iter().map(|e| (e.0, e.1)).collect();
		let reach = |from: Key| {
			let mut seen = BTreeSet::new();
			let mut todo = VecDeque::from([from]);
			while let Some(key) = todo.pop_front() {
				for &(_, next) in work.iter().filter(|edge| edge.0 == key) {
					if seen.insert(next) {
						todo.push_back(next);
					}
				}
			}
			seen
		};
		let nodes: BTreeSet<Key> = work.iter().flat_map(|e| [e.0, e.1]).collect();
		let reachable: BTreeMap<Key, BTreeSet<Key>> =
			nodes.iter().map(|&key| (key, reach(key))).collect();
		let mut groups: BTreeSet<BTreeSet<Key>> = BTreeSet::new();
		for &key in &nodes {
			if reachable[&key].contains(&key) {
				groups.insert(
					nodes
						.iter()
						.copied()
						.filter(|&other| {
							reachable[&key].contains(&other) && reachable[&other].contains(&key)
						})
						.collect(),
				);
			}
		}
		groups.len()
	}
}

#[derive(Debug, PartialEq, Eq)]
struct Verdict {
	open: BTreeSet<ConductorRequestId>,
	cycle: bool,
	dead_awaits: Vec<Key>,
	dead_joins: BTreeSet<(Key, Key)>,
	awaits_nothing: bool,
}

impl Verdict {
	fn permitted(&self) -> bool {
		self.open.is_empty()
			&& !self.cycle
			&& self.dead_awaits.is_empty()
			&& self.dead_joins.is_empty()
			&& !self.awaits_nothing
	}
}

fn oracle(model: &Model, awaits: Option<&[Key]>) -> Verdict {
	let mut oracle = Oracle::new(model);
	let open = model
		.requests
		.iter()
		.enumerate()
		.filter(|(_, (_, open))| *open)
		.map(|(index, _)| request_id(u8::try_from(index).unwrap()))
		.collect();
	let mut dead_joins = BTreeSet::new();
	for (waiter, blocker, kind) in model.edges.clone() {
		if kind == WorkKind::Join && oracle.liveness(blocker, &mut Vec::new()) != Liveness::Live {
			dead_joins.insert((waiter, blocker));
		}
	}
	let Some(awaits) = awaits else {
		return Verdict {
			open,
			cycle: false,
			dead_awaits: Vec::new(),
			dead_joins,
			awaits_nothing: false,
		};
	};
	let mut dead_awaits = Vec::new();
	let mut live = false;
	for &key in awaits {
		if dead_awaits.contains(&key) {
			continue;
		}
		match oracle.liveness(key, &mut Vec::new()) {
			Liveness::Live => live = true,
			Liveness::Done => {}
			Liveness::Dead => dead_awaits.push(key),
		}
	}
	Verdict {
		open,
		cycle: awaits.iter().any(|&key| oracle.reaches_conductor(key)),
		dead_awaits,
		dead_joins,
		awaits_nothing: !live,
	}
}

// ---- Mapping the oracle's keys onto the domain ----------------------------

fn request_id(index: u8) -> ConductorRequestId {
	ConductorRequestId::mint(CARD, &format!("r{index}"))
}

fn subnode(index: Option<u8>) -> Option<Uuid> {
	index.map(|index| SUBNODES[usize::from(index)])
}

fn node(key: Key) -> WaitNode {
	match key {
		Key::Team { subnode: s, name } => WaitNode::TeamParticipant {
			subnode: subnode(s),
			participant: NAMES[usize::from(name)].into(),
		},
		Key::Item {
			subnode: s,
			queue,
			attempt,
			name,
		} => WaitNode::ItemParticipant {
			subnode: subnode(s),
			queue: QUEUES[usize::from(queue)].into(),
			item_id: "i".into(),
			attempt: attempt.map(u32::from),
			participant: NAMES[usize::from(name)].into(),
		},
		Key::QueueItem { subnode: s, queue } => WaitNode::QueueItem {
			subnode: subnode(s),
			queue: QUEUES[usize::from(queue)].into(),
			item_id: "i".into(),
		},
		Key::Ask { subnode: s, key } => WaitNode::Request {
			subnode: subnode(s),
			request_id: request_id(key).to_string(),
		},
		Key::Request(index) => WaitNode::ConductorRequest {
			request_id: request_id(index),
		},
		Key::Conductor => WaitNode::Conductor,
	}
}

fn progress_owner(owner: Owner) -> ProgressOwner {
	use WaitResolverSummary as Summary;
	let resolver = ProgressOwner::Resolver;
	let timer = |timer| {
		ProgressOwner::Resolver(Summary::Timer {
			wake_at: at(),
			timer,
		})
	};
	match owner {
		Owner::Runnable => ProgressOwner::Runnable,
		Owner::Dispatch => ProgressOwner::ConductorDispatch,
		Owner::Human => resolver(Summary::HumanRequest {
			answer_by: None,
			human: HumanWaitKind::Question,
		}),
		Owner::Approval => resolver(Summary::CapabilityApproval),
		Owner::Operation => resolver(Summary::Operation { wake_at: at() }),
		Owner::Outage => timer(TimerWaitKind::Outage),
		Owner::Retry => timer(TimerWaitKind::Retry),
		Owner::Allowance => timer(TimerWaitKind::ExternalAgentAllowance),
		Owner::ProfileHold => resolver(Summary::ProfileHold {
			hold: ProfileHoldKind::SignIn,
		}),
		Owner::Intervention => resolver(Summary::Intervention {
			intervention: intervention::Kind::ManualPause,
		}),
		Owner::AutoRecovery => resolver(Summary::IdentityAutoRecovery {
			recovery: IdentityAutoRecoveryKind::IdentityRefresh,
		}),
		Owner::Deletion => resolver(Summary::TenantDeletion),
		Owner::Settle => resolver(Summary::CardSettle),
		Owner::PendingDelivery => resolver(Summary::PendingConductorDelivery),
		Owner::Duty => resolver(Summary::DutyObservation { wake_at: at() }),
		Owner::ProtectedStop => ProgressOwner::HumanProtectedStop,
		Owner::BusyRetry => ProgressOwner::DeferredBusyRetry,
		Owner::RunEndConfirm => ProgressOwner::AwaitingRunEndConfirmation,
		Owner::TaskWatch => resolver(Summary::ActivationWatch {
			wake_at: at(),
			team_wait: true,
		}),
		Owner::PlanWatch => resolver(Summary::ActivationWatch {
			wake_at: at(),
			team_wait: false,
		}),
		Owner::AwaitingDecision => resolver(Summary::AwaitingConductorDecision),
		Owner::QueueWait => ProgressOwner::WorkQueueWait,
		Owner::Unbound => ProgressOwner::Unbound,
		Owner::Remote => ProgressOwner::RemoteUnconfirmed,
		Owner::Terminal => ProgressOwner::Terminal,
		Owner::Missing => ProgressOwner::Missing,
	}
}

fn work_kind(kind: WorkKind) -> WaitKind {
	match kind {
		WorkKind::Ask => WaitKind::Ask,
		WorkKind::Join => WaitKind::Join,
		WorkKind::Downstream => WaitKind::DownstreamResult,
		WorkKind::ItemCompletion => WaitKind::ItemCompletion,
	}
}

fn resolutions() -> [ResolutionWait; 4] {
	[
		ResolutionWait::Approval {
			approval_id: Uuid::from_u128(1),
		},
		ResolutionWait::HumanQuestion {
			request_id: Uuid::from_u128(2),
			answer_by: None,
		},
		ResolutionWait::Operation {
			operation_id: Uuid::from_u128(3),
			wake_at: at(),
		},
		ResolutionWait::Pause(PauseOwner::TenantDeletion {
			deletion_id: Uuid::from_u128(4),
		}),
	]
}

fn origin(index: u8, seat: Option<Key>) -> RequestOrigin {
	let task = Uuid::from_u128(0x1000 + u128::from(index));
	let run = Uuid::from_u128(0x2000 + u128::from(index));
	match seat {
		None => RequestOrigin::Person {
			message: Uuid::from_u128(0x3000 + u128::from(index)),
		},
		Some(Key::Team {
			subnode: Some(s),
			name,
		}) => RequestOrigin::TeamMember {
			subnode: SUBNODES[usize::from(s)],
			participant: NAMES[usize::from(name)].into(),
			task,
			run,
		},
		Some(Key::Item {
			subnode: Some(s),
			queue,
			attempt: Some(attempt),
			name,
		}) => RequestOrigin::WorkQueueParticipant {
			subnode: SUBNODES[usize::from(s)],
			queue: QUEUES[usize::from(queue)].into(),
			item_id: "i".into(),
			attempt: u32::from(attempt),
			source: ItemSource {
				task,
				run,
				attempt: 1,
			},
			participant: NAMES[usize::from(name)].into(),
			task,
			run,
		},
		Some(other) => unreachable!("not a recipient seat: {other:?}"),
	}
}

// ---- Strategies -----------------------------------------------------------

fn subnode_index() -> BoxedStrategy<Option<u8>> {
	prop_oneof![1 => Just(None), 3 => (0u8..2).prop_map(Some)].boxed()
}

fn work_key() -> BoxedStrategy<Key> {
	prop_oneof![
		(subnode_index(), 0u8..2).prop_map(|(subnode, name)| Key::Team { subnode, name }),
		(subnode_index(), 0u8..2, prop::option::of(1u8..3), 0u8..2).prop_map(
			|(subnode, queue, attempt, name)| Key::Item {
				subnode,
				queue,
				attempt,
				name
			}
		),
		(subnode_index(), 0u8..2).prop_map(|(subnode, queue)| Key::QueueItem { subnode, queue }),
	]
	.boxed()
}

fn await_key() -> BoxedStrategy<Key> {
	prop_oneof![
		12 => work_key(),
		1 => (subnode_index(), 0u8..3).prop_map(|(subnode, key)| Key::Ask { subnode, key }),
		1 => (0u8..4).prop_map(Key::Request),
		1 => Just(Key::Conductor),
	]
	.boxed()
}

fn recipient() -> BoxedStrategy<Option<Key>> {
	prop_oneof![
		1 => Just(None),
		2 => (0u8..2, 0u8..2).prop_map(|(s, name)| Some(Key::Team { subnode: Some(s), name })),
		2 => (0u8..2, 0u8..2, 1u8..3, 0u8..2).prop_map(|(s, queue, attempt, name)| {
			Some(Key::Item {
				subnode: Some(s),
				queue,
				attempt: Some(attempt),
				name,
			})
		}),
	]
	.boxed()
}

fn intent() -> BoxedStrategy<Intent> {
	let wait = prop_oneof![
		Just(AbandoningWait::TaskWait),
		Just(AbandoningWait::TeamWait),
		Just(AbandoningWait::HandoffWait),
	];
	prop_oneof![
		6 => (wait, prop::collection::vec(await_key(), 0..4))
			.prop_map(|(wait, awaits)| Intent::Abandon(wait, awaits)),
		2 => Just(Intent::Complete),
		1 => (0usize..4).prop_map(Intent::Resolve),
	]
	.boxed()
}

// ---- The state machine ----------------------------------------------------

struct CardMachine;

impl ReferenceStateMachine for CardMachine {
	type State = Model;
	type Transition = Step;

	fn init_state() -> BoxedStrategy<Self::State> {
		Just(Model::default()).boxed()
	}

	fn transitions(state: &Self::State) -> BoxedStrategy<Self::Transition> {
		let kind = prop_oneof![
			Just(WorkKind::Ask),
			Just(WorkKind::Join),
			Just(WorkKind::Downstream),
			Just(WorkKind::ItemCompletion),
		];
		let mut steps = vec![
			(
				5,
				(work_key(), prop::sample::select(OWNERS.to_vec()))
					.prop_map(|(key, owner)| Step::Register(key, owner))
					.boxed(),
			),
			(
				4,
				(work_key(), work_key(), kind)
					.prop_map(|(waiter, blocker, kind)| Step::Work(waiter, blocker, kind))
					.boxed(),
			),
			(
				1,
				(work_key(), 0u8..3, work_key())
					.prop_map(|(waiter, key, responder)| Step::KeyedAsk(waiter, key, responder))
					.boxed(),
			),
			(3, intent().prop_map(Step::Evaluate).boxed()),
		];
		if state.requests.len() < 4 {
			steps.push((1, recipient().prop_map(Step::Open).boxed()));
		}
		let open: Vec<usize> = state
			.requests
			.iter()
			.enumerate()
			.filter(|(_, (_, open))| *open)
			.map(|(index, _)| index)
			.collect();
		if !open.is_empty() {
			steps.push((1, prop::sample::select(open).prop_map(Step::Decide).boxed()));
		}
		proptest::strategy::Union::new_weighted(steps).boxed()
	}

	fn preconditions(state: &Self::State, transition: &Self::Transition) -> bool {
		match transition {
			Step::Decide(index) => state.requests.get(*index).is_some_and(|(_, open)| *open),
			Step::Open(_) => state.requests.len() < 4,
			_ => true,
		}
	}

	fn apply(mut state: Self::State, transition: &Self::Transition) -> Self::State {
		match transition {
			Step::Register(key, owner) => {
				state.owners.insert(*key, *owner);
			}
			Step::Work(waiter, blocker, kind) => state.edges.push((*waiter, *blocker, *kind)),
			Step::KeyedAsk(waiter, key, responder) => {
				// The ask takes its waiter's Subnode.
				let ask = Key::Ask {
					subnode: waiter.subnode(),
					key: *key,
				};
				state.edges.push((*waiter, ask, WorkKind::Ask));
				state.edges.push((ask, *responder, WorkKind::Ask));
			}
			Step::Open(seat) => state.requests.push((*seat, true)),
			Step::Decide(index) => state.requests[*index].1 = false,
			Step::Evaluate(_) => {}
		}
		state
	}
}

struct Card {
	ledger: ConductorRequestLedger,
	graph: WaitGraph,
}

impl Card {
	fn evaluate(&self, model: &Model, intent: &Intent) {
		let snapshot = CardWaitSnapshot::new(&self.ledger, self.graph.clone());
		let before = snapshot.graph().clone();
		let (domain_intent, awaits) = match intent {
			Intent::Abandon(wait, awaits) => (
				ConductorWaitIntent::Abandon {
					wait: *wait,
					awaits: awaits.iter().copied().map(node).collect(),
				},
				Some(awaits.as_slice()),
			),
			Intent::Complete => (ConductorWaitIntent::Complete, None),
			Intent::Resolve(index) => (
				ConductorWaitIntent::Resolve(resolutions()[*index].clone()),
				None,
			),
		};
		let result = snapshot.evaluate(domain_intent.clone());
		assert_eq!(snapshot.graph(), &before, "evaluation changed the graph");

		match (intent, result) {
			(Intent::Resolve(index), result) => {
				let permit = result.expect("a resolution wait is always permitted");
				assert_eq!(
					permit.redeem(),
					AllowedWait::Resolve(resolutions()[*index].resolver())
				);
			}
			(_, result) => {
				let expected = oracle(model, awaits);
				match result {
					Ok(permit) => {
						assert!(
							expected.permitted(),
							"permitted, but the oracle denies: {expected:?}"
						);
						assert_eq!(permit.card(), CARD);
						let allowed = match domain_intent {
							ConductorWaitIntent::Abandon { wait, awaits } => {
								AllowedWait::Abandon { wait, awaits }
							}
							ConductorWaitIntent::Complete => AllowedWait::Complete,
							ConductorWaitIntent::Resolve(_) => unreachable!(),
						};
						assert_eq!(permit.redeem(), allowed);
					}
					Err(denial) => {
						assert!(!expected.permitted(), "denied, but the oracle permits");
						self.compare(
							model,
							&snapshot,
							&denial,
							&expected,
							awaits.unwrap_or_default(),
						);
					}
				}
			}
		}

		// Query 1 never sees the escalation or a hypothetical edge, and the
		// ledger's requests do not change its answer.
		let actual = snapshot.graph().find_actual_work_cycles();
		assert_eq!(actual, self.graph.find_actual_work_cycles());
		assert_eq!(actual.len(), Oracle::new(model).work_cycle_groups());
		for edge in actual.iter().flat_map(|cycle| cycle.edges()) {
			assert_ne!(edge.kind, WaitKind::EscalationDecision);
			for end in [&edge.waiter, &edge.blocker] {
				assert!(
					!matches!(end, WaitNode::Conductor | WaitNode::ConductorRequest { .. }),
					"{edge:?}"
				);
			}
		}
	}

	fn compare(
		&self,
		model: &Model,
		snapshot: &CardWaitSnapshot<'_>,
		denial: &ConductorWaitDenial,
		expected: &Verdict,
		awaits: &[Key],
	) {
		let open: BTreeSet<_> = denial.open_requests().iter().copied().collect();
		assert_eq!(open, expected.open);
		assert_eq!(denial.cycle().is_some(), expected.cycle);
		if let Some(cycle) = denial.cycle() {
			let edges = cycle.edges();
			assert_eq!(edges[0].waiter, WaitNode::Conductor);
			assert!(awaits.iter().any(|&key| node(key) == edges[0].blocker));
			assert_eq!(edges.last().unwrap().blocker, WaitNode::Conductor);
			for pair in edges.windows(2) {
				assert_eq!(pair[0].blocker, pair[1].waiter);
			}
			for edge in &edges[1..] {
				assert!(snapshot.graph().edges().contains(edge), "{edge:?}");
			}
		}
		let missing: Vec<WaitNode> = denial
			.missing_progress()
			.iter()
			.map(|wait| wait.node.clone())
			.collect();
		let dead: Vec<WaitNode> = expected.dead_awaits.iter().copied().map(node).collect();
		assert_eq!(missing, dead);
		let oracle = Oracle::new(model);
		for (wait, &key) in denial.missing_progress().iter().zip(&expected.dead_awaits) {
			self.check_witness(snapshot, &wait.node, &wait.path, &wait.terminal_blocker);
			// A node that cannot move itself is its own witness.
			let own = match oracle.class_of(key) {
				Class::ConductorOnly => Some(ProgressGap::ConductorOnly),
				Class::Lost => Some(ProgressGap::MissingOwner),
				Class::Proves | Class::Settles | Class::Follows | Class::Done => None,
			};
			if let Some(gap) = own {
				assert_eq!(wait.gap, gap, "{key:?}");
				assert!(wait.path.is_empty(), "{key:?}");
			}
		}
		let joins: BTreeSet<(WaitNode, WaitNode)> = denial
			.missing_join_branches()
			.iter()
			.map(|wait| (wait.node.clone(), wait.path[0].blocker.clone()))
			.collect();
		let dead_joins: BTreeSet<(WaitNode, WaitNode)> = expected
			.dead_joins
			.iter()
			.map(|&(join, branch)| (node(join), node(branch)))
			.collect();
		assert_eq!(joins, dead_joins);
		assert_eq!(
			denial.missing_join_branches().len(),
			dead_joins.len(),
			"one report per Join branch"
		);
		for wait in denial.missing_join_branches() {
			assert_eq!(wait.path[0].kind, WaitKind::Join);
			self.check_witness(snapshot, &wait.node, &wait.path, &wait.terminal_blocker);
		}
		assert_eq!(denial.awaits_nothing(), expected.awaits_nothing);
	}

	/// A witness is a real path of the graph from the node to its blocker.
	fn check_witness(
		&self,
		snapshot: &CardWaitSnapshot<'_>,
		start: &WaitNode,
		path: &[crate::topology::team::deadlock::WaitEdge],
		terminal: &WaitNode,
	) {
		let mut at = start;
		for edge in path {
			assert_eq!(&edge.waiter, at);
			assert!(snapshot.graph().edges().contains(edge), "{edge:?}");
			at = &edge.blocker;
		}
		assert_eq!(at, terminal);
	}
}

impl StateMachineTest for Card {
	type SystemUnderTest = Self;
	type Reference = CardMachine;

	fn init_test(_: &Model) -> Self {
		Self {
			ledger: ConductorRequestLedger::new(
				CARD,
				ConductorSeat::Accepting {
					run: Uuid::from_u128(0xc1),
				},
			),
			graph: WaitGraph::default(),
		}
	}

	fn apply(mut card: Self, model: &Model, step: Step) -> Self {
		match step {
			Step::Register(key, owner) => {
				card.graph.register_node(node(key), progress_owner(owner))
			}
			Step::Work(waiter, blocker, kind) => {
				card.graph
					.add_edge(node(waiter), node(blocker), work_kind(kind), "work")
			}
			Step::KeyedAsk(waiter, key, responder) => card.graph.add_request_wait(
				node(waiter),
				request_id(key).to_string(),
				node(responder),
				"keyed ask",
			),
			Step::Open(seat) => {
				let index = u8::try_from(card.ledger.requests().count()).unwrap();
				let origin = origin(index, seat);
				// Only a Participant asks a Conductor Question; a person's
				// request is a Topology Request.
				let kind = match origin {
					RequestOrigin::Person { .. } => ConductorRequestKind::TopologyRequest,
					_ => ConductorRequestKind::ConductorQuestion,
				};
				card.ledger
					.apply(LedgerCommand::Open(OpenRequest {
						admission_key: format!("r{index}"),
						kind,
						journal: origin.subnode().map(|subnode| JournalLink {
							subnode,
							sequence: u64::from(index),
						}),
						origin,
						proposal: None,
						text: "Which fixture should I use?".into(),
					}))
					.expect("the admission is valid");
			}
			Step::Decide(index) => {
				let request = request_id(u8::try_from(index).unwrap());
				let reply = match card.ledger.request(request).map(|open| open.kind()) {
					Some(ConductorRequestKind::TopologyRequest) => {
						Reply::Decline("Keep the current Topology".into())
					}
					_ => Reply::Answer("Use the shared one".into()),
				};
				card.ledger
					.apply(LedgerCommand::Reply { request, reply })
					.expect("the request is open");
			}
			Step::Evaluate(intent) => card.evaluate(model, &intent),
		}
		card
	}

	fn check_invariants(card: &Self, model: &Model) {
		let open: BTreeSet<_> = card.ledger.open_requests().map(|r| r.id()).collect();
		let expected: BTreeSet<_> = model
			.requests
			.iter()
			.enumerate()
			.filter(|(_, (_, open))| *open)
			.map(|(index, _)| request_id(u8::try_from(index).unwrap()))
			.collect();
		assert_eq!(open, expected);
	}
}

prop_state_machine! {
	#[test]
	fn conductor_wait_eligibility_matches_the_oracle(sequential 1..40 => Card);
}
