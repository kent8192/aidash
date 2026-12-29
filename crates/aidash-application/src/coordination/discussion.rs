use super::*;
use aidash_domain::{
	BoardEntry, BoardEntryKind, Notice,
	message::{self, Author, NewMessage},
	notice::{NoticeKind, TurnNotice},
	task::Actor,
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
		let participant = self.admit(auth, now)?.role_kind == RunKind::Participant;
		let state = self.task_mut(auth.task_id)?;
		let board = if participant {
			state.board(now)
		} else {
			Vec::new()
		};
		let inbox = state
			.inboxes
			.get_mut(&auth.run_id)
			.ok_or_else(|| missing("Run inbox"))?;
		Ok(inbox.at_turn_boundary(&board))
	}
}
impl TaskState {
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
		self.announce(message.clone());
		Ok(message)
	}

	pub(crate) fn announce(&mut self, message: Message) {
		let replied_to = message
			.reply_to_id
			.and_then(|id| self.messages.iter().find(|m| m.id == id));
		for (id, inbox) in &mut self.inboxes {
			let run = &self.runs[id];
			if run.phase.has_ended() || run.role_kind != RunKind::Participant {
				continue;
			}
			let own = replied_to
				.filter(|m| m.author == Author::Run(*id))
				.map(|m| m.id);
			if let Some(kind) = NoticeKind::of_message(&message, *id, own.as_slice()) {
				inbox.receive(Notice {
					id: Uuid::new_v4().into(),
					kind,
					created_at: message.created_at,
				});
			}
		}
		self.messages.push(message);
	}
	pub(super) fn question(&mut self, body: &str, now: DateTime<Utc>) {
		self.announce(Message {
			id: Uuid::new_v4().into(),
			workspace_id: self.task.workspace_id,
			task_id: self.task.id,
			author: Author::System,
			reply_to_id: None,
			board_kind: Some(BoardEntryKind::Question),
			body: body.into(),
			artifact_refs: Vec::new(),
			claim_id: None,
			created_at: now,
		});
	}
}
