//! Query 3 seen by a Conductor about to sleep (ADR 0240 §6): which awaited
//! dependency, and which mandatory Join branch, has no progress owner
//! independent of the Conductor.
//!
//! Diagnostics ([`WaitGraph::find_unresolvable_waits`]) ask whether a wait has
//! any owner at all, so a seat the Conductor will dispatch counts there. Here
//! the Conductor is the one going to sleep, so anything only the Conductor
//! moves cannot prove progress, and a generic watch or the 1-hour ceiling
//! proves nothing either. A Work Queue that goes on carries along the seats
//! that its results still reach.
use super::{ProgressOwner, WaitEdge, WaitGraph, WaitKind, WaitNode};
use crate::{
	run_state::{TimerWaitKind, WaitResolverSummary},
	topology::work_queue::QueueOutlook,
};
use std::collections::{BTreeMap, BTreeSet};

/// Why a dependency cannot prove progress while the Conductor sleeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ProgressGap {
	/// The dependency's owner is lost, or it is an unbound leaf.
	MissingOwner,
	/// Nothing in the graph registers or explains the dependency.
	UnregisteredLeaf,
	/// Only the Conductor moves it: an undispatched seat, a Participant
	/// awaiting the Conductor's decision, or the Conductor itself.
	ConductorOnly,
	/// It waits on a generic watch, the 1-hour ceiling, or only on work that
	/// already ended, so nothing independent will wake it.
	NoIndependentProof,
	/// It waits in a cycle of dependencies that never resolves.
	Cycle,
}

impl ProgressGap {
	pub fn label(self) -> &'static str {
		match self {
			Self::MissingOwner => "missing progress owner",
			Self::UnregisteredLeaf => "unregistered blocker",
			Self::ConductorOnly => "only the Conductor can move it",
			Self::NoIndependentProof => "no progress independent of the Conductor",
			Self::Cycle => "waits in a cycle",
		}
	}
}

/// A dependency without independent progress, with the witness path to the
/// node that lacks it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnprovenWait {
	pub node: WaitNode,
	pub terminal_blocker: WaitNode,
	pub path: Vec<WaitEdge>,
	pub gap: ProgressGap,
}

impl UnprovenWait {
	pub fn summary(&self) -> String {
		let path = if self.path.is_empty() {
			self.node.label()
		} else {
			super::format_cycle(&self.path)
		};
		format!("{path}: {}", self.gap.label())
	}
}

/// The answer of [`WaitGraph::find_unresolvable_for_conductor_wait`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConductorWaitGaps {
	/// Awaited dependencies, in the order given, that cannot progress without
	/// the Conductor.
	pub missing_progress: Vec<UnprovenWait>,
	/// Join edges anywhere on the graph whose mandatory branch cannot
	/// progress without the Conductor, or ended without delivering its piece.
	/// `node` is the Join.
	pub missing_join_branches: Vec<UnprovenWait>,
	/// Whether at least one awaited dependency makes progress on its own. A
	/// wait on nothing, or only on ended work, is woken by the ceiling alone.
	pub progress_proven: bool,
}

/// How a node's owner counts while the Conductor sleeps.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Standing {
	/// Settles on its own whatever it still waits on: a protected stop, a
	/// deferred stop retry or a Run end awaiting confirmation.
	Settles,
	/// Makes progress itself, unless something it waits on cannot.
	Proves,
	/// As [`Self::Proves`], but its Run is closing and takes no more input.
	Closes,
	/// Already ended: it needs nothing and proves nothing.
	Done,
	/// Progresses only through what it waits on.
	Follows,
	/// Only the Conductor moves it.
	ConductorOnly,
	/// Its owner is affirmatively lost.
	Lost,
}

fn owner_standing(owner: &ProgressOwner) -> Standing {
	match owner {
		ProgressOwner::Runnable | ProgressOwner::HostDelivery => Standing::Proves,
		ProgressOwner::ConductorDispatch => Standing::ConductorOnly,
		ProgressOwner::Resolver(summary) => resolver_standing(summary),
		ProgressOwner::WorkQueueWait
		| ProgressOwner::Unbound
		| ProgressOwner::RemoteUnconfirmed => Standing::Follows,
		ProgressOwner::HumanProtectedStop
		| ProgressOwner::DeferredBusyRetry
		| ProgressOwner::AwaitingRunEndConfirmation => Standing::Settles,
		ProgressOwner::Terminal => Standing::Done,
		ProgressOwner::Missing => Standing::Lost,
	}
}

/// Whether a node with this owner goes on, or already ended, whatever it
/// still waits on.
pub(super) fn moves_by_itself(owner: &ProgressOwner) -> bool {
	matches!(
		owner_standing(owner),
		Standing::Settles | Standing::Proves | Standing::Closes | Standing::Done
	)
}

