use super::*;
use crate::topology::team::queued_slots;

impl State {
	pub(super) fn queue_item(&self, queue: &str, item: &str) -> Result<&QueueItemRecord, Refusal> {
		self.queues
			.get(queue)
			.ok_or(Refusal::UnknownQueue)?
			.state
			.items
			.get(item)
			.ok_or(Refusal::UnknownItem)
	}

	pub(super) fn queue_change(
		&mut self,
		change: &Change,
		now: DateTime<Utc>,
	) -> Result<Vec<Notice>, Refusal> {
		use Change::*;
		let name = match change {
			Enqueued { queue, .. }
			| QueuePassEnqueued { queue, .. }
			| QueuePassRecorded { queue, .. }
			| QueueDelivered { queue, .. }
			| JudgmentHold { queue, .. }
			| ItemDispatched { queue, .. }
			| Taken { queue, .. }
			| Settled { queue, .. }
			| Evaluated { queue, .. }
			| LimitChanged { queue, .. }
			| HoldReleased { queue, .. }
			| BreakerResumed { queue, .. }
			| QueueClosed { queue, .. } => queue,
			_ => return Err(Refusal::UnknownQueue),
		};
		let doc = &self.topology.as_ref().ok_or(Refusal::Unlinked)?.document;
		// Older events store the label only. Their stream position is immutable.
		let wave_id = Uuid::new_v5(
			&self.trace_id.ok_or(Refusal::Unlinked)?,
			format!(
				"{}:{name}:{}",
				self.topology.as_ref().ok_or(Refusal::Unlinked)?.conductor,
				self.sequence
			)
			.as_bytes(),
		);
		let q = self.queues.get_mut(name).ok_or(Refusal::UnknownQueue)?;
		if q.state.stopped {
			return Err(Refusal::Stopped);
		}
		match change {
			Enqueued {
				waiter,
				wave,
				items,
				..
			} => {
				let (entries, source) = if let Some(id) = waiter {
					let member = self.members.get(id).ok_or(Refusal::UnknownParticipant)?;
					if member.stopped {
						return Err(Refusal::Stopped);
					}
					(
						crate::topology::team::enqueue_entries(doc, id, name),
						Some(member.task),
					)
				} else {
					if !doc
						.load_balancing
						.iter()
						.any(|b| b.queue == *name && b.source.is_some())
					{
						return Err(Refusal::Unlinked);
					}
					(crate::topology::team::source_entries(doc, name), None)
				};
				if entries.is_empty() {
					return Err(Refusal::Unlinked);
				}
				if entries
					.iter()
					.any(|id| self.inactive_participants.contains(id))
				{
					return Err(Refusal::Stopped);
				}
				let (wave_id, ids) = q
					.state
					.enqueue_identified(entries, wave.clone(), items.clone(), wave_id)
					.map_err(Refusal::Invalid)?;
				q.wave_waiters.insert(wave_id, waiter.clone());
				if let Some(task) = source {
					q.state.set_source_task(&ids, task);
				}
				q.waiter = waiter.clone();
			}
			QueuePassEnqueued {
				holder,
				item,
				source,
				..
			} => {
				if self.inactive_participants.contains(holder) {
					return Err(Refusal::Stopped);
				}
				if !doc
					.load_balancing
					.iter()
					.any(|q| q.queue == *name && q.members.contains(holder))
				{
					return Err(Refusal::Unlinked);
				}
				self.work
					.bind_queue(holder, &item.item_id)
					.map_err(|_| Refusal::StaleHolder)?;
				let (_, ids) = q
					.state
					.enqueue_identified(
						BTreeSet::from([holder.clone()]),
						Some(item.item_id.clone()),
						vec![item.clone()],
						wave_id,
					)
					.map_err(Refusal::Invalid)?;
				q.state.set_source_task(&ids, *source);
			}
			QueuePassRecorded {
				item,
				task,
				pass,
				max_rounds,
				..
			} => {
				let row = q.state.items.get_mut(item).ok_or(Refusal::UnknownItem)?;
				if row.status != QueueItemStatus::Running
					|| row.child_task_id != Some(*task)
					|| row.pass.is_some()
				{
					return Err(Refusal::StaleHolder);
				}
				self.work
					.check_queue_pass(doc, &row.entry, item, pass.choice, *max_rounds)
					.map_err(|e| Refusal::Invalid(e.into()))?;
				row.pass = Some(pass.clone());
			}
			QueueDelivered {
				item,
				content,
				max_rounds,
				..
			} => {
				let row = q.state.items.get(item).ok_or(Refusal::UnknownItem)?;
				if !row.status.is_terminal() || !self.work.holds_item(&row.entry, item) {
					return Err(Refusal::StaleHolder);
				}
				let pass = self
					.work
					.settle_queue(doc, row, content, *max_rounds)
					.map_err(|e| Refusal::Invalid(e.into()))?;
				if pass
					.destinations
					.values()
					.flatten()
					.any(|id| self.inactive_participants.contains(id))
					|| pass
						.notices
						.iter()
						.filter_map(|notice| notice.recipient.as_ref())
						.any(|id| self.inactive_participants.contains(id))
				{
					return Err(Refusal::Stopped);
				}
				self.last_change_at = Some(now);
				return Ok(pass.notices);
			}
			JudgmentHold {
				item, task, held, ..
			} => {
				if !held && q.state.running_count() >= q.state.scaler.effective_limit() as usize {
					return Err(Refusal::StaleHolder);
				}
				let i = q.state.items.get_mut(item).ok_or(Refusal::UnknownItem)?;
				if i.child_task_id != Some(*task)
					|| i.status.is_terminal()
					|| i.judgment_hold == *held
					|| (*held && i.status != QueueItemStatus::Running)
				{
					return Err(Refusal::StaleHolder);
				}
				i.judgment_hold = *held;
				i.status = if *held {
					QueueItemStatus::Pending
				} else {
					QueueItemStatus::Running
				};
			}
			ItemDispatched {
				item,
				task,
				budget_refused,
				thread,
				..
			} => {
				let first = q.state.next_dispatch_item(DispatchAdmission {
					budget_refused: *budget_refused,
					capacity_waiting: q.capacity_waiting,
					now,
				});
				if first.as_ref() != Some(item) {
					return Err(Refusal::Invalid(
						"Dispatch must start the first eligible queue item".into(),
					));
				}
				if !self.used_tasks.insert(*task) {
					return Err(Refusal::DuplicateTask);
				}
				q.state.bind_child_task(item, *task, *thread);
				q.last_evaluated_at.get_or_insert(now);
			}
			Taken {
				tasks,
				budget_refused,
				thread,
				..
			} => {
				let ids = q.state.next_dispatch_batch(DispatchAdmission {
					budget_refused: *budget_refused,
					capacity_waiting: q.capacity_waiting,
					now,
				});
				if ids.is_empty() || !ids.iter().eq(tasks.keys()) {
					return Err(Refusal::Invalid(
						"Dispatch batch differs from queue admission".into(),
					));
				}
				for (item, task) in tasks {
					if !self.used_tasks.insert(*task) {
						return Err(Refusal::DuplicateTask);
					}
					q.state.bind_child_task(item, *task, *thread);
				}
				q.last_evaluated_at.get_or_insert(now);
			}
			Settled {
				item,
				task,
				outcome,
				..
			} => {
				let i = q.state.items.get(item).ok_or(Refusal::UnknownItem)?;
				if i.status.is_terminal() {
					return Err(Refusal::Ended);
				}
				if i.status != QueueItemStatus::Running || i.child_task_id != Some(*task) {
					return Err(Refusal::StaleHolder);
				}
				outcome.settle_item(&mut q.state, item)?;
				if !matches!(outcome, Outcome::CapacityReturned) {
					q.settled_trees.push((*task, now));
				}
				self.last_change_at = Some(now);
			}
			LimitChanged { limit, .. } => q.state.scaler.set_max_concurrency(*limit),
			Evaluated {
				signals,
				capacity_waiting,
				..
			} => {
				q.state.scaler.restart_round_after_gap(
					q.last_evaluated_at,
					chrono::Duration::seconds(15),
					now,
				);
				q.state.evaluate(*signals, now);
				q.capacity_waiting = *capacity_waiting;
				q.last_evaluated_at = Some(now);
				q.settled_trees
					.retain(|(_, at)| now - *at < chrono::Duration::seconds(30));
			}
			HoldReleased { sign_in, .. } => {
				if *sign_in {
					q.state.resume_after_sign_in();
				} else {
					q.state.resume_after_outage();
				}
			}
			BreakerResumed { by, .. } => {
				let by = match by {
					LiftBy::Person { subject } if !subject.is_empty() => BreakerResumer::Person,
					LiftBy::Person { .. } => return Err(Refusal::PersonRequired),
					LiftBy::Agent => BreakerResumer::Conductor,
				};
				q.state
					.resume_breaker(by)
					.map_err(|refusal| match refusal {
						ResumeRefusal::PersonRequired => Refusal::PersonRequired,
						ResumeRefusal::NotHeld => Refusal::Invalid(refusal.message().into()),
					})?;
			}
			QueueClosed { reason, .. } => {
				q.state.close(reason);
			}
			_ => return Err(Refusal::UnknownQueue),
		}
		Ok(vec![])
	}
}

