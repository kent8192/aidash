use super::*;
use aidash_domain::{
	BoardEntry, BoardEntryKind, Notice, NoticeDeliveryState, NoticePriority, TurnNoticeBudget,
	ids::{MessageId, NoticeId},
	message::{self, Author, MessageRefusal, NewMessage},
	notice::{NoticeKind, TurnNotice},
	task::{Actor, Leave},
};
impl WorkspaceState {
	pub fn thread(&self, person: IdentityId, id: TaskId) -> Result<&[Message]> {
		self.access(person)?;
		Ok(&self.task(id)?.messages)
	}
	pub fn board(
		&self,
		person: IdentityId,
		id: TaskId,
		now: DateTime<Utc>,
	) -> Result<Vec<BoardEntry>> {
		self.access(person)?;
		Ok(self.task(id)?.board(now))
	}
	pub fn post_person(
		&mut self,
		person: IdentityId,
		id: TaskId,
		new: NewMessage,
		now: DateTime<Utc>,
	) -> Result<Message> {
		let by = self.access(person)?;
		self.task_mut(id)?.post(Actor::Person(by), new, now)
	}
	pub fn post_run(
		&mut self,
		auth: RunAuthority,
		new: NewMessage,
		now: DateTime<Utc>,
	) -> Result<Message> {
		let run = self.participant(auth, now)?.clone();
		self.task_mut(auth.task_id)?
			.post(Actor::Run(&run, &auth), new, now)
	}
	pub fn turn(&mut self, auth: RunAuthority, now: DateTime<Utc>) -> Result<Option<TurnNotice>> {
		self.admit(auth, now)?;
		let mut budget = self
			.task(auth.task_id)?
			.inboxes
			.get(&auth.run_id)
			.ok_or_else(|| missing("Run inbox"))?
			.turn_budget
			.clone();
		let turn = self.turn_with_budget(
			auth,
			budget.as_mut().unwrap_or(&mut TurnNoticeBudget::default()),
			now,
		)?;
		if let Some(budget) = budget {
			self.task_mut(auth.task_id)?
				.inboxes
				.get_mut(&auth.run_id)
				.ok_or_else(|| missing("Run inbox"))?
				.turn_budget = Some(budget);
		}
		Ok(turn)
	}

	/// Call once on admission of a new turn. Repeated calls to turn consume the saved allowance.
	pub fn begin_notice_turn(
		&mut self,
		auth: RunAuthority,
		context_window: Option<usize>,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.admit(auth, now)?;
		self.task_mut(auth.task_id)?
			.inboxes
			.get_mut(&auth.run_id)
			.ok_or_else(|| missing("Run inbox"))?
			.turn_budget = Some(TurnNoticeBudget::new(context_window));
		Ok(())
	}

	/// Store the returned content in the Agent context in this same transaction.
	/// ACP passes the same allowance to every response in the turn.
	pub fn turn_with_budget(
		&mut self,
		auth: RunAuthority,
		budget: &mut TurnNoticeBudget,
		now: DateTime<Utc>,
	) -> Result<Option<TurnNotice>> {
		let participant = self.admit(auth, now)?.role_kind == RunKind::Participant;
		let state = self.task_mut(auth.task_id)?;
		let inbox = state
			.inboxes
			.get_mut(&auth.run_id)
			.ok_or_else(|| missing("Run inbox"))?;
		Ok(inbox.present(
			if participant { &state.messages } else { &[] },
			state.task.current_goal_revision,
			budget,
			now,
		))
	}

	pub fn read_messages(
		&self,
		auth: RunAuthority,
		message_ids: &[MessageId],
		after_task_seq: u64,
		limit: usize,
		now: DateTime<Utc>,
	) -> Result<Vec<Message>> {
		self.reader(auth, now)?;
		Ok(self
			.task(auth.task_id)?
			.messages
			.iter()
			.filter(|m| {
				m.task_seq > after_task_seq
					&& (message_ids.is_empty() || message_ids.contains(&m.id))
			})
			.take(limit)
			.cloned()
			.collect())
	}

