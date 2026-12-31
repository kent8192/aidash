use super::*;
use std::collections::BTreeSet;

/// One allowance per inference turn, shared by every coordination response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TurnNoticeBudget {
	pub remaining_bytes: usize,
	pub token_limit: Option<usize>,
}

impl TurnNoticeBudget {
	pub fn new(context_window: Option<usize>) -> Self {
		let token_limit = context_window
			.filter(|tokens| *tokens != 0)
			.map(|tokens| (tokens / 20).min(4096));
		Self {
			remaining_bytes: token_limit.map_or(8192, |n| n * 4),
			token_limit,
		}
	}
	fn charge(&mut self, bytes: usize) -> bool {
		let Some(left) = self.remaining_bytes.checked_sub(bytes) else {
			return false;
		};
		self.remaining_bytes = left;
		true
	}
}

impl Default for TurnNoticeBudget {
	fn default() -> Self {
		Self::new(None)
	}
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct UrgentIndicator {
	pub urgent_notice_ids: Vec<NoticeId>,
	pub urgent_message_ids: Vec<MessageId>,
	pub current_goal_revision: GoalRevision,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct BoardSummary {
	pub by_kind: BTreeMap<BoardEntryKind, usize>,
	pub latest: Vec<MessageId>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub latest_question_ids: Vec<MessageId>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TurnNotice {
	pub notices: Vec<Notice>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub board: Option<BoardSummary>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub urgent_indicator: Option<UrgentIndicator>,
}

impl RunInbox {
	/// Commit this mutation together with the corresponding durable context write.
	/// An indicator carries no excerpt and acknowledges nothing.
	pub fn present(
		&mut self,
		messages: &[Message],
		goal: GoalRevision,
		budget: &mut TurnNoticeBudget,
		now: DateTime<Utc>,
	) -> Option<TurnNotice> {
		let mut pending = self.pending(messages);
		pending.sort_by_key(|n| std::cmp::Reverse(n.priority));
		let mut turn = TurnNotice::default();
		let mut shown = BTreeSet::new();
		let mut deferred = Vec::new();
		let mut blocked = None;
		for notice in &pending {
			if turn
				.notices
				.iter()
				.any(|other| same_cause(other, notice, messages))
			{
				shown.insert(notice.id);
				continue;
			}
			let separator = if turn.notices.is_empty() { 0 } else { 2 };
			let mut content = notice.clone();
			content.mark_presented(now);
			content.reason = content.reason.as_deref().map(excerpt);
			// ACP also serializes the Notice. Charge the larger representation,
			// including JSON escaping, without making inference depend on sizing.
			let overhead = if turn.notices.is_empty() {
				br#"{"notices":[]}"#.len()
			} else {
				1
			};
			let encoded =
				serde_json::to_vec(&content).map_or(usize::MAX, |bytes| bytes.len() + overhead);
			let bytes = (separator + content.render().len()).max(encoded);
			if blocked != Some(notice.priority) && budget.charge(bytes) {
				shown.insert(notice.id);
				turn.notices.push(content);
			} else {
				blocked = Some(notice.priority);
				if notice.priority == NoticePriority::Urgent {
					deferred.push(notice);
				}
			}
		}
		let new_board = self.unsummarized(messages, &pending);
		if let Some(last_entry) = new_board.last() {
			let mut by_kind = BTreeMap::new();
			for kind in new_board.iter().filter_map(|m| m.board_kind) {
				*by_kind.entry(kind).or_default() += 1;
			}
			let board = BoardSummary {
				by_kind,
				latest: new_board
					.iter()
					.rev()
					.take(NAMED_ENTRIES)
					.map(|m| m.id)
					.collect(),
				latest_question_ids: new_board
					.iter()
					.rev()
					.filter(|m| m.board_kind == Some(BoardEntryKind::Question))
					.take(NAMED_ENTRIES)
					.map(|m| m.id)
					.collect(),
			};
			let separator = if turn.notices.is_empty() { 0 } else { 2 };
			if budget.charge(separator + board.render().len()) {
				turn.board = Some(board);
				self.open_question_summarized_seq = last_entry.task_seq;
				self.board_seen = Some((last_entry.created_at, last_entry.id));
			}
		}
		let board_hole = if turn.board.is_none() {
			new_board.first().map(|m| m.task_seq)
		} else {
			None
		};
		self.record(messages, &pending, &shown, board_hole, now);
		if !deferred.is_empty() {
			turn.urgent_indicator = Some(UrgentIndicator {
				urgent_notice_ids: deferred
					.iter()
					.rev()
					.take(NAMED_ENTRIES)
					.map(|n| n.id)
					.collect(),
				urgent_message_ids: deferred
					.iter()
					.rev()
					.filter_map(|n| n.kind.message_id())
					.take(NAMED_ENTRIES)
					.collect(),
				current_goal_revision: goal,
			});
		}
		(turn.board.is_some() || !turn.notices.is_empty() || turn.urgent_indicator.is_some())
			.then_some(turn)
	}
	/// The full Messages in an explicit read have entered durable context. Merely
	/// returning an indicator or reading a page from storage must not call this.
	pub fn presented_messages(
		&mut self,
		messages: &[Message],
		saved: &[Message],
		now: DateTime<Utc>,
	) {
		let pending = self.pending(messages);
		let shown = pending
			.iter()
			.filter(|n| {
				n.kind.message_id().is_some_and(|id| {
					saved.iter().any(|m| {
						m.id == id
							&& m.task_id == self.task_id
							&& m.workspace_id == self.workspace_id
							&& messages.contains(m)
					})
				})
			})
			.map(|n| n.id)
			.collect();
		let board_hole = self
			.unsummarized(messages, &pending)
			.first()
			.map(|m| m.task_seq);
		self.record(messages, &pending, &shown, board_hole, now);
	}

	fn unsummarized<'a>(&self, messages: &'a [Message], pending: &[Notice]) -> Vec<&'a Message> {
		messages
			.iter()
			.filter(|m| {
				self.pending_event(m)
					&& m.task_seq > self.open_question_summarized_seq
					&& m.author != Author::Run(self.run_id)
					&& m.board_kind.is_some()
					&& m.board_kind != Some(BoardEntryKind::GoalRevised)
					&& (m.board_kind != Some(BoardEntryKind::Question)
						|| !pending.iter().any(|n| n.task_seq == m.task_seq))
			})
			.collect()
	}

	fn record(
		&mut self,
		messages: &[Message],
		pending: &[Notice],
		shown: &BTreeSet<NoticeId>,
		board_hole: Option<u64>,
		now: DateTime<Utc>,
	) {
		let hole = pending
			.iter()
			.filter(|n| !shown.contains(&n.id) && n.task_seq > 0)
			.map(|n| n.task_seq)
			.chain(board_hole)
			.min();
		let last = messages
			.iter()
			.filter(|m| m.task_id == self.task_id && m.workspace_id == self.workspace_id)
			.map(|m| m.task_seq)
			.max()
			.unwrap_or(self.contiguous_task_seq);
		self.contiguous_task_seq = self.contiguous_task_seq.max(hole.map_or(last, |n| n - 1));
		for n in pending.iter().filter(|n| shown.contains(&n.id)) {
			if n.delivery_state == NoticeDeliveryState::Downgraded {
				self.exceptions.insert(
					n.task_seq,
					NoticeException::Downgraded {
						presented_at: Some(now),
					},
				);
			} else if n.task_seq > self.contiguous_task_seq {
				self.exceptions.insert(
					n.task_seq,
					NoticeException::EarlyPresented { presented_at: now },
				);
			}
		}
		self.unread.retain_mut(|n| {
			if !shown.contains(&n.id) {
				return true;
			}
			n.mark_presented(now);
			self.presented.push(n.clone());
			false
		});
	}
}

impl Notice {
	fn mark_presented(&mut self, now: DateTime<Utc>) {
		self.presented_at = Some(now);
		if self.delivery_state != NoticeDeliveryState::Downgraded {
			self.delivery_state = NoticeDeliveryState::Presented;
		}
	}
}

/// Compare originals. A common excerpt can hide a different instruction after character 500.
fn same_cause(a: &Notice, b: &Notice, messages: &[Message]) -> bool {
	let (Some(x), Some(y)) = (a.kind.message_id(), b.kind.message_id()) else {
		return a.kind == b.kind;
	};
	let get = |id| messages.iter().find(|m| m.id == id);
	if let (Some(x), Some(y)) = (get(x), get(y)) {
		x.same_cause(y)
	} else {
		x == y
	}
}
