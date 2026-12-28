//! Work held by Participants. The host serializes transitions on the Card row
//! and writes each resulting notice in the same transaction.
pub mod deadlock;
mod migration;

use super::work_queue::{QueueItemRecord, QueueItemStatus};
use super::{BackPass, LoopControl, Pair, ParticipantKind, Topology, Wake};
use crate::agent_result::{DeferredExchange, HostNotice, NoticeText, Said, TeamNotice, Writer};
use crate::federation::execution::node_handoff::ConfirmedInput;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// The scope is the issuing Run or, for host commands, the Card trace.
pub fn ask_request_id(scope: uuid::Uuid, operation: &str) -> String {
	format!(
		"req-{}",
		uuid::Uuid::new_v5(&scope, format!("ask:{operation}").as_bytes()).simple()
	)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Work {
	pieces: Vec<Piece>,
	waiting: BTreeSet<String>,
	answers: BTreeMap<String, Vec<NoticeText>>,
	/// Moves of each holder's delivered work. A turn-end reminder counts
	/// only against one delivery of the held pieces (ADR 0216).
	#[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
	revisions: BTreeMap<String, u64>,
	/// Texts handed to External Agent seats so far, for [`Piece::release`].
	#[serde(default, skip_serializing_if = "is_zero")]
	releases: u64,
}

fn is_zero(value: &u64) -> bool {
	*value == 0
}

impl Work {
	/// Whether `holder` currently holds any open Ask obligation (including a
	/// keyed Ask reassigned across a Topology Migration where the current graph
	/// no longer has an incoming Ask or Pass route, ADR 0213 and ADR 0272).
	pub fn has_open_ask(&self, holder: &str) -> bool {
		self.pieces
			.iter()
			.any(|piece| piece.holder == holder && piece.asker.is_some())
	}

	/// Every text that this work carries. An empty one says that the holder has
	/// already received it, so a caller must not fill it.
	pub(crate) fn texts_mut(&mut self) -> impl Iterator<Item = &mut NoticeText> {
		self.pieces
			.iter_mut()
			.flat_map(|piece| piece.message.iter_mut().chain(piece.given.as_mut()))
			.chain(self.answers.values_mut().flatten())
	}
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Piece {
	#[serde(default, skip_serializing_if = "Option::is_none")]
	id: Option<String>,
	/// Only host-routed returns on this branch can supply delivery evidence.
	/// Old, already-running work has no complete record of this association.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	answered: Option<BTreeSet<String>>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	delivery: Option<uuid::Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	node_task: Option<uuid::Uuid>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	queue_item: Option<String>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	request_id: Option<String>,
	/// The Completion Message a Host Return carries to a Node, with the
	/// attachments the Node may read. Cleared when the piece binds a Node Task.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	host_message: Option<ConfirmedInput>,
	holder: String,
	// None is the Conductor. A Participant may ask once per waiting turn.
	asker: Option<String>,
	#[serde(default)]
	ask_thread: Option<String>,
	rounds: BTreeMap<String, u64>,
	/// What waits for the holder, and empty once delivered: the words that hand the work
	/// over, with what Aidash says about them.
	message: Vec<NoticeText>,
	/// The delivered text, kept to split a joined file delivery or for a seat
	/// whose replacement cannot read its predecessor's inputs (ADR 0252).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	given: Option<NoticeText>,
	/// The Run that wrote `message`, or `None` when the host did. The text can wait at
	/// a join or be sent again, and its reads must stay with that Run (ADR 0221).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	posted_by: Option<uuid::Uuid>,
	/// Which release handed the piece to its holder, for kept texts and
	/// every result of a Work Queue item. The [`Notice`] names it, because
	/// an unrelated post can have the same text, and another notice can still be held.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	release: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PieceOrigin<'a> {
	Handoff,
	Ask {
		asker: &'a str,
		thread: Option<&'a str>,
		request_id: Option<&'a str>,
	},
}
impl PieceOrigin<'_> {
	pub fn render(self, body: &str) -> String {
		match self {
			Self::Ask {
				request_id: Some(id),
				..
			} => format!("[request_id: {id}]\n{body}"),
			_ => body.to_owned(),
		}
	}
}
impl Piece {
	fn origin(&self) -> PieceOrigin<'_> {
		match &self.asker {
			Some(asker) => PieceOrigin::Ask {
				asker,
				thread: self.ask_thread.as_deref(),
				request_id: self.request_id.as_deref(),
			},
			None => PieceOrigin::Handoff,
		}
	}
	/// The one text this piece delivers, labelled with its Ask and its result reference.
	fn take_delivery(&mut self, keep: bool) -> NoticeText {
		let mut aidash = Vec::new();
		if let PieceOrigin::Ask {
			request_id: Some(id),
			..
		} = self.origin()
		{
			aidash.push(HostNotice::Team(TeamNotice::AskRequest {
				request_id: id.to_owned(),
			}));
		}
		if let Some(delivery) = self.delivery {
			aidash.push(HostNotice::Team(TeamNotice::ResultReference { delivery }));
		}
		let mut words = Vec::new();
		for part in std::mem::take(&mut self.message) {
			match part {
				NoticeText::Words(said) => words.push(said),
				NoticeText::Aidash(notice) => aidash.push(*notice),
				NoticeText::Work {
					aidash: said,
					words: text,
				} => {
					aidash.extend(said);
					words.extend(text);
				}
			}
		}
		// Words that no notice labels stay one text while one writer wrote them
		// all; otherwise each keeps its own writer.
		let mixed = words.windows(2).any(|pair| pair[0].by != pair[1].by);
		let text = if aidash.is_empty() && !mixed {
			let by = words.first().map_or(Writer::Unrecorded, |first| first.by);
			let producers = words
				.iter()
				.flat_map(|said| said.producers.iter().copied())
				.collect();
			let exchange = words.iter_mut().find_map(|said| said.exchange.take());
			let text = words
				.into_iter()
				.map(|said| said.text)
				.collect::<Vec<_>>()
				.join("\n\n");
			NoticeText::Words(Said {
				exchange,
				by,
				text,
				producers,
			})
		} else {
			NoticeText::Work { aidash, words }
		};
		self.given = keep.then(|| text.clone());
		text
	}

	/// Delivered work a Node notice can bind, as in `Work::bind_node`.
	fn ready_for_node(&self, seat: &str, queued: Option<&str>) -> bool {
		self.holder == seat
			&& self.message.is_empty()
			&& self.queue_item.as_deref() == queued
			&& self.node_task.is_none()
	}
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReadyReplyTargets {
	Empty,
	/// No Ask carries the supplied ID, and the ready Asks are plain ones,
	/// which have no ID to copy.
	Unkeyed,
	One,
	Multiple,
}
#[derive(Debug, PartialEq, Eq)]
pub enum ReplyRefusal {
	Stale,
	Unknown,
	Unkeyed,
	Ambiguous,
}
impl ReplyRefusal {
	pub fn message(&self) -> &'static str {
		match self {
			Self::Stale => "No matching handoff is ready for this return.",
			Self::Unknown => {
				"No matching request is ready for this return. Check the request_id of the current ask_request notice. Copy only its identifier into request_id and retry work_return with question set to null. Each new Ask has its own identifier."
			}
			Self::Unkeyed => {
				"The request waiting for this reply has no request ID. Retry work_return with both request_id and question set to null."
			}
			Self::Ambiguous => "Multiple requests are waiting for a reply; specify request_id.",
		}
	}
}
/// What a piece still has to deliver. Blank words are nothing to deliver: a piece
/// with no message holds work that was delivered and waits for its reply.
fn to_deliver(texts: impl IntoIterator<Item = NoticeText>) -> Vec<NoticeText> {
	texts
		.into_iter()
		.filter(|text| !matches!(text, NoticeText::Words(said) if said.text.is_empty()))
		.collect()
}
fn host_returned(input: &ConfirmedInput) -> NoticeText {
	TeamNotice::HostReturned {
		message: input.message,
	}
	.into()
}

