use crate::ids::{GoalRevision, MessageId, NoticeId, RunId, TaskId, WorkspaceId};
use crate::message::{Author, BoardEntryKind, Message};
use crate::text::text_enum;
use chrono::{DateTime, Duration, Utc};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

mod presentation;
pub use presentation::{BoardSummary, TurnNotice, TurnNoticeBudget, UrgentIndicator};

pub const URGENT_WINDOW: Duration = Duration::seconds(30);
const EXCERPT_CHARS: usize = 500;
const NAMED_ENTRIES: usize = 10;

text_enum! {
	pub enum Interrupt {
		Stopped => "stopped",
		AccessLost => "access_lost",
		Paused => "paused",
		ImageRevoked => "image_revoked",
		ImageMalware => "image_malware",
	}
	#[derive(Default)]
	pub enum NoticePriority {
		#[default]
		Normal => "normal",
		High => "high",
		Urgent => "urgent",
	}
	#[derive(Default)]
	pub enum NoticeDeliveryState {
		#[default]
		Pending => "pending",
		Presented => "presented",
		Downgraded => "downgraded",
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NoticeKind {
	Interrupt {
		cause: Interrupt,
	},
	Mention {
		message_id: MessageId,
		author: Author,
		excerpt: String,
	},
	Question {
		message_id: MessageId,
		author: Author,
		excerpt: String,
	},
	Broadcast {
		message_id: MessageId,
		author: Author,
		excerpt: String,
	},
	StallWarning {
		reclaimed_at: DateTime<Utc>,
	},
	GoalRevised {
		message_id: MessageId,
		#[serde(default)]
		goal_revision: Option<GoalRevision>,
		excerpt: String,
	},
	/// The Run's base image digest was replaced after revocation or retirement (ADR 0295 IM9).
	ImageReplaced {
		from_digest: String,
		to_digest: String,
		image: crate::custom_image::ImageChoice,
		reason: String,
	},
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Notice {
	pub id: NoticeId,
	pub kind: NoticeKind,
	pub created_at: DateTime<Utc>,
	#[serde(default)]
	pub task_seq: u64,
	#[serde(default)]
	pub priority: NoticePriority,
	#[serde(default)]
	pub reason: Option<String>,
	#[serde(default)]
	pub delivery_state: NoticeDeliveryState,
	#[serde(default)]
	pub presented_at: Option<DateTime<Utc>>,
	#[serde(default)]
	pub interrupted_at: Option<DateTime<Utc>>,
	/// Duplicate causes share a single cancellation while keeping every Message searchable.
	#[serde(default)]
	pub grouped_with: Option<NoticeId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
	AlreadyReceived,
	EnforceNow(Interrupt),
	InterruptWhenSafe,
	AtNextSafeOpportunity,
	AtNextTurn,
}

/// A sequence identifies an immutable event within the Task of this Inbox.
pub type TaskEventKey = u64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NoticeException {
	EarlyPresented { presented_at: DateTime<Utc> },
	Downgraded { presented_at: Option<DateTime<Utc>> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct RunInbox {
	pub workspace_id: WorkspaceId,
	pub task_id: TaskId,
	pub run_id: RunId,
	pub unread: Vec<Notice>,
	#[serde(default)]
	pub presented: Vec<Notice>,
	pub board_seen: Option<(DateTime<Utc>, MessageId)>,
	#[serde(default)]
	pub joined_at_task_seq: u64,
	#[serde(default)]
	pub contiguous_task_seq: u64,
	#[serde(default)]
	pub open_question_summarized_seq: u64,
	#[serde(default)]
	pub exceptions: BTreeMap<TaskEventKey, NoticeException>,
	#[serde(default)]
	pub last_urgent_sent_at: Option<DateTime<Utc>>,
	/// Shared by all tool responses of a turn, including after lease takeover.
	#[serde(default)]
	pub turn_budget: Option<TurnNoticeBudget>,
	#[serde(default)]
	pub last_peer_interruption_at: Option<DateTime<Utc>>,
	#[serde(default)]
	pub inference_completed_since_interruption: bool,
	#[serde(default)]
	pub interruptions: BTreeMap<NoticeId, DateTime<Utc>>,
}

fn excerpt(body: &str) -> String {
	let mut text: String = body.chars().take(EXCERPT_CHARS).collect();
	if text.len() < body.len() {
		text.pop();
		text.push('…');
	}
	text
}

impl NoticeKind {
	/// A shared question is counted by the Board summary, never copied into individual Inboxes.
	pub fn of_message(message: &Message, run: RunId, own: &[MessageId]) -> Option<Self> {
		if message.author == Author::Run(run) {
			return None;
		}
		let message_id = message.id;
		let author = message.author;
		if message.board_kind == Some(BoardEntryKind::GoalRevised) && author == Author::System {
			return Some(Self::GoalRevised {
				message_id,
				goal_revision: message.goal_revision,
				excerpt: excerpt(&message.body),
			});
		}
		if message.recipient_run_ids.contains(&run)
			|| message.reply_to_id.is_some_and(|id| own.contains(&id))
		{
			let excerpt = excerpt(&message.body);
			return Some(if message.board_kind == Some(BoardEntryKind::Question) {
				Self::Question {
					message_id,
					author,
					excerpt,
				}
			} else {
				Self::Mention {
					message_id,
					author,
					excerpt,
				}
			});
		}
		if message.reply_to_id.is_none() {
			return Self::broadcast(message);
		}
		None
	}

	fn broadcast(message: &Message) -> Option<Self> {
		if message.recipient_run_ids.is_empty()
			&& message.priority >= NoticePriority::High
			&& (message.board_kind != Some(BoardEntryKind::Question)
				|| message.priority == NoticePriority::Urgent)
		{
			return Some(Self::Broadcast {
				message_id: message.id,
				author: message.author,
				excerpt: excerpt(&message.body),
			});
		}
		None
	}

	pub fn message_id(&self) -> Option<MessageId> {
		match self {
			Self::Mention { message_id, .. }
			| Self::Question { message_id, .. }
			| Self::GoalRevised { message_id, .. }
			| Self::Broadcast { message_id, .. } => Some(*message_id),
			Self::Interrupt { .. } | Self::StallWarning { .. } | Self::ImageReplaced { .. } => None,
		}
	}

	pub fn is_peer(&self) -> bool {
		matches!(
			self,
			Self::Mention {
				author: Author::Run(_),
				..
			} | Self::Question {
				author: Author::Run(_),
				..
			}
		)
	}
}

impl Notice {
	pub fn new(id: NoticeId, kind: NoticeKind, created_at: DateTime<Utc>) -> Self {
		Self {
			id,
			kind,
			created_at,
			task_seq: 0,
			priority: NoticePriority::Normal,
			reason: None,
			delivery_state: NoticeDeliveryState::Pending,
			presented_at: None,
			interrupted_at: None,
			grouped_with: None,
		}
	}

	pub fn for_message(message: &Message, run: RunId, kind: NoticeKind) -> Self {
		let id = Uuid::new_v5(&run.get(), message.id.get().as_bytes()).into();
		Self {
			task_seq: message.task_seq,
			priority: message.priority.max(NoticePriority::High),
			reason: message.reason.clone(),
			..Self::new(id, kind, message.created_at)
		}
	}

	pub fn blocks_retirement(&self) -> bool {
		self.presented_at.is_none()
			&& matches!(
				self.kind,
				NoticeKind::Mention { .. }
					| NoticeKind::Question { .. }
					| NoticeKind::GoalRevised { .. }
			)
	}
}

impl RunInbox {
	pub fn new(workspace_id: WorkspaceId, task_id: TaskId, run_id: RunId) -> Self {
		Self {
			workspace_id,
			task_id,
			run_id,
			unread: vec![],
			presented: vec![],
			board_seen: None,
			joined_at_task_seq: 0,
			contiguous_task_seq: 0,
			open_question_summarized_seq: 0,
			exceptions: BTreeMap::new(),
			last_urgent_sent_at: None,
			turn_budget: None,
			last_peer_interruption_at: None,
			inference_completed_since_interruption: false,
			interruptions: BTreeMap::new(),
		}
	}

	pub fn joined_at(mut self, seq: u64) -> Self {
		self.joined_at_task_seq = seq;
		self.contiguous_task_seq = seq;
		self.open_question_summarized_seq = seq;
		self
	}

	pub fn receive(&mut self, notice: Notice) -> Delivery {
		if self
			.unread
			.iter()
			.chain(&self.presented)
			.any(|known| known.id == notice.id)
		{
			return Delivery::AlreadyReceived;
		}
		let delivery = match notice.kind {
			NoticeKind::Interrupt { cause } => Delivery::EnforceNow(cause),
			_ if notice.priority == NoticePriority::Urgent
				&& notice.grouped_with.is_none()
				&& !self.interruptions.contains_key(&notice.id) =>
			{
				Delivery::InterruptWhenSafe
			}
			_ if notice.priority >= NoticePriority::High => Delivery::AtNextSafeOpportunity,
			_ => Delivery::AtNextTurn,
		};
		if notice.delivery_state == NoticeDeliveryState::Downgraded {
			self.exceptions.insert(
				notice.task_seq,
				NoticeException::Downgraded {
					presented_at: notice.presented_at,
				},
			);
		}
		if notice.presented_at.is_some() {
			self.presented.push(notice);
		} else {
			self.unread.push(notice);
		}
		delivery
	}

	pub fn allow_urgent_request(&mut self, now: DateTime<Utc>) -> bool {
		if self
			.last_urgent_sent_at
			.is_some_and(|last| now < last + URGENT_WINDOW)
		{
			return false;
		}
		self.last_urgent_sent_at = Some(now);
		true
	}

	pub fn peer_protected(&self, now: DateTime<Utc>) -> bool {
		self.last_peer_interruption_at.is_some_and(|last| {
			now < last + URGENT_WINDOW || !self.inference_completed_since_interruption
		})
	}

	/// Call only for a confirmed, complete model reply.
	pub fn note_inference_completed(&mut self) {
		self.inference_completed_since_interruption = true;
	}

	/// At the safe cancellation boundary, after checking execution authority.
	pub fn note_interruption(&mut self, notice: &Notice, now: DateTime<Utc>) -> bool {
		if notice.priority != NoticePriority::Urgent
			|| notice.presented_at.is_some()
			|| self.interruptions.contains_key(&notice.id)
		{
			return false;
		}
		if notice.kind.is_peer() {
			if self.peer_protected(now) {
				return false;
			}
			self.last_peer_interruption_at = Some(now);
			self.inference_completed_since_interruption = false;
		}
		if let Some(row) = self.unread.iter_mut().find(|n| n.id == notice.id) {
			row.interrupted_at = Some(now);
		}
		self.interruptions.insert(notice.id, now);
		true
	}

	fn pending_event(&self, m: &Message) -> bool {
		m.task_id == self.task_id
			&& m.workspace_id == self.workspace_id
			&& m.task_seq > self.contiguous_task_seq.max(self.joined_at_task_seq)
			&& !matches!(
				self.exceptions.get(&m.task_seq),
				Some(
					NoticeException::EarlyPresented { .. }
						| NoticeException::Downgraded {
							presented_at: Some(_)
						}
				)
			)
	}

	/// Individual deliveries plus a transient view of shared urgent and high events.
	pub fn pending(&self, messages: &[Message]) -> Vec<Notice> {
		let mut pending = self.unread.clone();
		for m in messages.iter().filter(|m| {
			self.pending_event(m)
				&& m.recipient_run_ids.is_empty()
				&& m.priority >= NoticePriority::High
		}) {
			let kind = match m.reply_to_id {
				None => NoticeKind::of_message(m, self.run_id, &[]),
				Some(target)
					if messages.iter().any(|original| {
						original.id == target
							&& original.task_id == m.task_id
							&& original.workspace_id == m.workspace_id
							&& !matches!(original.author, Author::Run(_))
					}) && m.author != Author::Run(self.run_id) =>
				{
					NoticeKind::broadcast(m)
				}
				Some(_) => None,
			};
			if let Some(kind) = kind {
				let mut row = Notice::for_message(m, self.run_id, kind);
				row.interrupted_at = self.interruptions.get(&row.id).copied();
				pending.push(row);
			}
		}
		pending.sort_by_key(|n| n.task_seq);
		pending
	}

	pub fn next_urgent(&self, messages: &[Message], now: DateTime<Utc>) -> Option<Notice> {
		self.pending(messages).into_iter().find(|n| {
			n.priority == NoticePriority::Urgent
				&& n.interrupted_at.is_none()
				&& n.grouped_with.is_none()
				&& (!n.kind.is_peer() || !self.peer_protected(now))
		})
	}
}