impl Outcome {
	/// Apply the classified outcome after the Journal has checked the running child Task.
	pub fn settle_item(&self, state: &mut WorkQueueState, item: &str) -> Result<(), Refusal> {
		let attempts = state.items.get(item).ok_or(Refusal::UnknownItem)?.attempts;
		match self {
			Outcome::CapacityReturned => state.record_capacity_return(item),
			Outcome::Completed { summary, acp } => {
				state.record_success(item, summary.clone(), acp.clone())
			}
			Outcome::Conflict(error) => state.record_fold_conflict(item, error.clone()),
			Outcome::Failed(error) => {
				state.record_logical_failure(item, error.clone());
			}
			Outcome::Retry(error) if attempts >= 3 => {
				let reason = format!(
					"Failed {} times for infrastructure reasons: {error}",
					attempts
				);
				state.record_logical_failure(item, reason);
			}
			Outcome::Retry(error) => state.record_transient_failure(item, error.clone()),
			Outcome::SignIn {
				profile,
				request_id,
			} => {
				state.record_acp_sign_in_required(item, profile.clone(), request_id.clone());
			}
			Outcome::Outage {
				profile,
				reset_at,
				reason,
			} => state.record_acp_allowance_exhausted(
				item,
				profile,
				reset_at.clone(),
				reason.clone(),
			),
			Outcome::Reconcile(reason) => state.record_acp_unknown_disconnect(item, reason.clone()),
		}
		Ok(())
	}
}