/// Count matching logical addresses after filtering by the supplied key.
pub fn resolve_reply<'a>(
	provided: Option<&str>,
	targets: impl IntoIterator<Item = PieceOrigin<'a>>,
) -> Result<(), ReplyRefusal> {
	use ReadyReplyTargets::*;
	let ready: BTreeSet<_> = targets.into_iter().collect();
	let matches = ready
		.iter()
		.filter(|origin| {
			provided.is_none_or(
				|id| matches!(origin, PieceOrigin::Ask{request_id:Some(key),..} if *key==id),
			)
		})
		.count();
	// Only plain Asks (and Handoffs) are ready: no ID exists to copy.
	let unkeyed = || {
		ready.iter().any(|origin| {
			matches!(
				origin,
				PieceOrigin::Ask {
					request_id: None,
					..
				}
			)
		}) && !ready.iter().any(|origin| {
			matches!(
				origin,
				PieceOrigin::Ask {
					request_id: Some(_),
					..
				}
			)
		})
	};
	let ready = match matches {
		0 if provided.is_some() && unkeyed() => Unkeyed,
		0 => Empty,
		1 => One,
		_ => Multiple,
	};
	match (provided, ready) {
		(None, Empty) => Err(ReplyRefusal::Stale),
		(Some(_), Empty) => Err(ReplyRefusal::Unknown),
		(_, Unkeyed) => Err(ReplyRefusal::Unkeyed),
		(None, One) | (Some(_), One) => Ok(()),
		(None, Multiple) | (Some(_), Multiple) => Err(ReplyRefusal::Ambiguous),
	}
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct HeldRequest {
	pub request_id: Option<String>,
	pub asker: Option<String>,
	pub ask_thread: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Notice {
	pub recipient: Option<String>,
	pub messages: Vec<NoticeText>,
	/// Releases named by [`Given::piece`] for kept texts and Work Queue
	/// results. Empty for a note and an answer.
	pub pieces: Vec<u64>,
}

/// A text the seat was given for work it still holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Given<'a> {
	/// Names this delivery within its [`Work`].
	pub piece: u64,
	/// The request ID, when the work is a keyed Ask.
	pub request: Option<&'a str>,
	/// The Run that wrote the text, or `None` when the host did.
	pub author: Option<uuid::Uuid>,
	pub text: &'a NoticeText,
}

/// What the host knows about a piece that a [`Notice`] names. A piece without this record
/// is unknown, which is never the same as [`PieceContent::NoResult`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PieceContent {
	/// The Work Queue result with this delivery reference.
	Result(uuid::Uuid),
	/// Other work, such as an Ask or a pass.
	NoResult,
}

/// What one Run wrote in a notice for one Ask, or for other work.
#[derive(Debug, PartialEq, Eq)]
pub struct NoticePart {
	pub request: Option<String>,
	/// The Run that wrote the texts, or `None` for a note and for the host's words.
	pub author: Option<uuid::Uuid>,
	pub messages: Vec<NoticeText>,
	/// The held work these texts belong to, as in [`Notice::pieces`].
	pub pieces: Vec<u64>,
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
	pub fn notice(&self) -> TeamNotice {
		let [from, to] = &self.pair;
		TeamNotice::RoundCeiling {
			thread: self.thread.clone(),
			from: from.clone(),
			to: to.clone(),
			ceiling: self.ceiling,
		}
	}
}

#[derive(Debug)]
pub struct PassResult {
	pub notices: Vec<Notice>,
	pub destinations: BTreeMap<String, BTreeSet<String>>,
	/// The keyed Asks whose work each destination got, and `None` when it got other
	/// work too. A join can hold the text back, so no notice may name them yet.
	pub requests: BTreeMap<String, BTreeSet<Option<String>>>,
	/// How many pieces the Pass added, for [`Work::record_author`].
	pub added: usize,
	/// Return Threads and askers for pieces that broke at an Exit Point.
	/// Some(empty) means there was a return without an ask Thread.
	pub returned_links: Option<BTreeMap<String, BTreeSet<String>>>,
	pub ceilings_reached: BTreeSet<RoundCeilingReached>,
}

pub(super) const UNLINKED_ASK: &str = concat!(
	"Use the Thread ID declared in the Topology (threads[].id). ",
	"Check that you can write there and that the Thread allows you to ask this recipient."
);

pub const CIRCULAR_WAIT: &str = "This ask would create a circular wait.";

impl Work {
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

	/// Report cycles among outstanding asks and blocked joins after work changes hands.
	pub fn wait_cycle_with<'a>(&'a self, doc: &'a Topology) -> Option<Vec<&'a str>> {
		let routes = routes(doc);
		let join_blockers = self.join_blocker_pieces(&routes);
		let mut participant_set: BTreeSet<&str> = self.waiting.iter().map(String::as_str).collect();
		for (join, blockers) in &join_blockers {
			participant_set.insert(join);
			for piece in blockers {
				participant_set.insert(piece.holder.as_str());
			}
		}
		for piece in &self.pieces {
			if let Some(asker) = piece.asker.as_deref()
				&& self.waiting.contains(asker)
			{
				participant_set.insert(piece.holder.as_str());
			}
		}
		let participants: Vec<&str> = participant_set.into_iter().collect();
		let by_id: BTreeMap<_, _> = participants
			.iter()
			.enumerate()
			.map(|(index, id)| (*id, index))
			.collect();
		let mut edges = vec![vec![]; participants.len()];
		for piece in &self.pieces {
			if let Some(asker) = piece.asker.as_deref()
				&& self.waiting.contains(asker)
				&& let (Some(&from), Some(&to)) =
					(by_id.get(asker), by_id.get(piece.holder.as_str()))
			{
				edges[from].push(to);
			}
		}
		for (join, blockers) in join_blockers {
			if let Some(&from) = by_id.get(join) {
				for piece in blockers {
					if let Some(&to) = by_id.get(piece.holder.as_str()) {
						edges[from].push(to);
					}
				}
			}
		}
		super::task_plan::find_cycle(&edges)
			.map(|cycle| cycle.into_iter().map(|index| participants[index]).collect())
	}

	fn join_blocker_pieces<'a>(&'a self, edges: &[Route<'_>]) -> Vec<(&'a str, Vec<&'a Piece>)> {
		let pending_holders: BTreeSet<&str> = self
			.pieces
			.iter()
			.filter(|p| !p.message.is_empty())
			.map(|p| p.holder.as_str())
			.collect();
		let mut result = Vec::new();
		for id in pending_holders {
			let parents: BTreeSet<_> = edges
				.iter()
				.filter(|e| e.to == id && e.back.is_none())
				.map(|e| e.from)
				.collect();
			if parents.len() > 1 {
				let blockers: Vec<&Piece> = self
					.pieces
					.iter()
					.filter(|piece| piece.holder != id && can_reach(edges, piece, id))
					.collect();
				if !blockers.is_empty() {
					result.push((id, blockers));
				}
			}
		}
		result
	}

	pub fn held_by(&self, who: &str) -> bool {
		self.can_act(who).is_ok()
	}

	pub fn waiting_for(&self, who: &str) -> Vec<String> {
		self.pieces
			.iter()
			.filter(|p| p.asker.as_deref() == Some(who))
			.map(|p| p.holder.clone())
			.collect::<BTreeSet<_>>()
			.into_iter()
			.collect()
	}

