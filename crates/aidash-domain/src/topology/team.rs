//! Work held by Participants. The host serializes transitions on the Card row
//! and writes each resulting notice in the same transaction.
use super::work_queue::{QueueItemRecord, QueueItemStatus};
use super::{BackPass, LoopControl, Pair, Topology, Wake};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Work {
	pieces: Vec<Piece>,
	waiting: BTreeSet<String>,
	answers: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Piece {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	node_task: Option<uuid::Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	queue_item: Option<String>,
	holder: String,
	// None is the Conductor. A Participant may ask once per waiting turn.
	asker: Option<String>,
	#[serde(default)]
	ask_thread: Option<String>,
	rounds: BTreeMap<String, u64>,
	message: String,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Notice {
	pub recipient: Option<String>,
	pub messages: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum LoopChoice {
	Continue,
	Break,
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct RoundCeilingReached {
	pub thread: String,
	pub pair: Pair,
	pub ceiling: u64,
}

impl RoundCeilingReached {
	pub fn message(&self) -> String {
		let [from, to] = &self.pair;
		format!(
			"The loop on Thread {:?} ({from} → {to}) stopped at the Tenant round limit ({}). Continue the work on the break path.",
			self.thread, self.ceiling
		)
	}
}

#[derive(Debug)]
pub struct PassResult {
	pub notices: Vec<Notice>,
	pub destinations: BTreeMap<String, BTreeSet<String>>,
	/// Return Threads and askers for pieces that broke at an Exit Point.
	/// Some(empty) means there was a return without an ask Thread.
	pub returned_links: Option<BTreeMap<String, BTreeSet<String>>>,
	pub ceilings_reached: BTreeSet<RoundCeilingReached>,
}

pub const CIRCULAR_WAIT: &str = "This ask would create a circular wait.";

impl Work {
	pub(super) fn is_empty(&self) -> bool {
		self.pieces.is_empty() && self.waiting.is_empty()
	}

	/// Withdraw work involving a stopped Participant and release waits whose
	/// last outstanding piece was withdrawn.
	pub(super) fn withdraw(&mut self, id: &str) {
		self.pieces
			.retain(|p| p.holder != id && p.asker.as_deref() != Some(id));
		self.waiting
			.retain(|asker| self.pieces.iter().any(|p| p.asker.as_ref() == Some(asker)));
		self.answers.retain(|asker, _| {
			self.pieces
				.iter()
				.any(|p| p.asker.as_deref().unwrap_or_default() == asker)
		});
	}

	/// Report cycles among actual outstanding asks after work changes hands.
	pub fn wait_cycle(&self) -> Option<Vec<&str>> {
		let participants: Vec<_> = self.waiting.iter().map(String::as_str).collect();
		let by_id: BTreeMap<_, _> = participants
			.iter()
			.enumerate()
			.map(|(index, id)| (*id, index))
			.collect();
		let mut edges = vec![vec![]; participants.len()];
		for piece in &self.pieces {
			if let Some(asker) = piece.asker.as_deref()
				&& let (Some(&from), Some(&to)) =
					(by_id.get(asker), by_id.get(piece.holder.as_str()))
			{
				edges[from].push(to);
			}
		}
		super::task_plan::find_cycle(&edges)
			.map(|cycle| cycle.into_iter().map(|index| participants[index]).collect())
	}

	pub fn unfinished(&self, member: &str) -> bool {
		self.waiting.contains(member) || self.pieces.iter().any(|p| p.holder == member)
	}

	/// Every outstanding ask must still have its return Thread. Work from
	/// the Conductor must still be able to reach an Exit Point.
	pub fn check_replacement(&self, doc: &Topology) -> Result<(), &'static str> {
		let routes = routes(doc);
		for piece in &self.pieces {
			if let Some(thread) = &piece.ask_thread
				&& !doc.threads.iter().any(|link| &link.id == thread)
			{
				return Err("A Thread with an outstanding ask cannot be removed.");
			}
			if piece.asker.is_none()
				&& !doc.exit_points.iter().any(|exit| {
					exit == &piece.holder
						|| (piece.node_task.is_none() && can_reach(&routes, piece, exit))
				}) {
				return Err("The new Topology leaves unfinished work without an Exit Point.");
			}
		}
		Ok(())
	}

	pub fn handoff(&mut self, doc: &Topology, text: &str) -> Result<Vec<Notice>, &'static str> {
		for id in &doc.entry_points {
			self.receive(id, None, None, text);
		}
		Ok(self.wake(doc))
	}

	fn receive(
		&mut self,
		holder: &str,
		asker: Option<String>,
		ask_thread: Option<String>,
		text: &str,
	) {
		self.pieces.push(Piece {
			node_task: None,
			queue_item: None,
			holder: holder.into(),
			asker,
			ask_thread,
			rounds: BTreeMap::new(),
			message: text.into(),
		});
	}

	fn can_act(&self, who: &str) -> Result<(), &'static str> {
		if !self.unfinished(who)
			|| self.waiting.contains(who)
			|| self
				.pieces
				.iter()
				.all(|p| p.holder != who || !p.message.is_empty() || p.queue_item.is_some())
		{
			return Err("No delivered work is ready for this Participant.");
		}
		Ok(())
	}

	pub fn ask(
		&mut self,
		doc: &Topology,
		from: &str,
		thread: &str,
		to: &str,
		text: &str,
	) -> Result<Vec<Notice>, &'static str> {
		self.can_act(from)?;
		let declared = doc.threads.iter().any(|link| {
			link.id == thread
				&& link.writers.iter().any(|w| w == from)
				&& link.ask.iter().any(|[a, b]| a == from && b == to)
		});
		if !declared {
			return Err("The Thread does not declare this ask pair.");
		}
		let mut pending = vec![to];
		let mut checked = BTreeSet::new();
		while let Some(participant) = pending.pop() {
			if participant == from {
				return Err(CIRCULAR_WAIT);
			}
			if self.waiting.contains(participant) && checked.insert(participant) {
				pending.extend(self.pieces.iter().filter_map(|piece| {
					(piece.asker.as_deref() == Some(participant)).then_some(piece.holder.as_str())
				}));
			}
		}
		self.waiting.insert(from.into());
		self.receive(to, Some(from.into()), Some(thread.into()), text);
		Ok(self.wake(doc))
	}

	pub fn pass(
		&mut self,
		doc: &Topology,
		from: &str,
		text: &str,
		choice: Option<LoopChoice>,
		max_rounds: u64,
	) -> Result<PassResult, &'static str> {
		self.can_act(from)?;
		self.pass_held(doc, from, text, choice, max_rounds, None)
	}

	fn pass_held(
		&mut self,
		doc: &Topology,
		from: &str,
		text: &str,
		choice: Option<LoopChoice>,
		max_rounds: u64,
		item: Option<&str>,
	) -> Result<PassResult, &'static str> {
		let held =
			|p: &Piece| p.holder == from && p.message.is_empty() && p.queue_item.as_deref() == item;
		let pieces: Vec<_> = self.pieces.iter().filter(|p| held(p)).collect();
		if pieces.is_empty() {
			return Err("No delivered work belongs to this queue item.");
		}
		let routes = routes(doc);
		let edges: Vec<_> = routes.iter().filter(|e| e.from == from).collect();
		let controlled = check_choice(&edges, &pieces, choice, max_rounds)?;
		let mut next = Vec::new();
		let mut returned = Vec::new();
		let can_return_on_break =
			(controlled || item.is_some()) && doc.exit_points.iter().any(|id| id == from);
		let mut destinations = BTreeMap::<String, BTreeSet<String>>::new();
		let mut ceilings_reached = BTreeSet::new();
		for piece in pieces {
			let continuing =
				choice == Some(LoopChoice::Continue) && can_continue(&edges, piece, max_rounds);
			let can_return = remaining_carriers(doc, &routes, piece, max_rounds);
			let mut targets = BTreeMap::<&str, Vec<&Route<'_>>>::new();
			for &edge in &edges {
				let selected = if controlled {
					if continuing {
						edge.controlled()
					} else {
						edge.back.is_none()
					}
				} else {
					true
				};
				if selected
					&& edge.enabled(piece, max_rounds)
					&& can_return.as_ref().is_none_or(|ids| ids.contains(edge.to))
				{
					if !edge.writable {
						return Err("Only a writer can pass work on this Thread.");
					}
					destinations
						.entry(edge.thread.into())
						.or_default()
						.insert(edge.to.into());
					targets.entry(edge.to).or_default().push(edge);
				}
			}
			if targets.is_empty() {
				if can_return_on_break && !continuing {
					returned.push(piece);
					continue;
				}
				return Err(
					"No pass pair is available for this work. Return it at its destination.",
				);
			}
			for (target, routes) in targets {
				let mut copy = piece.clone();
				copy.holder = target.into();
				copy.queue_item = None;
				copy.message = text.into();
				for route in routes {
					if let Some((back, key)) = &route.back {
						let count = copy.rounds.entry(key.clone()).or_default();
						*count += 1;
						if back.rounds.is_none() && *count == max_rounds {
							ceilings_reached.insert(RoundCeilingReached {
								thread: route.thread.into(),
								pair: back.pair.clone(),
								ceiling: max_rounds,
							});
						}
					}
				}
				next.push(copy);
			}
		}
		let returned_links = (!returned.is_empty()).then(|| return_links(returned.iter().copied()));
		let addresses = returned.into_iter().map(|p| p.asker.clone()).collect();
		self.pieces.retain(|p| !held(p));
		self.pieces.extend(next);
		Ok(PassResult {
			notices: self.complete_answers(doc, text, addresses),
			destinations,
			returned_links,
			ceilings_reached,
		})
	}

	pub fn return_links(&self, holder: &str) -> BTreeMap<String, BTreeSet<String>> {
		return_links(
			self.pieces
				.iter()
				.filter(|p| p.holder == holder && p.message.is_empty() && p.queue_item.is_none()),
		)
	}

	pub fn answer(
		&mut self,
		doc: &Topology,
		from: &str,
		text: &str,
	) -> Result<Vec<Notice>, &'static str> {
		// A Participant woken only to read a note can finish that turn without
		// publishing a result to the Conductor or consuming a pending ask.
		if !self.unfinished(from) && doc.participants.iter().any(|p| p.id() == from) {
			return Ok(Vec::new());
		}
		self.answer_held(doc, from, text, None)
	}

	/// Keep the original return addresses and lap counts while an item runs.
	pub fn bind_queue(&mut self, holder: &str, item: &str) -> Result<(), &'static str> {
		self.can_act(holder)?;
		for piece in &mut self.pieces {
			if piece.holder == holder
				&& piece.message.is_empty()
				&& piece.queue_item.is_none()
				&& piece.node_task.is_none()
			{
				piece.queue_item = Some(item.into());
			}
		}
		Ok(())
	}

	pub fn holds_item(&self, holder: &str, item: &str) -> bool {
		self.pieces
			.iter()
			.any(|p| p.holder == holder && p.queue_item.as_deref() == Some(item))
	}

	/// Check an item Run's pass without releasing work before the Goal verdict.
	pub fn check_queue_pass(
		&self,
		doc: &Topology,
		holder: &str,
		item: &str,
		choice: Option<LoopChoice>,
		max_rounds: u64,
	) -> Result<(), &'static str> {
		let pieces: Vec<_> = self
			.pieces
			.iter()
			.filter(|p| p.holder == holder && p.queue_item.as_deref() == Some(item))
			.collect();
		if pieces.is_empty() {
			return Err("No delivered work belongs to this queue item.");
		}
		let routes = routes(doc);
		let edges: Vec<_> = routes.iter().filter(|e| e.from == holder).collect();
		check_choice(&edges, &pieces, choice, max_rounds)?;
		Ok(())
	}

	/// Only successful items follow pass pairs. A failed item has no
	/// routing decision, even if its worker recorded one before failing.
	pub fn settle_queue(
		&mut self,
		doc: &Topology,
		item: &QueueItemRecord,
		manifest: &str,
		max_rounds: u64,
	) -> Result<PassResult, &'static str> {
		if item.status == QueueItemStatus::Completed {
			return self.pass_held(
				doc,
				&item.entry,
				manifest,
				item.pass.as_ref().and_then(|pass| pass.choice),
				max_rounds,
				Some(&item.item_id),
			);
		}
		if !item.status.is_terminal() {
			return Err("The queue item is still active.");
		}
		if !self.holds_item(&item.entry, &item.item_id) {
			return Err("No delivered work belongs to this queue item.");
		}
		let mut askers = BTreeSet::new();
		self.pieces.retain(|piece| {
			if piece.holder != item.entry
				|| piece.queue_item.as_deref() != Some(item.item_id.as_str())
			{
				return true;
			}
			if piece.asker.is_some() {
				askers.insert(piece.asker.clone());
			}
			false
		});
		// Release any waiting asker and joins, but report the failure to
		// the Conductor immediately, even while other items still run.
		let siblings = self.pieces.iter().any(|p| p.asker.is_none());
		if !siblings {
			askers.insert(None);
		}
		let mut notices = self.complete_answers(doc, manifest, askers);
		if siblings {
			notices.push(Notice {
				recipient: None,
				messages: vec![manifest.into()],
			});
		}
		Ok(PassResult {
			notices,
			destinations: BTreeMap::new(),
			returned_links: None,
			ceilings_reached: BTreeSet::new(),
		})
	}

	/// Bind just the pieces delivered in this Node notice to the source Task.
	pub fn bind_node(
		&mut self,
		from: &str,
		task: uuid::Uuid,
		queued_notice: Option<&str>,
	) -> Result<(), &'static str> {
		let mut found = false;
		for piece in self.pieces.iter_mut().filter(|p| {
			p.holder == from
				&& p.message.is_empty()
				&& p.queue_item.as_deref() == queued_notice
				&& p.node_task.is_none()
		}) {
			piece.queue_item = None;
			piece.node_task = Some(task);
			found = true;
		}
		if !found {
			return Err("No newly delivered work belongs to this Node.");
		}
		Ok(())
	}

	pub fn answer_node(
		&mut self,
		doc: &Topology,
		from: &str,
		task: uuid::Uuid,
		text: &str,
	) -> Result<Vec<Notice>, &'static str> {
		self.answer_held(doc, from, text, Some(task))
	}

	fn answer_held(
		&mut self,
		doc: &Topology,
		from: &str,
		text: &str,
		task: Option<uuid::Uuid>,
	) -> Result<Vec<Notice>, &'static str> {
		self.can_act(from)?;
		let held = |p: &Piece| {
			p.holder == from
				&& p.message.is_empty()
				&& p.queue_item.is_none()
				&& p.node_task == task
		};
		if !self.pieces.iter().any(held) {
			return Err("No matching handoff is ready for this return.");
		}
		if !doc.exit_points.iter().any(|id| id == from)
			&& self
				.pieces
				.iter()
				.filter(|p| held(p))
				.any(|p| p.asker.is_none())
		{
			return Err("Only an Exit Point may return to the Conductor.");
		}
		let addresses = self
			.pieces
			.iter()
			.filter(|p| held(p))
			.map(|p| p.asker.clone())
			.collect();
		self.pieces.retain(|p| !held(p));
		Ok(self.complete_answers(doc, text, addresses))
	}

	fn complete_answers(
		&mut self,
		doc: &Topology,
		text: &str,
		addresses: BTreeSet<Option<String>>,
	) -> Vec<Notice> {
		let mut notices = Vec::new();
		for address in addresses {
			let key = address.clone().unwrap_or_default();
			self.answers
				.entry(key.clone())
				.or_default()
				.push(text.into());
			if !self.pieces.iter().any(|p| p.asker == address) {
				self.waiting.remove(&key);
				notices.push(Notice {
					recipient: address,
					messages: self.answers.remove(&key).unwrap_or_default(),
				});
			}
		}
		notices.extend(self.wake(doc));
		notices
	}

	fn wake(&mut self, doc: &Topology) -> Vec<Notice> {
		let edges = routes(doc);
		let mut notices = vec![];
		for p in &doc.participants {
			let id = p.id();
			if self.waiting.contains(id)
				|| !self
					.pieces
					.iter()
					.any(|p| p.holder == id && !p.message.is_empty())
			{
				continue;
			}
			let parents: BTreeSet<_> = edges
				.iter()
				.filter(|e| e.to == id && e.back.is_none())
				.map(|e| &e.from)
				.collect();
			if parents.len() > 1
				&& self
					.pieces
					.iter()
					.any(|piece| piece.holder != id && can_reach(&edges, piece, id))
			{
				continue;
			}
			let messages = self
				.pieces
				.iter_mut()
				.filter(|p| p.holder == id && !p.message.is_empty())
				.map(|p| std::mem::take(&mut p.message))
				.collect();
			notices.push(Notice {
				recipient: Some(id.into()),
				messages,
			});
		}
		notices
	}
}

