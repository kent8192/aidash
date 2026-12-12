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
			| Taken { queue, .. }
			| Settled { queue, .. }
			| Evaluated { queue, .. }
			| LimitChanged { queue, .. }
			| HoldReleased { queue, .. } => queue,
			_ => return Err(Refusal::UnknownQueue),
		};
		let doc = &self.topology.as_ref().ok_or(Refusal::Unlinked)?.document;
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
				let slot = queued_slots(doc)
					.into_iter()
					.find(|slot| slot.queue == *name)
					.ok_or(Refusal::UnknownQueue)?;
				let (entry, source) = if let Some(id) = waiter {
					let entry = doc
						.threads
						.iter()
						.flat_map(|thread| &thread.pass)
						.find(|[from, to]| {
							from == id && !slot.members.contains(from) && slot.entries.contains(to)
						})
						.map(|[_, to]| to)
						.ok_or(Refusal::Unlinked)?;
					let m = self.members.get(id).ok_or(Refusal::UnknownParticipant)?;
					if m.stopped {
						return Err(Refusal::Stopped);
					}
					(entry, Some(m.task))
				} else {
					if !doc
						.load_balancing
						.iter()
						.any(|b| b.queue == *name && b.source.is_some())
					{
						return Err(Refusal::Unlinked);
					}
					let entry = slot
						.entries
						.iter()
						.find(|id| doc.entry_points.contains(id))
						.ok_or(Refusal::Unlinked)?;
					(entry, None)
				};
				if self.inactive_participants.contains(entry) {
					return Err(Refusal::Stopped);
				}
				let (_, ids) = q
					.state
					.enqueue_wave(entry, wave.clone(), items.clone())
					.map_err(Refusal::Invalid)?;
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
					.enqueue_wave(holder, Some(item.item_id.clone()), vec![item.clone()])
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
			Taken {
				tasks,
				budget_refused,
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
					q.state.bind_child_task(item, *task);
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