	pub fn join_waiting_for(&self, doc: &Topology, who: &str) -> Vec<String> {
		let edges = routes(doc);
		self.join_blocker_pieces(&edges)
			.into_iter()
			.find(|(join, _)| *join == who)
			.map(|(_, blockers)| {
				blockers
					.into_iter()
					.map(|p| p.holder.clone())
					.collect::<BTreeSet<_>>()
					.into_iter()
					.collect()
			})
			.unwrap_or_default()
	}

	pub fn is_empty(&self) -> bool {
		self.pieces.is_empty() && self.waiting.is_empty() && self.answers.is_empty()
	}

	pub fn is_settled_for(&self, members: &BTreeSet<String>) -> bool {
		!members.iter().any(|m| self.unfinished(m))
	}

	pub fn unfinished(&self, member: &str) -> bool {
		self.waiting.contains(member) || self.pieces.iter().any(|p| p.holder == member)
	}

	/// Every outstanding ask must still have its return Thread. Work from
	/// the Conductor must still be able to reach an Exit Point.
	/// The revision of the holder's delivered work, while it holds any.
	/// Waiting for another seat or reading a board note is no delivery.
	pub fn held_revision(&self, member: &str) -> Option<u64> {
		self.pieces
			.iter()
			.any(|p| p.holder == member && p.message.is_empty() && p.queue_item.is_none())
			.then(|| self.revisions.get(member).copied().unwrap_or_default())
	}

	fn moved(&mut self, member: &str) {
		let revision = self.revisions.entry(member.into()).or_default();
		*revision = revision.saturating_add(1);
	}

	/// A successfully enqueued wave advances its feeder's held work, even
	/// though the feeder stays responsible for returning the result.
	pub fn enqueued(&mut self, member: &str) {
		if self.held_revision(member).is_some() {
			self.moved(member);
		}
	}

	pub fn holds_node_work(&self, task: uuid::Uuid) -> bool {
		self.pieces.iter().any(|p| p.node_task == Some(task))
	}

	/// Pin the Completion Messages a Host Return attached to the pieces this
	/// Node notice binds. An explicit pass may release an earlier, buffered
	/// Host Return waiting at a join.
	pub fn node_inputs(
		&self,
		seat: &str,
		queued: Option<&str>,
		initial: &[ConfirmedInput],
	) -> Vec<ConfirmedInput> {
		let mut inputs = initial.to_vec();
		for input in self
			.pieces
			.iter()
			.filter(|p| p.ready_for_node(seat, queued))
			.filter_map(|p| p.host_message.as_ref())
		{
			if !inputs.iter().any(|pin| pin.message == input.message) {
				inputs.push(input.clone());
			}
		}
		inputs
	}

	/// Send a holder's final message on its behalf (ADR 0216): answer each
	/// Ask at its return address, return the Conductor's work from an Exit
	/// Point, or pass it along its only eligible route. A loop choice, several
	/// routes or a queue entry need the holder's decision, so such a piece
	/// stays held. `None` when the holder has no delivered work.
	pub fn host_return(
		&self,
		doc: &Topology,
		from: &str,
		input: &ConfirmedInput,
		max_rounds: u64,
	) -> Option<(Self, Vec<Notice>)> {
		self.can_act(from).ok()?;
		let mut next = self.clone();
		let exit = doc.exit_points.iter().any(|id| id == from);
		let routes = routes(doc);
		let edges: Vec<_> = routes.iter().filter(|e| e.from == from).collect();
		let controlled = edges.iter().any(|e| e.controlled());
		let queued: BTreeSet<_> = queued_slots(doc)
			.into_iter()
			.flat_map(|slot| slot.members)
			.collect();
		let mut addresses = BTreeSet::new();
		let mut returns = Vec::new();
		let mut pieces = Vec::new();
		for piece in std::mem::take(&mut next.pieces) {
			if piece.holder != from
				|| !piece.message.is_empty()
				|| piece.queue_item.is_some()
				|| piece.node_task.is_some()
			{
				pieces.push(piece);
				continue;
			}
			if piece.asker.is_some() || exit {
				if let (Some(asker), Some(id)) = (&piece.asker, &piece.request_id) {
					returns.push((asker.clone(), id.clone(), piece.answered.clone()));
				}
				addresses.insert(piece.asker.clone());
				continue;
			}
			let can_return = remaining_carriers(doc, &routes, &piece, max_rounds);
			let targets: Vec<_> = edges
				.iter()
				.filter(|e| {
					e.enabled(&piece, max_rounds)
						&& can_return.as_ref().is_none_or(|ids| ids.contains(e.to))
				})
				.collect();
			let mut destinations: BTreeSet<&str> = targets.iter().map(|e| e.to).collect();
			let sole = destinations.pop_first().filter(|_| destinations.is_empty());
			let Some(to) = sole.filter(|to| {
				!controlled && !queued.contains(*to) && targets.iter().all(|e| e.writable)
			}) else {
				pieces.push(piece);
				continue;
			};
			let mut copy = piece.clone();
			copy.holder = to.into();
			copy.delivery = None;
			copy.message = vec![host_returned(input)];
			copy.posted_by = None;
			copy.host_message = doc
				.participants
				.iter()
				.any(|p| p.id() == to && matches!(p, super::Participant::Node { .. }))
				.then(|| input.clone());
			for route in &targets {
				if let Some((_, key)) = &route.back {
					copy.answered = Some(BTreeSet::new());
					*copy.rounds.entry(key.clone()).or_default() += 1;
				}
			}
			pieces.push(copy);
		}
		next.pieces = pieces;
		for (asker, id, nested) in returns {
			for piece in next
				.pieces
				.iter_mut()
				.filter(|p| p.holder == asker && p.message.is_empty())
			{
				if let (Some(answers), Some(nested)) = (&mut piece.answered, &nested) {
					answers.extend(nested.iter().cloned());
					answers.insert(id.clone());
				} else {
					piece.answered = None;
				}
			}
		}
		next.moved(from);
		let notices = next.complete_answers(doc, &[host_returned(input)], addresses);
		Some((next, notices))
	}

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