struct Route<'a> {
	from: &'a str,
	to: &'a str,
	thread: &'a str,
	writable: bool,
	back: Option<(&'a BackPass, String)>,
}

fn return_links<'a>(pieces: impl Iterator<Item = &'a Piece>) -> BTreeMap<String, BTreeSet<String>> {
	let mut links = BTreeMap::<String, BTreeSet<String>>::new();
	for p in pieces {
		if let (Some(thread), Some(asker)) = (&p.ask_thread, &p.asker) {
			links
				.entry(thread.clone())
				.or_default()
				.insert(asker.clone());
		}
	}
	links
}

impl Route<'_> {
	fn controlled(&self) -> bool {
		self.back
			.as_ref()
			.is_some_and(|(back, _)| back.control() == LoopControl::BreakContinue)
	}

	fn enabled(&self, piece: &Piece, max_rounds: u64) -> bool {
		self.back.as_ref().is_none_or(|(back, key)| {
			piece.rounds.get(key).copied().unwrap_or_default() < back.rounds.unwrap_or(max_rounds)
		})
	}
}

fn can_continue(edges: &[&Route<'_>], piece: &Piece, max_rounds: u64) -> bool {
	edges
		.iter()
		.any(|e| e.controlled() && e.enabled(piece, max_rounds))
}

fn check_choice(
	edges: &[&Route<'_>],
	pieces: &[&Piece],
	choice: Option<LoopChoice>,
	max_rounds: u64,
) -> Result<bool, &'static str> {
	let controlled = edges.iter().any(|e| e.controlled());

	if controlled && pieces.iter().any(|p| can_continue(edges, p, max_rounds)) {
		if choice.is_none() {
			return Err(
				"This participant closes a loop. Call pass with loop: \"continue\" to go round again or loop: \"break\" to leave it.",
			);
		}
	} else if controlled && choice == Some(LoopChoice::Continue) {
		return Err("This loop's rounds are used up. Call pass with loop: \"break\" to leave it.");
	} else if !controlled && choice.is_some() {
		return Err("loop applies only to a participant that closes a break/continue loop");
	}

	Ok(controlled)
}

fn routes(doc: &Topology) -> Vec<Route<'_>> {
	let mut routes = Vec::new();
	for thread in &doc.threads {
		let backs: BTreeMap<_, _> = thread.back.iter().map(|back| (&back.pair, back)).collect();
		let pairs: BTreeSet<_> = thread.pass.iter().collect();
		for pair @ [from, to] in pairs {
			routes.push(Route {
				from,
				to,
				thread: &thread.id,
				writable: thread.writers.contains(from),
				back: backs
					.get(pair)
					.map(|&back| (back, serde_json::json!([thread.id, from, to]).to_string())),
			});
		}
	}
	routes
}

