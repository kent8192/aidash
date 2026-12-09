//! A Thread retains each work edge's source through composition. Only its
//! structural signature participates in comparison with the written document.
use super::{Check, MAX_DOCUMENT_BYTES, Rule};
use crate::topology::{
	Board, Mesh, Operator, ParallelSpec, ParticipantKind, QueuedShape, Ring, Shape, StarSpoke,
	Thread, Topology, Tree, Wake,
};
use serde::Serialize;
use std::{
	collections::{BTreeMap, BTreeSet},
	rc::Rc,
};

type Names<'a> = BTreeSet<&'a str>;
pub(crate) type Endpoints<'a> = [&'a str; 2];

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) enum Traffic {
	Ask,
	Pass,
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) enum Class {
	Ordinary,
	RingStart(u64),
	Peer,
	Back(u64),
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub(crate) struct Edge<'a> {
	pub(crate) pair: Endpoints<'a>,
	pub(crate) traffic: Traffic,
	pub(crate) source: Rc<str>,
	pub(crate) via: Vec<Rc<str>>,
	pub(crate) class: Class,
}

#[derive(Clone, Default, Eq, PartialEq, Ord, PartialOrd, Serialize)]
struct Signature<'a> {
	participants: Names<'a>,
	writers: Names<'a>,
	ask: BTreeSet<Endpoints<'a>>,
	pass: BTreeSet<Endpoints<'a>>,
	#[serde(skip_serializing_if = "Option::is_none")]
	wake: Option<Wake>,
}
impl<'a> From<&'a Thread> for Signature<'a> {
	fn from(t: &'a Thread) -> Self {
		Self {
			participants: names(&t.participants),
			writers: names(&t.writers),
			ask: t
				.ask
				.iter()
				.map(|[a, b]| [a.as_str(), b.as_str()])
				.collect(),
			pass: t
				.pass
				.iter()
				.map(|[a, b]| [a.as_str(), b.as_str()])
				.collect(),
			wake: t.wake.clone(),
		}
	}
}

#[derive(Clone, Default)]
struct Wire<'a> {
	members: Names<'a>,
	writers: Names<'a>,
	wake: Option<Wake>,
	edges: BTreeSet<Edge<'a>>,
}
impl<'a> Wire<'a> {
	fn new(members: Names<'a>) -> Self {
		Self {
			writers: members.clone(),
			members,
			..Self::default()
		}
	}
	fn signature(&self) -> Signature<'a> {
		let mut s = Signature {
			participants: self.members.clone(),
			writers: self.writers.clone(),
			wake: self.wake.clone(),
			..Signature::default()
		};
		for edge in &self.edges {
			match edge.traffic {
				Traffic::Ask => s.ask.insert(edge.pair),
				Traffic::Pass => s.pass.insert(edge.pair),
			};
		}
		s
	}
}

#[derive(Clone, Debug)]
pub(crate) struct QueuedRegion<'a> {
	pub(crate) queue: &'a str,
	pub(crate) path: String,
	pub(crate) members: Names<'a>,
	pub(crate) entries: Names<'a>,
	pub(crate) exits: Names<'a>,
	pub(crate) upstream: Names<'a>,
}

#[derive(Default)]
pub(crate) struct Expansion<'a> {
	wires: Vec<Wire<'a>>,
	pub(crate) members: Names<'a>,
	pub(crate) replaced_slots: Names<'a>,
	pub(crate) entries: Names<'a>,
	pub(crate) exits: Names<'a>,
	// A declaration survives even when a substitution removes its only pair.
	rounds: BTreeMap<Rc<str>, u64>,
	pub(crate) queues: Vec<QueuedRegion<'a>>,
}

