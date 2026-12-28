use super::*;
use crate::topology::{Participant, team};

/// Check a document that a new command applies. Replay skips this: it accepts
/// what was valid when the document was recorded (ADR 0252).
pub(super) fn admit(doc: &crate::topology::Topology) -> Result<(), Refusal> {
	check(doc, crate::topology::ValidationMode::Admission)
}

fn check(
	doc: &crate::topology::Topology,
	mode: crate::topology::ValidationMode,
) -> Result<(), Refusal> {
	// The Tenant ceiling is checked at admission and pinned on each pass.
	// A valid historical Topology may exceed today's default.
	let support = crate::topology::Support {
		max_rounds: crate::topology::MAX_ROUNDS_LIMIT,
		..crate::topology::ALL_PARTICIPANTS
	};
	match crate::topology::validate_with_mode(doc, &support, mode).first() {
		Some(v) => Err(Refusal::Invalid(v.message.clone())),
		None => Ok(()),
	}
}

impl State {
	/// A replacement may reuse a Participant name. Only its current Task
	/// (or a running item Task at this queue entry) may write under that name.
	pub(super) fn authorize_sender(&self, event: &Event) -> Result<(), Refusal> {
		let id = match &event.change {
			Change::QueuePassRecorded {
				queue, item, task, ..
			} => {
				if event.sender_task != Some(*task) {
					return Err(Refusal::StaleHolder);
				}
				&self.queue_item(queue, item)?.entry
			}
			// An item-internal Participant writes only under its item attempt
			// (ADR 0240 §1), never under the Subnode's own members.
			Change::Routed(
				Route::TopologyRequested {
					from,
					item: Some(scope),
					..
				}
				| Route::ConductorAsked {
					from,
					item: Some(scope),
					..
				},
			) => {
				if self.stopped.is_some() {
					return Err(Refusal::Stopped);
				}
				return self.authorize_item_sender(scope, from, event.sender_task);
			}
			Change::Routed(Route::PersonNote { from: Some(id), .. }) => {
				return if event.sender_task.is_none()
					&& self.document()?.participants.iter().any(
						|p| matches!(p, Participant::Person { id: person, .. } if person == id),
					) {
					Ok(())
				} else {
					Err(Refusal::PersonRequired)
				};
			}
			Change::Routed(
				Route::Asked { from, .. }
				| Route::Passed { from, .. }
				| Route::Note { from, .. }
				| Route::Progress { from, .. }
				| Route::PlanProposed { from, .. }
				| Route::TopologyRequested { from, .. }
				| Route::ConductorAsked { from, .. }
				| Route::Answered {
					from,
					node_task: None,
					..
				},
			) => from,
			Change::Routed(Route::NoteRead { participant, .. }) => participant,
			Change::NodeQuestionAnswered { from, .. } => from,
			Change::Reenqueued {
				waiter: Some(from), ..
			}
			| Change::Enqueued {
				waiter: Some(from), ..
			} => from,
			_ => return Ok(()),
		};
		if self.stopped.is_some() {
			return Err(Refusal::Stopped);
		}
		let doc = self.document()?;
		let participant = doc
			.participants
			.iter()
			.find(|p| p.id() == id)
			.ok_or(Refusal::Unlinked)?;
		// A route carrying a Conductor Request is scoped to its origin seat: a
		// member writes it as itself, an item Participant under its item
		// attempt (handled above). A person asks only through Topology
		// Requests, since a Conductor Question comes from a Participant Run.
		let carries_request = matches!(
			&event.change,
			Change::Routed(
				Route::ConductorAsked { .. }
					| Route::TopologyRequested {
						request_id: Some(_),
						..
					} | Route::PlanProposed {
					request_id: Some(_),
					..
				}
			)
		);
		if matches!(participant, Participant::Person { .. }) {
			return if matches!(event.change, Change::Routed(Route::ConductorAsked { .. })) {
				Err(Refusal::Invalid(
					"Only a Participant asks a Conductor Question".into(),
				))
			} else {
				Ok(())
			};
		}
		let task = event.sender_task.ok_or(Refusal::StaleHolder)?;
		if self
			.members
			.get(id)
			.is_some_and(|m| !m.stopped && m.task == task)
		{
			return Ok(());
		}
		if carries_request {
			return Err(Refusal::StaleHolder);
		}
		let current = self.queues.values().any(|queue| {
			queue.state.items.values().any(|item| {
				item.entry == *id
					&& item.status == QueueItemStatus::Running
					&& item.child_task_id == Some(task)
			})
		});
		current.then_some(()).ok_or(Refusal::StaleHolder)
	}