impl State {
	/// Rebuild the admitted item delta without repeating dispatch, allocating
	/// identifiers, or replacing unaffected work in other queues.
	pub(super) fn advance_items(
		&mut self,
		progress: &ItemProgress,
		now: DateTime<Utc>,
	) -> Result<(), Refusal> {
		if progress.revision != self.revision {
			return Err(Refusal::StaleHolder);
		}
		let mut settled = false;
		for (name, delta) in &progress.queues {
			let prior = self.queues.get(name).ok_or(Refusal::UnknownQueue)?;
			if &delta.state.queue != name || delta.state.wave_counter < prior.state.wave_counter {
				return Err(Refusal::StaleHolder);
			}
			if prior.state.stopped && !delta.state.stopped {
				return Err(Refusal::Stopped);
			}
			let mut next = delta.clone();
			let mut records = prior.state.items.clone();
			let mut executions = prior.executions.clone();
			for (id, row) in std::mem::take(&mut next.state.items) {
				let old = records.get(&id);
				if row.item_id != id
					|| old.is_some_and(|o| {
						o.wave != row.wave || o.status.is_terminal() && o.status != row.status
					}) {
					return Err(Refusal::StaleHolder);
				}
				if old.is_none() {
					let slot = queued_slots(self.document()?)
						.into_iter()
						.find(|s| s.queue == *name)
						.ok_or(Refusal::UnknownQueue)?;
					if row.entries.is_empty()
						|| !row.entries.is_subset(&slot.entries)
						|| !row.entries.contains(&row.entry)
					{
						return Err(Refusal::Unlinked);
					}
					if row
						.entries
						.iter()
						.any(|e| self.inactive_participants.contains(e))
					{
						return Err(Refusal::Stopped);
					}
				}
				if let Some(task) = row.child_task_id
					&& old.and_then(|o| o.child_task_id) != Some(task)
				{
					self.reserve(task)?;
				}
				settled |= row.status.is_terminal() && old.is_none_or(|o| !o.status.is_terminal());
				records.insert(id, row);
			}
			for (id, exec) in std::mem::take(&mut next.executions) {
				let row = records.get(&id).ok_or(Refusal::UnknownItem)?;
				if exec.item_id != id || exec.revision < 0 || exec.revision as u64 > self.revision {
					return Err(Refusal::StaleHolder);
				}
				let doc = exec.document.as_ref().unwrap_or(self.document()?);
				let slot = queued_slots(doc)
					.into_iter()
					.find(|s| s.queue == *name)
					.ok_or(Refusal::UnknownQueue)?;
				for (who, participant) in &exec.participants {
					if !slot.members.contains(who) || &participant.name != who {
						return Err(Refusal::Unlinked);
					}
					if executions
						.get(&id)
						.and_then(|e| e.participants.get(who))
						.is_none_or(|p| p.task != participant.task)
						&& Some(participant.task) != row.child_task_id
					{
						self.reserve(participant.task)?;
					}
				}
				executions.insert(id, exec);
			}
			next.state.items = records;
			next.executions = executions;
			self.queues.insert(name.clone(), next);
		}
		if let Some(work) = &progress.work {
			self.work.clone_from(work);
		}
		if let Some(draining) = &progress.draining {
			for (member, binding) in draining.values() {
				if !self.used_tasks.contains(&member.task) {
					return Err(Refusal::StaleHolder);
				}
				check_pinned_binding(&binding.agent, binding.model.as_ref())?;
			}
			self.draining.clone_from(draining);
		}
		if settled {
			self.last_change_at = Some(now);
		}
		Ok(())
	}
}