fn names(v: &[String]) -> Names<'_> {
	v.iter().map(String::as_str).collect()
}
impl<'a> Expansion<'a> {
	#[cfg(test)]
	pub(crate) fn round_sources(&self) -> impl Iterator<Item = &Rc<str>> {
		self.rounds.keys()
	}
	pub(crate) fn edges(&self) -> impl Iterator<Item = &Edge<'a>> {
		self.wires.iter().flat_map(|w| &w.edges)
	}
	fn absorb(&mut self, other: Self) {
		self.members.extend(other.members);
		self.replaced_slots.extend(other.replaced_slots);
		self.wires.extend(other.wires);
		self.rounds.extend(other.rounds);
		self.queues.extend(other.queues);
	}
	fn at(id: &'a str) -> Self {
		Self {
			members: [id].into(),
			entries: [id].into(),
			exits: [id].into(),
			..Self::default()
		}
	}
	#[cfg(test)]
	pub(crate) fn threads(&self) -> Vec<Thread> {
		self.wires
			.iter()
			.map(Wire::signature)
			.collect::<BTreeSet<_>>()
			.into_iter()
			.enumerate()
			.map(|(i, s)| {
				let mut v = serde_json::to_value(s).unwrap();
				v["id"] = format!("link-{i}").into();
				v["why"] = "standard".into();
				serde_json::from_value(v).unwrap()
			})
			.collect()
	}
	#[cfg(test)]
	pub(crate) fn from_threads(threads: &'a [Thread], back: Option<Endpoints<'_>>) -> Self {
		let wires = threads
			.iter()
			.map(|t| {
				let mut w = Wire {
					members: names(&t.participants),
					writers: names(&t.writers),
					wake: t.wake.clone(),
					..Wire::default()
				};
				for (traffic, pairs) in [(Traffic::Ask, &t.ask), (Traffic::Pass, &t.pass)] {
					for [a, b] in pairs {
						w.edges.insert(Edge {
							pair: [a, b],
							source: "/shape".into(),
							via: vec![],
							traffic,
							class: if traffic == Traffic::Pass
								&& back == Some([a.as_str(), b.as_str()])
							{
								Class::Back(1)
							} else {
								Class::Ordinary
							},
						});
					}
				}
				w
			})
			.collect();
		Self {
			wires,
			..Self::default()
		}
	}
	pub(super) fn compare(&self, doc: &Topology, c: &mut Check<'_>) {
		let written: BTreeSet<_> = doc.threads.iter().map(Signature::from).collect();
		let expected: BTreeSet<_> = self.wires.iter().map(Wire::signature).collect();
		for (i, t) in doc.threads.iter().enumerate() {
			if !expected.contains(&Signature::from(t)) {
				c.error(Rule::Expansion,"unexpected_thread",format!("/threads/{i}"),format!("Thread {:?} is absent from this shape's expansion. Remove it or choose the shape that includes it.",t.id));
			}
		}
		for missing in expected.difference(&written) {
			let fields = serde_json::to_string(missing).expect("Thread fields serialize as JSON");
			c.error(
				Rule::Expansion,
				"missing_thread",
				"/threads",
				format!(
					"Add a Thread with a unique id, a why, and these fields (omit wake when absent): {fields}"
				),
			);
		}
		for (key, points, expected) in [
			("entry_points", &doc.entry_points, &self.entries),
			("exit_points", &doc.exit_points, &self.exits),
		] {
			if names(points) != *expected {
				c.error(
					Rule::Expansion,
					"different_points",
					format!("/{key}"),
					format!("Set {key} to the shape's Participants {expected:?}."),
				);
			}
		}
		// Two-sided Work Queue consistency between shape and load_balancing (ADR 0193).
		let mut shape_queues = BTreeSet::new();
		for q in &self.queues {
			if !shape_queues.insert(q.queue) {
				c.error(
					Rule::WorkQueues,
					"duplicate_queue_name",
					q.path.clone(),
					format!(
						"Queue name {:?} is declared more than once in shape.",
						q.queue
					),
				);
			}
		}
		let lb_queues: BTreeSet<&str> = doc
			.load_balancing
			.iter()
			.map(|lb| lb.queue.as_str())
			.collect();
		for q in &self.queues {
			if !lb_queues.contains(q.queue) {
				c.error(
					Rule::WorkQueues,
					"missing_load_balancing",
					q.path.clone(),
					format!(
						"Add a matching entry for queue {:?} in load_balancing with a why.",
						q.queue
					),
				);
			}
		}
		for (i, lb) in doc.load_balancing.iter().enumerate() {
			if !shape_queues.contains(lb.queue.as_str()) {
				c.error(
					Rule::WorkQueues,
					"unknown_queue",
					format!("/load_balancing/{i}/queue"),
					format!(
						"Queue {:?} is not declared anywhere in shape. Remove it or bind it in shape.",
						lb.queue
					),
				);
			}
		}
	}
}