	pub fn start_item(
		&mut self,
		doc: &Topology,
		entries: &BTreeSet<String>,
		text: &str,
	) -> Result<Vec<Notice>, &'static str> {
		self.start_item_with_rounds(doc, entries, text, BTreeMap::new())
	}

	pub fn start_item_with_rounds(
		&mut self,
		doc: &Topology,
		entries: &BTreeSet<String>,
		text: &str,
		rounds: BTreeMap<String, u64>,
	) -> Result<Vec<Notice>, &'static str> {
		if entries.is_empty() {
			return Err("Provide at least one queue entry.");
		}
		for id in entries {
			let Some(participant) = doc.participants.iter().find(|p| p.id() == id) else {
				return Err("No Participant has this queue entry ID.");
			};
			if participant.kind() == ParticipantKind::Person {
				return Err("A Person cannot receive assigned queue work.");
			}
		}
		for id in entries {
			self.receive_with(id, None, None, None, rounds.clone(), text);
		}
		Ok(self.wake(doc))
	}

	pub fn release(&mut self, doc: &Topology, who: &str) -> Result<Vec<Notice>, &'static str> {
		self.can_act(who)?;
		let ordinary = |p: &Piece| {
			p.holder == who
				&& p.message.is_empty()
				&& p.queue_item.is_none()
				&& p.node_task.is_none()
		};
		if !self.pieces.iter().any(ordinary) {
			return Err("No delivered work is ready for this Participant.");
		}
		self.pieces.retain(|p| !ordinary(p));
		Ok(self.wake(doc))
	}

	pub fn handoff_to(&mut self, doc: &Topology, who: &str, text: &str) -> Vec<Notice> {
		self.handoff_to_with(doc, who, None, None, BTreeMap::new(), text)
	}

	pub fn handoff_to_with(
		&mut self,
		doc: &Topology,
		who: &str,
		asker: Option<String>,
		ask_thread: Option<String>,
		rounds: BTreeMap<String, u64>,
		text: &str,
	) -> Vec<Notice> {
		self.receive_with(who, asker, ask_thread, None, rounds, text);
		self.wake(doc)
	}

	/// An outside holder this Pass handed an open Ask to. Its reply could never
	/// route back into the item, so the caller refuses the Pass. A separate Ask
	/// an outside expert already held before the Pass does not count.
	pub fn forwarded_ask_outside(
		&self,
		before: &Work,
		members: &BTreeSet<String>,
		pass: &PassResult,
	) -> Option<String> {
		let open_asks = |work: &Work, holder: &str| {
			work.pieces
				.iter()
				.filter(|p| p.holder == holder && p.request_id.is_some() && p.asker.is_some())
				.count()
		};
		pass.destinations
			.values()
			.flatten()
			.filter(|holder| !members.contains(*holder))
			.find(|holder| open_asks(self, holder.as_str()) > open_asks(before, holder.as_str()))
			.cloned()
	}

	/// The ordinary Pass wakes its recipients immediately. Stage only the
	/// destinations of this Pass. An outside expert holding a separate Ask
	/// remains in this item until its reply arrives.
	pub fn stage_exit(
		&mut self,
		members: &BTreeSet<String>,
		pass: &PassResult,
		text: &str,
	) -> Work {
		let mut staged = Work::default();
		self.pieces.retain(|piece| {
			if members.contains(&piece.holder)
				|| !pass
					.destinations
					.values()
					.any(|ids| ids.contains(&piece.holder))
				|| (piece.request_id.is_some() && piece.asker.is_some())
			{
				return true;
			}
			let mut output = piece.clone();
			output.message = to_deliver([NoticeText::agent(text)]);
			staged.pieces.push(output);
			false
		});
		staged
	}

	/// Add what Aidash says about the completion whose words these pieces carry.
	pub fn annotate(&mut self, notice: &NoticeText) {
		for piece in &mut self.pieces {
			piece.message.push(notice.clone());
		}
	}

	/// Assign references before merging with the parent. Delayed joins keep the
	/// association on the piece, never in text supplied by a Participant.
	pub fn label_results(
		&mut self,
		mut assign: impl FnMut(&str, Option<&BTreeSet<String>>) -> uuid::Uuid,
	) {
		for piece in &mut self.pieces {
			let id = assign(&piece.holder, piece.answered.as_ref());
			piece.delivery = Some(id);
			piece.answered = Some(BTreeSet::new());
		}
	}

	/// Only pieces drained by wake() have actually reached this handoff. `only` names
	/// the pieces of one message, and the references of all others stay: a recipient can
	/// hold results whose own message was held back. No names means no results.
	pub fn take_released_results(
		&mut self,
		recipient: &str,
		only: Option<&[u64]>,
	) -> Vec<uuid::Uuid> {
		self.pieces
			.iter_mut()
			.filter(|piece| piece.holder == recipient && piece.message.is_empty())
			.filter(|piece| {
				only.is_none_or(|only| piece.release.is_some_and(|release| only.contains(&release)))
			})
			.filter_map(|piece| piece.delivery.take())
			.collect()
	}

	/// Whether `seat` still holds one of the pieces a notice names. It can end its turn
	/// while the notice is held back, and its work goes with that turn.
	pub fn holds_any(&self, seat: &str, pieces: &[u64]) -> bool {
		self.pieces.iter().any(|piece| {
			piece.holder == seat
				&& piece
					.release
					.is_some_and(|release| pieces.contains(&release))
		})
	}

	/// The host sends `result` in words of its own, so no notice names it any more.
	pub fn forget_released_result(&mut self, result: uuid::Uuid) {
		for piece in &mut self.pieces {
			if piece.message.is_empty() && piece.delivery == Some(result) {
				piece.delivery = None;
			}
		}
	}

	/// What each of the released `pieces` is that `seat` still holds. This comes from the
	/// host's own record and never from a reference in a text. A piece that is not in the
	/// answer is not held any more, and nothing is known about it here.
	pub fn contents_of(&self, seat: &str, pieces: &[u64]) -> BTreeMap<u64, PieceContent> {
		self.pieces
			.iter()
			.filter(|piece| piece.holder == seat)
			.filter_map(|piece| {
				let content = piece
					.delivery
					.map_or(PieceContent::NoResult, PieceContent::Result);
				Some((piece.release?, content))
			})
			.filter(|(release, _)| pieces.contains(release))
			.collect()
	}

	/// The results in a seat's work that still wait for other work before their release.
	pub fn waiting_results(&self, seat: &str) -> BTreeSet<uuid::Uuid> {
		self.pieces
			.iter()
			.filter(|piece| piece.holder == seat && !piece.message.is_empty())
			.filter_map(|piece| piece.delivery)
			.collect()
	}

	/// The results in a seat's work that no message has carried yet, whether they are
	/// released or still wait.
	pub fn unsent_results(&self, seat: &str) -> BTreeSet<uuid::Uuid> {
		self.pieces
			.iter()
			.filter(|piece| {
				piece.holder == seat && (piece.release.is_some() || !piece.message.is_empty())
			})
			.filter_map(|piece| piece.delivery)
			.collect()
	}

	/// Accumulate branches without draining their messages before judgment.
	pub fn stage_outputs(&mut self, outputs: Work) {
		self.pieces.extend(outputs.pieces);
	}

	/// Move the pieces held by `holders` into a new `Work`, keeping the rest.
	/// One Pass can select a Back Pass and a forward pair together; only the
	/// corrective pieces may leave before the item's Goal judgment.
	pub fn split_holders(&mut self, holders: &BTreeSet<String>) -> Work {
		let (split, kept): (Vec<_>, Vec<_>) = std::mem::take(&mut self.pieces)
			.into_iter()
			.partition(|piece| holders.contains(&piece.holder));
		self.pieces = kept;
		Work {
			pieces: split,
			waiting: BTreeSet::new(),
			answers: BTreeMap::new(),
			revisions: BTreeMap::new(),
			releases: 0,
		}
	}

	pub fn take_outside(&mut self, members: &BTreeSet<String>) -> Work {
		let mut kept = Vec::with_capacity(self.pieces.len());
		let mut outside = Vec::new();
		for mut piece in std::mem::take(&mut self.pieces) {
			if members.contains(&piece.holder) {
				kept.push(piece);
			} else {
				piece.queue_item = None;
				outside.push(piece);
			}
		}
		self.pieces = kept;
		Work {
			pieces: outside,
			waiting: BTreeSet::new(),
			answers: BTreeMap::new(),
			revisions: BTreeMap::new(),
			releases: 0,
		}
	}

	pub fn absorb(&mut self, doc: &Topology, other: Work) -> Vec<Notice> {
		for mut piece in other.pieces {
			piece.queue_item = None;
			if piece.message.is_empty() {
				piece.message = vec![TeamNotice::DeliveredEarlier.into()];
				piece.posted_by = None;
			}
			self.pieces.push(piece);
		}
		self.wake(doc)
	}

	pub fn drop_bound(&mut self, holder: &str, item: &str) {
		self.pieces
			.retain(|p| !(p.holder == holder && p.queue_item.as_deref() == Some(item)));
	}

	pub fn drop_bound_item(&mut self, item: &str) {
		self.pieces
			.retain(|p| p.queue_item.as_deref() != Some(item));
	}

	fn receive(
		&mut self,
		holder: &str,
		asker: Option<String>,
		ask_thread: Option<String>,
		text: &str,
	) {
		self.receive_with(holder, asker, ask_thread, None, BTreeMap::new(), text);
	}

	fn receive_with(
		&mut self,
		holder: &str,
		asker: Option<String>,
		ask_thread: Option<String>,
		request_id: Option<String>,
		rounds: BTreeMap<String, u64>,
		text: &str,
	) {
		self.pieces.push(Piece {
			id: None,
			answered: Some(BTreeSet::new()),
			delivery: None,
			node_task: None,
			queue_item: None,
			request_id,
			host_message: None,
			holder: holder.into(),
			asker,
			ask_thread,
			rounds,
			message: to_deliver([NoticeText::unrecorded(text)]),
			given: None,
			posted_by: None,
			release: None,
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
		self.ask_inner(doc, from, thread, to, text, None)
	}

	pub fn ask_request(
		&mut self,
		doc: &Topology,
		from: &str,
		thread: &str,
		to: &str,
		text: &str,
		request_id: impl Into<String>,
	) -> Result<Vec<Notice>, &'static str> {
		let request_id = request_id.into();
		if request_id.trim().is_empty() {
			return Err("A non-blank request_id is required.");
		}
		if self
			.pieces
			.iter()
			.any(|p| p.request_id.as_deref() == Some(request_id.as_str()))
		{
			return Err("Duplicate request_id.");
		}
		self.ask_inner(doc, from, thread, to, text, Some(request_id))
	}

	/// A host correction can replace multiple closed requests in the same round.
	/// The original Ask route, cycle and holder checks still apply to each one.
	pub fn correction_request(
		&mut self,
		doc: &Topology,
		from: &str,
		thread: &str,
		to: &str,
		text: &str,
		id: &str,
	) -> Result<Vec<Notice>, &'static str> {
		let waiting = self.waiting.remove(from);
		let result = self.ask_request(doc, from, thread, to, text, id);
		if waiting {
			self.waiting.insert(from.into());
		}
		result
	}

	pub(super) fn declared_ask(doc: &Topology, from: &str, thread: &str, to: &str) -> bool {
		doc.threads.iter().any(|link| {
			link.id == thread
				&& link.writers.iter().any(|w| w == from)
				&& link.ask.iter().any(|[a, b]| a == from && b == to)
		})
	}
	fn ask_inner(
		&mut self,
		doc: &Topology,
		from: &str,
		thread: &str,
		to: &str,
		text: &str,
		request_id: Option<String>,
	) -> Result<Vec<Notice>, &'static str> {
		self.can_act(from)?;
		if !Self::declared_ask(doc, from, thread, to) {
			return Err(UNLINKED_ASK);
		}
		let edges = routes(doc);
		let join_blockers: BTreeMap<&str, Vec<&str>> = self
			.join_blocker_pieces(&edges)
			.into_iter()
			.map(|(join, blockers)| {
				(
					join,
					blockers.into_iter().map(|p| p.holder.as_str()).collect(),
				)
			})
			.collect();
		let mut pending = vec![to];
		let mut checked = BTreeSet::new();
		while let Some(participant) = pending.pop() {
			if participant == from {
				return Err(CIRCULAR_WAIT);
			}
			if checked.insert(participant) {
				if self.waiting.contains(participant) {
					pending.extend(self.pieces.iter().filter_map(|piece| {
						(piece.asker.as_deref() == Some(participant))
							.then_some(piece.holder.as_str())
					}));
				}
				if let Some(deps) = join_blockers.get(participant) {
					pending.extend(deps.iter().copied());
				}
			}
		}
		self.waiting.insert(from.into());
		self.receive_with(
			to,
			Some(from.into()),
			Some(thread.into()),
			request_id,
			BTreeMap::new(),
			text,
		);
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
		self.pass_held(
			doc,
			from,
			&[NoticeText::agent(text)],
			choice,
			max_rounds,
			None,
		)
	}

	fn pass_held(
		&mut self,
		doc: &Topology,
		from: &str,
		text: &[NoticeText],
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
		let mut requests = BTreeMap::<String, BTreeSet<Option<String>>>::new();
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
				copy.delivery = None;
				copy.queue_item = None;
				copy.message = to_deliver(text.iter().cloned());
				copy.posted_by = None;
				requests
					.entry(target.into())
					.or_default()
					.insert(copy.asker.as_ref().and(copy.request_id.clone()));
				for route in routes {
					if let Some((back, key)) = &route.back {
						copy.answered = Some(BTreeSet::new());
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
		let added = next.len();
		self.pieces.extend(next);
		self.moved(from);
		Ok(PassResult {
			notices: self.complete_answers(doc, text, addresses),
			destinations,
			requests,
			added,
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

	pub fn return_links_for_request(
		&self,
		holder: &str,
		request_id: &str,
	) -> BTreeMap<String, BTreeSet<String>> {
		return_links(self.pieces.iter().filter(|p| {
			p.holder == holder
				&& p.message.is_empty()
				&& p.queue_item.is_none()
				&& p.request_id.as_deref() == Some(request_id)
		}))
	}

	pub fn ready_origins<'a>(
		&'a self,
		holder: &'a str,
		task: Option<uuid::Uuid>,
	) -> impl Iterator<Item = PieceOrigin<'a>> {
		self.pieces
			.iter()
			.filter(move |p| {
				p.holder == holder
					&& p.message.is_empty()
					&& p.queue_item.is_none()
					&& p.node_task == task
			})
			.map(Piece::origin)
	}
	pub fn render_pass(&self, holder: &str, text: &str) -> String {
		self.ready_origins(holder, None)
			.map(|o| o.render(text))
			.collect::<Vec<_>>()
			.join("\n\n")
	}
	/// The texts kept for the work this seat still holds.
	pub fn given(&self, seat: &str) -> impl Iterator<Item = Given<'_>> {
		self.pieces
			.iter()
			.filter(move |piece| piece.holder == seat && piece.message.is_empty())
			.filter_map(|piece| {
				Some(Given {
					piece: piece.release?,
					request: piece.asker.as_ref().and(piece.request_id.as_deref()),
					author: piece.posted_by,
					text: piece.given.as_ref()?,
				})
			})
	}

	/// Record that `run` wrote the newest `count` pieces. Call it right after the Ask,
	/// which adds one piece, or the Pass, which adds [`PassResult::added`]. A piece
	/// that the host wrote keeps no author.
	pub fn record_author(&mut self, count: usize, run: uuid::Uuid) {
		for piece in self.pieces.iter_mut().rev().take(count) {
			piece.posted_by = Some(run);
		}
	}

	/// Associate only the new, still waiting pieces of this Ask or Pass with
	/// its admitted files. A return can also wait for another branch to end.
	/// An immediate delivery has already taken its words out of both buffers.
	pub fn defer_exchange(
		&mut self,
		seat: &str,
		added: usize,
		returning: bool,
		exchange: &DeferredExchange,
	) -> bool {
		let mut held = false;
		for piece in self.pieces.iter_mut().rev().take(added) {
			if piece.holder == seat
				&& piece.posted_by == Some(exchange.author)
				&& let [NoticeText::Words(said)] = piece.message.as_mut_slice()
			{
				said.exchange = Some(Box::new(exchange.clone()));
				held = true;
			}
		}
		if returning
			&& let Some(NoticeText::Words(said)) = self
				.answers
				.get_mut(seat)
				.and_then(|texts| texts.last_mut())
		{
			said.exchange = Some(Box::new(exchange.clone()));
			held = true;
		}
		held
	}

	/// Split what one notice brings to a seat by Ask, author and exchange,
	/// so that the host can name the Ask in each
	/// delivery's key and keep each producer. `pieces` comes from the notice: only it
	/// tells which texts are held work, because a note can have the same text. The
	/// request ID and the author come from that work and never from a header a
	/// Participant wrote.
	/// A release without kept texts or delayed files stays in one part.
	pub fn split_by_request(
		&self,
		seat: &str,
		mut messages: Vec<NoticeText>,
		pieces: &[u64],
	) -> Vec<NoticePart> {
		let mut parts = Vec::<NoticePart>::new();
		// Work without a kept text stays in the one part of any other recipient. So does
		// work that the seat does not hold any more: its text is among the rest, and the
		// part has to name it, or it would look complete without it.
		let whole = || -> Vec<u64> {
			let kept: BTreeSet<_> = self.given(seat).map(|given| given.piece).collect();
			let rest = pieces.iter().filter(|&piece| !kept.contains(piece));
			rest.copied().collect()
		};
		for given in self
			.given(seat)
			.filter(|given| pieces.contains(&given.piece))
		{
			// What stays in `messages` is not held work: the host added it.
			let Some(index) = messages.iter().position(|text| text == given.text) else {
				continue;
			};
			let text = messages.remove(index);
			let same = parts.iter_mut().find(|part| {
				part.request.as_deref() == given.request
					&& part.author == given.author
					&& part.messages[0].exchange() == given.text.exchange()
			});
			match same {
				Some(part) => {
					part.messages.push(text);
					part.pieces.push(given.piece);
				}
				None => parts.push(NoticePart {
					request: given.request.map(str::to_owned),
					author: given.author,
					messages: vec![text],
					pieces: vec![given.piece],
				}),
			}
		}
		// An answer has no held piece. Its writer and exchange still travel
		// together when the last branch releases the buffered answers.
		if pieces.is_empty() {
			for text in messages.extract_if(.., |text| text.exchange().is_some()) {
				parts.push(NoticePart {
					request: None,
					author: text.exchange().map(|file| file.author),
					messages: vec![text],
					pieces: Vec::new(),
				});
			}
		}
		if !parts.is_empty() && parts.iter().all(|part| part.request.is_some()) {
			// The host added this to the Asks. Alone it would look like other work.
			for part in &mut parts {
				part.messages.extend(messages.iter().cloned());
				part.pieces.extend(whole());
			}
			return parts;
		}
		let host = parts
			.iter()
			.position(|part| part.request.is_none() && part.author.is_none());
		if let Some(index) = host {
			parts[index].messages.extend(messages);
			parts[index].pieces.extend(whole());
		} else if parts.is_empty() || !messages.is_empty() {
			parts.push(NoticePart {
				request: None,
				author: None,
				messages,
				pieces: whole(),
			});
		}
		// Other work goes before the Asks.
		parts.sort_by_key(|part| part.request.is_some());
		parts
	}

	pub fn held_requests(&self, holder: &str) -> Vec<HeldRequest> {
		self.ready_origins(holder, None)
			.collect::<BTreeSet<_>>()
			.into_iter()
			.map(|origin| match origin {
				PieceOrigin::Handoff => HeldRequest {
					request_id: None,
					asker: None,
					ask_thread: None,
				},
				PieceOrigin::Ask {
					asker,
					thread,
					request_id,
				} => HeldRequest {
					request_id: request_id.map(str::to_owned),
					asker: Some(asker.into()),
					ask_thread: thread.map(str::to_owned),
				},
			})
			.collect()
	}

	pub fn held_rounds(&self, who: &str) -> BTreeMap<String, u64> {
		let mut rounds = BTreeMap::new();
		for piece in self.pieces.iter().filter(|p| {
			p.holder == who
				&& p.message.is_empty()
				&& p.queue_item.is_none()
				&& p.node_task.is_none()
		}) {
			merge_rounds(&mut rounds, &piece.rounds);
		}
		rounds
	}

	pub fn bound_rounds(&self, item: &str) -> BTreeMap<String, u64> {
		let mut rounds = BTreeMap::new();
		for piece in self
			.pieces
			.iter()
			.filter(|p| p.queue_item.as_deref() == Some(item))
		{
			merge_rounds(&mut rounds, &piece.rounds);
		}
		rounds
	}

	pub fn item_rounds(&self) -> BTreeMap<String, u64> {
		let mut rounds = BTreeMap::new();
		for piece in &self.pieces {
			merge_rounds(&mut rounds, &piece.rounds);
		}
		rounds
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
		self.answer_held(doc, from, text, None, None)
	}

	pub fn answer_request(
		&mut self,
		doc: &Topology,
		from: &str,
		request_id: &str,
		text: &str,
	) -> Result<Vec<Notice>, &'static str> {
		self.answer_held(doc, from, text, None, Some(request_id))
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

	pub fn bind_queue_entries(
		&mut self,
		entries: &BTreeSet<String>,
		item: &str,
	) -> Result<(), &'static str> {
		if entries.is_empty() {
			return Err("Provide at least one queue entry.");
		}
		for holder in entries {
			self.can_act(holder)?;
		}
		for holder in entries {
			self.bind_queue(holder, item)?;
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
		manifest: &[NoticeText],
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
				messages: manifest.to_vec(),
				pieces: Vec::new(),
			});
		}
		Ok(PassResult {
			notices,
			destinations: BTreeMap::new(),
			requests: BTreeMap::new(),
			added: 0,
			returned_links: None,
			ceilings_reached: BTreeSet::new(),
		})
	}

	fn bound_returns(&self, item: &str) -> Vec<HeldRequest> {
		let mut origins = self
			.pieces
			.iter()
			.filter(|p| p.queue_item.as_deref() == Some(item))
			.map(|p| HeldRequest {
				asker: p.asker.clone(),
				ask_thread: p.ask_thread.clone(),
				request_id: p.request_id.clone(),
			})
			.collect::<BTreeSet<_>>();
		if origins.is_empty() {
			origins.insert(HeldRequest {
				asker: None,
				ask_thread: None,
				request_id: None,
			});
		}
		origins.into_iter().collect()
	}
	/// Absorb pieces extracted from an item's internal `Work` while preserving
	/// any return address and accumulated rounds bound to `item` in the parent.
	pub fn settle_outside(&mut self, doc: &Topology, item: &str, mut other: Work) -> Vec<Notice> {
		let origins = self.bound_returns(item);
		let bound_rounds = self.bound_rounds(item);
		self.drop_bound_item(item);
		for mut piece in std::mem::take(&mut other.pieces) {
			merge_rounds(&mut piece.rounds, &bound_rounds);
			if piece.asker.is_some() {
				other.pieces.push(piece);
				continue;
			}
			for origin in &origins {
				let mut copy = piece.clone();
				if origins.len() > 1 {
					copy.id = None;
				}
				copy.asker = origin.asker.clone();
				copy.ask_thread = origin.ask_thread.clone();
				copy.request_id = origin.request_id.clone();
				other.pieces.push(copy);
			}
		}
		self.absorb(doc, other)
	}

	/// Settle a bound item directly to downstream targets (e.g. Host Return or
	/// manifest delivery), preserving any bound return address and rounds.
	pub fn settle_bound_to(
		&mut self,
		doc: &Topology,
		item: &str,
		targets: &BTreeSet<String>,
		rounds: BTreeMap<String, u64>,
		text: &str,
	) -> Vec<Notice> {
		let origins = self.bound_returns(item);
		let mut merged = self.bound_rounds(item);
		merge_rounds(&mut merged, &rounds);
		self.drop_bound_item(item);
		for target in targets {
			for origin in &origins {
				self.receive_with(
					target,
					origin.asker.clone(),
					origin.ask_thread.clone(),
					origin.request_id.clone(),
					merged.clone(),
					text,
				);
			}
		}
		self.wake(doc)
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
		self.answer_held(doc, from, text, Some(task), None)
	}

	fn answer_held(
		&mut self,
		doc: &Topology,
		from: &str,
		text: &str,
		task: Option<uuid::Uuid>,
		request_id: Option<&str>,
	) -> Result<Vec<Notice>, &'static str> {
		self.can_act(from)?;
		let ready = |p: &Piece| {
			p.holder == from
				&& p.message.is_empty()
				&& p.queue_item.is_none()
				&& p.node_task == task
		};
		// Replay shares this path. Without keyed Asks, one implicit return
		// answers every plain Ask and Handoff it holds, so only a keyed Ask
		// makes an omitted ID ambiguous here. Admission also checks a supplied
		// ID with `resolve_reply` first (Subnode Journal `decide`, Work Queue returns).
		if task.is_none()
			&& request_id.is_none()
			&& self.ready_origins(from, None).any(|origin| {
				matches!(
					origin,
					PieceOrigin::Ask {
						request_id: Some(_),
						..
					}
				)
			}) {
			resolve_reply(None, self.ready_origins(from, None)).map_err(|e| e.message())?;
		}
		let held =
			|p: &Piece| ready(p) && request_id.is_none_or(|id| p.request_id.as_deref() == Some(id));
		if !self.pieces.iter().any(held) {
			return Err(resolve_reply(request_id, self.ready_origins(from, task))
				.err()
				.unwrap_or(ReplyRefusal::Stale)
				.message());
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
		// Propagate answers only to the work that was held by this asker.
		// Newly arrived work waiting at a join has not participated in the Ask.
		let returns: Vec<_> = self
			.pieces
			.iter()
			.filter(|p| held(p))
			.filter_map(|p| Some((p.asker.clone()?, p.request_id.clone()?, p.answered.clone())))
			.collect();
		self.pieces.retain(|p| !held(p));
		self.moved(from);
		for (asker, id, nested) in returns {
			for piece in self
				.pieces
				.iter_mut()
				.filter(|p| p.holder == asker && p.message.is_empty())
			{
				if let (Some(answers), Some(nested)) = (&mut piece.answered, &nested) {
					answers.extend(nested.iter().cloned());
					answers.insert(id.clone());
				} else {
					piece.answered = None;
				}
			}
		}
		Ok(self.complete_answers(doc, &[NoticeText::agent(text)], addresses))
	}

	fn complete_answers(
		&mut self,
		doc: &Topology,
		text: &[NoticeText],
		addresses: BTreeSet<Option<String>>,
	) -> Vec<Notice> {
		let mut notices = Vec::new();
		for address in addresses {
			let key = address.clone().unwrap_or_default();
			self.answers
				.entry(key.clone())
				.or_default()
				.extend_from_slice(text);
			if !self.pieces.iter().any(|p| p.asker == address) {
				self.waiting.remove(&key);
				notices.push(Notice {
					recipient: address,
					messages: self.answers.remove(&key).unwrap_or_default(),
					pieces: Vec::new(),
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
			// A delayed exchange must remain distinguishable from the Pass
			// that releases it, even for ordinary Agents and identical words.
			let keep = matches!(p, super::Participant::ExternalAgent { .. })
				|| self.pieces.iter().any(|piece| {
					piece.holder == id && piece.message.iter().any(|text| text.exchange().is_some())
				}) || doc
				.load_balancing
				.iter()
				.any(|q| q.members.iter().any(|m| m == id));
			let mut messages = vec![];
			let mut pieces = vec![];
			for piece in self
				.pieces
				.iter_mut()
				.filter(|p| p.holder == id && !p.message.is_empty())
			{
				let text = piece.take_delivery(keep);
				// Seats that keep pieces split by each piece's author/request.
				// Other recipients need any earlier authors attached on both
				// explicit releases and ordinary final Passes that release a join.
				messages.push(if !keep {
					text.with_producers(piece.posted_by)
				} else {
					text
				});
				piece.release = None;
				if keep || piece.delivery.is_some() {
					self.releases += 1;
					piece.release = Some(self.releases);
					pieces.push(self.releases);
				}
			}
			self.moved(id);
			notices.push(Notice {
				recipient: Some(id.into()),
				messages,
				pieces,
			});
		}
		notices
	}
}

fn merge_rounds(into: &mut BTreeMap<String, u64>, from: &BTreeMap<String, u64>) {
	for (key, &count) in from {
		let entry = into.entry(key.clone()).or_default();
		if count > *entry {
			*entry = count;
		}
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
	"conductor_ask",
	"queue_enqueue",
	"queue_delivery_read",
	"queue_delivery_ask",
	"queue_delivery_decide",
	"queue_wave_read",
	"report_invalid_input",
];

/// The Participant tool of Conductor Requests (ADR 0240). A Participant has it
/// only while its Card's Conductor binding answers with `request_reply`, so
/// [`tools`] never lists it; the host adds it beside the routed tools.
pub const CONDUCTOR_ASK: &str = "conductor_ask";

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
	// Index both ends of a pass once. Keep document order and handle shared
	// members even while validating an untrusted document.
	let mut by_member = BTreeMap::<&str, Vec<usize>>::new();
	let mut slots = Vec::with_capacity(doc.load_balancing.len());
	for queue in &doc.load_balancing {
		for member in &queue.members {
			by_member
				.entry(member.as_str())
				.or_default()
				.push(slots.len());
		}
		slots.push(QueuedSlot {
			queue: queue.queue.clone(),
			members: queue.members.iter().cloned().collect(),
			entries: BTreeSet::new(),
			exits: BTreeSet::new(),
			upstream: BTreeSet::new(),
		});
	}
	for [from, to] in doc.threads.iter().flat_map(|thread| &thread.pass) {
		for &index in by_member.get(from.as_str()).into_iter().flatten() {
			let slot = &mut slots[index];
			if !slot.members.contains(to) {
				slot.exits.insert(from.clone());
			}
		}
		for &index in by_member.get(to.as_str()).into_iter().flatten() {
			let slot = &mut slots[index];
			if !slot.members.contains(from) {
				slot.entries.insert(to.clone());
				slot.upstream.insert(from.clone());
			}
		}
	}
	slots
}

/// Who receives the results of `queue`: the Participants outside it that its
/// members pass to. A Back Pass returns work and delivers no result.
pub fn outside_recipients(doc: &Topology, queue: &str) -> BTreeSet<String> {
	let Some(slot) = queued_slots(doc)
		.into_iter()
		.find(|slot| slot.queue == queue)
	else {
		return BTreeSet::new();
	};
	doc.threads
		.iter()
		.flat_map(|thread| {
			thread
				.pass
				.iter()
				.filter(|pair| !thread.back.iter().any(|back| back.pair == **pair))
		})
		.filter(|[from, to]| slot.members.contains(from) && !slot.members.contains(to))
		.map(|[_, to]| to.clone())
		.collect()
}

/// The Participants outside `queue` that its results reach, handed on by
/// others or not.
pub fn seats_behind(doc: &Topology, queue: &str) -> BTreeSet<String> {
	let edges = routes(doc);
	let mut todo = Vec::from_iter(outside_recipients(doc, queue));
	let mut seats = BTreeSet::new();
	while let Some(from) = todo.pop() {
		let next = edges.iter().filter(|e| e.from == from && e.back.is_none());
		if !seats.contains(&from) {
			todo.extend(next.map(|e| e.to.to_owned()));
			seats.insert(from);
		}
	}
	seats
}

/// Upstream feeders outside all Work Queues may enqueue waves into a Work Queue.
pub fn can_enqueue(doc: &Topology, caller: &str, queue: &str) -> bool {
	!enqueue_entries(doc, caller, queue).is_empty()
}

/// Queue entries reachable from `caller` by a writable pass pair.
/// Participants working inside any Work Queue cannot enqueue recursively (ADR 0209).
pub fn enqueue_entries(doc: &Topology, caller: &str, queue: &str) -> BTreeSet<String> {
	let slots = queued_slots(doc);
	if slots.iter().any(|slot| slot.members.contains(caller)) {
		return BTreeSet::new();
	}
	let Some(slot) = slots.iter().find(|slot| slot.queue == queue) else {
		return BTreeSet::new();
	};
	doc.threads
		.iter()
		.filter(|thread| thread.writers.iter().any(|w| w == caller))
		.flat_map(|thread| &thread.pass)
		.filter(|[from, to]| from == caller && slot.entries.contains(to))
		.map(|[_, to]| to.clone())
		.collect()
}

/// Initial items from `load_balancing.source` start at every queue entry that is
/// also a Topology Entry Point (ADR 0209).
pub fn source_entries(doc: &Topology, queue: &str) -> BTreeSet<String> {
	let Some(slot) = queued_slots(doc)
		.into_iter()
		.find(|slot| slot.queue == queue)
	else {
		return BTreeSet::new();
	};
	doc.entry_points
		.iter()
		.filter(|entry| slot.entries.contains(*entry))
		.cloned()
		.collect()
}

/// The entries a pending item still has to start at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingEntries {
	pub entries: BTreeSet<String>,
	/// The item came from `load_balancing.source`, so its entries receive the
	/// confirmed plan inputs as Topology Entry Points.
	pub from_source: bool,
}

/// Verify that pending items for `queue` still have valid entry routes in `new_doc`.
/// Items from a `source` also need their entries to stay Entry Points, or the
/// confirmed plan inputs would silently miss them (ADR 0260).
pub fn check_queue_replacement(
	new_doc: &Topology,
	queue: &str,
	pending: &[PendingEntries],
) -> Result<(), String> {
	let Some(slot) = queued_slots(new_doc)
		.into_iter()
		.find(|slot| slot.queue == queue)
	else {
		return Err(format!(
			"Work Queue {queue:?} cannot be removed while items are pending."
		));
	};
	for PendingEntries {
		entries,
		from_source,
	} in pending
	{
		if entries.is_empty()
			|| !entries
				.iter()
				.all(|entry| slot.members.contains(entry) && slot.entries.contains(entry))
		{
			return Err(format!(
				"The new Topology strands pending items in Work Queue {queue:?} without usable entries {entries:?}."
			));
		}
		if *from_source
			&& let Some(entry) = entries
				.iter()
				.find(|entry| !new_doc.entry_points.contains(entry))
		{
			return Err(format!(
				"The new Topology removes Entry Point {entry:?}, which pending source items in Work Queue {queue:?} still start at."
			));
		}
	}
	Ok(())
}

/// Static role facts for one Participant in a Topology, used to narrow
/// model-facing coordination ToolSpecs without breaking Request Head caching
/// (ADR 0272).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TeamToolShape {
	/// Participant can receive an Ask (directly or through a Pass transfer)
	/// and so may need `work_return.request_id`.
	pub can_be_asked: bool,
	/// Participant has a writable Ask or Pass route to a Node Participant and
	/// so may answer a receiving-Node question through `work_return.question`.
	pub can_reach_node: bool,
	/// Participant is an Exit Point of a planned Task that declares named
	/// results, so `work_return.result` and `continue_work` apply.
	pub confirms_named_result: bool,
	/// Participant closes an outgoing `break_continue` Back Pass loop, so
	/// `pass.loop` applies.
	pub closes_controlled_loop: bool,
}

