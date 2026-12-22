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

	/// The recipient right after admission: the sending Run itself in the
	/// seat's `generation`, or the parent Thread for a person.
	pub(super) fn initial_recipient(&self, generation: u64) -> RequestRecipient {
		match self {
			Self::TeamMember { task, run, .. } | Self::WorkQueueParticipant { task, run, .. } => {
				RequestRecipient::Participant {
					seat: self.seat().expect("Participant origins have a seat"),
					task: *task,
					holder: SeatHolder {
						run: *run,
						generation,
						vacant: false,
					},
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

/// The Run that holds a seat, or held it last. `generation` only grows: each
/// new holder and each vacancy counts one. A command that names the generation
/// it saw is therefore refused once the seat moved on, even when a later
/// vacancy looks like an earlier one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SeatHolder {
	pub run: Uuid,
	pub generation: u64,
	/// `run` takes no reply now: it ended, or accepts no input for the moment.
	pub vacant: bool,
}

impl SeatHolder {
	/// The Run that takes a reply now.
	pub fn live(&self) -> Option<Uuid> {
		(!self.vacant).then_some(self.run)
	}

	pub(super) fn vacate(&mut self) {
		self.vacant = true;
		self.generation += 1;
	}

	pub(super) fn succeed(&mut self, run: Uuid) {
		self.run = run;
		self.vacant = false;
		self.generation += 1;
	}
}

/// Who may currently receive a request's outcome (ADR 0240 §2). It follows
/// the origin seat through successor Runs and authorized replacement without
/// changing the [`RequestOrigin`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestRecipient {
	/// The seat's authorized Task and the Run that holds it. While the holder
	/// is vacant, a reply waits as `PendingDelivery`.
	Participant {
		seat: RecipientSeat,
		task: Uuid,
		holder: SeatHolder,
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
			&& matches!(self, Self::Participant { holder, .. } if holder.live() == Some(reader.run))
	}

	/// Another Run holds the reader's seat and Task, or held it last. A Run
	/// that was replaced stays replaced when its successor ends. A new
	/// successor counts as the holder once the Card Writer recorded it, which
	/// it does before it answers any Participant.
	pub fn supersedes(&self, reader: &ReaderRun<'_>) -> bool {
		self.holds_seat(reader)
			&& matches!(self, Self::Participant { holder, .. } if holder.run != reader.run)
	}

	/// The holder of the seat, vacant or not.
	pub fn holder(&self) -> Option<&SeatHolder> {
		match self {
			Self::Participant { holder, .. } => Some(holder),
			Self::ParentThread { .. } => None,
		}
	}

	pub(super) fn run(&self) -> Option<(Uuid, Uuid)> {
		match self {
			Self::Participant { task, holder, .. } => holder.live().map(|run| (*task, run)),
			Self::ParentThread { .. } => None,
		}
	}
}
