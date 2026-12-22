//! Cross-boundary wait-graph deadlock detection for teams, Work Queue items,
//! shared-expert requests, joins, Task Plan dependencies and Conductor
//! Requests (ADR 0209, ADR 0240 §6).
//!
//! A graph built for one Subnode leaves node scopes out. A Card-wide graph
//! qualifies every Subnode node with its Subnode, and every item-internal
//! Participant with its item attempt, so same-named Participants and Queues
//! of different Subnodes or attempts never collide.
//!
//! The graph answers three separate questions (ADR 0240 §6):
//!
//! 1. [`WaitGraph::find_actual_work_cycles`]: cycles among committed work
//!    dependencies. Destructive cycle handling takes only their
//!    [`WorkCycle`]s.
//! 2. [`WaitGraph::check_hypothetical_conductor_wait`]: whether the Conductor
//!    waiting on some work would close a cycle. It borrows the graph, adds
//!    nothing to it, and answers with a [`HypotheticalCycle`] that destructive
//!    handling cannot take.
//! 3. [`WaitGraph::find_unresolvable_waits`] and
//!    [`WaitGraph::find_unresolvable_for_conductor_wait`]: waits without a
//!    progress owner, for diagnostics, recovery, Interventions and the
//!    Conductor's wait eligibility.
use super::{Piece, Topology, Work, queued_slots, routes};
use crate::conductor_request::{
	ConductorRequestId, ConductorRequestLedger, OwedReply, RecipientSeat,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use uuid::Uuid;

mod conductor_wait;
pub use conductor_wait::{ConductorWaitGaps, ProgressGap, UnprovenWait};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WaitNode {
	/// A persistent Participant in a team.
	TeamParticipant {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		subnode: Option<Uuid>,
		participant: String,
	},
	/// A Participant working inside a specific Work Queue item. `attempt` is
	/// the item attempt it works in.
	ItemParticipant {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		subnode: Option<Uuid>,
		queue: String,
		item_id: String,
		#[serde(default, skip_serializing_if = "Option::is_none")]
		attempt: Option<u32>,
		participant: String,
	},
	/// A Work Queue item waiting for its internal work to settle.
	QueueItem {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		subnode: Option<Uuid>,
		queue: String,
		item_id: String,
	},
	/// An outstanding cross-boundary or shared-expert request (a Keyed Ask,
	/// ADR 0239). Never a Conductor Request.
	Request {
		#[serde(default, skip_serializing_if = "Option::is_none")]
		subnode: Option<Uuid>,
		request_id: String,
	},
	/// A Task Plan entry waiting on dependencies or its team.
	Task { task_id: String },
	/// The Card's Conductor. Committed edges only ever lead into it: an edge
	/// out of it exists only as a hypothetical wait.
	Conductor,
	/// An open Conductor Request (ADR 0240 §1). Its ID space is separate from
	/// [`WaitNode::Request`]'s Keyed Asks.
	ConductorRequest { request_id: ConductorRequestId },
}

impl WaitNode {
	pub fn team(participant: impl Into<String>) -> Self {
		Self::TeamParticipant {
			subnode: None,
			participant: participant.into(),
		}
	}

	pub fn item_participant(
		queue: impl Into<String>,
		item_id: impl Into<String>,
		participant: impl Into<String>,
	) -> Self {
		Self::ItemParticipant {
			subnode: None,
			queue: queue.into(),
			item_id: item_id.into(),
			attempt: None,
			participant: participant.into(),
		}
	}

	pub fn queue_item(queue: impl Into<String>, item_id: impl Into<String>) -> Self {
		Self::QueueItem {
			subnode: None,
			queue: queue.into(),
			item_id: item_id.into(),
		}
	}

	pub fn request(request_id: impl Into<String>) -> Self {
		Self::Request {
			subnode: None,
			request_id: request_id.into(),
		}
	}

	pub fn task(task_id: impl Into<String>) -> Self {
		Self::Task {
			task_id: task_id.into(),
		}
	}

	/// The Participant seat a Conductor Request belongs to, qualified as on a
	/// Card-wide graph.
	pub fn seat(seat: &RecipientSeat) -> Self {
		match &seat.item {
			None => Self::TeamParticipant {
				subnode: Some(seat.subnode),
				participant: seat.participant.clone(),
			},
			Some(item) => Self::ItemParticipant {
				subnode: Some(seat.subnode),
				queue: item.queue.clone(),
				item_id: item.item.clone(),
				attempt: Some(item.attempt),
				participant: seat.participant.clone(),
			},
		}
	}

	/// The Subnode qualifying this node on a Card-wide graph.
	pub fn subnode(&self) -> Option<Uuid> {
		match self {
			Self::TeamParticipant { subnode, .. }
			| Self::ItemParticipant { subnode, .. }
			| Self::QueueItem { subnode, .. }
			| Self::Request { subnode, .. } => *subnode,
			Self::Task { .. } | Self::Conductor | Self::ConductorRequest { .. } => None,
		}
	}

	pub fn label(&self) -> String {
		let label = match self {
			Self::TeamParticipant { participant, .. } => format!("participant {participant}"),
			Self::ItemParticipant {
				queue,
				item_id,
				attempt: None,
				participant,
				..
			} => format!("item {queue}/{item_id} participant {participant}"),
			Self::ItemParticipant {
				queue,
				item_id,
				attempt: Some(attempt),
				participant,
				..
			} => format!("item {queue}/{item_id} attempt {attempt} participant {participant}"),
			Self::QueueItem { queue, item_id, .. } => format!("item {queue}/{item_id}"),
			Self::Request { request_id, .. } => format!("request {request_id}"),
			Self::Task { task_id } => format!("task {task_id}"),
			Self::Conductor => "conductor".to_owned(),
			Self::ConductorRequest { request_id } => format!("conductor request {request_id}"),
		};
		match self.subnode() {
			Some(subnode) => format!("{label} in subnode {subnode}"),
			None => label,
		}
	}

	/// The `(queue, item_id)` of a node inside or naming a Work Queue item.
	fn queue_item_key(&self) -> Option<(String, String)> {
		match self {
			Self::QueueItem { queue, item_id, .. }
			| Self::ItemParticipant { queue, item_id, .. } => Some((queue.clone(), item_id.clone())),
			Self::TeamParticipant { .. }
			| Self::Request { .. }
			| Self::Task { .. }
			| Self::Conductor
			| Self::ConductorRequest { .. } => None,
		}
	}

	/// Whether the node belongs to the Conductor Request escalation path.
	fn escalation(&self) -> bool {
		matches!(self, Self::Conductor | Self::ConductorRequest { .. })
	}
}

/// How the nodes of one team's or one item's work are qualified.
#[derive(Clone, Copy, Debug, Default)]
struct Scope {
	subnode: Option<Uuid>,
}

impl Scope {
	fn team(self, participant: &str) -> WaitNode {
		WaitNode::TeamParticipant {
			subnode: self.subnode,
			participant: participant.to_owned(),
		}
	}

	fn queue_item(self, queue: &str, item_id: &str) -> WaitNode {
		WaitNode::QueueItem {
			subnode: self.subnode,
			queue: queue.to_owned(),
			item_id: item_id.to_owned(),
		}
	}

	fn item_participant(
		self,
		queue: &str,
		item_id: &str,
		attempt: Option<u32>,
		participant: &str,
	) -> WaitNode {
		WaitNode::ItemParticipant {
			subnode: self.subnode,
			queue: queue.to_owned(),
			item_id: item_id.to_owned(),
			attempt,
			participant: participant.to_owned(),
		}
	}
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitKind {
	Ask,
	Join,
	DownstreamResult,
	ItemCompletion,
	TaskDependency,
	/// A Participant waits on its open Conductor Request, and the request on
	/// the Conductor's decision (ADR 0240 §2).
	EscalationDecision,
}

impl WaitKind {
	pub fn label(self) -> &'static str {
		match self {
			Self::Ask => "ask",
			Self::Join => "join",
			Self::DownstreamResult => "downstream_result",
			Self::ItemCompletion => "item_completion",
			Self::TaskDependency => "task_dependency",
			Self::EscalationDecision => "escalation_decision",
		}
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WaitEdge {
	pub waiter: WaitNode,
	pub blocker: WaitNode,
	pub kind: WaitKind,
	pub detail: String,
}

impl WaitEdge {
	/// Whether the edge is a committed work dependency. Conductor Request
	/// escalation and any edge leaving the Conductor are not.
	fn is_work_dependency(&self) -> bool {
		self.kind != WaitKind::EscalationDecision
			&& !self.waiter.escalation()
			&& !self.blocker.escalation()
	}
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressOwner {
	Runnable,
	/// A seat without a Run: only the Conductor can dispatch it. Diagnostics
	/// count it like [`ProgressOwner::Runnable`], since a working Conductor
	/// moves it; it never proves progress while the Conductor itself sleeps.
	ConductorDispatch,
	Resolver(crate::run_state::WaitResolverSummary),
	/// The host durably owes a decided Conductor Request's reply to the seat's
	/// current Run and retries until it is read (ADR 0240 §2).
	HostDelivery,
	/// A typed item or participant wait. Keep ACP and request metadata local.
	WorkQueueWait,
	HumanProtectedStop,
	DeferredBusyRetry,
	AwaitingRunEndConfirmation,
	Terminal,
	/// No Run is bound to this node. It progresses only through what it
	/// waits on, so it is unresolvable only as a leaf.
	Unbound,
	/// A peer reported a suspension without naming its owner. Polling
	/// continues, so this is not evidence of an ownerless wait.
	RemoteUnconfirmed,
	/// The node's bound Run or owner is affirmatively lost. Outgoing waits
	/// cannot substitute for it: nothing would consume their result.
	Missing,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnresolvableReason {
	MissingOwner,
	UnregisteredLeaf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnresolvableWait {
	pub node: WaitNode,
	pub terminal_blocker: WaitNode,
	pub path: Vec<WaitEdge>,
	pub reason: UnresolvableReason,
}

impl UnresolvableWait {
	/// The `(queue, item_id)` pairs this diagnosis concerns. Diagnostics only:
	/// destructive handling takes [`affected_items`] of [`WorkCycle`]s.
	pub fn items(&self) -> BTreeSet<(String, String)> {
		let mut items = path_items(&self.path);
		if self.path.is_empty()
			&& let Some(item) = self.node.queue_item_key()
		{
			items.insert(item);
		}
		items
	}
}

/// A cycle of committed work dependencies. Only
/// [`WaitGraph::find_actual_work_cycles`] builds one, and destructive cycle
/// handling ([`affected_items`]) takes nothing else.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkCycle(Vec<WaitEdge>);

impl WorkCycle {
	pub fn edges(&self) -> &[WaitEdge] {
		&self.0
	}
}

impl std::ops::Deref for WorkCycle {
	type Target = [WaitEdge];

	fn deref(&self) -> &[WaitEdge] {
		&self.0
	}
}

/// The cycle the Conductor would close by waiting. It starts with the
/// hypothetical edge from [`WaitNode::Conductor`], which the graph never
/// holds. It only denies the wait; it is no [`WorkCycle`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HypotheticalCycle(Vec<WaitEdge>);

impl HypotheticalCycle {
	pub fn edges(&self) -> &[WaitEdge] {
		&self.0
	}
}

pub fn format_unresolvable_wait(wait: &UnresolvableWait) -> String {
	let path = if wait.path.is_empty() {
		wait.node.label()
	} else {
		format_cycle(&wait.path)
	};
	let reason = match wait.reason {
		UnresolvableReason::MissingOwner => "missing progress owner",
		UnresolvableReason::UnregisteredLeaf => "unregistered blocker",
	};
	format!("{path}: {reason}")
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WaitGraph {
	nodes: BTreeMap<WaitNode, ProgressOwner>,
	edges: Vec<WaitEdge>,
}

impl WaitGraph {
	pub fn register_node(&mut self, node: WaitNode, owner: ProgressOwner) {
		self.nodes.insert(node, owner);
	}

	pub fn owner(&self, node: &WaitNode) -> Option<&ProgressOwner> {
		self.nodes.get(node)
	}

	pub fn nodes(&self) -> &BTreeMap<WaitNode, ProgressOwner> {
		&self.nodes
	}

	/// Walk backwards from ownerless leaves. One shortest witness per waiter
	/// suffices even for a Join, where every input is required. Edge-only
	/// graphs have no ownership snapshot and support cycle checks alone.
	pub fn find_unresolvable_waits(&self) -> Vec<UnresolvableWait> {
		if self.nodes.is_empty() {
			return Vec::new();
		}
		let mut incoming: BTreeMap<&WaitNode, Vec<&WaitEdge>> = BTreeMap::new();
		let mut waiters = BTreeSet::new();
		for edge in &self.edges {
			incoming.entry(&edge.blocker).or_default().push(edge);
			waiters.insert(&edge.waiter);
		}
		let mut next = BTreeMap::<&WaitNode, Option<&WaitEdge>>::new();
		for node in self.nodes.keys().chain(incoming.keys().copied()) {
			let seed = match self.owner(node) {
				Some(ProgressOwner::Missing) => true,
				Some(ProgressOwner::Unbound) | None => {
					!waiters.contains(node)
						&& !matches!(
							node,
							WaitNode::Request { .. } | WaitNode::ConductorRequest { .. }
						)
				}
				Some(_) => false,
			};
			if seed {
				next.insert(node, None);
			}
		}
		let mut todo: VecDeque<_> = next.keys().copied().collect();
		while let Some(blocker) = todo.pop_front() {
			for &edge in incoming.get(blocker).into_iter().flatten() {
				// A stop supersedes retained asks. Its owner settles the Run independently.
				if matches!(
					self.owner(&edge.waiter),
					Some(
						ProgressOwner::HumanProtectedStop
							| ProgressOwner::DeferredBusyRetry
							| ProgressOwner::AwaitingRunEndConfirmation
							| ProgressOwner::Terminal
					)
				) {
					continue;
				}
				if let std::collections::btree_map::Entry::Vacant(slot) = next.entry(&edge.waiter) {
					slot.insert(Some(edge));
					todo.push_back(&edge.waiter);
				}
			}
		}
		next.keys()
			.copied()
			.map(|node| {
				let mut path = Vec::new();
				let mut leaf = node;
				while let Some(edge) = next[leaf] {
					path.push(edge.clone());
					leaf = &edge.blocker;
				}
				UnresolvableWait {
					node: node.clone(),
					terminal_blocker: leaf.clone(),
					path,
					reason: if self.nodes.contains_key(leaf) {
						UnresolvableReason::MissingOwner
					} else {
						UnresolvableReason::UnregisteredLeaf
					},
				}
			})
			.collect()
	}

	pub fn edges(&self) -> &[WaitEdge] {
		&self.edges
	}

	pub fn add_edge(
		&mut self,
		waiter: WaitNode,
		blocker: WaitNode,
		kind: WaitKind,
		detail: impl Into<String>,
	) {
		self.edges.push(WaitEdge {
			waiter,
			blocker,
			kind,
			detail: detail.into(),
		});
	}

	pub fn add_downstream_wait(
		&mut self,
		waiter: WaitNode,
		blocker: WaitNode,
		detail: impl Into<String>,
	) {
		self.add_edge(waiter, blocker, WaitKind::DownstreamResult, detail);
	}

	pub fn add_task_dependency(
		&mut self,
		task_id: impl Into<String>,
		depends_on: impl Into<String>,
	) {
		let task_id = task_id.into();
		let depends_on = depends_on.into();
		let detail = format!("task {task_id} depends on task {depends_on}");
		self.add_edge(
			WaitNode::Task { task_id },
			WaitNode::Task {
				task_id: depends_on,
			},
			WaitKind::TaskDependency,
			detail,
		);
	}

	/// A Keyed Ask from `waiter` to `responder`. The request node takes the
	/// waiter's Subnode, so equal request IDs of two Subnodes never merge.
	pub fn add_request_wait(
		&mut self,
		waiter: WaitNode,
		request_id: impl Into<String>,
		responder: WaitNode,
		detail: impl Into<String>,
	) {
		let detail = detail.into();
		let req_node = WaitNode::Request {
			subnode: waiter.subnode(),
			request_id: request_id.into(),
		};
		self.add_edge(waiter, req_node.clone(), WaitKind::Ask, detail.clone());
		self.add_edge(req_node, responder, WaitKind::Ask, detail);
	}

	/// `waiter` waits on its open Conductor Request `request`, and the request
	/// on the Conductor's decision. An edge already present is not repeated.
	pub fn add_conductor_request_wait(
		&mut self,
		waiter: Option<WaitNode>,
		request: ConductorRequestId,
	) {
		let node = WaitNode::ConductorRequest {
			request_id: request,
		};
		let add = |graph: &mut Self, waiter: WaitNode, blocker: WaitNode, detail: String| {
			let present = graph.edges.iter().any(|edge| {
				edge.waiter == waiter
					&& edge.blocker == blocker
					&& edge.kind == WaitKind::EscalationDecision
			});
			if !present {
				graph.add_edge(waiter, blocker, WaitKind::EscalationDecision, detail);
			}
		};
		if let Some(waiter) = waiter {
			let detail = format!("{} waiting on conductor request {request}", waiter.label());
			add(self, waiter, node.clone(), detail);
		}
		add(
			self,
			node,
			WaitNode::Conductor,
			format!("conductor request {request} awaiting the Conductor's decision"),
		);
	}

	/// Record every undecided request on the Card's ledger: its recipient
	/// seat waits on it, and it waits on the Conductor (ADR 0240 §6). A
	/// decided request whose reply is on its way to the seat's current Run is
	/// the host's to deliver, and the seat waits on that. A reply for a vacant
	/// seat needs the seat's next Run first: unless the seat gets one by
	/// itself (an item retry), only the Conductor starts it, so it proves no
	/// progress while the Conductor sleeps. Any other decided request adds
	/// nothing: a Run still waiting on it proves no progress. Register the
	/// seats before calling this.
	pub fn add_conductor_requests(&mut self, ledger: &ConductorRequestLedger) {
		for request in ledger.requests() {
			let waiter = match request.recipient() {
				crate::conductor_request::RequestRecipient::Participant { seat, .. } => {
					Some(WaitNode::seat(seat))
				}
				crate::conductor_request::RequestRecipient::ParentThread { .. } => None,
			};
			if request.is_open() {
				self.add_conductor_request_wait(waiter, request.id());
			} else if let (Some(owed), Some(waiter)) = (request.owed_reply(), waiter) {
				let owner = match owed {
					OwedReply::LiveRun => ProgressOwner::HostDelivery,
					OwedReply::NextRun
						if self
							.owner(&waiter)
							.is_some_and(conductor_wait::moves_by_itself) =>
					{
						// The seat's own owner says how it goes on.
						continue;
					}
					OwedReply::NextRun => ProgressOwner::ConductorDispatch,
				};
				let node = WaitNode::ConductorRequest {
					request_id: request.id(),
				};
				if self
					.edges
					.iter()
					.any(|edge| edge.waiter == waiter && edge.blocker == node)
				{
					continue;
				}
				self.register_node(node.clone(), owner);
				let detail = format!(
					"{} waiting for the reply to {}",
					waiter.label(),
					request.id()
				);
				self.add_edge(waiter, node, WaitKind::EscalationDecision, detail);
			}
		}
	}

	/// Record ask and join wait edges from the parent team's `Work`, linking
	/// any pieces bound to a queue item (`queue_item: Some(...)`) to `WaitNode::QueueItem`.
	pub fn add_team_work(&mut self, doc: &Topology, work: &Work) {
		self.team_work(Scope::default(), doc, work);
	}

	/// [`Self::add_team_work`] for one Subnode of a Card-wide graph: every
	/// node is qualified with `subnode`.
	pub fn add_team_work_in_subnode(&mut self, subnode: Uuid, doc: &Topology, work: &Work) {
		self.team_work(
			Scope {
				subnode: Some(subnode),
			},
			doc,
			work,
		);
	}

	fn team_work(&mut self, scope: Scope, doc: &Topology, work: &Work) {
		let queue_by_member: BTreeMap<String, String> = queued_slots(doc)
			.into_iter()
			.flat_map(|slot| {
				let queue = slot.queue;
				slot.members.into_iter().map(move |m| (m, queue.clone()))
			})
			.collect();
		let piece_node =
			|piece: &Piece| match (&piece.queue_item, queue_by_member.get(&piece.holder)) {
				(Some(item_id), Some(queue)) => scope.queue_item(queue, item_id),
				_ => scope.team(&piece.holder),
			};
		for piece in &work.pieces {
			if let Some(asker) = &piece.asker
				&& work.waiting.contains(asker)
			{
				let waiter = scope.team(asker);
				let blocker = piece_node(piece);
				let detail = format!("{asker} waiting on {}", piece.holder);
				if let Some(req_id) = &piece.request_id {
					self.add_request_wait(waiter, req_id.clone(), blocker, detail);
				} else {
					self.add_edge(waiter, blocker, WaitKind::Ask, detail);
				}
			}
		}
		let edges = routes(doc);
		for (join, blockers) in work.join_blocker_pieces(&edges) {
			let waiter = scope.team(join);
			for piece in blockers {
				self.add_edge(
					waiter.clone(),
					piece_node(piece),
					WaitKind::Join,
					format!("join {join} waiting for {}", piece.holder),
				);
			}
		}
	}

	/// Record item-completion, ask, and join wait edges from a Work Queue item's `Work`.
	pub fn add_item_work(
		&mut self,
		doc: &Topology,
		queue: &str,
		item_id: &str,
		members: &BTreeSet<String>,
		work: &Work,
	) {
		self.item_work(Scope::default(), doc, queue, item_id, None, members, work);
	}

	/// [`Self::add_item_work`] for one item attempt in one Subnode of a
	/// Card-wide graph: every node is qualified with `subnode`, and every
	/// item-internal Participant with `attempt`.
	#[allow(clippy::too_many_arguments)] // The item's full identity, then its work.
	pub fn add_item_work_in_subnode(
		&mut self,
		subnode: Uuid,
		doc: &Topology,
		queue: &str,
		item_id: &str,
		attempt: u32,
		members: &BTreeSet<String>,
		work: &Work,
	) {
		self.item_work(
			Scope {
				subnode: Some(subnode),
			},
			doc,
			queue,
			item_id,
			Some(attempt),
			members,
			work,
		);
	}

	#[allow(clippy::too_many_arguments)] // The item's full identity, then its work.
	fn item_work(
		&mut self,
		scope: Scope,
		doc: &Topology,
		queue: &str,
		item_id: &str,
		attempt: Option<u32>,
		members: &BTreeSet<String>,
		work: &Work,
	) {
		let item_node = scope.queue_item(queue, item_id);
		let actor = |participant: &str| {
			if members.contains(participant) {
				scope.item_participant(queue, item_id, attempt, participant)
			} else {
				scope.team(participant)
			}
		};
		for member in members {
			if work.unfinished(member) {
				self.add_edge(
					item_node.clone(),
					scope.item_participant(queue, item_id, attempt, member),
					WaitKind::ItemCompletion,
					format!("item {queue}/{item_id} waiting on {member}"),
				);
			}
		}
		for piece in &work.pieces {
			if let Some(asker) = &piece.asker
				&& work.waiting.contains(asker)
			{
				let waiter = actor(asker);
				let blocker = actor(&piece.holder);
				let detail = format!("{queue}/{item_id}: {asker} waiting on {}", piece.holder);
				if let Some(req_id) = &piece.request_id {
					self.add_request_wait(waiter, req_id.clone(), blocker, detail);
				} else {
					self.add_edge(waiter, blocker, WaitKind::Ask, detail);
				}
			}
		}
		let edges = routes(doc);
		for (join, blockers) in work.join_blocker_pieces(&edges) {
			let waiter = actor(join);
			for piece in blockers {
				self.add_edge(
					waiter.clone(),
					actor(&piece.holder),
					WaitKind::Join,
					format!(
						"{queue}/{item_id}: join {join} waiting for {}",
						piece.holder
					),
				);
			}
		}
	}

	/// Query 1: one simple cycle per cyclic strongly connected component of
	/// committed work dependencies, in deterministic order. Conductor Request
	/// escalation and Conductor edges are never part of one, so a Conductor
	/// wait can never reach destructive cycle handling.
	pub fn find_actual_work_cycles(&self) -> Vec<WorkCycle> {
		let work: Vec<&WaitEdge> = self
			.edges
			.iter()
			.filter(|edge| edge.is_work_dependency())
			.collect();
		let mut node_set = BTreeSet::new();
		for edge in &work {
			node_set.insert(&edge.waiter);
			node_set.insert(&edge.blocker);
		}
		let nodes: Vec<&WaitNode> = node_set.into_iter().collect();
		let n = nodes.len();
		if n == 0 {
			return Vec::new();
		}
		let by_node: BTreeMap<&WaitNode, usize> = nodes
			.iter()
			.enumerate()
			.map(|(i, &node)| (node, i))
			.collect();
		let mut adj: Vec<Vec<(usize, &WaitEdge)>> = vec![Vec::new(); n];
		let mut rev: Vec<Vec<usize>> = vec![Vec::new(); n];
		for &edge in &work {
			let u = by_node[&edge.waiter];
			let v = by_node[&edge.blocker];
			adj[u].push((v, edge));
			rev[v].push(u);
		}
		for list in &mut adj {
			list.sort_by_key(|&(v, _)| v);
		}
		for list in &mut rev {
			list.sort_unstable();
		}

		// Iterative Kosaraju SCCs.
		let mut seen = vec![false; n];
		let mut order = Vec::with_capacity(n);
		for root in 0..n {
			let mut stack = vec![(root, false)];
			while let Some((u, done)) = stack.pop() {
				if done {
					order.push(u);
				} else if !seen[u] {
					seen[u] = true;
					stack.push((u, true));
					for &(v, _) in adj[u].iter().rev() {
						if !seen[v] {
							stack.push((v, false));
						}
					}
				}
			}
		}

		seen.fill(false);
		let mut sccs = Vec::new();
		for root in order.into_iter().rev() {
			if seen[root] {
				continue;
			}
			let mut group = Vec::new();
			let mut stack = vec![root];
			while let Some(u) = stack.pop() {
				if !seen[u] {
					seen[u] = true;
					group.push(u);
					for &v in &rev[u] {
						if !seen[v] {
							stack.push(v);
						}
					}
				}
			}
			group.sort_unstable();
			let cyclic = group.len() > 1 || adj[group[0]].iter().any(|&(v, _)| v == group[0]);
			if cyclic {
				sccs.push(group);
			}
		}
		sccs.sort_by_key(|group| group[0]);

		let mut cycles = Vec::with_capacity(sccs.len());
		for group in sccs {
			let group_set: BTreeSet<usize> = group.iter().copied().collect();
			let start = group[0];
			let mut parent: BTreeMap<usize, (usize, &WaitEdge)> = BTreeMap::new();
			let mut todo = VecDeque::new();
			let mut found: Option<(usize, &WaitEdge)> = None;
			for &(v, edge) in &adj[start] {
				if !group_set.contains(&v) {
					continue;
				}
				if v == start {
					found = Some((start, edge));
					break;
				}
				if let std::collections::btree_map::Entry::Vacant(slot) = parent.entry(v) {
					slot.insert((start, edge));
					todo.push_back(v);
				}
			}
			while found.is_none()
				&& let Some(u) = todo.pop_front()
			{
				for &(v, edge) in &adj[u] {
					if !group_set.contains(&v) {
						continue;
					}
					if v == start {
						found = Some((u, edge));
						break;
					}
					if let std::collections::btree_map::Entry::Vacant(slot) = parent.entry(v) {
						slot.insert((u, edge));
						todo.push_back(v);
					}
				}
			}
			if let Some((mut cur, closing_edge)) = found {
				let mut cycle = vec![closing_edge.clone()];
				while cur != start {
					let (prev, edge) = parent[&cur];
					cycle.push(edge.clone());
					cur = prev;
				}
				cycle.reverse();
				cycles.push(WorkCycle(cycle));
			}
		}
		cycles
	}

	/// Query 2: whether the Conductor waiting on `awaits` would close a cycle
	/// through committed edges, such as a Participant waiting on the
	/// Conductor's decision. It borrows the graph and never adds the
	/// hypothetical edges to it. The first cycle found, in `awaits` order,
	/// starts with the hypothetical edge.
	pub fn check_hypothetical_conductor_wait(
		&self,
		awaits: &[WaitNode],
	) -> Option<HypotheticalCycle> {
		awaits.iter().find_map(|target| {
			let proposed = WaitEdge {
				waiter: WaitNode::Conductor,
				blocker: target.clone(),
				kind: WaitKind::DownstreamResult,
				detail: format!("the Conductor would wait on {}", target.label()),
			};
			self.would_close_cycle(proposed).map(HypotheticalCycle)
		})
	}

	/// Check whether adding `proposed` would close a wait cycle, returning the
	/// resulting cycle path starting with `proposed` if so.
	pub fn would_close_cycle(&self, proposed: WaitEdge) -> Option<Vec<WaitEdge>> {
		if proposed.waiter == proposed.blocker {
			return Some(vec![proposed]);
		}
		let mut parent: BTreeMap<&WaitNode, (&WaitNode, &WaitEdge)> = BTreeMap::new();
		let mut visited: BTreeSet<&WaitNode> = BTreeSet::from([&proposed.blocker]);
		let mut todo = VecDeque::from([&proposed.blocker]);
		while let Some(cur) = todo.pop_front() {
			for edge in self.edges.iter().filter(|e| &e.waiter == cur) {
				if edge.blocker == proposed.waiter {
					let mut suffix = vec![edge.clone()];
					let mut back = cur;
					while back != &proposed.blocker {
						let (prev, prev_edge) = parent[back];
						suffix.push(prev_edge.clone());
						back = prev;
					}
					suffix.reverse();
					let mut cycle = Vec::with_capacity(1 + suffix.len());
					cycle.push(proposed);
					cycle.extend(suffix);
					return Some(cycle);
				}
				if visited.insert(&edge.blocker) {
					parent.insert(&edge.blocker, (cur, edge));
					todo.push_back(&edge.blocker);
				}
			}
		}
		None
	}
}

/// Format a wait cycle into a concise human-readable wait path.
pub fn format_cycle(cycle: &[WaitEdge]) -> String {
	let Some(first) = cycle.first() else {
		return String::new();
	};
	let mut out = first.waiter.label();
	for edge in cycle {
		out.push_str(&format!(
			" --[{}]--> {}",
			edge.kind.label(),
			edge.blocker.label()
		));
	}
	out
}

/// Identify all `(queue, item_id)` pairs involved in any detected work cycle.
/// The input of destructive cycle handling, so it takes only [`WorkCycle`]s.
pub fn affected_items(cycles: &[WorkCycle]) -> BTreeSet<(String, String)> {
	cycles.iter().flat_map(|cycle| path_items(cycle)).collect()
}

fn path_items(path: &[WaitEdge]) -> BTreeSet<(String, String)> {
	path.iter()
		.flat_map(|edge| [&edge.waiter, &edge.blocker])
		.filter_map(WaitNode::queue_item_key)
		.collect()
}

#[cfg(test)]
mod tests;