	/// The sender is the running item attempt's entry Task, or the live Task
	/// bound to that seat inside the attempt.
	fn authorize_item_sender(
		&self,
		scope: &ItemScope,
		from: &str,
		sender: Option<Uuid>,
	) -> Result<(), Refusal> {
		let task = sender.ok_or(Refusal::StaleHolder)?;
		let queue = self.queues.get(&scope.queue).ok_or(Refusal::UnknownQueue)?;
		if queue.state.stopped {
			return Err(Refusal::Stopped);
		}
		let row = queue
			.state
			.items
			.get(&scope.item)
			.ok_or(Refusal::UnknownItem)?;
		if row.status != QueueItemStatus::Running || row.attempts != scope.attempt {
			return Err(Refusal::StaleHolder);
		}
		if row.entry == from && row.child_task_id == Some(task) {
			// The entry writes as the Item Task until that Task ended, even while
			// the item still waits to settle.
			return queue
				.item_task_live(&scope.item, scope.attempt, task)
				.then_some(())
				.ok_or(Refusal::StaleHolder);
		}
		queue
			.attempts
			.get(&scope.item)
			.and_then(|attempts| attempts.get(&scope.attempt))
			.and_then(|attempt| attempt.participants.get(from))
			.is_some_and(|seat| seat.task == task && !seat.ended && !seat.status.is_terminal())
			.then_some(())
			.ok_or(Refusal::StaleHolder)
	}

