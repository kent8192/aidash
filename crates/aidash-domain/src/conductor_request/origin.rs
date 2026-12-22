use crate::topology::work_queue::execution::ItemSource;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// One attempt of one Work Queue item. Item-internal Participants are scoped
/// by it (ADR 0209): another item, or another attempt of the same item, is a
/// different scope.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ItemScope {
	pub queue: String,
	pub item: String,
	pub attempt: u32,
}

/// An item attempt a Migration replaced, kept whether or not it held any
/// request, so nothing opens under the replaced attempt again (ADR 0240 §3).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub(super) struct MigratedAttempt {
	pub(super) subnode: Uuid,
	pub(super) item: ItemScope,
	pub(super) successor_attempt: u32,
	pub(super) migration: String,
}

/// Who sent a Conductor Request. It never changes after admission, so a
/// replacement, stop, reassignment, successor Run or Conductor handover never
/// rewrites provenance (ADR 0240 §2).
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestOrigin {
	/// A member of a Subnode's team.
	TeamMember {
		subnode: Uuid,
		participant: String,
		task: Uuid,
		run: Uuid,
	},
	/// A Participant inside one attempt of a Work Queue item. `attempt` is the
	/// item attempt; `source` is the seat's [`ItemSource`] (its Task, Run and
	/// seat attempt) and must agree with `task` and `run`.
	WorkQueueParticipant {
		subnode: Uuid,
		queue: String,
		item_id: String,
		attempt: u32,
		source: ItemSource,
		participant: String,
		task: Uuid,
		run: Uuid,
	},
	/// A person's admitted Graph View edit, identified by its Message.
	Person { message: Uuid },
}

impl RequestOrigin {
	/// The Participant seat that owns the reply, or `None` for a person.
	pub fn seat(&self) -> Option<RecipientSeat> {
		match self {
			Self::TeamMember {
				subnode,
				participant,
				..
			} => Some(RecipientSeat {
				subnode: *subnode,
				participant: participant.clone(),
				item: None,
			}),
			Self::WorkQueueParticipant {
				subnode,
				queue,
				item_id,
				attempt,
				participant,
				..
			} => Some(RecipientSeat {
				subnode: *subnode,
				participant: participant.clone(),
				item: Some(ItemScope {
					queue: queue.clone(),
					item: item_id.clone(),
					attempt: *attempt,
				}),
			}),
			Self::Person { .. } => None,
		}
	}

	/// The Subnode whose Journal recorded the request, if a Participant sent it.
	pub fn subnode(&self) -> Option<Uuid> {
		match self {
			Self::TeamMember { subnode, .. } | Self::WorkQueueParticipant { subnode, .. } => {
				Some(*subnode)
			}
			Self::Person { .. } => None,
		}
	}

	/// The recipient right after admission: the sending Run itself, or the
	/// parent Thread for a person.
	pub(super) fn initial_recipient(&self) -> RequestRecipient {
		match self {
			Self::TeamMember { task, run, .. } | Self::WorkQueueParticipant { task, run, .. } => {
				RequestRecipient::Participant {
					seat: self.seat().expect("Participant origins have a seat"),
					task: *task,
					run: Some(*run),
				}
			}
			Self::Person { message } => RequestRecipient::ParentThread { message: *message },
		}
	}

	/// A Work Queue origin's seat identity must name the same Task and Run.
	pub(super) fn check(&self) -> Result<(), String> {
		match self {
			Self::WorkQueueParticipant {
				source, task, run, ..
			} if source.task != *task || source.run != *run => {
				Err("The Work Queue origin's item source must name the same Task and Run".into())
			}
			Self::TeamMember { participant, .. }
			| Self::WorkQueueParticipant { participant, .. }
				if participant.trim().is_empty() =>
			{
				Err("Name the requesting Participant".into())
			}
			_ => Ok(()),
		}
	}
}

/// A Participant seat a reply belongs to: one name in one Subnode, and for an
/// item-internal Participant, one item attempt.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct RecipientSeat {
	pub subnode: Uuid,
	pub participant: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub item: Option<ItemScope>,
}

/// Who may currently receive a request's outcome (ADR 0240 §2). It follows
/// the origin seat through successor Runs and authorized replacement without
/// changing the [`RequestOrigin`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestRecipient {
	/// The seat's authorized Task. `run` is `None` while the seat has no live
	/// Run; a reply then waits as `PendingDelivery`.
	Participant {
		seat: RecipientSeat,
		task: Uuid,
		run: Option<Uuid>,
	},
	/// A person's request: the outcome is published to the parent Thread.
	ParentThread { message: Uuid },
}

/// A Run asking for a request's reply.
#[derive(Clone, Copy, Debug)]
pub struct ReaderRun<'a> {
	pub seat: &'a RecipientSeat,
	pub task: Uuid,
	pub run: Uuid,
}

impl RequestRecipient {
	/// The reader holds the authorized seat and Task, whatever its Run.
	pub fn holds_seat(&self, reader: &ReaderRun<'_>) -> bool {
		self.held_by(reader.seat, reader.task)
	}

	/// `task` is the authorized Task of `seat`.
	pub fn held_by(&self, seat: &RecipientSeat, task: Uuid) -> bool {
		matches!(self, Self::Participant { seat: current, task: holder, .. } if current == seat && *holder == task)
	}

	/// The reader is exactly the authorized Run (ADR 0221). A replaced Run, a
	/// foreign Participant, or a Participant of another item or attempt is not.
	pub fn authorizes(&self, reader: &ReaderRun<'_>) -> bool {
		self.holds_seat(reader)
			&& matches!(self, Self::Participant { run: Some(run), .. } if *run == reader.run)
	}

	/// Another live Run holds the reader's seat and Task now.
	pub fn supersedes(&self, reader: &ReaderRun<'_>) -> bool {
		self.holds_seat(reader)
			&& matches!(self, Self::Participant { run: Some(run), .. } if *run != reader.run)
	}

	pub(super) fn run(&self) -> Option<(Uuid, Uuid)> {
		match self {
			Self::Participant {
				task,
				run: Some(run),
				..
			} => Some((*task, *run)),
			_ => None,
		}
	}
}
