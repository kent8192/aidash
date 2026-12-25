//! Cross-boundary wait-graph deadlock detection for teams, Work Queue items,
//! shared-expert requests, joins, and Task Plan dependencies (ADR 0209).
use super::{Piece, Topology, Work, queued_slots, routes};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WaitNode {
	/// A persistent Participant in the parent team.
	TeamParticipant { participant: String },
	/// A Participant working inside a specific Work Queue item.
	ItemParticipant {
		queue: String,
		item_id: String,
		participant: String,
	},
	/// A Work Queue item waiting for its internal work to settle.
	QueueItem { queue: String, item_id: String },
	/// An outstanding cross-boundary or shared-expert request.
	Request { request_id: String },
	/// A Task Plan entry waiting on dependencies or its team.
	Task { task_id: String },
}

impl WaitNode {
	pub fn label(&self) -> String {
		match self {
			Self::TeamParticipant { participant } => format!("participant {participant}"),
			Self::ItemParticipant {
				queue,
				item_id,
				participant,
			} => format!("item {queue}/{item_id} participant {participant}"),
			Self::QueueItem { queue, item_id } => format!("item {queue}/{item_id}"),
			Self::Request { request_id } => format!("request {request_id}"),
			Self::Task { task_id } => format!("task {task_id}"),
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
}

impl WaitKind {
	pub fn label(self) -> &'static str {
		match self {
			Self::Ask => "ask",
			Self::Join => "join",
			Self::DownstreamResult => "downstream_result",
			Self::ItemCompletion => "item_completion",
			Self::TaskDependency => "task_dependency",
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

/// Who owns making the next step of progress for a node in [`WaitGraph`] (ADR 0227 §5).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProgressOwner {
	/// Active execution, bounded wait/retry, or unclaimed runnable work owns progress.
	AutoProgressing,
	/// At least one eligible resolver can act on an open Intervention or decision.
	Resolver {
		resolvers: Vec<crate::intervention::Resolver>,
	},
	/// No automatic progress condition and no eligible resolver exists.
	Unowned { reason: String },
}

impl ProgressOwner {
	pub fn is_owned(&self) -> bool {
		match self {
			Self::AutoProgressing => true,
			Self::Resolver { resolvers } => !resolvers.is_empty(),
			Self::Unowned { .. } => false,
		}
	}

	pub fn unowned_reason(&self) -> Option<&str> {
		match self {
			Self::AutoProgressing => None,
			Self::Resolver { resolvers } if resolvers.is_empty() => {
				Some("Intervention has no eligible resolver")
			}
			Self::Resolver { .. } => None,
			Self::Unowned { reason } => Some(reason.as_str()),
		}
	}
}

/// A non-cyclic wait whose terminal node has no automatic progress or resolver.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnownedWait {
	pub terminal: WaitNode,
	pub waiters: Vec<WaitNode>,
	pub path: Vec<WaitEdge>,
	pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WaitGraph {
	edges: Vec<WaitEdge>,
	owners: BTreeMap<WaitNode, ProgressOwner>,
}

impl WaitGraph {
	pub fn edges(&self) -> &[WaitEdge] {
		&self.edges
	}

	pub fn set_owner(&mut self, node: WaitNode, owner: ProgressOwner) {
		self.owners.insert(node, owner);
	}

	pub fn owner(&self, node: &WaitNode) -> Option<&ProgressOwner> {
		self.owners.get(node)
	}

	pub fn owners(&self) -> &BTreeMap<WaitNode, ProgressOwner> {
		&self.owners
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

	pub fn add_request_wait(
		&mut self,
		waiter: WaitNode,
		request_id: impl Into<String>,
		responder: WaitNode,
		detail: impl Into<String>,
	) {
		let request_id = request_id.into();
		let detail = detail.into();
		let req_node = WaitNode::Request {
			request_id: request_id.clone(),
		};
		self.add_edge(waiter, req_node.clone(), WaitKind::Ask, detail.clone());
		self.add_edge(req_node, responder, WaitKind::Ask, detail);
	}

	/// Record ask and join wait edges from the parent team's `Work`, linking
	/// any pieces bound to a queue item (`queue_item: Some(...)`) to `WaitNode::QueueItem`.
	pub fn add_team_work(&mut self, doc: &Topology, work: &Work) {
		let queue_by_member: BTreeMap<String, String> = queued_slots(doc)
			.into_iter()
			.flat_map(|slot| {
				let queue = slot.queue;
				slot.members.into_iter().map(move |m| (m, queue.clone()))
			})
			.collect();
		let piece_node =
			|piece: &Piece| match (&piece.queue_item, queue_by_member.get(&piece.holder)) {
				(Some(item_id), Some(queue)) => WaitNode::QueueItem {
					queue: queue.clone(),
					item_id: item_id.clone(),
				},
				_ => WaitNode::TeamParticipant {
					participant: piece.holder.clone(),
				},
			};
		for piece in &work.pieces {
			if let Some(asker) = &piece.asker
				&& work.waiting.contains(asker)
			{
				let waiter = WaitNode::TeamParticipant {
					participant: asker.clone(),
				};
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
			let waiter = WaitNode::TeamParticipant {
				participant: join.to_owned(),
			};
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
		let item_node = WaitNode::QueueItem {
			queue: queue.to_owned(),
			item_id: item_id.to_owned(),
		};
		let actor = |participant: &str| {
			if members.contains(participant) {
				WaitNode::ItemParticipant {
					queue: queue.to_owned(),
					item_id: item_id.to_owned(),
					participant: participant.to_owned(),
				}
			} else {
				WaitNode::TeamParticipant {
					participant: participant.to_owned(),
				}
			}
		};
		for member in members {
			if work.unfinished(member) {
				self.add_edge(
					item_node.clone(),
					WaitNode::ItemParticipant {
						queue: queue.to_owned(),
						item_id: item_id.to_owned(),
						participant: member.clone(),
					},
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

	/// Return one simple cycle per cyclic strongly connected component in deterministic order.
	pub fn find_cycles(&self) -> Vec<Vec<WaitEdge>> {
		let mut node_set = BTreeSet::new();
		for edge in &self.edges {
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
		for edge in &self.edges {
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
				cycles.push(cycle);
			}
		}
		cycles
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

	/// Return every non-cyclic wait whose terminal node has no automatic progress
	/// and no eligible resolver (ADR 0227 §5).
	pub fn find_unowned_waits(&self) -> Vec<UnownedWait> {
		let cyclic: BTreeSet<WaitNode> = self
			.find_cycles()
			.into_iter()
			.flatten()
			.flat_map(|edge| [edge.waiter, edge.blocker])
			.collect();
		let mut outgoing: BTreeMap<&WaitNode, Vec<&WaitEdge>> = BTreeMap::new();
		let mut incoming: BTreeMap<&WaitNode, Vec<&WaitEdge>> = BTreeMap::new();
		let mut all_nodes: BTreeSet<&WaitNode> = BTreeSet::new();
		for edge in &self.edges {
			all_nodes.insert(&edge.waiter);
			all_nodes.insert(&edge.blocker);
			outgoing.entry(&edge.waiter).or_default().push(edge);
			incoming.entry(&edge.blocker).or_default().push(edge);
		}
		for node in self.owners.keys() {
			all_nodes.insert(node);
		}
		for list in incoming.values_mut() {
			list.sort_by(|a, b| a.waiter.cmp(&b.waiter));
		}

		let mut unowned = Vec::new();
		for node in all_nodes {
			if cyclic.contains(node) {
				continue;
			}
			let has_out = outgoing.get(node).is_some_and(|edges| !edges.is_empty());
			if has_out {
				continue;
			}
			let has_in = incoming.get(node).is_some_and(|edges| !edges.is_empty());
			let reason = match self.owners.get(node) {
				Some(owner) => match owner.unowned_reason() {
					Some(reason) => reason.to_owned(),
					None => continue,
				},
				None if has_in => "no registered progress owner".to_owned(),
				None => continue,
			};
			// Collect transitive waiters and one deterministic edge path to `node`.
			let mut waiters = BTreeSet::new();
			let mut next_hop: BTreeMap<&WaitNode, &WaitEdge> = BTreeMap::new();
			let mut queue = VecDeque::new();
			queue.push_back(node);
			while let Some(cur) = queue.pop_front() {
				if let Some(in_edges) = incoming.get(cur) {
					for edge in in_edges {
						if waiters.insert(edge.waiter.clone()) {
							next_hop.insert(&edge.waiter, edge);
							queue.push_back(&edge.waiter);
						}
					}
				}
			}
			let mut path = Vec::new();
			if let Some(start) = waiters.iter().next() {
				let mut cur = start;
				let mut guard = 0;
				while cur != node && guard <= waiters.len() {
					if let Some(edge) = next_hop.get(cur) {
						path.push((*edge).clone());
						cur = &edge.blocker;
						guard += 1;
					} else {
						break;
					}
				}
			}
			unowned.push(UnownedWait {
				terminal: node.clone(),
				waiters: waiters.into_iter().collect(),
				path,
				reason,
			});
		}
		unowned
	}
}

/// Format an unowned non-cyclic wait into a concise human-readable diagnostic.
pub fn format_unowned_wait(wait: &UnownedWait) -> String {
	if wait.path.is_empty() {
		return format!(
			"{} has no progress owner: {}",
			wait.terminal.label(),
			wait.reason
		);
	}
	let mut out = format_cycle(&wait.path);
	out.push_str(&format!(" (unowned: {})", wait.reason));
	out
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

/// Identify all `(queue, item_id)` pairs involved in any detected wait cycle.
pub fn affected_items(cycles: &[Vec<WaitEdge>]) -> BTreeSet<(String, String)> {
	let mut items = BTreeSet::new();
	for edge in cycles.iter().flatten() {
		for node in [&edge.waiter, &edge.blocker] {
			match node {
				WaitNode::QueueItem { queue, item_id }
				| WaitNode::ItemParticipant { queue, item_id, .. } => {
					items.insert((queue.clone(), item_id.clone()));
				}
				WaitNode::TeamParticipant { .. }
				| WaitNode::Request { .. }
				| WaitNode::Task { .. } => {}
			}
		}
	}
	items
}