impl TeamToolShape {
	/// Conservative shape when a draining Participant's earlier Topology
	/// revision is unavailable; keeps optional reply selectors available.
	pub const fn full() -> Self {
		Self {
			can_be_asked: true,
			can_reach_node: true,
			confirms_named_result: true,
			closes_controlled_loop: true,
		}
	}
}

/// Derive a Participant's static coordination-tool shape from its current
/// Topology and whether its planned Task declares named results (ADR 0272).
pub fn tool_shape(doc: &Topology, id: &str, has_named_results: bool) -> TeamToolShape {
	let slots = queued_slots(doc);
	let own_slot = slots.iter().find(|slot| slot.members.contains(id));
	// A Pass transfers the duty to answer an Ask. Walk backwards across
	// incoming Pass edges (restricted to the same Work Queue when queued) to
	// determine whether `id` can ever hold an open Ask request.
	let mut seen = BTreeSet::new();
	let mut pending = vec![id];
	let mut can_be_asked = false;
	while let Some(holder) = pending.pop() {
		if !seen.insert(holder) {
			continue;
		}
		for link in &doc.threads {
			if link.ask.iter().any(|[_, to]| to == holder) {
				can_be_asked = true;
				break;
			}
			pending.extend(
				link.pass
					.iter()
					.filter(|[from, to]| {
						to == holder
							&& match own_slot {
								Some(slot) => slot.members.contains(from),
								None => !slots.iter().any(|slot| slot.members.contains(from)),
							}
					})
					.map(|[from, _]| from.as_str()),
			);
		}
		if can_be_asked {
			break;
		}
	}
	let node_ids: BTreeSet<&str> = doc
		.participants
		.iter()
		.filter(|p| matches!(p, super::Participant::Node { .. }))
		.map(super::Participant::id)
		.collect();
	let can_reach_node = !node_ids.is_empty()
		&& doc.threads.iter().any(|link| {
			link.writers.iter().any(|w| w == id)
				&& link
					.ask
					.iter()
					.chain(&link.pass)
					.any(|[from, to]| from == id && node_ids.contains(to.as_str()))
		});
	let confirms_named_result = has_named_results && doc.exit_points.iter().any(|exit| exit == id);
	let closes_controlled_loop = doc.threads.iter().any(|link| {
		link.writers.iter().any(|w| w == id)
			&& link.back.iter().any(|back| {
				back.pair[0] == id && back.control() == super::LoopControl::BreakContinue
			})
	});
	TeamToolShape {
		can_be_asked,
		can_reach_node,
		confirms_named_result,
		closes_controlled_loop,
	}
}