	/// An explicit read is a query. The caller records presentation only when saving context.
	pub fn read_notices(
		&self,
		auth: RunAuthority,
		notice_ids: &[NoticeId],
		after_task_seq: u64,
		limit: usize,
		now: DateTime<Utc>,
	) -> Result<Vec<Notice>> {
		self.participant(auth, now)?;
		let state = self.task(auth.task_id)?;
		Ok(state
			.pending_notices(auth.run_id)?
			.into_iter()
			.filter(|n| {
				(n.task_seq > after_task_seq || (n.task_seq == 0 && after_task_seq == 0))
					&& (notice_ids.is_empty() || notice_ids.contains(&n.id))
			})
			.take(limit)
			.collect())
	}

	/// Acknowledge only full, authorized Messages saved alongside this transaction.
	pub fn presented_messages(
		&mut self,
		auth: RunAuthority,
		saved: &[Message],
		now: DateTime<Utc>,
	) -> Result<()> {
		self.participant(auth, now)?;
		let state = self.task_mut(auth.task_id)?;
		state
			.inboxes
			.get_mut(&auth.run_id)
			.ok_or_else(|| missing("Run inbox"))?
			.presented_messages(&state.messages, saved, now);
		Ok(())
	}

	pub fn has_retirement_blocking_news(
		&self,
		auth: RunAuthority,
		now: DateTime<Utc>,
	) -> Result<bool> {
		self.participant(auth, now)?;
		Ok(self
			.task(auth.task_id)?
			.pending_notices(auth.run_id)?
			.iter()
			.any(Notice::blocks_retirement))
	}

	/// False leaves the same lease in place for one more turn. Explicit retirement uses leave.
	pub fn retire_naturally(&mut self, auth: RunAuthority, now: DateTime<Utc>) -> Result<bool> {
		if self.has_retirement_blocking_news(auth, now)? {
			return Ok(false);
		}
		self.leave(auth, Leave::Retire, now)?;
		Ok(true)
	}

	pub fn next_urgent(&self, auth: RunAuthority, now: DateTime<Utc>) -> Result<Option<Notice>> {
		self.participant(auth, now)?;
		let state = self.task(auth.task_id)?;
		Ok(state
			.inboxes
			.get(&auth.run_id)
			.ok_or_else(|| missing("Run inbox"))?
			.next_urgent(&state.messages, now))
	}

	pub fn note_urgent_interruption(
		&mut self,
		auth: RunAuthority,
		id: NoticeId,
		now: DateTime<Utc>,
	) -> Result<bool> {
		let Some(notice) = self.next_urgent(auth, now)?.filter(|n| n.id == id) else {
			return Ok(false);
		};
		let state = self.task_mut(auth.task_id)?;
		Ok(state
			.inboxes
			.get_mut(&auth.run_id)
			.ok_or_else(|| missing("Run inbox"))?
			.note_interruption(&notice, now))
	}

	pub fn note_inference_completed(
		&mut self,
		auth: RunAuthority,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.admit(auth, now)?;
		self.task_mut(auth.task_id)?
			.inboxes
			.get_mut(&auth.run_id)
			.ok_or_else(|| missing("Run inbox"))?
			.note_inference_completed();
		Ok(())
	}
}
impl TaskState {
	pub fn pending_notices(&self, run: RunId) -> Result<Vec<Notice>> {
		let participant = self.run(run)?;
		let inbox = self.inboxes.get(&run).ok_or_else(|| missing("Run inbox"))?;
		if participant.phase.has_ended() || participant.role_kind != RunKind::Participant {
			return Ok(inbox.unread.clone());
		}
		Ok(inbox.pending(&self.messages))
	}

	pub fn last_task_seq(&self) -> u64 {
		self.messages.last().map_or(0, |m| m.task_seq)
	}

	pub fn board(&self, now: DateTime<Utc>) -> Vec<BoardEntry> {
		if self.withdrawn.is_empty() {
			return message::board(&self.messages, &self.claims, &self.artifacts, now);
		}
		let visible: Vec<_> = self
			.artifacts
			.iter()
			.filter(|a| !self.withdrawn.contains(&a.reference()))
			.cloned()
			.collect();
		message::board(&self.messages, &self.claims, &visible, now)
	}