	pub(super) fn replace(
		&mut self,
		applied: &AppliedTopology,
		now: DateTime<Utc>,
	) -> Result<(), Refusal> {
		let doc = &applied.document;
		check(doc, crate::topology::ValidationMode::Replay)?;
		for p in &doc.participants {
			let reference = match p {
				Participant::Agent { agent, .. } => Some(agent.as_str()),
				Participant::ExternalAgent { external_agent, .. } => Some(external_agent.as_str()),
				Participant::Node { agent, .. } => agent.as_deref(),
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
			check_pinned_binding(&b.agent, b.model.as_ref())?;
		}
		if ConfirmedPlanInput::distinct(applied.confirmed_inputs.iter().copied())
			!= applied.confirmed_inputs
		{
			return Err(invalid("A confirmed plan input is listed twice"));
		}
		if let Some(old) = &self.topology {
			// Delivered inputs cannot be taken back, and items already started
			// read them from here instead of keeping their own copy (ADR 0260).
			if old.confirmed_inputs != applied.confirmed_inputs {
				return Err(invalid("A started Subnode keeps its confirmed plan inputs"));
			}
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
					executions: BTreeMap::new(),
					attempts: BTreeMap::new(),
					wave_waiters: BTreeMap::new(),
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
		if let Some(old) = self.topology.as_ref() {
			let replaced = old
				.document
				.participants
				.iter()
				.filter(|first| {
					!doc.participants
						.iter()
						.any(|next| first.same_identity(next))
				})
				.map(|member| member.id().to_owned())
				.collect::<Vec<_>>();
			for participant in replaced {
				self.clear_send_history(&participant);
			}
		}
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
			Route::HandedOff { .. }
			| Route::PersonNote { .. }
			// Sender authorization already checked the item seat.
			| Route::TopologyRequested { item: Some(_), .. }
			| Route::ConductorAsked { item: Some(_), .. } => None,
			Route::Progress { from, .. }
			| Route::PlanProposed { from, .. }
			| Route::TopologyRequested { from, .. }
			| Route::ConductorAsked { from, .. }
			| Route::Asked { from, .. }
			| Route::Passed { from, .. }
			| Route::Answered { from, .. }
			| Route::HostReturned { from, .. }
			| Route::Note { from, .. } => Some(from),
			Route::NoteRead { participant, .. } | Route::NodeBound { participant, .. } => {
				Some(participant)
			}
		};
		let active = |id: &str| {
			doc.participants.iter().any(|p| p.id() == id)
				&& !self.inactive_participants.contains(id)
		};
		if from.is_some_and(|id| !active(id)) {
			return Err(Refusal::Unlinked);
		}
		// `authorize_sender` checked that the member's Task sent this.
		let author = from
			.and_then(|id| self.members.get(id))
			.and_then(|member| member.run);
		if let Route::Asked { from, .. } | Route::Passed { from, .. } | Route::Answered { from, .. } =
			route && !self.work.held_by(from)
		{
			return Err(Refusal::StaleHolder);
		}
		let notices = match route {
			Route::Progress { result, .. } => {
				if result.trim().is_empty() {
					return Err(invalid("Name the result to confirm while work continues"));
				}
				self.last_change_at = Some(now);
				Ok(vec![])
			}
			Route::PersonNote {
				thread,
				named,
				text,
				delegated,
				..
			} => {
				let link = doc
					.threads
					.iter()
					.find(|link| &link.id == thread)
					.ok_or(Refusal::Unlinked)?;
				let recipients = link.participants.iter().filter(|id| {
					let wake = match &link.wake {
						None | Some(crate::topology::Wake::All) => true,
						Some(crate::topology::Wake::Named) => named.contains(id),
						Some(crate::topology::Wake::Moderator(moderator)) => moderator == *id,
					};
					wake && self.members.contains_key(*id)
				});
				Ok(recipients
					.map(|id| Notice {
						recipient: Some(id.clone()),
						messages: vec![if *delegated {
							NoticeText::agent(text.clone())
						} else {
							NoticeText::person(text.clone())
						}],
						pieces: Vec::new(),
					})
					.collect())
			}
			Route::PlanProposed {
				from,
				proposal,
				reason,
				..
			} => Ok(vec![Notice {
				recipient: None,
				messages: vec![
					TeamNotice::PlanProposed {
						proposal: proposal.to_string(),
						from: from.clone(),
					}
					.into(),
					NoticeText::agent(reason.clone()),
				],
				pieces: Vec::new(),
			}]),
			Route::TopologyRequested {
				from,
				message,
				reason,
				item,
				..
			} => Ok(vec![Notice {
				recipient: None,
				messages: vec![
					TeamNotice::TopologyRequested {
						message: message.to_string(),
						from: from.clone(),
						item: item.clone(),
					}
					.into(),
					NoticeText::agent(reason.clone()),
				],
				pieces: Vec::new(),
			}]),
			Route::ConductorAsked {
				from,
				request_id,
				text,
				item,
			} => {
				if text.trim().is_empty() {
					return Err(invalid("Write the question for the Conductor"));
				}
				Ok(vec![Notice {
					recipient: None,
					messages: vec![
						TeamNotice::ConductorAsked {
							request_id: request_id.to_string(),
							from: from.clone(),
							item: item.clone(),
						}
						.into(),
						NoticeText::unrecorded(text.clone()),
					],
					pieces: Vec::new(),
				}])
			}
			Route::NoteRead { participant, .. } => {
				if self.work.unfinished(participant) {
					return Err(invalid("Participant still has work to return"));
				}
				self.member(participant)?.returned = true;
				self.last_change_at = Some(now);
				Ok(vec![])
			}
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
				request_id,
				from,
				thread,
				to,
				text,
			} => {
				if !active(to) || !team::Work::declared_ask(doc, from, thread, to) {
					return Err(Refusal::Unlinked);
				}
				let asked = match request_id {
					Some(id) => self.work.ask_request(doc, from, thread, to, text, id),
					None => self.work.ask(doc, from, thread, to, text),
				};
				if let (Ok(_), Some(run)) = (&asked, author) {
					self.work.record_author(1, run);
				}
				asked
			}
			Route::Passed {
				from,
				text,
				choice,
				max_rounds,
			} => {
				let pass = self
					.work
					.pass(doc, from, text, *choice, *max_rounds)
					.map_err(invalid)?;
				if let Some(run) = author {
					self.work.record_author(pass.added, run);
				}
				if !pass.destinations.values().flatten().all(|id| active(id)) {
					return Err(Refusal::Stopped);
				}
				// A Pass also parks its sender when it forwards the last piece.
				// A later Woken clears this marker before the team can settle.
				if let Some(member) = self.members.get_mut(from) {
					member.returned = !self.work.unfinished(from)
						&& !self
							.queues
							.values()
							.flat_map(|queue| queue.executions.values())
							.any(|item| item.awaits_external_reply_from(from));
				}
				if pass.returned_links.is_some() {
					self.last_change_at = Some(now);
				}
				Ok(pass.notices)
			}
			Route::Answered {
				from,
				request_id,
				node_task,
				text,
			} => {
				if !self.work.unfinished(from) {
					return Err(Refusal::StaleHolder);
				}
				let result = match node_task {
					Some(task) if self.has_unconfirmed_node_stop(*task) => {
						return Err(Refusal::Stopped);
					}
					Some(task) => self.work.answer_node(doc, from, *task, text),
					None => match request_id {
						Some(id) => self.work.answer_request(doc, from, id, text),
						None => self.work.answer(doc, from, text),
					},
				};
				if result.is_ok() {
					if let Some(task) = node_task {
						self.node_tasks.remove(task);
						// A reply may arrive before the dispatch acknowledgement.
						self.pending_nodes.retain(
							|_, pending| !matches!(pending, PendingNode::Dispatch { task: sent, .. } if sent == task),
						);
					}
					if let Some(m) = self.members.get_mut(from) {
						m.returned = true;
					}
					let awaiting = self.members_awaiting_conductor();
					for (id, m) in &mut self.members {
						if m.waiting_for_reply
							&& self.work.waiting_for(id).is_empty()
							&& !awaiting.contains(&(id.clone(), m.task))
						{
							m.waiting_for_reply = false;
						}
					}
					self.last_change_at = Some(now);
				}
				result
			}
			Route::HostReturned {
				from,
				input,
				max_rounds,
			} => {
				let Some((next, notices)) = self.work.host_return(doc, from, input, *max_rounds)
				else {
					return Err(Refusal::StaleHolder);
				};
				if !notices
					.iter()
					.filter_map(|n| n.recipient.as_deref())
					.all(active)
				{
					return Err(Refusal::Stopped);
				}
				if !next.unfinished(from)
					&& let Some(member) = self.members.get_mut(from)
				{
					member.returned = true;
				}
				self.work = next;
				self.last_change_at = Some(now);
				Ok(notices)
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
						messages: vec![NoticeText::unrecorded(text.clone())],
						pieces: Vec::new(),
					})
					.collect())
			}
			Route::NodeBound {
				participant,
				task,
				queue_key,
			} => {
				self.reserve(*task)?;
				self.work
					.bind_node(participant, *task, queue_key.as_deref())
					.map_err(invalid)?;
				self.node_tasks.insert(*task, participant.clone());
				Ok(vec![])
			}
		}
		.map_err(invalid)?;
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
pub(super) fn route_refusal(reason: team::ReplyRefusal) -> Refusal {
	match reason {
		team::ReplyRefusal::Stale => Refusal::StaleHolder,
		team::ReplyRefusal::Unknown
		| team::ReplyRefusal::Unkeyed
		| team::ReplyRefusal::Ambiguous => invalid(reason.message()),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	#[test]
	fn reply_refusals_preserve_their_class() {
		use team::{PieceOrigin::*, ReplyRefusal::*, resolve_reply};
		let ask = Ask {
			asker: "a",
			thread: Some("t"),
			request_id: Some("k"),
		};
		assert_eq!(resolve_reply(None, []), Err(Stale));
		assert_eq!(resolve_reply(Some("stale"), [ask, Handoff]), Err(Unknown));
		assert_eq!(resolve_reply(None, [ask, Handoff]), Err(Ambiguous));
		assert_eq!(resolve_reply(Some("k"), [ask, ask, Handoff]), Ok(()));
		assert_eq!(route_refusal(Stale), Refusal::StaleHolder);
		for reason in [Unknown, Unkeyed, Ambiguous] {
			let expected = invalid(reason.message());
			assert_eq!(route_refusal(reason), expected);
		}
	}
}