fn resolver_standing(summary: &WaitResolverSummary) -> Standing {
	match summary {
		WaitResolverSummary::Timer { timer, .. } => match timer {
			TimerWaitKind::Outage
			| TimerWaitKind::Timer
			| TimerWaitKind::ExternalAgentAllowance
			| TimerWaitKind::Retry
			| TimerWaitKind::PlacementCapacity => Standing::Proves,
			TimerWaitKind::FailureDelivery(_) => Standing::Closes,
		},
		WaitResolverSummary::CompletionReview | WaitResolverSummary::CardSettle => Standing::Closes,
		WaitResolverSummary::HumanRequest { .. }
		| WaitResolverSummary::CapabilityApproval
		| WaitResolverSummary::Operation { .. }
		| WaitResolverSummary::DutyObservation { .. }
		| WaitResolverSummary::Intervention { .. }
		| WaitResolverSummary::IdentityAutoRecovery { .. }
		| WaitResolverSummary::TenantDeletion
		// A person ends a sign-in or a missing key, a reset ends an outage.
		| WaitResolverSummary::ProfileHold { .. } => Standing::Proves,
		// A task_wait (the 1-hour ceiling included) or Task Plan dependencies:
		// woken only by what it waits on. A Run parked for a decided reply is
		// the same: its own claim is no proof, the ledger's delivery is
		// (`ProgressOwner::HostDelivery`).
		WaitResolverSummary::ActivationWatch { .. }
		| WaitResolverSummary::PendingConductorDelivery => Standing::Follows,
		WaitResolverSummary::AwaitingConductorDecision => Standing::ConductorOnly,
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
	Live,
	Done,
	/// `via` is the edge to the blocker that cannot progress, if any.
	Dead {
		gap: ProgressGap,
		via: Option<usize>,
	},
}

impl WaitGraph {
	fn standing(&self, node: &WaitNode) -> Standing {
		match node {
			WaitNode::Conductor => Standing::ConductorOnly,
			// Routing nodes: their answer comes from where they lead. A decided
			// Conductor Request leads to the host's delivery, its owner.
			WaitNode::Request { .. } => Standing::Follows,
			_ => self.owner(node).map_or(Standing::Follows, owner_standing),
		}
	}

	/// Whether the seat's Run sleeps until its next input or the wait ceiling.
	fn sleeps(&self, seat: &WaitNode) -> bool {
		matches!(
			self.owner(seat),
			Some(ProgressOwner::Resolver(
				WaitResolverSummary::ActivationWatch { .. }
			))
		)
	}

	/// The gap of a node that waits on nothing and cannot progress alone.
	fn leaf_gap(&self, node: &WaitNode) -> ProgressGap {
		match self.owner(node) {
			None => ProgressGap::UnregisteredLeaf,
			Some(ProgressOwner::Unbound) => ProgressGap::MissingOwner,
			Some(_) => ProgressGap::NoIndependentProof,
		}
	}

	/// Why `edge` stops its waiter from progressing, once its blocker is
	/// decided. Ended work blocks nothing, except on a Join: a Join edge stands
	/// only while its branch still holds an unfinished piece, and a branch that
	/// ended holding one never delivers it.
	fn edge_gap(
		&self,
		status: &BTreeMap<&WaitNode, Status>,
		edge: &WaitEdge,
	) -> Option<ProgressGap> {
		match status.get(&edge.blocker) {
			Some(Status::Dead { gap, .. }) => Some(*gap),
			Some(Status::Done) if edge.kind == WaitKind::Join => {
				Some(ProgressGap::NoIndependentProof)
			}
			_ => None,
		}
	}

	/// The least fixpoint of independent progress over every node: a node
	/// proves progress only once everything it waits on is known to. A node
	/// still unknown at the end waits in a cycle. `beside` has the standing of
	/// each node that a Work Queue decides about.
	fn conductor_wait_status(
		&self,
		beside: &BTreeMap<&WaitNode, Standing>,
	) -> BTreeMap<&WaitNode, Status> {
		let mut out: BTreeMap<&WaitNode, Vec<usize>> = BTreeMap::new();
		let mut nodes: BTreeSet<&WaitNode> = self.nodes.keys().collect();
		for (index, edge) in self.edges.iter().enumerate() {
			nodes.insert(&edge.waiter);
			nodes.insert(&edge.blocker);
			// The Conductor sleeps: whatever it would wait on is not its progress.
			if edge.waiter != WaitNode::Conductor {
				out.entry(&edge.waiter).or_default().push(index);
			}
		}
		let mut status: BTreeMap<&WaitNode, Status> = BTreeMap::new();
		let mut open = Vec::new();
		for &node in &nodes {
			let beside = beside.get(node).copied();
			match beside.unwrap_or_else(|| self.standing(node)) {
				Standing::Settles => {
					status.insert(node, Status::Live);
				}
				Standing::Done => {
					status.insert(node, Status::Done);
				}
				Standing::ConductorOnly => {
					status.insert(
						node,
						Status::Dead {
							gap: ProgressGap::ConductorOnly,
							via: None,
						},
					);
				}
				Standing::Lost => {
					status.insert(
						node,
						Status::Dead {
							gap: ProgressGap::MissingOwner,
							via: None,
						},
					);
				}
				standing @ (Standing::Proves | Standing::Closes | Standing::Follows) => {
					open.push((node, standing));
				}
			}
		}
		let empty = Vec::new();
		let mut changed = true;
		while changed {
			changed = false;
			for &(node, standing) in &open {
				if status.contains_key(node) {
					continue;
				}
				let edges = out.get(node).unwrap_or(&empty);
				let decided = if let Some((via, gap)) = edges.iter().find_map(|&edge| {
					self.edge_gap(&status, &self.edges[edge])
						.map(|gap| (edge, gap))
				}) {
					Some(Status::Dead {
						gap,
						via: Some(via),
					})
				} else if edges
					.iter()
					.all(|&edge| status.contains_key(&self.edges[edge].blocker))
				{
					let live = edges
						.iter()
						.any(|&edge| status.get(&self.edges[edge].blocker) == Some(&Status::Live));
					Some(match standing {
						Standing::Proves | Standing::Closes => Status::Live,
						_ if edges.is_empty() => Status::Dead {
							gap: self.leaf_gap(node),
							via: None,
						},
						_ if live => Status::Live,
						_ => Status::Dead {
							gap: ProgressGap::NoIndependentProof,
							via: None,
						},
					})
				} else {
					None
				};
				if let Some(decided) = decided {
					status.insert(node, decided);
					changed = true;
				}
			}
		}
		for &(node, _) in &open {
			if !status.contains_key(node) {
				// Point at a blocker in the same unresolved cycle for the witness.
				let via = out
					.get(node)
					.unwrap_or(&empty)
					.iter()
					.copied()
					.find(|&edge| !status.contains_key(&self.edges[edge].blocker));
				status.insert(
					node,
					Status::Dead {
						gap: ProgressGap::Cycle,
						via,
					},
				);
			}
		}
		status
	}

	/// The status of every node beside `queues`, and those `queues` that go on
	/// without the Conductor. Such a queue starts an item itself, has one under way
	/// that goes on, or would start the result that reaches it.
	///
	/// A result reaches whom such a queue passes to. It goes further only through a
	/// seat that goes on and still takes input: not one whose Run ended or is
	/// closing, nor one that waits for the Conductor. Each step can prove another
	/// queue or seat, so this repeats until nothing is added.
	fn status_beside<'a>(
		&'a self,
		queues: &'a [QueueOutlook],
	) -> (BTreeMap<&'a WaitNode, Status>, Vec<&'a QueueOutlook>) {
		let mut going: Vec<&QueueOutlook> = Vec::new();
		let mut reached: BTreeSet<&WaitNode> = BTreeSet::new();
		loop {
			let mut beside = BTreeMap::new();
			for queue in queues {
				let at_gate = queue.waiting.iter().chain(&queue.held);
				if going.contains(&queue) {
					// It settles each item or takes it to the Conductor.
					let items = at_gate.chain(&queue.under_way);
					beside.extend(items.map(|item| (item, Standing::Settles)));
				} else {
					beside.extend(at_gate.map(|item| (item, Standing::ConductorOnly)));
				}
			}
			// The next result wakes a seat that sleeps.
			let sleeping = reached.iter().filter(|seat| self.sleeps(seat));
			beside.extend(sleeping.map(|&seat| (seat, Standing::Proves)));

			let status = self.conductor_wait_status(&beside);
			let live = |node: &WaitNode| status.get(node) == Some(&Status::Live);
			let goes_on = |queue: &&QueueOutlook| {
				queue.starts
					|| queue.under_way.iter().any(live)
					|| (queue.takes_more && queue.members.iter().any(|seat| reached.contains(seat)))
			};
			let now_going: Vec<_> = queues.iter().filter(goes_on).collect();
			let hands_on = |seat: &WaitNode| {
				let takes_input =
					matches!(self.standing(seat), Standing::Proves | Standing::Follows);
				now_going.iter().any(|queue| queue.members.contains(seat))
					|| (reached.contains(seat) && live(seat) && takes_input)
			};
			let now_reached: BTreeSet<_> = queues
				.iter()
				.flat_map(|queue| &queue.passes)
				.filter(|[from, _]| hands_on(from))
				.map(|[_, to]| to)
				.collect();
			if now_going == going && now_reached == reached {
				return (status, going);
			}
			(going, reached) = (now_going, now_reached);
		}
	}

	/// Follow the dead witness edges from `node` to the node lacking progress.
	fn unproven(&self, status: &BTreeMap<&WaitNode, Status>, node: &WaitNode) -> UnprovenWait {
		let mut path = Vec::new();
		let mut seen = BTreeSet::from([node]);
		let mut leaf = node;
		let mut gap = ProgressGap::UnregisteredLeaf;
		while let Some(Status::Dead { gap: found, via }) = status.get(leaf) {
			gap = *found;
			let Some(edge) = via.map(|index| &self.edges[index]) else {
				break;
			};
			path.push(edge.clone());
			leaf = &edge.blocker;
			if !seen.insert(leaf) {
				break;
			}
		}
		UnprovenWait {
			node: node.clone(),
			terminal_blocker: leaf.clone(),
			path,
			gap,
		}
	}

	/// Query 3 for a Conductor about to wait on `awaits` (ADR 0240 §6). Every
	/// awaited dependency must make progress without the Conductor, no Join
	/// anywhere may miss a mandatory branch, and at least one awaited
	/// dependency must actually be moving. It borrows the graph and changes
	/// nothing, so it never feeds destructive cycle handling.
	pub fn find_unresolvable_for_conductor_wait(&self, awaits: &[WaitNode]) -> ConductorWaitGaps {
		self.find_unresolvable_beside_queues(awaits, &[])
	}

	/// [`Self::find_unresolvable_for_conductor_wait`] beside the Card's Work Queues.
	/// An awaited queue that goes on without the Conductor backs its wait, whatever
	/// other items stand still. Any queue that goes on also keeps the seats going
	/// that only wait for it. When nothing backs the wait, the awaited items that
	/// stand still are missing progress too.
	pub(crate) fn find_unresolvable_beside_queues(
		&self,
		awaits: &[WaitNode],
		queues: &[QueueOutlook],
	) -> ConductorWaitGaps {
		let (status, going) = self.status_beside(queues);
		let mut gaps = self.gaps(&status, awaits);
		gaps.progress_proven |= going.iter().any(|queue| queue.awaited);
		if !gaps.progress_proven {
			for queue in queues.iter().filter(|queue| queue.awaited) {
				let under_way = self.gaps(&status, &queue.under_way).missing_progress;
				let held = queue.held.iter().map(|item| UnprovenWait {
					node: item.clone(),
					terminal_blocker: item.clone(),
					path: Vec::new(),
					gap: ProgressGap::ConductorOnly,
				});
				gaps.missing_progress.extend(under_way);
				gaps.missing_progress.extend(held);
			}
		}
		gaps
	}

	/// What `status` leaves unproven of a wait on `awaits`.
	fn gaps(&self, status: &BTreeMap<&WaitNode, Status>, awaits: &[WaitNode]) -> ConductorWaitGaps {
		let mut gaps = ConductorWaitGaps::default();
		let mut reported = BTreeSet::new();
		for node in awaits {
			if !reported.insert(node) {
				continue;
			}
			match status.get(node) {
				Some(Status::Live) => gaps.progress_proven = true,
				Some(Status::Done) => {}
				Some(Status::Dead { .. }) => {
					gaps.missing_progress.push(self.unproven(status, node));
				}
				// Nothing on the graph names it: the Conductor itself, or an
				// unregistered leaf.
				None => gaps.missing_progress.push(UnprovenWait {
					node: node.clone(),
					terminal_blocker: node.clone(),
					path: Vec::new(),
					gap: match self.standing(node) {
						Standing::ConductorOnly => ProgressGap::ConductorOnly,
						_ => ProgressGap::UnregisteredLeaf,
					},
				}),
			}
		}
		let mut joins = BTreeSet::new();
		for edge in &self.edges {
			if edge.kind != WaitKind::Join {
				continue;
			}
			let Some(gap) = self.edge_gap(status, edge) else {
				continue;
			};
			if !joins.insert((&edge.waiter, &edge.blocker)) {
				continue;
			}
			let branch = self.unproven(status, &edge.blocker);
			let mut path = vec![edge.clone()];
			path.extend(branch.path);
			gaps.missing_join_branches.push(UnprovenWait {
				node: edge.waiter.clone(),
				terminal_blocker: branch.terminal_blocker,
				path,
				gap,
			});
		}
		gaps
	}
}
