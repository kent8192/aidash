//! Work held by Participants. The host serializes transitions on the Card row
//! and writes each resulting notice in the same transaction.
use super::{
	Topology, Wake,
	validation::{
		Check,
		expansion::{Class, Traffic, expand},
	},
};
use crate::federation::execution::node_handoff::ConfirmedInput;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Work {
	pieces: Vec<Piece>,
	waiting: BTreeSet<String>,
	answers: BTreeMap<String, Vec<String>>,
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	revisions: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Piece {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	node_task: Option<uuid::Uuid>,
	/// Trusted source of a Host Return waiting to join a Node handoff.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	host_message: Option<(uuid::Uuid, uuid::Uuid)>,
	holder: String,
	// None is the Conductor. A Participant may ask once per waiting turn.
	asker: Option<String>,
	#[serde(default)]
	ask_thread: Option<String>,
	rounds: BTreeMap<String, u64>,
	message: String,
}

impl Piece {
	fn ready_for_node(&self, seat: &str) -> bool {
		self.holder == seat && self.message.is_empty() && self.node_task.is_none()
	}

	fn targets<'a>(&self, edges: &'a [Route]) -> BTreeMap<&'a str, BTreeSet<&'a str>> {
		let mut targets: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
		for edge in edges
			.iter()
			.filter(|e| e.from == self.holder && e.enabled(self))
		{
			let paths = targets.entry(&edge.to).or_default();
			if matches!(edge.class, Class::Back(_)) {
				paths.insert(&edge.source);
			}
		}
		targets
	}

	fn passed(&self, target: &str, backs: BTreeSet<&str>, text: &str) -> Self {
		let mut copy = self.clone();
		copy.holder = target.into();
		copy.host_message = None;
		copy.message = text.into();
		for path in backs {
			*copy.rounds.entry(path.into()).or_default() += 1;
		}
		copy
	}
}

#[derive(Debug, PartialEq, Eq)]
pub struct Notice {
	pub recipient: Option<String>,
	pub messages: Vec<String>,
}

pub const CIRCULAR_WAIT: &str = "This ask would create a circular wait.";

impl Work {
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

	/// A turn-end notice applies only to this delivery of the held pieces.
	/// Waiting for another seat or receiving a board note is not a delivery.
	pub fn held_revision(&self, member: &str) -> Option<u64> {
		self.pieces
			.iter()
			.any(|piece| piece.holder == member && piece.message.is_empty())
			.then(|| self.revisions.get(member).copied().unwrap_or_default())
	}

	fn moved(&mut self, member: &str) {
		let revision = self.revisions.entry(member.into()).or_default();
		*revision = revision.saturating_add(1);
	}

	/// A successfully enqueued wave advances its feeder's held work,
	/// even though the feeder stays responsible for returning the result.
	pub fn enqueued(&mut self, member: &str) {
		if self.held_revision(member).is_some() {
			self.moved(member);
		}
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
			host_message: None,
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
				.all(|p| p.holder != who || !p.message.is_empty())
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

	/// Destinations of an actual pass after applying each held piece's round budget.
	pub fn pass_targets(&self, doc: &Topology, from: &str) -> BTreeSet<String> {
		routes(doc)
			.into_iter()
			.filter(|e| {
				e.from == from
					&& self
						.pieces
						.iter()
						.any(|p| p.holder == from && p.message.is_empty() && e.enabled(p))
			})
			.map(|e| e.to)
			.collect()
	}

	pub fn pass(
		&mut self,
		doc: &Topology,
		from: &str,
		text: &str,
	) -> Result<Vec<Notice>, &'static str> {
		self.can_act(from)?;
		let edges = routes(doc);
		let mut next = Vec::new();
		for piece in self
			.pieces
			.iter()
			.filter(|p| p.holder == from && p.message.is_empty())
		{
			let targets = piece.targets(&edges);
			if targets.is_empty() {
				return Err(
					"No pass pair is available for this work. Return it at its destination.",
				);
			}
			for (target, backs) in targets {
				next.push(piece.passed(target, backs, text));
			}
		}
		self.pieces
			.retain(|p| p.holder != from || !p.message.is_empty());
		self.pieces.extend(next);
		self.moved(from);
		Ok(self.wake(doc))
	}