	fn post(&mut self, by: Actor<'_>, new: NewMessage, now: DateTime<Utc>) -> Result<Message> {
		if self.messages.iter().any(|m| m.id == new.id) {
			return Err(Error::Conflict("Repeated Message ID".into()));
		}
		if new.artifact_refs.iter().any(|v| self.withdrawn.contains(v)) {
			return Err(missing("Artifact"));
		}
		let reply = new
			.reply_to
			.and_then(|id| self.messages.iter().find(|m| m.id == id));
		let message = Message::post(new, by, &self.task, reply, &self.artifacts, now)?;
		let reply_run = reply.and_then(|m| match m.author {
			Author::Run(id) => Some(id),
			_ => None,
		});
		let mut addressed: BTreeSet<_> = message.recipient_run_ids.iter().copied().collect();
		addressed.extend(reply_run);
		for &run_id in &addressed {
			let Some(run) = self
				.run(run_id)
				.ok()
				.filter(|r| r.role_kind == RunKind::Participant)
			else {
				return Err(
					aidash_domain::Error::from(MessageRefusal::RecipientNotParticipant { run_id })
						.into(),
				);
			};
			if run.phase.has_ended() {
				return Err(
					aidash_domain::Error::from(MessageRefusal::RecipientLeft { run_id }).into(),
				);
			}
		}
		self.commit_message(message, addressed)
	}

	pub(crate) fn announce(&mut self, message: Message) -> Result<()> {
		self.commit_message(message, BTreeSet::new()).map(|_| ())
	}

	fn commit_message(
		&mut self,
		mut message: Message,
		addressed: BTreeSet<RunId>,
	) -> Result<Message> {
		let now = message.created_at;
		message.task_seq = self
			.last_task_seq()
			.checked_add(1)
			.ok_or_else(|| Error::Conflict("Task sequence exhausted".into()))?;
		let urgent = message.priority == NoticePriority::Urgent;
		let mut reconsider = BTreeSet::new();
		if urgent && addressed.is_empty() {
			reconsider.extend(
				self.runs
					.values()
					.filter(|r| r.role_kind == RunKind::Participant && !r.phase.has_ended())
					.map(|r| r.id),
			);
		}
		// A Participant can address only one Run urgently. Group pending retries
		// before consuming either peer's allowance.
		let duplicate = if urgent && matches!(message.author, Author::Run(_)) {
			addressed
				.first()
				.and_then(|id| self.inboxes.get(id))
				.and_then(|inbox| {
					inbox.unread.iter().find(|n| {
						n.grouped_with.is_none()
							&& n.interrupted_at.is_none()
							&& n.kind
								.message_id()
								.and_then(|id| self.messages.iter().rev().find(|m| m.id == id))
								.is_some_and(|m| m.same_cause(&message))
					})
				})
				.map(|n| (n.id, n.priority, n.delivery_state))
		} else {
			None
		};
		let mut allowed = true;
		if urgent
			&& duplicate.is_none()
			&& let Author::Run(sender) = message.author
		{
			allowed = self
				.inboxes
				.get_mut(&sender)
				.ok_or_else(|| missing("Run inbox"))?
				.allow_urgent_request(now);
		}
		for id in addressed {
			let inbox = self
				.inboxes
				.get_mut(&id)
				.ok_or_else(|| missing("Run inbox"))?;
			let kind = NoticeKind::of_message(&message, id, message.reply_to_id.as_slice())
				.ok_or_else(|| Error::Invalid("Missing recipient".into()))?;
			let mut notice = Notice::for_message(&message, id, kind);
			if let Some((original, priority, outcome)) = duplicate {
				notice.grouped_with = Some(original);
				notice.priority = priority;
				notice.delivery_state = outcome;
			} else if urgent {
				if notice.kind.is_peer() && (!allowed || inbox.peer_protected(now)) {
					notice.priority = NoticePriority::High;
					notice.delivery_state = NoticeDeliveryState::Downgraded;
				} else {
					reconsider.insert(id);
				}
			}
			inbox.receive(notice);
		}
		self.messages.push(message.clone());
		if !reconsider.is_empty() {
			self.cancel_unsent_operations(&reconsider, now)?;
		}
		self.resolve_peer_waits(now)?;
		Ok(message)
	}
	pub(super) fn question(&mut self, body: &str, now: DateTime<Utc>) -> Result<()> {
		self.announce(Message {
			id: Uuid::new_v4().into(),
			workspace_id: self.task.workspace_id,
			task_id: self.task.id,
			author: Author::System,
			recipient_run_ids: vec![],
			priority: Default::default(),
			reason: None,
			task_seq: 0,
			goal_revision: None,
			reply_to_id: None,
			board_kind: Some(BoardEntryKind::Question),
			body: body.into(),
			artifact_refs: Vec::new(),
			claim_id: None,
			created_at: now,
		})
	}
}