pub fn tools(doc: &Topology, id: &str) -> Vec<&'static str> {
	let slots = queued_slots(doc);
	let in_queue = slots.iter().any(|slot| slot.members.contains(id));
	// A Pass transfers the duty to answer an Ask. Walk back only within
	// the current item, so a route from another queue grants no reply tool.
	let can_be_asked = slots
		.iter()
		.find(|slot| slot.members.contains(id))
		.is_some_and(|slot| {
			let mut seen = BTreeSet::new();
			let mut pending = vec![id];
			while let Some(holder) = pending.pop() {
				if !seen.insert(holder) {
					continue;
				}
				for link in &doc.threads {
					if link.ask.iter().any(|[_, to]| to == holder) {
						return true;
					}
					pending.extend(
						link.pass
							.iter()
							.filter(|[from, to]| to == holder && slot.members.contains(from))
							.map(|[from, _]| from.as_str()),
					);
				}
			}
			false
		});
	let mut names = if !in_queue || can_be_asked {
		vec!["work_return", "topology_request"]
	} else {
		vec!["topology_request"]
	};
	// Routing replaces the Subnode coordination list. Every participant
	// still declares the outcome of its own Task, including a queue item.
	names.push("task_outcome");
	// Any participant can hold an input that proves wrong (ADR 0253).
	names.push("report_invalid_input");
	let may_enqueue = !in_queue
		&& slots
			.iter()
			.any(|slot| !enqueue_entries(doc, id, &slot.queue).is_empty());
	// Declared downstream recipients of any Work Queue exit pass, including
	// recipients queued in another Work Queue.
	let is_delivery_recipient = doc.threads.iter().any(|link| {
		link.pass.iter().any(|[from, to]| {
			to == id
				&& link.writers.iter().any(|writer| writer == from)
				&& slots
					.iter()
					.any(|slot| slot.members.contains(from) && !slot.members.contains(to))
		})
	});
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
		("queue_delivery_read", is_delivery_recipient),
		("queue_delivery_ask", is_delivery_recipient),
		("queue_delivery_decide", is_delivery_recipient),
		("queue_wave_read", may_enqueue),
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