// An ordinary first leg can lose its only way back when a later Back Pass
// runs out. Asked work can return to its asker from any holder.
fn remaining_carriers<'a>(
	doc: &'a Topology,
	edges: &[Route<'a>],
	piece: &Piece,
	max_rounds: u64,
) -> Option<BTreeSet<&'a str>> {
	if piece.asker.is_some()
		|| piece.rounds.is_empty()
		|| edges.iter().all(|e| e.enabled(piece, max_rounds))
	{
		return None;
	}
	let mut incoming = BTreeMap::<_, Vec<_>>::new();
	for edge in edges.iter().filter(|e| e.enabled(piece, max_rounds)) {
		incoming.entry(edge.to).or_default().push(edge.from);
	}
	let mut todo: Vec<_> = doc.exit_points.iter().map(String::as_str).collect();
	let mut seen = BTreeSet::new();
	while let Some(id) = todo.pop() {
		if seen.insert(id)
			&& let Some(parents) = incoming.get(id)
		{
			todo.extend(parents);
		}
	}
	Some(seen)
}

fn can_reach(edges: &[Route<'_>], piece: &Piece, join: &str) -> bool {
	let mut todo = vec![piece.holder.as_str()];
	let mut seen = BTreeSet::new();
	while let Some(from) = todo.pop() {
		if !seen.insert(from) {
			continue;
		}
		for e in edges.iter().filter(|e| e.from == from && e.back.is_none()) {
			if e.to == join {
				return true;
			}
			todo.push(e.to);
		}
	}
	false
}

pub fn note_recipients(
	link: &super::Thread,
	from: &str,
	named: &[String],
) -> Result<Vec<String>, &'static str> {
	if !link.writers.iter().any(|id| id == from)
		|| named.iter().any(|id| !link.participants.contains(id))
	{
		return Err("The sender or recipient is outside the Thread.");
	}
	let recipients = match &link.wake {
		None | Some(Wake::All) => &link.participants[..],
		Some(Wake::Named) => named,
		Some(Wake::Moderator(id)) if id != from => std::slice::from_ref(id),
		Some(Wake::Moderator(_)) => named,
	};
	Ok(recipients
		.iter()
		.filter(|id| id.as_str() != from)
		.cloned()
		.collect::<BTreeSet<_>>()
		.into_iter()
		.collect())
}

