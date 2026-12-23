//! Checks on the written relations. A board or notes Thread uses one
//! intermediate vertex so a large Thread never builds a quadratic edge list.
use super::{
	document::*,
	team::queued_slots,
	validation::{Check, Rule, ValidationMode},
};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

type Graph = Vec<Vec<usize>>;

fn reached(graph: &Graph, starts: impl IntoIterator<Item = usize>) -> Vec<bool> {
	let mut seen = vec![false; graph.len()];
	let mut stack: Vec<_> = starts.into_iter().collect();
	while let Some(v) = stack.pop() {
		if !seen[v] {
			seen[v] = true;
			stack.extend(&graph[v]);
		}
	}
	seen
}

fn reverse(graph: &Graph) -> Graph {
	let mut reverse = vec![vec![]; graph.len()];
	for (a, edges) in graph.iter().enumerate() {
		for &b in edges {
			reverse[b].push(a);
		}
	}
	reverse
}

// Iterative Kosaraju: report every cyclic component, and do not blame the
// acyclic Participants downstream of it. A long chain uses no call stack.
fn components(graph: &Graph) -> Vec<Vec<usize>> {
	let mut groups = vec![];
	let mut seen = vec![false; graph.len()];
	let mut order = Vec::new();
	for root in 0..graph.len() {
		let mut stack = vec![(root, false)];
		while let Some((v, done)) = stack.pop() {
			if done {
				order.push(v);
			} else if !seen[v] {
				seen[v] = true;
				stack.push((v, true));
				stack.extend(graph[v].iter().map(|&n| (n, false)));
			}
		}
	}
	let back = reverse(graph);
	seen.fill(false);
	for root in order.into_iter().rev() {
		if seen[root] {
			continue;
		}
		let mut stack = vec![root];
		let mut group = Vec::new();
		while let Some(v) = stack.pop() {
			if !seen[v] {
				seen[v] = true;
				group.push(v);
				stack.extend(&back[v]);
			}
		}
		groups.push(group);
	}
	groups
}

fn cyclic_components(graph: &Graph) -> impl Iterator<Item = Vec<usize>> {
	components(graph)
		.into_iter()
		.filter(|group| group.len() > 1 || graph[group[0]].contains(&group[0]))
}

fn cycles(
	mut forward: Graph,
	asks: &[([&str; 2], String, bool)],
	ids: &BTreeMap<&str, usize>,
	doc: &Topology,
	c: &mut Check<'_>,
) {
	let mut undeclared = false;
	for group in cyclic_components(&forward) {
		undeclared = true;
		let names: Vec<_> = group.iter().map(|&i| doc.participants[i].id()).collect();
		c.error(
			Rule::Cycles,
			"undeclared_cycle",
			format!("/participants/{}", group[0]),
			format!(
				"Work can cycle among {names:?}. Declare the pass pair that closes the cycle in the Thread's `back`."
			),
		);
	}
	if undeclared || !asks.iter().any(|(_, _, repeatable)| *repeatable) {
		return;
	}
	for &(pair, _, repeatable) in asks {
		if repeatable {
			let [a, b] = pair;
			forward[ids[a]].push(ids[b]);
		}
	}
	for group in cyclic_components(&forward) {
		let names: Vec<_> = group.iter().map(|&i| doc.participants[i].id()).collect();
		c.error(
			Rule::Cycles,
			"recursive_ask",
			format!("/participants/{}", group[0]),
			format!("Asks can start fresh work indefinitely among {names:?}. Remove the ask pairs that close this cycle."),
		);
	}
}

