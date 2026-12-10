use super::*;
use crate::topology::{Participant, team};

impl State {
	pub(super) fn replace(
		&mut self,
		applied: &AppliedTopology,
		now: DateTime<Utc>,
	) -> Result<(), Refusal> {
		let doc = &applied.document;
		for p in &doc.participants {
			let reference = match p {
				Participant::Agent { agent, .. } => Some(agent.as_str()),
				Participant::ExternalAgent { external_agent, .. } => Some(external_agent.as_str()),
				_ => None,
			};
			for value in reference.into_iter().chain(p.model()) {
				if !value
					.rsplit_once('@')
					.is_some_and(|(id, v)| !id.is_empty() && semver::Version::parse(v).is_ok())
				{
					return Err(Refusal::UnresolvedVersion);
				}
			}
		}
		for b in applied.bindings.values() {
			if std::iter::once(&b.agent)
				.chain(b.model.as_ref().map(|m| &m.model))
				.any(|r| r.id.is_empty() || semver::Version::parse(&r.version).is_err())
			{
				return Err(Refusal::UnresolvedVersion);
			}
		}
		if let Some(old) = &self.topology {
			for p in &old.document.participants {
				if let Participant::Node { id, node, .. } = p
					&& self.work.unfinished(id)
					&& !doc.participants.iter().any(
						|p| matches!(p, Participant::Node{id:next,node:target,..} if next==id && target==node),
					) {
					return Err(Refusal::Invalid(
						"A Node with unfinished work cannot be replaced".into(),
					));
				}
			}
		}
		self.work.check_replacement(doc).map_err(invalid)?;
		if self
			.members
			.keys()
			.any(|id| !doc.participants.iter().any(|p| p.id() == id))
		{
			return Err(Refusal::Invalid(
				"Record departing Participants before applying the replacement".into(),
			));
		}
		for (id, q) in &self.queues {
			if !doc.load_balancing.iter().any(|b| &b.queue == id)
				&& q.state.items.values().any(|i| !i.status.is_terminal())
			{
				return Err(Refusal::Invalid("Queue has unfinished items".into()));
			}
		}
		self.queues
			.retain(|id, _| doc.load_balancing.iter().any(|b| &b.queue == id));
		for b in &doc.load_balancing {
			let limit = applied.limits.get(&b.queue).copied();
			self.queues
				.entry(b.queue.clone())
				.or_insert_with(|| Queue {
					state: WorkQueueState::new(&b.queue, limit),
					waiter: None,
					capacity_waiting: false,
					last_evaluated_at: None,
					settled_trees: vec![],
				})
				.state
				.scaler
				.set_max_concurrency(limit);
		}
		self.revision = self
			.revision
			.checked_add(1)
			.ok_or_else(|| invalid("Topology revision exhausted"))?;
		self.started_at.get_or_insert(now);
		self.topology = Some(Box::new(applied.clone()));
		Ok(())
	}

	pub(super) fn route(
		&mut self,
		route: &Route,
		now: DateTime<Utc>,
	) -> Result<Vec<Notice>, Refusal> {
		let doc = &self.topology.as_ref().ok_or(Refusal::Unlinked)?.document;
		let from = match route {
			Route::HandedOff { .. } => None,
			Route::Asked { from, .. }
			| Route::Passed { from, .. }
			| Route::Answered { from, .. }
			| Route::Note { from, .. } => Some(from),
			Route::NodeBound { participant, .. } => Some(participant),
		};
		let active = |id: &str| {
			doc.participants.iter().any(|p| p.id() == id)
				&& !self.inactive_participants.contains(id)
		};
		if from.is_some_and(|id| !active(id)) {
			return Err(Refusal::Unlinked);
		}
		let notices = match route {
			Route::HandedOff { text } => {
				let queued = team::queued_slots(doc)
					.into_iter()
					.flat_map(|slot| slot.members)
					.collect::<BTreeSet<_>>();
				let mut local = doc.clone();
				local.entry_points.retain(|id| !queued.contains(id));
				if !local.entry_points.iter().all(|id| active(id)) {
					return Err(Refusal::Stopped);
				}
				self.work.handoff(&local, text)
			}
			Route::Asked {
				from,
				thread,
				to,
				text,
			} => {
				if !active(to) {
					return Err(Refusal::Unlinked);
				}
				self.work.ask(doc, from, thread, to, text)
			}
			Route::Passed { from, text } => {
				if !self
					.work
					.pass_targets(doc, from)
					.iter()
					.all(|id| active(id))
				{
					return Err(Refusal::Stopped);
				}
				self.work.pass(doc, from, text)
			}
			Route::Answered {
				from,
				node_task,
				text,
			} => {
				let result = match node_task {
					Some(task) => self.work.answer_node(doc, from, *task, text),
					None => self.work.answer(doc, from, text),
				};
				if result.is_ok() {
					if let Some(m) = self.members.get_mut(from) {
						m.returned = true;
					}
					self.last_change_at = Some(now);
				}
				result
			}
			Route::Note {
				from,
				thread,
				named,
				text,
			} => {
				let link = doc
					.threads
					.iter()
					.find(|t| t.id == *thread)
					.ok_or(Refusal::Unlinked)?;
				let recipients =
					team::note_recipients(link, from, named).map_err(|_| Refusal::Unlinked)?;
				if !recipients.iter().all(|id| active(id)) {
					return Err(Refusal::Stopped);
				}
				Ok(recipients
					.into_iter()
					.map(|id| Notice {
						recipient: Some(id),
						messages: vec![text.clone()],
					})
					.collect())
			}
			Route::NodeBound { participant, task } => {
				self.reserve(*task)?;
				self.work.bind_node(participant, *task).map_err(invalid)?;
				self.node_tasks.insert(*task, participant.clone());
				Ok(vec![])
			}
		}
		.map_err(|reason| match reason {
			"The Thread does not declare this ask pair." => Refusal::Unlinked,
			"No delivered work is ready for this Participant."
			| "No matching handoff is ready for this return." => Refusal::StaleHolder,
			_ => invalid(reason),
		})?;
		if notices
			.iter()
			.filter_map(|n| n.recipient.as_ref())
			.any(|id| self.members.get(id).is_some_and(|m| m.stopped))
		{
			return Err(Refusal::Stopped);
		}
		Ok(notices)
	}
}
fn invalid(reason: &str) -> Refusal {
	Refusal::Invalid(reason.into())
}