/// A Participant finds partners through a Topology Request and works through the team's written pairs.
pub fn prohibited_tool(name: &str) -> bool {
	name.starts_with("subnode_")
		|| matches!(
			name,
			"delete_subnode"
				| "task_create"
				| "task_delegate"
				| "task_assign"
				| "agent_discover"
				| "workspace_message"
				| "thread_message"
		)
}

pub const TOOLS: &[&str] = &[
	"ask",
	"pass",
	"work_return",
	"write_note",
	"topology_request",
	"queue_enqueue",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueuedSlot {
	pub queue: String,
	pub members: BTreeSet<String>,
	pub entries: BTreeSet<String>,
	pub exits: BTreeSet<String>,
	pub upstream: BTreeSet<String>,
}

/// Derive the queue's interfaces from pass pairs crossing its member boundary.
pub fn queued_slots(doc: &Topology) -> Vec<QueuedSlot> {
	doc.load_balancing
		.iter()
		.map(|queue| {
			let mut slot = QueuedSlot {
				queue: queue.queue.clone(),
				members: queue.members.iter().cloned().collect(),
				entries: BTreeSet::new(),
				exits: BTreeSet::new(),
				upstream: BTreeSet::new(),
			};
			for [from, to] in doc.threads.iter().flat_map(|thread| &thread.pass) {
				match (slot.members.contains(from), slot.members.contains(to)) {
					(false, true) => {
						slot.entries.insert(to.clone());
						slot.upstream.insert(from.clone());
					}
					(true, false) => {
						slot.exits.insert(from.clone());
					}
					_ => {}
				}
			}
			slot
		})
		.collect()
}

/// Upstream feeders may enqueue waves into the Work Queue.
pub fn can_enqueue(doc: &Topology, caller: &str, queue: &str) -> bool {
	queued_slots(doc).iter().any(|slot| {
		slot.queue == queue && slot.upstream.contains(caller) && !slot.members.contains(caller)
	})
}

pub fn tools(doc: &Topology, id: &str) -> Vec<&'static str> {
	let slots = queued_slots(doc);
	// Ephemeral Work Queue child Tasks settle their item when their Run completes;
	// exposing persistent-seat `work_return` would put the child into `team_wait`
	// and wake the Conductor mid-wave instead of settling the queue item.
	let in_queue = slots.iter().any(|slot| slot.members.contains(id));
	let mut names = if in_queue {
		vec!["topology_request"]
	} else {
		vec!["work_return", "topology_request"]
	};
	let may_enqueue = slots
		.iter()
		.any(|slot| slot.upstream.contains(id) && !slot.members.contains(id));
	for (name, available) in [
		(
			"ask",
			doc.threads
				.iter()
				.any(|l| l.writers.iter().any(|w| w == id) && l.ask.iter().any(|[a, _]| a == id)),
		),
		(
			"pass",
			doc.threads
				.iter()
				.any(|l| l.writers.iter().any(|w| w == id) && l.pass.iter().any(|[a, _]| a == id)),
		),
		(
			"write_note",
			doc.threads
				.iter()
				.any(|l| l.writers.iter().any(|w| w == id)),
		),
		("queue_enqueue", may_enqueue),
	] {
		if available {
			names.push(name);
		}
	}
	names
}