pub(super) fn check(doc: &Topology, c: &mut Check<'_>) {
	let n = doc.participants.len();
	let ids: BTreeMap<_, _> = doc
		.participants
		.iter()
		.enumerate()
		.map(|(i, p)| (p.id(), i))
		.collect();
	let lookup = |s: &String| ids.get(s.as_str()).copied();
	let exits: BTreeSet<_> = doc.exit_points.iter().filter_map(lookup).collect();
	let entries: Vec<_> = doc.entry_points.iter().filter_map(lookup).collect();
	let mut pass = vec![vec![]; n];
	let mut work = vec![vec![]; n];
	let mut forward = Vec::new();
	let mut backs = Vec::new();
	let mut asks = Vec::new();
	let mut controlled = BTreeSet::new();
	let mut fixed = Vec::new();
	let mut unbounded = Vec::new();
	let mut acyclic = vec![vec![]; n];
	let mut ext_pass_targets: BTreeMap<usize, BTreeSet<usize>> = BTreeMap::new();
	let mut notes = vec![vec![]; n + doc.threads.len()];
	let mut board_edges = Vec::new();
	for (i, t) in doc.threads.iter().enumerate() {
		let path = format!("/threads/{i}");
		let members: BTreeSet<_> = t.participants.iter().collect();
		let writers: BTreeSet<_> = t.writers.iter().collect();
		let board = t.is_board();
		if board {
			if members.len() < 3 {
				c.error(
					Rule::Boards,
					"board_size",
					format!("{path}/participants"),
					"Give a board at least three distinct Participants, or omit wake on a two-party Thread.",
				);
			}
			if writers.is_empty() {
				c.error(
					Rule::Boards,
					"board_writers",
					format!("{path}/writers"),
					"Name at least one board Participant who may write.",
				);
			}
			match &t.wake {
				None => c.error(
					Rule::Boards,
					"board_wake",
					format!("{path}/wake"),
					"Choose named, all, or a moderator for the board's wake mode.",
				),
				Some(Wake::All) if members.len() > 8 => c.error(
					Rule::Boards,
					"wake_all_limit",
					format!("{path}/wake"),
					"Use named or a moderator when a board has more than eight Participants.",
				),
				Some(Wake::Moderator(id)) if !members.contains(id) || !writers.contains(id) => c
					.error(
						Rule::Boards,
						"board_moderator",
						format!("{path}/wake/moderator"),
						"Choose a board Participant listed among its writers.",
					),
				_ => {}
			}
		}
		for (j, p) in t.participants.iter().enumerate() {
			if members.len() != 2 && c.kinds.get(p.as_str()) == Some(&ParticipantKind::Node) {
				c.error(
					Rule::PeopleAndNodes,
					"node_thread",
					format!("{path}/participants/{j}"),
					"Place another Node in a two-party Thread.",
				);
			}
			if let Some(v) = lookup(p) {
				notes[n + i].push(v);
				if board {
					board_edges.push((n + i, v));
				}
			}
		}
		for p in &writers {
			if members.contains(p)
				&& let Some(v) = lookup(p)
			{
				notes[v].push(n + i);
				if board {
					board_edges.push((v, n + i));
				}
			}
		}
		let back_by_pair: BTreeMap<_, _> = t
			.back
			.iter()
			.enumerate()
			.map(|(j, back)| (&back.pair, (j, back)))
			.collect();
		let ask_pairs: BTreeSet<_> = t.ask.iter().map(|[a, b]| (a, b)).collect();
		for (key, pairs) in [("ask", &t.ask), ("pass", &t.pass)] {
			for (j, [from, to]) in pairs.iter().enumerate() {
				let p = format!("{path}/{key}/{j}");
				if members.contains(from)
					&& !writers.contains(from)
					&& matches!(
						c.kinds.get(from.as_str()),
						Some(ParticipantKind::Agent | ParticipantKind::ExternalAgent)
					) {
					c.error(Rule::Authority, "writer_required", format!("{p}/0"),
						format!("{from} cannot {key} on this Thread. Choose a writer as the sender or request writing rights."));
				}
				if c.kinds.get(from.as_str()) == Some(&ParticipantKind::Node) {
					c.error(
						Rule::PeopleAndNodes,
						"node_giver",
						format!("{p}/0"),
						"Remove this outgoing work pair. Another Node can only receive work.",
					);
				}
				if c.kinds.get(to.as_str()) == Some(&ParticipantKind::Person) {
					c.error(
						Rule::PeopleAndNodes,
						"person_receiver",
						format!("{p}/1"),
						"Send this person a question or approval as a note. Choose an Agent or Node for work.",
					);
				}
				if c.mode == ValidationMode::Admission
					&& key == "ask" && c.kinds.get(from.as_str())
					== Some(&ParticipantKind::ExternalAgent)
				{
					c.error(
						Rule::PeopleAndNodes,
						"external_agent_ask",
						format!("{p}/0"),
						format!(
							"{from:?} is an External Agent and cannot send outgoing ask requests. Let another Participant ask it instead."
						),
					);
				}
				if let (Some(a), Some(b)) = (lookup(from), lookup(to)) {
					if key == "pass" {
						pass[a].push(b);
						if c.mode == ValidationMode::Admission
							&& doc.participants[a].kind() == ParticipantKind::ExternalAgent
						{
							let targets = ext_pass_targets.entry(a).or_default();
							if targets.insert(b) && targets.len() > 1 {
								c.error(
									Rule::SimplePassing,
									"external_agent_branching_pass",
									format!("{p}/1"),
									format!(
										"{from:?} is an External Agent and may declare at most one unconditional outgoing pass target."
									),
								);
							}
						}
						if doc.participants[b].kind() == ParticipantKind::Node
							&& !exits.contains(&b)
						{
							c.error(
								Rule::PeopleAndNodes,
								"node_pass_target",
								format!("{p}/1"),
								"Make this Node an Exit Point or ask it for a result.",
							);
						}
					}
					let pair = [from.as_str(), to.as_str()];
					if key == "pass" {
						if let Some((index, back)) = back_by_pair.get(&pairs[j]) {
							if c.mode == ValidationMode::Admission
								&& doc.participants[a].kind() == ParticipantKind::ExternalAgent
							{
								c.error(
									Rule::Cycles,
									"external_agent_back_pass",
									format!("{path}/back/{index}"),
									format!(
										"{from:?} is an External Agent and cannot own a Back Pass or loop choice."
									),
								);
							}
							backs.push(pair);
							if back.control() == LoopControl::BreakContinue {
								controlled.insert((i, *index, a));
							} else {
								fixed.push((i, *index, a));
							}
							if back.rounds.is_none() {
								unbounded.push((a, b, format!("{path}/back/{index}")));
							}
						} else {
							acyclic[a].push(b);
							forward.push(pair);
						}
					} else {
						let peer = board || ask_pairs.contains(&(to, from));
						asks.push((pair, p, !peer));
					}
					work[a].push(b);
				}
			}
		}
	}
	let holders: BTreeSet<_> = controlled.iter().map(|&(_, _, id)| id).collect();
	for (thread, back, from) in fixed {
		if holders.contains(&from) {
			let holder = doc.participants[from].id();
			c.error(Rule::SimplePassing,"mixed_back_controls",format!("/threads/{thread}/back/{back}"),
				format!("Neither continue nor break can take this fixed Back Pass. Use the same control for every Back Pass from {holder}."));
		}
	}
	for (thread, back, from) in controlled {
		if acyclic[from].is_empty() && !exits.contains(&from) {
			let holder = doc.participants[from].id();
			c.error(
				Rule::Cycles,
				"no_break_route",
				format!("/threads/{thread}/back/{back}"),
				format!(
					"{holder} closes a break/continue loop but has nowhere to go on break. Give it a pass pair that is not a Back Pass, or make it an Exit Point."
				),
			);
		}
	}
	cycles(acyclic, &asks, &ids, doc, c);
	ask_returns(doc, &forward, &backs, &asks, &ids, c);
	ask_joins(
		doc,
		forward.into_iter(),
		backs.into_iter(),
		asks.iter().map(|(pair, path, _)| (*pair, path.as_str())),
		c,
	);
	work.resize_with(notes.len(), Vec::new);
	for (a, b) in board_edges {
		work[a].push(b);
	}
	let working = reached(&work, entries.iter().copied());
	let notified = reached(
		&notes,
		(0..n).filter(|&i| {
			working[i]
				&& matches!(
					doc.participants[i].kind(),
					ParticipantKind::Agent | ParticipantKind::ExternalAgent
				)
		}),
	);
	let carriers = reached(&pass, entries);
	let can_return = reached(&reverse(&pass), exits);
	check_break_paths(&pass, &unbounded, &can_return, c);
	for (i, p) in doc.participants.iter().enumerate() {
		let person = p.kind() == ParticipantKind::Person;
		if !(if person { notified[i] } else { working[i] }) {
			let repair = if person {
				"Connect this person by notes from a reachable Agent."
			} else {
				"Connect this Participant by work from an Entry Point."
			};
			c.error(
				Rule::Reachability,
				"unreachable",
				format!("/participants/{i}"),
				repair,
			);
		}
		if carriers[i] && !can_return[i] {
			c.error(Rule::Carriers,"stranded_carrier",format!("/participants/{i}"),"This carrier cannot return the hand-over. Make it an Exit Point or give it a pass path to one.");
		}
	}
	check_closed_queues(doc, c);
}