	/// Return a final message to its asker or the Conductor, or pass it to
	/// the only next seat. A queue requires explicit items and has no receiver.
	pub fn host_return(
		&self,
		doc: &Topology,
		from: &str,
		message: &str,
		input: &ConfirmedInput,
	) -> Option<(Self, Vec<Notice>)> {
		self.can_act(from).ok()?;
		let mut next = self.clone();
		let exit = doc.exit_points.iter().any(|id| id == from);
		let edges = routes(doc);
		let mut addresses = BTreeSet::new();
		let mut pieces = Vec::new();
		for piece in next.pieces {
			if piece.holder != from || piece.node_task.is_some() || !piece.message.is_empty() {
				pieces.push(piece);
			} else if exit || piece.asker.is_some() {
				let key = piece.asker.clone().unwrap_or_default();
				next.answers.entry(key).or_default().push(message.into());
				addresses.insert(piece.asker);
			} else {
				let targets = piece.targets(&edges);
				if targets.len() != 1 {
					pieces.push(piece);
					continue;
				}
				let (to, backs) = targets.into_iter().next()?;
				if queued_slots(doc)
					.iter()
					.any(|slot| slot.members.contains(to))
				{
					pieces.push(piece);
					continue;
				}
				let mut passed = piece.passed(to, backs, message);
				if doc
					.participants
					.iter()
					.any(|p| matches!(p, super::Participant::Node { id, .. } if id == to))
				{
					passed.host_message = Some((input.thread, input.message));
				}
				pieces.push(passed);
			}
		}
		next.pieces = pieces;
		let notices = next.release(doc, addresses);
		Some((next, notices))
	}

	pub fn holds_node_work(&self, task: uuid::Uuid) -> bool {
		self.pieces
			.iter()
			.any(|piece| piece.node_task == Some(task))
	}