fn units(doc: &Topology) -> BTreeMap<String, (serde_json::Value, String)> {
	use serde_json::json;
	let mut units = BTreeMap::new();
	for (group, items) in [
		("participants", json!(doc.participants)),
		("threads", json!(doc.threads)),
	] {
		if let Some(items) = items.as_array() {
			for item in items {
				let mut value = item.clone();
				let Some(fields) = value.as_object_mut() else {
					continue;
				};
				let Some(why) = fields.remove("why") else {
					continue;
				};
				let Some(id) = fields.get("id").and_then(|v| v.as_str()) else {
					continue;
				};
				units.insert(
					format!("{group}/{id}"),
					(value, why.as_str().unwrap_or_default().into()),
				);
			}
		}
	}
	units.insert(
		"why_entry_exit".into(),
		(
			json!([doc.entry_points, doc.exit_points]),
			doc.why_entry_exit.clone(),
		),
	);
	for lb in &doc.load_balancing {
		units.insert(
			format!("load_balancing/{}", lb.queue),
			(
				json!({"queue": lb.queue, "members": lb.members, "source": lb.source, "scaling": lb.scaling, "completion_criteria": lb.completion_criteria}),
				lb.why.clone(),
			),
		);
	}
	units
}
/// Identify an edited unit whose rationale was carried over verbatim.
pub fn stale_reason(old: &Topology, new: &Topology) -> Option<String> {
	let before = units(old);
	units(new).into_iter().find_map(|(path, (value, reason))| {
		before
			.get(&path)
			.is_some_and(|(v, r)| v != &value && r == &reason)
			.then_some(path)
	})
}