fn check_break_paths(
	pass: &Graph,
	unbounded: &[(usize, usize, String)],
	can_return: &[bool],
	c: &mut Check<'_>,
) {
	if unbounded.is_empty() {
		return;
	}
	let groups = components(pass);
	let mut component = vec![0; pass.len()];
	for (i, group) in groups.iter().enumerate() {
		for &member in group {
			component[member] = i;
		}
	}
	let mut can_break = vec![false; groups.len()];
	for (from, edges) in pass.iter().enumerate() {
		for &to in edges {
			if component[from] != component[to] && can_return[to] {
				can_break[component[from]] = true;
			}
		}
	}
	for (from, to, path) in unbounded {
		if component[*from] == component[*to] && !can_break[component[*from]] {
			c.error(
				Rule::Cycles,
				"no_break_path",
				path,
				"Give this cycle a pass to a Participant outside it that can reach an Exit Point.",
			);
		}
	}
}

/// Every Work Queue body must be a closed subgraph: external threads may only
/// enter through its entry points and leave through its exit points, no ask may
/// enter from outside, and no board may span across a queue boundary (ADR 0193, ADR 0209).
fn check_closed_queues(doc: &Topology, c: &mut Check<'_>) {
	let entry_points: BTreeSet<&str> = doc.entry_points.iter().map(String::as_str).collect();
	for (i, q) in queued_slots(doc).into_iter().enumerate() {
		if q.entries.is_empty() || q.exits.is_empty() {
			c.error(
				Rule::WorkQueues,
				"empty_queue_interface",
				format!("/load_balancing/{i}/members"),
				format!(
					"Work Queue {:?} must receive a pass from outside and pass to a Participant outside.",
					q.queue
				),
			);
		} else {
			for (ep_idx, ep) in doc.entry_points.iter().enumerate() {
				if q.members.contains(ep.as_str()) && !q.entries.contains(ep.as_str()) {
					c.error(
						Rule::WorkQueues,
						"queue_boundary_entry",
						format!("/entry_points/{ep_idx}"),
						format!(
							"Topology entry point {ep:?} is inside Work Queue {:?} but is not one of its entry points {:?}.",
							q.queue, q.entries
						),
					);
				}
			}
			if doc.load_balancing[i].source.is_some()
				&& !q.entries.iter().any(|e| entry_points.contains(e.as_str()))
			{
				c.error(
					Rule::WorkQueues,
					"queue_source_no_entry",
					format!("/load_balancing/{i}/source"),
					format!(
						"Work Queue {:?} declares a `source` but none of its entry points {:?} are listed in `entry_points`.",
						q.queue, q.entries
					),
				);
			}
		}
		for (t_idx, t) in doc.threads.iter().enumerate() {
			let has_in = t
				.participants
				.iter()
				.any(|p| q.members.contains(p.as_str()));
			let has_out = t
				.participants
				.iter()
				.any(|p| !q.members.contains(p.as_str()));
			if !(has_in && has_out) {
				continue;
			}
			let path = format!("/threads/{t_idx}");
			if t.participants.len() >= 3 || t.wake.is_some() {
				c.error(
					Rule::WorkQueues,
					"queue_boundary_board",
					path.clone(),
					format!(
						"Thread {:?} is a board crossing Work Queue {:?}. Keep boards strictly inside or outside a Work Queue.",
						t.id, q.queue
					),
				);
			}
			for (kind, pairs) in [("ask", &t.ask), ("pass", &t.pass)] {
				for (j, [from, to]) in pairs.iter().enumerate() {
					let from_in = q.members.contains(from.as_str());
					let to_in = q.members.contains(to.as_str());
					if kind == "ask" && !from_in && to_in {
						c.error(
							Rule::WorkQueues,
							"queue_incoming_ask",
							format!("{path}/ask/{j}"),
							format!(
								"{from:?} cannot ask {to:?} inside Work Queue {:?}: the target Participant alone cannot identify an item. Use a pass pair or `queue_enqueue` to submit new work.",
								q.queue
							),
						);
					}
					if c.mode == ValidationMode::Admission
						&& kind == "pass" && !from_in
						&& to_in && c.kinds.get(from.as_str())
						== Some(&ParticipantKind::ExternalAgent)
					{
						c.error(
							Rule::WorkQueues,
							"external_agent_queue_producer",
							format!("{path}/pass/{j}/0"),
							format!(
								"{from:?} is an External Agent and cannot enqueue or pass work into Work Queue {:?}.",
								q.queue
							),
						);
					}
					if !from_in && to_in && !q.entries.contains(to.as_str()) {
						c.error(
							Rule::WorkQueues,
							"queue_boundary_entry",
							format!("{path}/{kind}/{j}/1"),
							format!(
								"External work entering Work Queue {:?} must target its entry points {:?}.",
								q.queue, q.entries
							),
						);
					}
					if from_in && !to_in && !q.exits.contains(from.as_str()) {
						c.error(
							Rule::WorkQueues,
							"queue_boundary_exit",
							format!("{path}/{kind}/{j}/0"),
							format!(
								"Work leaving Work Queue {:?} must originate from its exit points {:?}.",
								q.queue, q.exits
							),
						);
					}
				}
			}
		}
	}
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Hop {
	Pass,
	Back,
	Ask,
}
type Steps = Vec<BTreeSet<(usize, Hop)>>;

struct Paths {
	start: usize,
	parents: Vec<Option<(usize, Hop)>>,
}
impl Paths {
	/// Breadth-first predecessors for nonempty paths, including paths
	/// back to the starting vertex. Each receiver needs only one search.
	fn from(start: usize, graph: &Steps) -> Self {
		let mut parents = vec![None; graph.len()];
		let mut todo = VecDeque::from([start]);
		while let Some(at) = todo.pop_front() {
			for &(next, kind) in &graph[at] {
				if parents[next].is_none() {
					parents[next] = Some((at, kind));
					if next != start {
						todo.push_back(next);
					}
				}
			}
		}
		Self { start, parents }
	}
	fn path(&self, mut to: usize) -> Option<Vec<(usize, Hop, usize)>> {
		let mut steps = Vec::new();
		loop {
			let (from, kind) = self.parents[to]?;
			steps.push((from, kind, to));
			if from == self.start {
				break;
			}
			to = from;
		}
		steps.reverse();
		Some(steps)
	}
}

/// Each ask starts a fresh ticket with its own round allowances. A ticket
/// may neither pass to its asker nor start a repeatable series of ordinary
/// asks through a declared back pair.
pub(super) fn ask_returns(
	doc: &Topology,
	forward: &[[&str; 2]],
	backs: &[[&str; 2]],
	declared_asks: &[([&str; 2], String, bool)],
	ids: &BTreeMap<&str, usize>,
	c: &mut Check<'_>,
) {
	let mut passes = vec![BTreeSet::new(); doc.participants.len()];
	for (pairs, kind) in [(forward, Hop::Pass), (backs, Hop::Back)] {
		for &[from, to] in pairs {
			passes[ids[from]].insert((ids[to], kind));
		}
	}
	let mut ordinary = passes.clone();
	let mut asks = BTreeMap::<usize, BTreeSet<(usize, &str, bool)>>::new();
	for &([from, to], ref path, repeatable) in declared_asks {
		let (a, b) = (ids[from], ids[to]);
		asks.entry(b).or_default().insert((a, path, repeatable));
		if repeatable {
			ordinary[a].insert((b, Hop::Ask));
		}
	}
	for (y, askers) in asks {
		let pass_paths = (!passes[y].is_empty()).then(|| Paths::from(y, &passes));
		let mixed = (!backs.is_empty() && !ordinary[y].is_empty() && askers.iter().any(|a| a.2))
			.then(|| Paths::from(y, &ordinary));
		let asked = doc.participants[y].id();
		for (x, source, repeatable) in askers {
			let asker = doc.participants[x].id();
			if let Some(steps) = pass_paths.as_ref().and_then(|p| p.path(x)) {
				let route = std::iter::once(asked)
					.chain(steps.iter().map(|&(_, _, to)| doc.participants[to].id()))
					.collect::<Vec<_>>()
					.join(" → ");
				c.error(Rule::Carriers,"ask_passes_to_asker",source,format!("{asker:?} asks {asked:?}, whose piece can pass back along {route}. Remove the ask pair or take {asked:?} off the pass path back to {asker:?}."));
			} else if repeatable
				&& let Some(steps) = mixed.as_ref().and_then(|p| p.path(x))
				&& steps.iter().any(|s| s.1 == Hop::Back)
			{
				let mut route = asked.to_owned();
				for (_, kind, to) in steps {
					route.push_str(match kind {
						Hop::Ask => " asks ",
						Hop::Pass => " passes to ",
						Hop::Back => " passes back to ",
					});
					route.push_str(doc.participants[to].id());
				}
				c.error(Rule::Carriers,"recursive_round_ask",source,format!("{asker:?} asks {asked:?}; {route}, which can repeat the outstanding ask with fresh rounds. Remove the ask or break this route before it returns to {asker:?}."));
			}
		}
	}
}

/// Downstream vertices (0..n) follow work that must finish to answer an ask.
/// Upstream vertices (n..2n) trace a held piece backwards along ordinary
/// passes. A join waits for its upstream holders, and an asker holds its
/// piece until its downstream work returns. A cycle crossing an ask is a
/// circular wait, including a wait through intermediate asks or other joins.
pub(super) fn ask_joins<'a>(
	doc: &Topology,
	pass: impl Iterator<Item = [&'a str; 2]>,
	backs: impl Iterator<Item = [&'a str; 2]>,
	asks: impl Iterator<Item = ([&'a str; 2], &'a str)>,
	c: &mut Check<'_>,
) {
	let n = doc.participants.len();
	let ids: BTreeMap<_, _> = doc
		.participants
		.iter()
		.enumerate()
		.map(|(i, p)| (p.id(), i))
		.collect();
	let endpoints = |[x, y]: [&str; 2]| Some((*ids.get(x)?, *ids.get(y)?));
	let pass: BTreeSet<_> = pass.filter_map(endpoints).collect();
	let mut forward = vec![vec![]; n];
	for (a, b) in pass {
		forward[a].push(b);
	}
	let upstream = reverse(&forward);
	if upstream.iter().all(|parents| parents.len() < 2) {
		return;
	}
	let mut waits = vec![vec![]; 2 * n];
	for (j, parents) in upstream.iter().enumerate() {
		for &p in parents {
			waits[p].push(j);
			waits[n + j].push(n + p);
			if parents.len() >= 2 {
				waits[j].push(n + p);
			}
		}
	}
	let asks: BTreeSet<_> = asks
		.filter_map(|(p, path)| endpoints(p).map(|(a, b)| (a, b, path)))
		.collect();
	for &(a, b, _) in &asks {
		waits[a].push(b);
		waits[n + a].push(b);
	}
	let mut reported = BTreeSet::new();
	let backs: BTreeSet<_> = backs.filter_map(endpoints).collect();
	// Preserve the existing no-back clause and diagnostics. A newly asked
	// ticket can also travel downstream through a back pair to a blocked
	// join. The join still waits only for live *forward* predecessors.
	for include_backs in [false, true] {
		let (code, qualifier) = if include_backs {
			if backs.is_empty() {
				break;
			}
			for &(a, b) in &backs {
				waits[a].push(b);
			}
			("ask_round_join_stall", "round-enabled work at ")
		} else {
			("ask_join_stall", "")
		};
		let mut component = vec![0; 2 * n];
		for (i, group) in components(&waits).into_iter().enumerate() {
			for node in group {
				component[node] = i;
			}
		}
		for &(a, b, path) in &asks {
			if component[n + a] != component[b] {
				continue;
			}
			let downstream = reached(&forward, forward[a].iter().copied());
			for (j, parents) in upstream.iter().enumerate() {
				if parents.len() >= 2
					&& downstream[j]
					&& component[j] == component[b]
					&& reported.insert((a, b, path, j))
				{
					let x = doc.participants[a].id();
					let y = doc.participants[b].id();
					let join = doc.participants[j].id();
					c.error(Rule::Carriers,code,path,format!("{x:?} asks {y:?} while {qualifier}join {join:?} depends on work held by {x:?}. Let {y:?} return its result to {x:?} itself before the join, or remove the ask pair."));
				}
			}
		}
	}
}