pub(crate) fn expand<'a>(doc: &'a Topology, c: &mut Check<'_>) -> Expansion<'a> {
	let e = Builder { doc, c }.shape(&doc.shape, "/shape");
	for (i, p) in doc.participants.iter().enumerate() {
		if e.replaced_slots.contains(p.id()) {
			c.error(Rule::Form,"replaced_slot_declared",format!("/participants/{i}/id"),
				format!("Remove {:?} from participants. This substitute place is replaced and its replacement does not use that identifier.",p.id()));
		}
	}
	let mut backs: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
	for edge in e.edges().filter(|e| matches!(e.class, Class::Back(_))) {
		backs.entry(&edge.source).or_default().insert(edge.pair);
	}
	for source in e.rounds.keys() {
		if backs.get(source).map_or(0, BTreeSet::len) != 1 {
			c.error(Rule::SimplePassing,"back_pair_count",source.to_string(),"Provide exactly one back pair after substitution. Give the replaced endpoint one entry or exit.");
		}
	}
	e
}

struct Builder<'a, 'b, 'c> {
	doc: &'a Topology,
	c: &'b mut Check<'c>,
}
impl<'a> Builder<'a, '_, '_> {
	fn edge(
		&self,
		wire: &mut Wire<'a>,
		pair: Endpoints<'a>,
		traffic: Traffic,
		class: Class,
		source: &Rc<str>,
	) {
		if self.c.kinds.get(pair[1]) != Some(&ParticipantKind::Person) {
			wire.edges.insert(Edge {
				pair,
				traffic,
				class,
				source: source.clone(),
				via: vec![],
			});
		}
	}
	fn link(
		&self,
		e: &mut Expansion<'a>,
		pair: Endpoints<'a>,
		traffic: Traffic,
		class: Class,
		path: &Rc<str>,
	) {
		let mut w = Wire::new(pair.into());
		self.edge(&mut w, pair, traffic, class, path);
		e.wires.push(w);
	}
	fn ports(
		&mut self,
		members: Names<'a>,
		local_in: Option<&'a Vec<String>>,
		local_out: Option<&'a Vec<String>>,
		path: &str,
	) -> Expansion<'a> {
		let mut result = Expansion {
			members,
			..Expansion::default()
		};
		for (key, local, root, ports) in [
			(
				"entry_points",
				local_in,
				&self.doc.entry_points,
				&mut result.entries,
			),
			(
				"exit_points",
				local_out,
				&self.doc.exit_points,
				&mut result.exits,
			),
		] {
			for (i, name) in local.unwrap_or(root).iter().enumerate() {
				if result.members.contains(name.as_str()) {
					ports.insert(name);
				} else if local.is_some() {
					self.c.error(
						Rule::Form,
						"point_outside_shape",
						format!("{path}/{key}/{i}"),
						"Choose a member of this shape for its local interface.",
					);
				}
			}
		}
		// An explicitly stated local interface remains a contract even
		// when the composition hides that interface from the root.
		if local_in.is_some() || local_out.is_some() {
			for id in result.entries.difference(&result.exits) {
				self.c.error(
					Rule::Carriers,
					"local_entry_without_exit",
					path,
					format!("Include entry {id:?} among this shape's exits so it can return work."),
				);
			}
			for id in result.entries.union(&result.exits) {
				if self.c.kinds.get(*id) == Some(&ParticipantKind::Person) {
					self.c.error(
						Rule::EntryExit,
						"person_point",
						path,
						format!(
							"Replace person {id:?} in the local interface with an Agent or Node."
						),
					);
				}
			}
		}
		result
	}
	// Each materialized work pair needs at least seven bytes in the written
	// relation. Avoid constructing an implicit clique or product that cannot
	// fit in any admissible document.
	fn expansion_fits(&mut self, pairs: usize, path: &str) -> bool {
		if pairs > MAX_DOCUMENT_BYTES / 7 {
			self.c.error(
				Rule::Form,
				"expanded_document_size",
				path,
				"Reduce this expansion so the explicit Thread relations fit within 256 KiB.",
			);
			return false;
		}
		true
	}
	fn shape(&mut self, s: &'a Shape, path: &str) -> Expansion<'a> {
		let source: Rc<str> = format!("{path}/{}", s.operator().name()).into();
		let mut e = Expansion::default();
		match s {
			Shape::One { one, .. } => return Expansion::at(one),
			Shape::Star { star, .. } => {
				e = Expansion::at(&star.hub);
				for (i, spoke) in star.spokes.iter().enumerate() {
					match spoke {
						StarSpoke::Member(b) => {
							e.members.insert(b);
							self.link(
								&mut e,
								[&star.hub, b],
								Traffic::Ask,
								Class::Ordinary,
								&source,
							);
						}
						StarSpoke::Queued(q) => {
							let spoke_path = format!("{source}/spokes/{i}");
							let mut child = self.queued(q, &spoke_path, [star.hub.as_str()].into());
							for &entry in &child.entries {
								self.link(
									&mut e,
									[&star.hub, entry],
									Traffic::Ask,
									Class::Ordinary,
									&source,
								);
							}
							child.entries.clear();
							child.exits.clear();
							e.absorb(child);
						}
					}
				}
			}
			Shape::Chain { chain, .. } => {
				e.members = names(chain);
				e.entries.extend(chain.first().map(String::as_str));
				e.exits.extend(chain.last().map(String::as_str));
				for w in chain.windows(2) {
					self.link(
						&mut e,
						[&w[0], &w[1]],
						Traffic::Pass,
						Class::Ordinary,
						&source,
					);
				}
			}
			Shape::Tree { tree, .. } => return self.tree(tree, &source),
			Shape::Ring { ring, .. } => return self.ring(ring, &source),
			Shape::Mesh { mesh, .. } => return self.mesh(mesh, &source),
			Shape::Board { board, .. } => return self.board(board, &source),
			Shape::Series { series, .. } => return self.parts(Operator::Series, series, &source),
			Shape::Parallel { parallel, .. } => match parallel {
				ParallelSpec::Parts(parts) => {
					return self.parts(Operator::Parallel, parts, &source);
				}
				ParallelSpec::Queued(q) => return self.queued(q, &source, Names::new()),
			},
			Shape::Loop { r#loop: lp, .. } => {
				e = self.shape(&lp.body, &format!("{source}/body"));
				e.rounds.insert(source.clone(), lp.rounds);
				if e.entries.len() != 1 || e.exits.len() != 1 || e.entries == e.exits {
					self.c.error(
						Rule::SimplePassing,
						"loop_interface",
						source.to_string(),
						"Wrap a body with one entry and one different exit. Use ring for identical endpoints.",
					);
				} else {
					let pair = [*e.exits.first().unwrap(), *e.entries.first().unwrap()];
					self.link(&mut e, pair, Traffic::Pass, Class::Back(lp.rounds), &source);
				}
			}
			Shape::Overlay { overlay, .. } => {
				e = self.shape(&overlay[0], &format!("{source}/0"));
				let top = self.shape(&overlay[1], &format!("{source}/1"));
				for id in top.members.difference(&e.members) {
					self.c.error(
						Rule::SimplePassing,
						"overlay_member",
						format!("{source}/1"),
						format!("Overlay member {id:?} must already occur in the first part."),
					);
				}
				for edge in top.edges().filter(|edge| edge.traffic == Traffic::Pass) {
					let [from, to] = edge.pair;
					self.c.error(
						Rule::SimplePassing,
						"overlay_pass",
						edge.source.to_string(),
						format!(
							"Move pass {from:?} to {to:?} to the base. Use only ask pairs and boards in the overlay."
						),
					);
				}
				e.absorb(top);
			}
			Shape::Substitute {
				substitute: sub, ..
			} => {
				e = self.shape(&sub.r#in, &format!("{source}/in"));
				let child = self.shape(&sub.with, &format!("{source}/with"));
				self.replace(&mut e, &sub.replace, child, &source);
			}
		}
		e
	}

	fn tree(&mut self, tree: &'a Tree, source: &Rc<str>) -> Expansion<'a> {
		let mut e = Expansion::at(&tree.root);
		let mut children = Names::new();
		for (a, bs) in &tree.children {
			e.members.insert(a);
			for b in bs {
				if b == &tree.root || !children.insert(b) {
					self.c.error(
						Rule::Expansion,
						"tree_parent",
						source.to_string(),
						format!("Give {b:?} one parent and leave the root without a parent."),
					);
				}
				e.members.insert(b);
				self.link(&mut e, [a, b], Traffic::Ask, Class::Ordinary, source);
			}
		}
		let mut visited = Names::new();
		let mut todo = vec![tree.root.as_str()];
		while let Some(p) = todo.pop() {
			if visited.insert(p)
				&& let Some(children) = tree.children.get(p)
			{
				todo.extend(children.iter().map(String::as_str));
			}
		}
		if visited != e.members {
			self.c.error(
				Rule::Expansion,
				"disconnected_tree",
				source.to_string(),
				"Connect every branch to the stated root.",
			);
		}
		e
	}

	fn ring(&self, ring: &'a Ring, source: &Rc<str>) -> Expansion<'a> {
		let mut e = Expansion {
			members: names(&ring.order),
			..Expansion::default()
		};
		e.rounds.insert(source.clone(), ring.rounds);
		if let (Some(first), Some(last)) = (ring.order.first(), ring.order.last()) {
			e.entries.insert(first);
			e.exits.insert(first);
			for (i, w) in ring.order.windows(2).enumerate() {
				self.link(
					&mut e,
					[&w[0], &w[1]],
					Traffic::Pass,
					if i == 0 {
						Class::RingStart(ring.rounds)
					} else {
						Class::Ordinary
					},
					source,
				);
			}
			self.link(
				&mut e,
				[last, first],
				Traffic::Pass,
				Class::Back(ring.rounds),
				source,
			);
		}
		e
	}

	fn mesh(&mut self, mesh: &'a Mesh, source: &Rc<str>) -> Expansion<'a> {
		let mut e = self.ports(
			names(&mesh.members),
			mesh.entry_points.as_ref(),
			mesh.exit_points.as_ref(),
			source,
		);
		let mut pairs = BTreeSet::new();
		if let Some(explicit) = &mesh.pairs {
			for (i, [a, b]) in explicit.iter().enumerate() {
				if a == b || !e.members.contains(a.as_str()) || !e.members.contains(b.as_str()) {
					self.c.error(
						Rule::Form,
						"mesh_pair",
						format!("{source}/pairs/{i}"),
						"Use two different members of this mesh.",
					);
				} else {
					pairs.insert([a.min(b).as_str(), a.max(b).as_str()]);
				}
			}
		} else if self.expansion_fits(
			e.members
				.len()
				.saturating_mul(e.members.len().saturating_sub(1))
				/ 2,
			source,
		) {
			let members: Vec<_> = e.members.iter().copied().collect();
			for (i, &a) in members.iter().enumerate() {
				for &b in &members[i + 1..] {
					pairs.insert([a, b]);
				}
			}
		}
		for [a, b] in pairs {
			let mut w = Wire::new([a, b].into());
			for pair in [[a, b], [b, a]] {
				self.edge(&mut w, pair, Traffic::Ask, Class::Peer, source);
			}
			e.wires.push(w);
		}
		e
	}

	fn board(&mut self, board: &'a Board, source: &Rc<str>) -> Expansion<'a> {
		let mut e = self.ports(
			names(&board.members),
			board.entry_points.as_ref(),
			board.exit_points.as_ref(),
			source,
		);
		let mut w = Wire::new(e.members.clone());
		w.wake = Some(board.wake.clone());
		let receivers: Vec<_> = e
			.members
			.iter()
			.copied()
			.filter(|id| self.c.kinds.get(*id) != Some(&ParticipantKind::Person))
			.collect();
		if self.expansion_fits(
			e.members
				.len()
				.saturating_sub(1)
				.saturating_mul(receivers.len()),
			source,
		) {
			for &a in &e.members {
				for &b in &receivers {
					if a != b {
						self.edge(&mut w, [a, b], Traffic::Ask, Class::Peer, source);
					}
				}
			}
		}
		e.wires.push(w);
		e
	}

	fn queued(&mut self, q: &'a QueuedShape, path: &str, upstream: Names<'a>) -> Expansion<'a> {
		let mut child = self.shape(&q.body, &format!("{path}/body"));
		self.register_queue(&mut child, &q.queue, path, upstream);
		child
	}

	fn register_queue(
		&mut self,
		child: &mut Expansion<'a>,
		queue: &'a str,
		path: &str,
		upstream: Names<'a>,
	) {
		if !child.queues.is_empty() {
			self.c.error(
				Rule::WorkQueues,
				"nested_work_queue",
				path.to_owned(),
				format!("Work Queue {queue:?} cannot nest another Work Queue inside its body."),
			);
		}
		if child.entries.is_empty() || child.exits.is_empty() {
			self.c.error(
				Rule::WorkQueues,
				"empty_queue_interface",
				path.to_owned(),
				format!(
					"Work Queue {queue:?} body must have at least one Entry Point and Exit Point."
				),
			);
		}
		child.queues.push(QueuedRegion {
			queue,
			path: path.to_owned(),
			members: child.members.clone(),
			entries: child.entries.clone(),
			exits: child.exits.clone(),
			upstream,
		});
	}

	fn parts(&mut self, op: Operator, series: &'a [Shape], source: &Rc<str>) -> Expansion<'a> {
		let mut e = Expansion::default();
		for (i, part) in series.iter().enumerate() {
			let mut child = self.shape(part, &format!("{source}/{i}"));
			if op == Operator::Series {
				if i == 0 {
					e.entries = child.entries.clone();
				} else {
					for q in &mut child.queues {
						if !q.entries.is_disjoint(&child.entries) {
							q.upstream.extend(e.exits.iter().copied());
						}
					}
					if e.exits.is_empty() || child.entries.is_empty() {
						self.c.error(
							Rule::EntryExit,
							"missing_local_points",
							format!("{source}/{i}"),
							"State the local exits and entries at this series boundary.",
						);
					}
					if self
						.expansion_fits(e.exits.len().saturating_mul(child.entries.len()), source)
					{
						for a in e.exits.clone() {
							for &b in &child.entries {
								self.link(&mut e, [a, b], Traffic::Pass, Class::Ordinary, source);
							}
						}
					}
				}
				e.exits = child.exits.clone();
			} else {
				for id in e.members.intersection(&child.members) {
					self.c.error(
						Rule::Form,
						"parallel_overlap",
						format!("{source}/{i}"),
						format!(
							"Use disjoint Participants in parallel parts. Rename {id:?} in one part."
						),
					);
				}
				e.entries.extend(&child.entries);
				e.exits.extend(&child.exits);
			}
			e.absorb(child);
		}
		e
	}

	fn replace(&mut self, base: &mut Expansion<'a>, id: &'a str, child: Expansion<'a>, path: &str) {
		if !base.members.remove(id) {
			self.c.error(
				Rule::Form,
				"missing_slot",
				format!("{path}/replace"),
				"Choose a place that occurs inside the in shape.",
			);
		} else if !child.members.contains(id) {
			base.replaced_slots.insert(id);
		}
		if child.entries.is_empty() || child.exits.is_empty() {
			self.c.error(
				Rule::EntryExit,
				"missing_local_points",
				format!("{path}/with"),
				"State the replacement's local Entry and Exit Points.",
			);
		}
		if base.entries.remove(id) {
			base.entries.extend(&child.entries);
		}
		if base.exits.remove(id) {
			base.exits.extend(&child.exits);
		}
		let mut wires = Vec::new();
		for mut w in std::mem::take(&mut base.wires) {
			if !w.members.remove(id) {
				wires.push(w);
				continue;
			}
			let mut edges = BTreeSet::new();
			let mut links = BTreeMap::new();
			for mut edge in w.edges {
				let [a, b] = edge.pair;
				if a == id || b == id {
					edge.via.push(Rc::from(path));
				}
				let from = if a == id {
					child.exits.clone()
				} else {
					[a].into()
				};
				let to = if b == id {
					child.entries.clone()
				} else {
					[b].into()
				};
				if !self.expansion_fits(from.len().saturating_mul(to.len()), path) {
					continue;
				}
				for &x in &from {
					for &y in &to {
						if w.wake.is_none() {
							links
								.entry([x.min(y), x.max(y)])
								.or_insert_with(|| Wire::new([x, y].into()));
						}
						if self.c.kinds.get(y) != Some(&ParticipantKind::Person) {
							edges.insert(Edge {
								pair: [x, y],
								..edge.clone()
							});
						}
					}
				}
			}
			if w.wake.is_some() {
				w.members.extend(&child.entries);
				w.members.extend(&child.exits);
				if w.writers.remove(id) {
					w.writers.extend(&child.exits);
				}
				if matches!(&w.wake,Some(Wake::Moderator(m)) if m==id) {
					if child.entries.len() == 1 {
						w.wake = Some(Wake::Moderator(child.entries.first().unwrap().to_string()));
					} else {
						self.c.error(
							Rule::Boards,
							"substitute_moderator",
							path,
							"Replace a moderator with exactly one receiving Participant who can write.",
						);
					}
				}
				w.edges = edges;
				wires.push(w);
			} else {
				for edge in edges {
					let [a, b] = edge.pair;
					links
						.entry([a.min(b), a.max(b)])
						.or_insert_with(|| Wire::new([a, b].into()))
						.edges
						.insert(edge);
				}
				if links.is_empty() {
					for &a in &w.members {
						for &b in &child.entries {
							wires.push(Wire::new([a, b].into()));
						}
					}
				}
				wires.extend(links.into_values());
			}
		}
		base.wires = wires;
		base.absorb(child);
	}
}