/// Threads whose writers the new document widened. A writer it adds is a
/// writing right the Conductor cannot grant alone: the requester approves it,
/// or the change is refused with a rule to ask them (ADR 0193). A new Thread
/// introduces its writers too; removing a writer or keeping the set is not a
/// widening.
pub fn widened_writers(old: &Topology, new: &Topology) -> Vec<String> {
	new.threads
		.iter()
		.filter_map(|thread| {
			let widened = match old.threads.iter().find(|saved| saved.id == thread.id) {
				None => !thread.writers.is_empty(),
				Some(previous) => thread
					.writers
					.iter()
					.any(|writer| !previous.writers.contains(writer)),
			};
			widened.then(|| thread.id.clone())
		})
		.collect()
}

/// The changed units and their Conductor-written rationales, before display formatting.
pub fn changed_whys(old: Option<&Topology>, new: &Topology) -> BTreeMap<String, String> {
	let before = old.map(units).unwrap_or_default();
	units(new)
		.into_iter()
		.filter(|(path, unit)| before.get(path) != Some(unit))
		.map(|(path, (_, why))| (path, why))
		.collect()
}

pub fn change_reasons(old: Option<&Topology>, new: &Topology) -> Vec<String> {
	changed_whys(old, new)
		.into_iter()
		.map(|(path, why)| format!("{path}: {why}"))
		.collect()
}
