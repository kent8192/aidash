//! What a Run is told, and what is enforced whether or not it reads anything (ADR 0287).
//!
//! A stop, lost access and an exhausted Budget take effect at once, in the runtime, at the Egress
//! gateway and at every commit. Everything else waits for the next turn and is shown there as a
//! message of its own: what a tool returned stays what the tool returned.
use crate::ids::{MessageId, NoticeId, RunId, TaskId, WorkspaceId};
use crate::message::{Author, BoardEntry, BoardEntryKind, Message};
use crate::text::text_enum;
use chrono::{DateTime, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// How many characters of a Message a Notice shows. The Message itself stays searchable.
const EXCERPT_CHARS: usize = 500;
/// How many new Board entries are named. The rest are counted.
const NAMED_ENTRIES: usize = 10;

text_enum! {
	/// What ends a Run's right to go on, no matter what it does.
	pub enum Interrupt {
		Stopped => "stopped",
		AccessLost => "access_lost",
		BudgetExhausted => "budget_exhausted",
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NoticeKind {
	Interrupt {
		cause: Interrupt,
	},
	/// A Message names this Run, or answers one of its own.
	Mention {
		message_id: MessageId,
		author: Author,
		excerpt: String,
	},
	/// A question that is open to every participant.
	Question {
		message_id: MessageId,
		author: Author,
		excerpt: String,
	},
	/// The Run made no progress for a while and will give its Slot back if that goes on.
	StallWarning {
		reclaimed_at: DateTime<Utc>,
	},
	GoalRevised {
		message_id: MessageId,
		excerpt: String,
	},
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Notice {
	pub id: NoticeId,
	pub kind: NoticeKind,
	pub created_at: DateTime<Utc>,
}

/// What to do with a Notice the moment it arrives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
	/// Cut the Run off now, in the middle of a tool call if need be.
	EnforceNow(Interrupt),
	/// Show it at the next turn.
	AtNextTurn,
}

/// The Notices one Run has not been shown yet, and how far it has seen the Board.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunInbox {
	pub workspace_id: WorkspaceId,
	pub task_id: TaskId,
	pub run_id: RunId,
	pub unread: Vec<Notice>,
	/// The last Board entry it was told of.
	pub board_seen: Option<(DateTime<Utc>, MessageId)>,
}

fn excerpt(body: &str) -> String {
	let mut text: String = body.chars().take(EXCERPT_CHARS).collect();
	if text.len() < body.len() {
		text.push('…');
	}
	text
}

impl NoticeKind {
	/// What `message` means to `run`, if it calls for a Notice of its own. Other Board entries are
	/// summed up.
	pub fn of_message(message: &Message, run: RunId, own: &[MessageId]) -> Option<Self> {
		if message.author == Author::Run(run) {
			return None;
		}
		let message_id = message.id;
		let excerpt = excerpt(&message.body);
		let names_run = message.mentions().contains(&run.get());
		let answers_run = message.reply_to_id.is_some_and(|id| own.contains(&id));
		if names_run || answers_run {
			return Some(Self::Mention {
				message_id,
				author: message.author,
				excerpt,
			});
		}
		match message.board_kind {
			Some(BoardEntryKind::Question) => Some(Self::Question {
				message_id,
				author: message.author,
				excerpt,
			}),
			Some(BoardEntryKind::GoalRevised) => Some(Self::GoalRevised {
				message_id,
				excerpt,
			}),
			_ => None,
		}
	}
}

impl RunInbox {
	pub fn new(workspace_id: WorkspaceId, task_id: TaskId, run_id: RunId) -> Self {
		Self {
			workspace_id,
			task_id,
			run_id,
			unread: Vec::new(),
			board_seen: None,
		}
	}

	pub fn receive(&mut self, notice: Notice) -> Delivery {
		let delivery = match notice.kind {
			NoticeKind::Interrupt { cause } => Delivery::EnforceNow(cause),
			NoticeKind::Mention { .. }
			| NoticeKind::Question { .. }
			| NoticeKind::StallWarning { .. }
			| NoticeKind::GoalRevised { .. } => Delivery::AtNextTurn,
		};
		// A redelivered Notice is the same one.
		if !self.unread.iter().any(|known| known.id == notice.id) {
			self.unread.push(notice);
		}
		delivery
	}

	/// What to show before the next model call: every unread Notice, and one summary of the Board
	/// entries of others since the last time. `None` when there is nothing new.
	pub fn at_turn_boundary(&mut self, board: &[BoardEntry]) -> Option<TurnNotice> {
		let notices = std::mem::take(&mut self.unread);
		let seen = self.board_seen;
		let position = |entry: &BoardEntry| (entry.message.created_at, entry.message.id);
		let new: Vec<&BoardEntry> = board
			.iter()
			.filter(|entry| {
				entry.message.workspace_id == self.workspace_id
					&& entry.message.task_id == self.task_id
			})
			.filter(|entry| seen.is_none_or(|seen| position(entry) > seen))
			.collect();
		if let Some(last) = new.iter().map(|entry| position(entry)).max() {
			self.board_seen = Some(last);
		}
		let of_others: Vec<&BoardEntry> = new
			.into_iter()
			.filter(|entry| entry.message.author != Author::Run(self.run_id))
			.collect();
		let mut by_kind: BTreeMap<BoardEntryKind, usize> = BTreeMap::new();
		for kind in of_others.iter().filter_map(|e| e.message.board_kind) {
			*by_kind.entry(kind).or_default() += 1;
		}
		let board = (!of_others.is_empty()).then(|| BoardSummary {
			by_kind,
			latest: of_others
				.iter()
				.rev()
				.take(NAMED_ENTRIES)
				.map(|entry| entry.message.id)
				.collect(),
		});
		(board.is_some() || !notices.is_empty()).then_some(TurnNotice { notices, board })
	}
}

/// How much is new on the Board. The entries are read on demand.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BoardSummary {
	pub by_kind: BTreeMap<BoardEntryKind, usize>,
	/// The newest entries, newest first.
	pub latest: Vec<MessageId>,
}

/// One message to the model at a turn boundary. That it was shown says nothing about whether the
/// Agent acted on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TurnNotice {
	pub notices: Vec<Notice>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub board: Option<BoardSummary>,
}