	pub fn return_links(&self, holder: &str) -> BTreeMap<String, BTreeSet<String>> {
		let mut links = BTreeMap::<String, BTreeSet<String>>::new();
		for p in self
			.pieces
			.iter()
			.filter(|p| p.holder == holder && p.message.is_empty())
		{
			if let (Some(thread), Some(asker)) = (&p.ask_thread, &p.asker) {
				links
					.entry(thread.clone())
					.or_default()
					.insert(asker.clone());
			}
		}
		links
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

	/// Pin only records attached by the host to the pieces being bound.
	/// An explicit pass may release an earlier, buffered Host Return.
	pub fn node_inputs(&self, seat: &str, initial: &[ConfirmedInput]) -> Vec<ConfirmedInput> {
		let mut inputs = initial.to_vec();
		let mut seen: BTreeSet<_> = initial.iter().map(|pin| pin.message).collect();
		for (thread, message) in self
			.pieces
			.iter()
			.filter(|piece| piece.ready_for_node(seat))
			.filter_map(|piece| piece.host_message)
		{
			if seen.insert(message) {
				inputs.push(ConfirmedInput {
					thread,
					message,
					attachments: vec![],
				});
			}
		}
		inputs
	}

	/// Bind just the pieces delivered in this Node notice to the source Task.
	pub fn bind_node(&mut self, from: &str, task: uuid::Uuid) -> Result<(), &'static str> {
		let mut found = false;
		for piece in self.pieces.iter_mut().filter(|p| p.ready_for_node(from)) {
			piece.node_task = Some(task);
			piece.host_message = None;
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
		let held = |p: &Piece| p.holder == from && p.message.is_empty() && p.node_task == task;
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
		let addresses: BTreeSet<_> = self
			.pieces
			.iter()
			.filter(|p| held(p))
			.map(|p| p.asker.clone())
			.collect();
		self.pieces.retain(|p| !held(p));
		self.moved(from);
		for address in &addresses {
			self.answers
				.entry(address.clone().unwrap_or_default())
				.or_default()
				.push(text.into());
		}
		Ok(self.release(doc, addresses))
	}

	fn release(&mut self, doc: &Topology, addresses: BTreeSet<Option<String>>) -> Vec<Notice> {
		let mut notices = Vec::new();
		for address in addresses {
			let key = address.clone().unwrap_or_default();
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
				.filter(|e| e.to == id && !matches!(e.class, Class::Back(_)))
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
			self.moved(id);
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

struct Route {
	from: String,
	to: String,
	source: String,
	class: Class,
}

impl Route {
	fn enabled(&self, piece: &Piece) -> bool {
		match self.class {
			Class::Ordinary => true,
			Class::Peer => false,
			Class::Back(limit) | Class::RingStart(limit) => {
				piece.rounds.get(&self.source).copied().unwrap_or_default() < limit
			}
		}
	}
}

fn routes(doc: &Topology) -> Vec<Route> {
	let mut check = Check::default();
	check
		.kinds
		.extend(doc.participants.iter().map(|p| (p.id(), p.kind())));
	expand(doc, &mut check)
		.edges()
		.filter(|e| e.traffic == Traffic::Pass)
		.map(|e| Route {
			from: e.pair[0].into(),
			to: e.pair[1].into(),
			class: e.class,
			source: e.source.to_string(),
		})
		.collect()
}

fn can_reach(edges: &[Route], piece: &Piece, join: &str) -> bool {
	let mut todo = vec![piece.holder.as_str()];
	let mut seen = BTreeSet::new();
	while let Some(from) = todo.pop() {
		if !seen.insert(from) {
			continue;
		}
		for e in edges
			.iter()
			.filter(|e| e.from == from && !matches!(e.class, Class::Back(_)) && e.enabled(piece))
		{
			if e.to == join {
				return true;
			}
			todo.push(&e.to);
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

/// These operations can delegate beyond a conducted team's written pairs.
pub fn prohibited_tool(name: &str) -> bool {
	name.starts_with("subnode_")
		|| matches!(
			name,
			"delete_subnode"
				| "task_create"
				| "task_delegate"
				| "task_assign"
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

/// Extract every declared Work Queue slot and its derived subgraph boundaries
/// directly from `doc.shape` (ADR 0193).
pub fn queued_slots(doc: &Topology) -> Vec<QueuedSlot> {
	let mut check = Check::default();
	for p in &doc.participants {
		check.kinds.insert(p.id(), p.kind());
	}
	expand(doc, &mut check)
		.queues
		.into_iter()
		.map(|q| QueuedSlot {
			queue: q.queue.into(),
			members: q.members.into_iter().map(Into::into).collect(),
			entries: q.entries.into_iter().map(Into::into).collect(),
			exits: q.exits.into_iter().map(Into::into).collect(),
			upstream: q.upstream.into_iter().map(Into::into).collect(),
		})
		.collect()
}

/// Check whether `caller` is permitted to enqueue waves into `queue`.
/// Upstream feeders (such as a `star` hub) may enqueue; Participants inside
/// the queued body itself may not self-enqueue directly (ADR 0193).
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
	// Routing replaces the Subnode coordination list. Every participant
	// still declares the outcome of its own Task, including a queue item.
	names.push("task_outcome");
	let may_enqueue = slots
		.iter()
		.any(|slot| slot.upstream.contains(id) && !slot.members.contains(id));
	for (name, available) in [
		(
			"ask",
			doc.threads
				.iter()
				.any(|l| l.ask.iter().any(|[a, _]| a == id)),
		),
		(
			"pass",
			doc.threads
				.iter()
				.any(|l| l.pass.iter().any(|[a, _]| a == id)),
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

fn shape_units(
	value: &serde_json::Value,
	path: &str,
	out: &mut BTreeMap<String, (serde_json::Value, String)>,
) -> serde_json::Value {
	use serde_json::Value;
	match value {
		Value::Array(items) => Value::Array(
			items
				.iter()
				.enumerate()
				.map(|(i, item)| shape_units(item, &format!("{path}/{i}"), out))
				.collect(),
		),
		Value::Object(fields) => {
			let local: serde_json::Map<_, _> = fields
				.iter()
				.filter(|(k, _)| *k != "why")
				.map(|(k, v)| (k.clone(), shape_units(v, &format!("{path}/{k}"), out)))
				.collect();
			if let Some(why) = fields.get("why").and_then(Value::as_str) {
				let operator = local.keys().next().cloned();
				out.insert(path.into(), (Value::Object(local), why.into()));
				serde_json::json!(operator)
			} else {
				Value::Object(local)
			}
		}
		other => other.clone(),
	}
}
fn units(doc: &Topology) -> BTreeMap<String, (serde_json::Value, String)> {
	use serde_json::json;
	let mut units = BTreeMap::new();
	shape_units(&json!(doc.shape), "shape", &mut units);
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
				json!({"queue": lb.queue, "source": lb.source, "scaling": lb.scaling, "completion_criteria": lb.completion_criteria}),
				lb.why.clone(),
			),
		);
	}
	units
}
/// Identify an edited unit whose rationale was carried over verbatim. Shape
/// children have their own rationale and are compared independently.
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

pub fn change_reasons(old: Option<&Topology>, new: &Topology) -> Vec<String> {
	let before = old.map(units).unwrap_or_default();
	units(new)
		.into_iter()
		.filter_map(|(path, unit)| {
			(before.get(&path) != Some(&unit)).then(|| format!("{path}: {}", unit.1))
		})
		.collect()
}
