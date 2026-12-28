use super::*;
use crate::topology::team::queued_slots;

/// Evaluate all four ADR 0227 §6 safety invariants for returning a Work Queue Slot
/// when an Item Run pauses.
pub fn evaluate_slot_parking_safety(
	run: &crate::Run,
	item: &QueueItemRecord,
	attempt: Option<&AttemptRecord>,
	external_operation_pending: bool,
	side_effects_fenced: bool,
) -> SlotParkingSafety {
	let attempt_uniquely_identified = attempt.is_some_and(|rec| {
		rec.attempt == item.attempts
			&& item.child_task_id == Some(rec.item_task)
			&& !rec.item_task_ended
			&& (rec.item_task == run.task_id
				|| rec.participants.values().any(|p| p.task == run.task_id))
	});
	// Every other participant and Run bound to this attempt must be ended/fenced
	// before returning the entire item's concurrency slot (ADR 0227 §6).
	let other_writers_fenced = attempt.is_some_and(|rec| {
		let no_other_live_run = rec
			.runs
			.values()
			.all(|other| other.run == run.id || !other.is_live());
		let no_other_active_participant = rec
			.participants
			.values()
			.all(|p| p.task == run.task_id || p.ended || p.status.is_terminal());
		no_other_live_run && no_other_active_participant
	});
	let writer_fenced = run.lease_owner.is_none()
		&& run.control == crate::RunControl::Paused
		&& other_writers_fenced;
	let side_effects_settled_or_fenced = !external_operation_pending
		&& side_effects_fenced
		&& !matches!(
			&run.state,
			crate::RunState::Waiting(wait)
				if matches!(
					wait.as_ref(),
					crate::WaitingState::Operation { .. }
						| crate::WaitingState::Reconciliation { .. }
						| crate::WaitingState::Approval { .. }
				)
		);
	let cannot_double_count =
		item.status == QueueItemStatus::Running && !item.slot_parked && !item.resume_authorized;
	SlotParkingSafety {
		attempt_uniquely_identified,
		writer_fenced,
		side_effects_settled_or_fenced,
		cannot_double_count,
	}
}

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
	) -> Result<(Vec<Notice>, Vec<Effect>), Refusal> {
		use Change::*;
		let name = match change {
			Reenqueued { queue, .. }
			| Enqueued { queue, .. }
			| QueuePassEnqueued { queue, .. }
			| QueuePassAdmitted { queue, .. }
			| QueuePassRecorded { queue, .. }
			| QueueDelivered { queue, .. }
			| JudgmentHold { queue, .. }
			| ItemDispatched { queue, .. }
			| Settled { queue, .. }
			| Evaluated { queue, .. }
			| LimitChanged { queue, .. }
			| HoldReleased { queue, .. }
			| InterventionParked { queue, .. }
			| InterventionResumeAuthorized { queue, .. }
			| InterventionHoldCleared { queue, .. }
			| ProfileHoldOpened { queue, .. }
			| ProfileHoldResolved { queue, .. }
			| ItemReconciliationOpened { queue, .. }
			| ItemReconciliationClosed { queue, .. }
			| PilotGateRecorded { queue, .. }
			| TaintHoldsRecorded { queue, .. }
			| BreakerResumed { queue, .. }
			| Readmitted { queue, .. }
			| ItemMigrated { queue, .. }
			| JudgeLease { queue, .. }
			| JudgeFailed { queue, .. }
			| ItemParticipantBound { queue, .. }
			| ItemRunBound { queue, .. }
			| ItemParticipantUpdated { queue, .. }
			| ItemPhaseChanged { queue, .. } => queue,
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
		if q.state.stopped && !matches!(change, QueueDelivered { .. }) {
			return Err(Refusal::Stopped);
		}
		match change {
			Reenqueued {
				waiter,
				wave,
				items,
				..
			}
			| Enqueued {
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
					// Nothing of this wave would start, so its Feeder must not
					// count it as handed over. A Pass still joins a held queue:
					// refusing it would strand the sender's finished work.
					if q.state.breaker_hold().is_some() {
						return Err(Refusal::Invalid(
							"This Work Queue is in a Breaker Hold. No items were added and you keep your work. Submit the wave again after the queue resumes.".into(),
						));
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
				let mut inherited = Vec::new();
				if self.evidence_cutover.is_some() {
					let predecessors = match change {
						Reenqueued { predecessors, .. } => Some(predecessors),
						_ => None,
					};
					if predecessors.is_some_and(|p| p.len() != items.len()) {
						return Err(Refusal::StaleHolder);
					}
					let mut claimed = BTreeSet::new();
					for spec in items {
						let matching = q.state.items.values().filter(|row| {
							row.spec.inputs == spec.inputs
								&& row.spec.instruction == spec.instruction
						});
						let Some(id) = predecessors.and_then(|p| p.get(&spec.item_id)) else {
							if matching.into_iter().any(|row| {
								q.executions
									.get(&row.spec.item_id)
									.is_some_and(|e| e.judge_not_yet_attempts > 0)
							}) {
								return Err(Refusal::Invalid(
									"Supply the predecessor for re-enqueued work.".into(),
								));
							}
							continue;
						};
						let prev = q.executions.get(id).ok_or(Refusal::UnknownItem)?;
						if !prev.phase.is_terminal()
							|| !claimed.insert(id)
							|| q.executions
								.values()
								.any(|e| e.predecessor.as_ref() == Some(id))
							|| prev.judge_not_yet_attempts >= 3
							|| matching.into_iter().any(|row| {
								q.executions.get(&row.spec.item_id).is_some_and(|e| {
									e.judge_not_yet_attempts > prev.judge_not_yet_attempts
								})
							}) {
							return Err(Refusal::StaleHolder);
						}
						inherited.push((
							spec.item_id.clone(),
							id.clone(),
							prev.judge_not_yet_attempts,
						));
					}
				}
				let (wave_id, ids) = q
					.state
					.enqueue_identified(entries, wave.clone(), items.clone(), wave_id)
					.map_err(Refusal::Invalid)?;
				for (id, predecessor, used) in inherited {
					let mut exec = initial_execution(&q.state.items[&id]);
					exec.predecessor = Some(predecessor);
					exec.judge_not_yet_attempts = used;
					exec.retire_evidence_gates();
					q.executions.insert(id, exec);
				}
				q.wave_waiters.insert(wave_id, waiter.clone());
				if let Some(task) = source {
					q.state.set_source_task(&ids, task);
				}
				q.waiter = waiter.clone();
			}
			QueuePassAdmitted {
				entries,
				item,
				source,
				initial_work,
				..
			} => {
				let slot = queued_slots(doc)
					.into_iter()
					.find(|slot| slot.queue == *name)
					.ok_or(Refusal::UnknownQueue)?;
				if entries.is_empty() || !entries.is_subset(&slot.entries) {
					return Err(Refusal::Unlinked);
				}
				if !entries.is_disjoint(&self.inactive_participants) {
					return Err(Refusal::Stopped);
				}
				if initial_work.is_none() {
					self.work
						.bind_queue_entries(entries, &item.item_id)
						.map_err(|_| Refusal::StaleHolder)?;
				}
				let (wave, ids) = q
					.state
					.enqueue_identified(
						entries.clone(),
						Some(item.item_id.clone()),
						vec![item.clone()],
						wave_id,
					)
					.map_err(Refusal::Invalid)?;
				q.state.set_source_task(&ids, *source);
				q.wave_waiters.insert(wave, None);
				let mut exec = initial_execution(&q.state.items[&item.item_id]);
				exec.initial_work = initial_work.as_deref().cloned();
				q.executions.insert(item.item_id.clone(), exec);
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
				return Ok((pass.notices, vec![]));
			}
			JudgmentHold {
				item,
				task,
				held,
				cause,
				..
			} => {
				if (self.evidence_cutover.is_some() && *held && cause.is_none())
					|| (!held && cause.is_some())
				{
					return Err(Refusal::StaleHolder);
				}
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
				if let Some(exec) = q.executions.get_mut(item) {
					if exec.held_image_reader.is_some() {
						return Err(Refusal::StaleHolder);
					}
					// Use the existing progress event and JudgmentHold wire shapes
					// together. Only the adjacent task-bound observation qualifies.
					if *held
						&& cause.is_none() && let Some(event) = exec.history.last()
						&& event.operation == "page_image_mismatch"
						&& event
							.request_id
							.as_deref()
							.and_then(|id| Uuid::parse_str(id).ok())
							== Some(*task)
					{
						let reader = event.from.as_ref().ok_or(Refusal::UnknownParticipant)?;
						if exec.judge_until.is_some()
							|| !exec
								.evidence_requirements()
								.iter()
								.any(|req| req.page_image_readers().contains(reader))
						{
							return Err(Refusal::StaleHolder);
						}
						exec.held_image_reader = Some(reader.clone());
						i.error.clone_from(&event.reason);
					}
				}
				i.judgment_hold = *held;
				i.judgment_hold_cause = if *held { *cause } else { None };
				i.status = if *held {
					QueueItemStatus::Pending
				} else {
					QueueItemStatus::Running
				};
				let attempt_num = i.attempts;
				if !held
					&& let Some(attempt_rec) = q
						.attempts
						.get_mut(item)
						.and_then(|m| m.get_mut(&attempt_num))
				{
					attempt_rec.judge_failures = 0;
					attempt_rec.judge_retry_at = None;
				}
				if let Some(exec) = q.executions.get_mut(item) {
					exec.phase = if *held {
						execution::ItemPhase::JudgmentHold
					} else {
						execution::ItemPhase::ReadyToJudge
					};
					exec.judgment_hold_cause = if *held { *cause } else { None };
				}
			}
			ItemDispatched {
				investigate,
				item,
				task,
				budget_refused,
				thread,
				..
			} => {
				if q.next_runnable(now) != Some(item.as_str()) {
					return Err(Refusal::Invalid("Dispatch skipped an eligible item".into()));
				}
				// A correction with an ended Task must take a fresh slot. Its
				// pending delivery is the same readiness signal as for readmission.
				if q.correction_ready(item)
					&& let Some(row) = q.state.items.get_mut(item)
					&& q.attempts
						.get(item)
						.and_then(|m| m.get(&row.attempts))
						.is_some_and(|a| a.item_task_ended)
				{
					row.awaiting_correction = false;
				}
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
				// A new Task would raise the attempt and drop the participants while
				// their Runs may still work. A live attempt continues by `Readmitted`.
				if q.attempts
					.get(item)
					.and_then(|m| m.get(&q.state.items[item].attempts))
					.is_some_and(|attempt| !attempt.item_task_ended)
				{
					return Err(Refusal::StaleHolder);
				}
				if !self.used_tasks.insert(*task) {
					return Err(Refusal::DuplicateTask);
				}
				let pin = pin_revision(
					self.evidence_cutover.is_some(),
					self.topology.as_ref().ok_or(Refusal::Unlinked)?,
					self.revision,
					&self.playbook_instructions,
					q.state.items.get(item).ok_or(Refusal::UnknownItem)?,
					name,
					*task,
				)?;
				q.state.bind_child_task(item, *task, *thread);
				// Keep prior bindings on their attempt for late Run acknowledgements.
				// They cannot receive work or contribute evidence on the new Task.
				if q.attempts.contains_key(item)
					&& let Some(exec) = q.executions.get_mut(item)
				{
					if exec.phase.is_terminal() {
						exec.retry();
					}
					exec.participants.clear();
					exec.judge_until = None;
					exec.last_error = None;
				}
				// Adoption is per item. A new Item Task for an already started
				// item can change its source Runs but cannot upgrade its policy.
				let first_dispatch = !q.attempts.contains_key(item);
				start_attempt(q, item, pin, self.evidence_cutover.is_some());
				if first_dispatch {
					q.executions
						.get_mut(item)
						.ok_or(Refusal::UnknownItem)?
						.investigate = *investigate;
				}
				q.last_evaluated_at.get_or_insert(now);
			}
			Readmitted {
				item,
				attempt,
				task,
				..
			} => {
				let row = q.state.items.get(item).ok_or(Refusal::UnknownItem)?;
				if row.status.is_terminal() {
					return Err(Refusal::Ended);
				}
				if row.status != QueueItemStatus::Pending
					|| row.judgment_hold
					|| row.attempts != *attempt
					|| row.child_task_id != Some(*task)
				{
					return Err(Refusal::StaleHolder);
				}
				if row.slot_parked && !row.resume_authorized {
					return Err(Refusal::Invalid(
						"Parked item requires Resume authorization before re-admission".into(),
					));
				}
				let admission = DispatchAdmission {
					budget_refused: false,
					capacity_waiting: q.capacity_waiting,
					now,
				};
				let allow_during_outage = row.outage_continuation
					== Some(OutageContinuation::NewTaskInput)
					&& q.state.outage_hold.is_some();
				let slots = if row.outage_continuation == Some(OutageContinuation::NewTaskInput) {
					q.state.available_slots_for_new_task_input(admission)
				} else {
					q.state.available_slots(admission)
				};
				// Readmission uses the same recorded window and unified admission
				// decision as a fresh start. The host brings the item back, so a
				// correction needs no reply to be its own candidate.
				let next = q.state.next_runnable_with_outage(
					|id| id == item || q.correction_ready(id),
					now,
					allow_during_outage,
				);
				if next != Some(item.as_str()) || slots == 0 {
					return Err(Refusal::Invalid(
						"Readmission must take the first eligible slot".into(),
					));
				}
				let attempt_rec = q
					.attempts
					.get(item)
					.and_then(|m| m.get(attempt))
					.ok_or(Refusal::StaleHolder)?;
				if attempt_rec.item_task != *task {
					return Err(Refusal::StaleHolder);
				}
				if attempt_rec.item_task_ended {
					return Err(Refusal::Ended);
				}
				let row = q.state.items.get_mut(item).ok_or(Refusal::UnknownItem)?;
				row.status = QueueItemStatus::Running;
				row.awaiting_correction = false;
				row.slot_parked = false;
				row.resume_authorized = false;
				row.parked_intervention_id = None;
				row.parked_intervention_generation = None;
				row.parked_intervention_kind = None;
				row.outage_continuation = None;
				if let Some(exec) = q.executions.get_mut(item) {
					exec.phase = execution::ItemPhase::Running;
				}
				q.last_evaluated_at.get_or_insert(now);
			}
			InterventionParked {
				item,
				attempt,
				task,
				intervention_id,
				generation,
				kind,
				reason,
				safety,
				..
			} => {
				let row = q.state.items.get(item).ok_or(Refusal::UnknownItem)?;
				if row.status.is_terminal() {
					return Err(Refusal::Ended);
				}
				if row.attempts != *attempt || row.child_task_id != Some(*task) {
					return Err(Refusal::StaleHolder);
				}
				let attempt_rec = q
					.attempts
					.get(item)
					.and_then(|m| m.get(attempt))
					.ok_or(Refusal::StaleHolder)?;
				if attempt_rec.item_task != *task || attempt_rec.item_task_ended {
					return Err(Refusal::Ended);
				}
				let returned = q
					.state
					.park_for_intervention(
						item,
						*kind,
						*intervention_id,
						*generation,
						reason.clone(),
						*safety,
					)
					.map_err(|code| match code {
						"unknown_item" => Refusal::UnknownItem,
						"ended" => Refusal::Ended,
						_ => Refusal::StaleHolder,
					})?;
				if let Some(exec) = q.executions.get_mut(item) {
					exec.last_error = Some(reason.clone());
					if returned {
						exec.phase = execution::ItemPhase::WaitingForRecovery;
					}
				}
				self.last_change_at = Some(now);
			}
			InterventionResumeAuthorized {
				item,
				attempt,
				task,
				intervention_id,
				generation,
				..
			} => {
				let row = q.state.items.get(item).ok_or(Refusal::UnknownItem)?;
				if row.status.is_terminal() {
					return Err(Refusal::Ended);
				}
				if row.attempts != *attempt || row.child_task_id != Some(*task) {
					return Err(Refusal::StaleHolder);
				}
				let attempt_rec = q
					.attempts
					.get(item)
					.and_then(|m| m.get(attempt))
					.ok_or(Refusal::StaleHolder)?;
				if attempt_rec.item_task != *task || attempt_rec.item_task_ended {
					return Err(Refusal::Ended);
				}
				q.state
					.authorize_parked_resume(item, *intervention_id, *generation)
					.map_err(|code| match code {
						"unknown_item" => Refusal::UnknownItem,
						"ended" => Refusal::Ended,
						_ => Refusal::StaleHolder,
					})?;
				self.last_change_at = Some(now);
			}
			InterventionHoldCleared { .. } => {
				q.state.clear_intervention_hold();
				self.last_change_at = Some(now);
			}
			JudgeLease {
				item,
				attempt,
				task,
				generation,
				action,
				..
			} => {
				let row = q.state.items.get(item).ok_or(Refusal::UnknownItem)?;
				let record = q
					.attempts
					.get_mut(item)
					.and_then(|a| a.get_mut(attempt))
					.ok_or(Refusal::StaleHolder)?;
				let exec = q.executions.get_mut(item).ok_or(Refusal::UnknownItem)?;
				if row.status.is_terminal() || record.item_task_ended {
					return Err(Refusal::Ended);
				}
				if row.attempts != *attempt
					|| row.child_task_id != Some(*task)
					|| record.item_task != *task
				{
					return Err(Refusal::StaleHolder);
				}
				// A lease can always end, even after its item left the judgeable
				// phases, or it would block the item when it comes back.
				let judgeable = exec.held_image_reader.is_none()
					&& matches!(
						exec.phase,
						execution::ItemPhase::ReadyToJudge | execution::ItemPhase::JudgmentHold
					);
				if !judgeable
					&& !matches!(action, JudgeAction::Release | JudgeAction::HandoffCommitted)
				{
					return Err(Refusal::StaleHolder);
				}
				match action {
					JudgeAction::Reserve => {
						if exec.judge_generation.checked_add(1) != Some(*generation)
							|| exec.judge_until.is_some_and(|until| until > now)
							|| record.judge_dispatch_state.is_some()
							|| record.judge_retry_at.is_some_and(|at| at > now)
							|| record.judge_failures > 3
							|| (exec.evidence_gates_retired && exec.judge_not_yet_attempts >= 3)
						{
							return Err(Refusal::StaleHolder);
						}
						exec.judge_generation = *generation;
						exec.judge_until = Some(
							now.checked_add_signed(chrono::Duration::minutes(5))
								.ok_or(Refusal::StaleHolder)?,
						);
					}
					JudgeAction::AuthorizeDispatch => {
						if exec.judge_generation != *generation
							|| exec.judge_until.is_none()
							|| record.judge_dispatch_state.is_some()
						{
							return Err(Refusal::StaleHolder);
						}
						record.judge_dispatch_state = Some(JudgeDispatchState::DispatchAuthorized);
					}
					JudgeAction::OutcomeUnknown => {
						if exec.judge_generation != *generation
							|| exec.judge_until.is_none()
							|| !matches!(
								record.judge_dispatch_state,
								Some(
									JudgeDispatchState::DispatchAuthorized
										| JudgeDispatchState::DispatchedOutcomeUnknown
								)
							) {
							return Err(Refusal::StaleHolder);
						}
						record.judge_dispatch_state =
							Some(JudgeDispatchState::DispatchedOutcomeUnknown);
					}
					JudgeAction::HandoffCommitted => {
						if exec.judge_generation != *generation || exec.judge_until.is_none() {
							return Err(Refusal::StaleHolder);
						}
						record.judge_dispatch_state = Some(JudgeDispatchState::HandoffCommitted);
					}
					JudgeAction::Release | JudgeAction::NotYet => {
						if exec.judge_generation != *generation || exec.judge_until.is_none() {
							return Err(Refusal::StaleHolder);
						}
						exec.judge_until = None;
						// A handed-off judgment keeps its generation for good
						// (ADR 0233 §3). The item's next judgment needs another.
						if record.judge_dispatch_state.take()
							== Some(JudgeDispatchState::HandoffCommitted)
						{
							exec.judge_generation = exec
								.judge_generation
								.checked_add(1)
								.ok_or(Refusal::StaleHolder)?;
						}
						if *action == JudgeAction::NotYet {
							exec.judge_not_yet_attempts = exec
								.judge_not_yet_attempts
								.checked_add(1)
								.ok_or(Refusal::StaleHolder)?;
						}
					}
					JudgeAction::LocalNotYet => {
						if exec.evidence_gates_retired
							|| exec.judge_generation != *generation
							|| exec.judge_until.is_some()
							|| record.judge_dispatch_state.is_some()
						{
							return Err(Refusal::StaleHolder);
						}
						exec.judge_not_yet_attempts = exec
							.judge_not_yet_attempts
							.checked_add(1)
							.ok_or(Refusal::StaleHolder)?;
					}
				}
			}
			JudgeFailed {
				item,
				attempt,
				error,
				..
			} => {
				let row = q.state.items.get(item).ok_or(Refusal::UnknownItem)?;
				if row.status.is_terminal() {
					return Err(Refusal::Ended);
				}
				if row.attempts != *attempt {
					return Err(Refusal::StaleHolder);
				}
				let attempt_rec = q
					.attempts
					.get_mut(item)
					.and_then(|m| m.get_mut(attempt))
					.ok_or(Refusal::StaleHolder)?;
				attempt_rec.judge_failures = attempt_rec.judge_failures.saturating_add(1);
				attempt_rec.last_judge_error = Some(error.clone());
				if let Some(delay) = judge_retry_delay(attempt_rec.judge_failures) {
					attempt_rec.judge_retry_at =
						Some(now.checked_add_signed(delay).ok_or_else(|| {
							Refusal::Invalid("Judge retry time out of range".into())
						})?);
				} else {
					attempt_rec.judge_retry_at = None;
					let row = q.state.items.get_mut(item).ok_or(Refusal::UnknownItem)?;
					row.judgment_hold = true;
					row.judgment_hold_cause =
						Some(crate::goal::machine::HoldCause::JudgeFailureLimitReached);
					row.status = QueueItemStatus::Pending;
					row.error = Some(error.clone());
					if let Some(exec) = q.executions.get_mut(item) {
						exec.phase = execution::ItemPhase::JudgmentHold;
						exec.judgment_hold_cause =
							Some(crate::goal::machine::HoldCause::JudgeFailureLimitReached);
						exec.last_error = Some(error.clone());
					}
					return Ok((
						vec![Notice {
							recipient: None,
							messages: vec![
								TeamNotice::JudgmentHold {
									queue: name.to_string(),
									item: item.to_string(),
									error: error.to_string(),
								}
								.into(),
							],
							pieces: Vec::new(),
						}],
						vec![],
					));
				}
			}
			ItemParticipantBound {
				item,
				attempt,
				participant,
				task,
				run,
				external_agent,
				..
			} => {
				let row = q.state.items.get(item).ok_or(Refusal::UnknownItem)?;
				if row.status.is_terminal() {
					return Err(Refusal::Ended);
				}
				if row.attempts != *attempt {
					return Err(Refusal::StaleHolder);
				}
				let doc = q
					.executions
					.get(item)
					.and_then(execution::ItemExecution::pinned_document)
					.ok_or(Refusal::StaleHolder)?;
				let slot = queued_slots(doc)
					.into_iter()
					.find(|s| s.queue == *name)
					.ok_or(Refusal::UnknownQueue)?;
				if !slot.members.contains(participant) {
					return Err(Refusal::Unlinked);
				}
				let needs_reserve = q
					.attempts
					.get(item)
					.and_then(|m| m.get(attempt))
					.and_then(|a| a.participants.get(participant))
					.is_none_or(|p| p.task != *task);
				if needs_reserve && !self.used_tasks.insert(*task) {
					return Err(Refusal::DuplicateTask);
				}
				let attempt_rec = q
					.attempts
					.get_mut(item)
					.and_then(|m| m.get_mut(attempt))
					.ok_or(Refusal::StaleHolder)?;
				if let Some(run_id) = run {
					if attempt_rec
						.runs
						.get(run_id)
						.is_some_and(|r| r.task != *task)
					{
						return Err(Refusal::StaleHolder);
					}
					attempt_rec.runs.entry(*run_id).or_insert(RunRecord {
						run: *run_id,
						task: *task,
						ended_phase: None,
					});
				}
				let replaced = attempt_rec.participants.insert(
					participant.clone(),
					AttemptParticipant {
						task: *task,
						run: *run,
						status: execution::ItemParticipantStatus::Working,
						wait_reason: None,
						held_by_hold_ids: BTreeSet::new(),
						reconciling: None,
						ended: false,
						waiting_for_reply: false,
					},
				);
				let abandoned = replaced.as_ref().and_then(|seat| seat.reconciling);
				// The seat goes on under another Task, so what it asked the
				// Conductor goes with it instead of reading as origin-ended.
				if let Some(previous) = replaced.filter(|seat| seat.task != *task) {
					Self::reassign_item_conductor_requests(
						&mut self.conductor_requests,
						&ItemScope {
							queue: name.clone(),
							item: item.clone(),
							attempt: *attempt,
						},
						participant,
						previous.task,
						*task,
					);
				}
				let kind = if doc.participants.iter().any(|p| {
					p.id() == participant
						&& matches!(p, crate::topology::Participant::ExternalAgent { .. })
				}) {
					execution::ItemParticipantKind::ExternalAgent
				} else {
					execution::ItemParticipantKind::Agent
				};
				let exec = q.executions.get_mut(item).ok_or(Refusal::StaleHolder)?;
				let carried = exec.carried_attempts.remove(participant).unwrap_or(0);
				exec.participants
					.entry(participant.clone())
					.and_modify(|p| {
						if p.task != *task {
							p.attempts = p.attempts.saturating_add(1);
						}
						p.task = *task;
						p.run = *run;
						p.status = execution::ItemParticipantStatus::Working;
						p.wait_reason = None;
						p.external_agent.clone_from(external_agent);
					})
					.or_insert(execution::ItemParticipant {
						name: participant.clone(),
						kind,
						task: *task,
						run: *run,
						status: execution::ItemParticipantStatus::Working,
						attempts: carried.saturating_add(1),
						wait_reason: None,
						role_prompt: None,
						external_agent: external_agent.clone(),
					});
				if let Some(request) = abandoned {
					q.end_reconciliation(item, request);
				}
			}
			ItemRunBound {
				item,
				attempt,
				task,
				run,
				..
			} => {
				let row = q.state.items.get(item).ok_or(Refusal::UnknownItem)?;
				if row.status.is_terminal() {
					return Err(Refusal::Ended);
				}
				if row.attempts != *attempt {
					return Err(Refusal::StaleHolder);
				}
				let attempt_rec = q
					.attempts
					.get_mut(item)
					.and_then(|m| m.get_mut(attempt))
					.ok_or(Refusal::StaleHolder)?;
				let is_item_task = attempt_rec.item_task == *task && !attempt_rec.item_task_ended;
				let matches_part = attempt_rec.participants.values().any(|p| p.task == *task);
				if !is_item_task && !matches_part {
					return Err(Refusal::StaleHolder);
				}
				if attempt_rec.runs.get(run).is_some_and(|r| r.task != *task) {
					return Err(Refusal::StaleHolder);
				}
				attempt_rec.runs.entry(*run).or_insert(RunRecord {
					run: *run,
					task: *task,
					ended_phase: None,
				});
				let mut abandoned = None;
				for (seat, part) in &mut attempt_rec.participants {
					if part.task == *task {
						part.run = Some(*run);
						part.ended = false;
						part.waiting_for_reply = false;
						part.status = execution::ItemParticipantStatus::Working;
						part.wait_reason = None;
						part.held_by_hold_ids.clear();
						abandoned = part.reconciling.take().or(abandoned);
						if let Some(exec_part) = q
							.executions
							.get_mut(item)
							.and_then(|e| e.participants.get_mut(seat))
							&& exec_part.task == *task
						{
							exec_part.run = Some(*run);
							exec_part.status = execution::ItemParticipantStatus::Working;
							exec_part.wait_reason = None;
						}
					}
				}
				if let Some(request) = abandoned {
					q.end_reconciliation(item, request);
				}
			}
			ItemParticipantUpdated {
				item,
				attempt,
				participant,
				status,
				wait_reason,
				..
			} => {
				let row = q.state.items.get(item).ok_or(Refusal::UnknownItem)?;
				if row.status.is_terminal() {
					return Err(Refusal::Ended);
				}
				if row.attempts != *attempt {
					return Err(Refusal::StaleHolder);
				}
				let attempt_rec = q
					.attempts
					.get_mut(item)
					.and_then(|m| m.get_mut(attempt))
					.ok_or(Refusal::StaleHolder)?;
				let part = attempt_rec
					.participants
					.get_mut(participant)
					.ok_or(Refusal::UnknownParticipant)?;
				part.status = *status;
				part.wait_reason.clone_from(wait_reason);
				part.ended = status.is_terminal();
				let mut abandoned = None;
				if !matches!(status, execution::ItemParticipantStatus::Waiting) {
					part.held_by_hold_ids.clear();
					part.waiting_for_reply = false;
					abandoned = part.reconciling.take();
				}
				if let Some(exec_part) = q
					.executions
					.get_mut(item)
					.and_then(|e| e.participants.get_mut(participant))
				{
					exec_part.status = *status;
					exec_part.wait_reason.clone_from(wait_reason);
				}
				if let Some(request) = abandoned {
					q.end_reconciliation(item, request);
				}
			}
			ItemPhaseChanged {
				item,
				attempt,
				phase,
				..
			} => {
				let row = q.state.items.get(item).ok_or(Refusal::UnknownItem)?;
				if row.status.is_terminal() {
					return Err(Refusal::Ended);
				}
				if row.attempts != *attempt {
					return Err(Refusal::StaleHolder);
				}
				let exec = q.executions.get_mut(item).ok_or(Refusal::StaleHolder)?;
				if exec.held_image_reader.is_some() {
					return Err(Refusal::StaleHolder);
				}
				if exec.evidence_gates_retired
					&& *phase == execution::ItemPhase::WaitingForCorrection
					&& exec.judge_not_yet_attempts >= 3
				{
					return Err(Refusal::StaleHolder);
				}
				exec.phase = *phase;
				if *phase == execution::ItemPhase::WaitingForCorrection {
					if let Some(row) = q.state.items.get_mut(item) {
						row.status = QueueItemStatus::Pending;
						row.awaiting_correction = true;
					}
					if self.evidence_cutover.is_none()
						&& let Some(attempt_rec) =
							q.attempts.get_mut(item).and_then(|m| m.get_mut(attempt))
					{
						attempt_rec.judge_failures = 0;
						attempt_rec.judge_retry_at = None;
					}
				}
			}
			Settled {
				item,
				task,
				outcome,
				..
			} => {
				let effects = self.settle_queue_item(name, item, *task, outcome, now)?;
				return Ok((vec![], effects));
			}
			ItemMigrated {
				item,
				attempt,
				task,
				migration,
				..
			} => {
				let effects =
					self.migrate_queue_item(name, item, *attempt, *task, migration, now)?;
				return Ok((vec![], effects));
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
			HoldReleased {
				sign_in,
				dependency_scope,
				item,
				attempt,
				generation,
				continuation,
				..
			} => {
				if *sign_in {
					q.state.resume_after_sign_in();
				} else if dependency_scope.is_some()
					|| item.is_some()
					|| attempt.is_some()
					|| generation.is_some()
					|| continuation.is_some()
				{
					let (Some(scope), Some(item_id), Some(attempt_num), Some(hold_gen)) =
						(dependency_scope, item, attempt, generation)
					else {
						return Err(Refusal::Invalid(
							"Scoped HoldReleased requires dependency_scope, item, attempt, and generation"
								.into(),
						));
					};
					let mode = continuation.unwrap_or(OutageContinuation::Reset);
					q.state
						.resume_after_outage_scoped(scope, item_id, *attempt_num, *hold_gen, mode)
						.map_err(|code| match code {
							"unknown_item" => Refusal::UnknownItem,
							"ended" => Refusal::Ended,
							_ => Refusal::StaleHolder,
						})?;
				} else {
					q.state.resume_after_outage();
				}
			}
			ProfileHoldOpened {
				hold,
				item,
				attempt,
				participant,
				..
			} => {
				hold.profile
					.validate()
					.map_err(|e| Refusal::Invalid(e.to_string()))?;
				if let Some(item_id) = item {
					let row = q.state.items.get(item_id).ok_or(Refusal::UnknownItem)?;
					if row.status.is_terminal() {
						return Err(Refusal::Ended);
					}
					if attempt.is_some_and(|att| row.attempts != att) {
						return Err(Refusal::StaleHolder);
					}
				}
				// The hold may be resolved before this event arrives. Opening it again
				// would leave nobody to resolve it.
				if q.state.profile_hold_is_late(hold) {
					return Err(Refusal::StaleHolder);
				}
				q.state.open_profile_hold(hold.clone(), item.as_deref());
				if let Some(item_id) = item
					&& let Some(row) = q.state.items.get(item_id)
					&& row.held_by_hold_ids.contains(&hold.hold_id)
				{
					let current = row.attempts;
					if let Some(exec) = q.executions.get_mut(item_id) {
						exec.phase = execution::ItemPhase::WaitingForRecovery;
					}
					if let Some(seat) = participant
						&& let Some(p) = q
							.attempts
							.get_mut(item_id)
							.and_then(|m| m.get_mut(&current))
							.and_then(|a| a.participants.get_mut(seat))
						&& !p.status.is_terminal()
					{
						p.held_by_hold_ids.insert(hold.hold_id);
						q.update_hold_waiters(hold.hold_id, None, |seat| {
							seat.status = execution::ItemParticipantStatus::Waiting;
							seat.wait_reason = Some(hold.reason.clone());
						});
					}
					q.leave_older_holds(item_id, current, participant.as_deref(), hold);
				}
			}
			ProfileHoldResolved {
				hold_id,
				hold_generation,
				profile,
				kind,
				resolution,
				item,
				attempt,
				..
			} => {
				if q.state.profile_holds.iter().any(|h| {
					h.hold_id == *hold_id
						&& h.hold_generation == *hold_generation
						&& (h.profile != *profile || h.kind != *kind)
				}) {
					return Err(Refusal::StaleHolder);
				}
				if matches!(resolution, ProfileHoldResolution::Trial { .. }) {
					let item_id = item.as_deref().ok_or(Refusal::UnknownItem)?;
					let row = q.state.items.get(item_id).ok_or(Refusal::UnknownItem)?;
					if attempt.is_some_and(|att| row.attempts != att) {
						return Err(Refusal::StaleHolder);
					}
					if q.state
						.try_profile_hold(*hold_id, *hold_generation, item_id)
					{
						q.release_hold_waiters(*hold_id, Some(item_id));
						q.resume_waits([item_id]);
					}
					return Ok((vec![], vec![]));
				}
				let effect = q
					.state
					.resolve_profile_hold(*hold_id, *hold_generation, resolution);
				if !effect.applied {
					return Ok((vec![], vec![]));
				}
				match resolution {
					ProfileHoldResolution::Released { .. } => {
						q.release_hold_waiters(*hold_id, None);
						q.resume_waits(effect.released_items.iter().map(String::as_str));
					}
					ProfileHoldResolution::Expired { reason } => {
						q.update_hold_waiters(*hold_id, None, |seat| {
							seat.wait_reason = Some(reason.clone());
						});
						for id in &effect.expired_items {
							if let Some(exec) = q.executions.get_mut(id) {
								exec.last_error = Some(reason.clone());
							}
						}
					}
					ProfileHoldResolution::Declined { reason } => {
						let failed: Vec<(String, u32)> = effect
							.failed_items
							.into_iter()
							.map(|id| {
								let attempt = q.state.items[&id].attempts;
								(id, attempt)
							})
							.collect();
						let outcome = Outcome::Failed(reason.clone());
						let mut effects = Vec::new();
						for (id, attempt) in failed {
							effects.extend(self.finish_attempt(name, &id, attempt, &outcome, now)?);
						}
						return Ok((vec![], effects));
					}
					// Handled above: it names one item and keeps the hold.
					ProfileHoldResolution::Trial { .. } => {}
				}
			}
			ItemReconciliationOpened {
				item,
				attempt,
				participant,
				request,
				reason,
				..
			} => {
				let row = q.state.items.get(item).ok_or(Refusal::UnknownItem)?;
				if row.status.is_terminal() {
					return Err(Refusal::Ended);
				}
				if row.attempts != *attempt {
					return Err(Refusal::StaleHolder);
				}
				let seat = q
					.attempts
					.get_mut(item)
					.and_then(|m| m.get_mut(attempt))
					.and_then(|a| a.participants.get_mut(participant))
					.ok_or(Refusal::UnknownParticipant)?;
				if seat.ended || seat.reconciling.is_some_and(|open| open != *request) {
					return Err(Refusal::StaleHolder);
				}
				seat.reconciling = Some(*request);
				seat.status = execution::ItemParticipantStatus::Waiting;
				seat.wait_reason = Some(reason.clone());
				q.state.open_reconciliation(item, *request, reason.clone());
				if let Some(exec) = q.executions.get_mut(item) {
					exec.phase = execution::ItemPhase::WaitingForRecovery;
					exec.last_error = Some(reason.clone());
				}
				q.show_seat(item, *attempt, participant);
			}
			ItemReconciliationClosed {
				item,
				attempt,
				request,
				..
			} => {
				let row = q.state.items.get(item).ok_or(Refusal::UnknownItem)?;
				if row.status.is_terminal() {
					return Err(Refusal::Ended);
				}
				if row.attempts != *attempt || !row.unreconciled.contains(request) {
					return Err(Refusal::StaleHolder);
				}
				let seat = q
					.attempts
					.get_mut(item)
					.and_then(|m| m.get_mut(attempt))
					.and_then(|a| {
						a.participants
							.iter_mut()
							.find(|(_, seat)| seat.reconciling == Some(*request))
					})
					.map(|(name, seat)| {
						seat.reconciling = None;
						if seat.held_by_hold_ids.is_empty() {
							// The same Run continues with the answer.
							seat.status = execution::ItemParticipantStatus::Working;
							seat.wait_reason = None;
						}
						name.clone()
					});
				if let Some(name) = seat {
					q.show_seat(item, *attempt, &name);
				}
				q.end_reconciliation(item, *request);
			}
			PilotGateRecorded { gate, events, .. } => q
				.state
				.record_pilot(gate, events)
				.map_err(|error| Refusal::Invalid(error.to_string()))?,
			TaintHoldsRecorded { items, .. } => {
				if !items.iter().all(|id| q.state.items.contains_key(id)) {
					return Err(Refusal::UnknownItem);
				}
				q.state.taint_held.clone_from(items);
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
				q.release_ended_pins();
			}
			_ => return Err(Refusal::UnknownQueue),
		}
		Ok((vec![], vec![]))
	}

	pub(super) fn is_image_hold_entry(&self, queue_name: &str, item: &str, task: Uuid) -> bool {
		self.queues.get(queue_name).is_some_and(|q| {
			q.executions.get(item).is_some_and(|exec| {
				exec.history.last().is_some_and(|event| {
					event.operation == "page_image_mismatch"
						&& event
							.request_id
							.as_deref()
							.and_then(|id| Uuid::parse_str(id).ok())
							== Some(task)
				})
			})
		})
	}

	pub(super) fn is_image_hold_recovery(&self, queue_name: &str, item: &str) -> bool {
		self.queues.get(queue_name).is_some_and(|q| {
			q.state
				.items
				.get(item)
				.is_some_and(|row| row.status == QueueItemStatus::Pending && row.judgment_hold)
				&& q.executions
					.get(item)
					.is_some_and(|exec| exec.held_image_reader.is_some())
		})
	}

	/// Move a running item to its successor attempt (ADR 0213, ADR 0240 §3).
	/// Unlike a retry, nothing the item produced is reset: the execution keeps
	/// its files, open Asks, outputs and work, and only the seats are rebound
	/// on the successor's Tasks.
	fn migrate_queue_item(
		&mut self,
		queue_name: &str,
		item: &str,
		attempt: u32,
		task: Uuid,
		migration: &str,
		now: DateTime<Utc>,
	) -> Result<Vec<Effect>, Refusal> {
		if migration.trim().is_empty() {
			return Err(Refusal::Invalid("Name the Migration".into()));
		}
		let q = self.queues.get(queue_name).ok_or(Refusal::UnknownQueue)?;
		let row = q.state.items.get(item).ok_or(Refusal::UnknownItem)?;
		if row.status.is_terminal() {
			return Err(Refusal::Ended);
		}
		let recovering = row.status == QueueItemStatus::Pending
			&& row.judgment_hold
			&& q.executions
				.get(item)
				.is_some_and(|e| e.held_image_reader.is_some());
		if recovering
			&& (q.capacity_waiting
				|| q.state.admission_wait_at(now).is_some()
				|| !q.state.item_admitted(item, now)
				|| (!row.keeps_slot
					&& q.state.running_count() >= q.state.scaler.effective_limit() as usize))
		{
			return Err(Refusal::StaleHolder);
		}
		if (!recovering && (row.status != QueueItemStatus::Running || row.judgment_hold))
			|| row.attempts != attempt
			|| row.child_task_id.is_none()
		{
			return Err(Refusal::StaleHolder);
		}
		let record = q
			.attempts
			.get(item)
			.and_then(|attempts| attempts.get(&attempt))
			.ok_or(Refusal::StaleHolder)?;
		// A protected Run waits for a person's stop decision; a Migration
		// never overrides that approval requirement.
		if record
			.runs
			.keys()
			.any(|run| self.deferred_stops.contains(run))
		{
			return Err(Refusal::Invalid(
				"A protected Run of this item waits for a person's stop decision".into(),
			));
		}
		// The successor starts on the revision in force now, like any new attempt.
		let pin = pin_revision(
			self.evidence_cutover.is_some(),
			self.topology.as_ref().ok_or(Refusal::Unlinked)?,
			self.revision,
			&self.playbook_instructions,
			row,
			queue_name,
			task,
		)?;
		if recovering {
			let exec = &q.executions[item];
			if record.judge_dispatch_state.is_some()
				|| exec.pinned().is_none_or(|old| old.revision >= pin.revision)
				|| !exec
					.evidence_requirements()
					.iter()
					.all(|req| pin.evidence_requirements.contains(req))
			{
				return Err(Refusal::StaleHolder);
			}
		}
		let old_task = record.item_task;
		if !self.used_tasks.insert(task) {
			return Err(Refusal::DuplicateTask);
		}
		let mut effects = Vec::new();
		let mut runs_to_cancel = Vec::new();
		let q = self
			.queues
			.get_mut(queue_name)
			.ok_or(Refusal::UnknownQueue)?;
		if let Some(record) = q
			.attempts
			.get_mut(item)
			.and_then(|attempts| attempts.get_mut(&attempt))
		{
			if !record.item_task_ended {
				effects.push(Effect::CancelItemTask {
					task: record.item_task,
				});
			}
			record.item_task_ended = true;
			if self.evidence_cutover.is_none() {
				record.judge_retry_at = None;
			}
			for part in record.participants.values_mut() {
				if !part.ended && !part.status.is_terminal() {
					effects.push(Effect::CancelParticipantTask { task: part.task });
				}
				if !part.status.is_terminal() {
					part.status = execution::ItemParticipantStatus::Cancelled;
					part.wait_reason = None;
				}
				part.ended = true;
				part.waiting_for_reply = false;
			}
			for (run, run_rec) in &record.runs {
				if run_rec.is_live() {
					runs_to_cancel.push((*run, run_rec.task));
				}
			}
		}
		if let Some(row) = q.state.items.get_mut(item) {
			if recovering {
				row.judgment_hold = false;
				row.judgment_hold_cause = None;
				row.status = QueueItemStatus::Running;
				row.error = None;
			}
			row.attempts = row.attempts.saturating_add(1);
		}
		let prior_requirements = q
			.executions
			.get(item)
			.map(|exec| exec.evidence_requirements().to_vec())
			.unwrap_or_default();
		// The successor works in the same Item Output Folder.
		q.state.bind_child_task(item, task, None);
		start_attempt(q, item, pin, self.evidence_cutover.is_some());
		if let Some(exec) = q.executions.get_mut(item) {
			// Seats bind again on the successor's Tasks; what they produced stays.
			if recovering {
				exec.prepare_image_recovery(old_task, &prior_requirements);
			}
			exec.release_seats_for_migration();
			exec.judge_until = None;
			exec.last_error = None;
		}
		for (run, run_task) in runs_to_cancel {
			self.record_unconfirmed_end(UnconfirmedEnd {
				kind: EndKind::Run,
				id: run,
				task: run_task,
				requested_at: now,
				warned: false,
			});
			effects.push(Effect::CancelRun { run });
		}
		self.last_change_at = Some(now);
		dedup_effects(&mut effects);
		Ok(effects)
	}

	fn settle_queue_item(
		&mut self,
		queue_name: &str,
		item: &str,
		task: Uuid,
		outcome: &Outcome,
		now: DateTime<Utc>,
	) -> Result<Vec<Effect>, Refusal> {
		// Completing the item would strand a Participant still waiting on the
		// Conductor (ADR 0240). Any other outcome ends the attempt, which
		// closes its requests as origin-ended.
		if matches!(outcome, Outcome::Completed { .. })
			&& self.item_awaits_conductor(queue_name, item)
		{
			return Err(Refusal::ConductorRequestsOpen);
		}
		let q = self
			.queues
			.get_mut(queue_name)
			.ok_or(Refusal::UnknownQueue)?;
		let attempt_num = {
			let i = q.state.items.get(item).ok_or(Refusal::UnknownItem)?;
			if i.status.is_terminal() {
				return Err(Refusal::Ended);
			}
			// A healthy sibling keeps working while the item waits for a hold or a
			// reconciliation, so its permanent failure still ends the item. The item
			// may even have left the wait without a slot by the time that arrives.
			let fails_wait = matches!(outcome, Outcome::Failed(_) | Outcome::Refused(_))
				&& (i.parked()
					|| q.executions
						.get(item)
						.is_some_and(|e| e.phase == execution::ItemPhase::WaitingForRecovery));
			// The Pod deadline may have returned this attempt before its
			// failure could be delivered. Only the same parked attempt may
			// surrender its Task without acquiring a second slot.
			let returns_delivery = matches!(outcome, Outcome::CapacityReturned)
				&& q.attempts
					.get(item)
					.and_then(|a| a.get(&i.attempts))
					.is_some_and(|a| a.can_return_delivery_capacity(i, None));
			if (i.status != QueueItemStatus::Running && !fails_wait && !returns_delivery)
				|| i.child_task_id != Some(task)
			{
				return Err(Refusal::StaleHolder);
			}
			i.attempts
		};
		outcome.settle_item(&mut q.state, item)?;
		// A capacity return unbinds this Item Task, and a success can reopen
		// the failed items of a Breaker Hold.
		q.release_ended_pins();
		if !matches!(outcome, Outcome::CapacityReturned) {
			q.settled_trees.push((task, now));
		}
		self.finish_attempt(queue_name, item, attempt_num, outcome, now)
	}

	/// Close the seats and Runs of one attempt after its item took `outcome`.
	/// The caller has already written the item's own status.
	fn finish_attempt(
		&mut self,
		queue_name: &str,
		item: &str,
		attempt_num: u32,
		outcome: &Outcome,
		now: DateTime<Utc>,
	) -> Result<Vec<Effect>, Refusal> {
		let q = self
			.queues
			.get_mut(queue_name)
			.ok_or(Refusal::UnknownQueue)?;
		let mut effects = Vec::new();
		let mut runs_to_cancel = Vec::new();
		let is_failure = matches!(
			outcome,
			Outcome::Failed(_) | Outcome::Refused(_) | Outcome::Conflict(_)
		) || matches!(outcome, Outcome::Retry(_) if attempt_num >= 3);
		let is_completed = matches!(outcome, Outcome::Completed { .. });
		let is_capacity = matches!(outcome, Outcome::CapacityReturned);
		let is_transient_retry = matches!(outcome, Outcome::Retry(_) if attempt_num < 3);

		if let Some(attempt_rec) = q
			.attempts
			.get_mut(item)
			.and_then(|m| m.get_mut(&attempt_num))
		{
			let task = attempt_rec.item_task;
			for (run, run_rec) in &attempt_rec.runs {
				if run_rec.is_live() {
					runs_to_cancel.push((*run, run_rec.task));
				}
			}
			if is_failure {
				if !attempt_rec.item_task_ended {
					effects.push(Effect::FailItemTask { task });
				}
				attempt_rec.item_task_ended = true;
			} else if is_completed {
				attempt_rec.item_task_ended = true;
				attempt_rec.judge_failures = 0;
			} else if is_capacity {
				if !attempt_rec.item_task_ended {
					effects.push(Effect::CancelItemTask { task });
				}
				attempt_rec.item_task_ended = true;
			}
			if self.evidence_cutover.is_none() {
				attempt_rec.judge_retry_at = None;
			}
			for part in attempt_rec.participants.values_mut() {
				if is_failure || is_capacity || is_transient_retry {
					if !part.ended && !part.status.is_terminal() {
						effects.push(Effect::CancelParticipantTask { task: part.task });
					}
					if !part.status.is_terminal() {
						part.status = execution::ItemParticipantStatus::Cancelled;
						part.wait_reason = None;
					}
					part.held_by_hold_ids.clear();
					part.reconciling = None;
					part.ended = true;
					part.waiting_for_reply = false;
				} else if is_completed {
					part.waiting_for_reply = false;
					if !part.status.is_terminal() {
						part.status = execution::ItemParticipantStatus::Completed;
						part.wait_reason = None;
					}
					part.ended = true;
				} else {
					part.waiting_for_reply = false;
				}
			}
		}
		if let Some(exec) = q.executions.get_mut(item) {
			match outcome {
				Outcome::Completed { .. } => {
					exec.phase = execution::ItemPhase::Completed;
					exec.last_error = None;
				}
				Outcome::Conflict(err) | Outcome::Failed(err) | Outcome::Refused(err) => {
					exec.phase = execution::ItemPhase::Failed;
					exec.last_error = Some(err.clone());
				}
				Outcome::Retry(err) if attempt_num >= 3 => {
					exec.phase = execution::ItemPhase::Failed;
					exec.last_error = Some(err.clone());
				}
				Outcome::Retry(err) => {
					exec.phase = execution::ItemPhase::Pending;
					exec.last_error = Some(err.clone());
				}
				Outcome::CapacityReturned => {
					exec.phase = execution::ItemPhase::Pending;
					exec.last_error = Some("capacity".into());
				}
				Outcome::SignIn { .. } | Outcome::Outage { .. } | Outcome::Reconcile(_) => {
					exec.phase = execution::ItemPhase::WaitingForRecovery;
				}
			}
			for part in exec.participants.values_mut() {
				if (is_failure || is_capacity || is_transient_retry) && !part.status.is_terminal() {
					part.status = execution::ItemParticipantStatus::Cancelled;
					part.wait_reason = None;
				} else if is_completed && !part.status.is_terminal() {
					part.status = execution::ItemParticipantStatus::Completed;
					part.wait_reason = None;
				}
			}
		}
		if q.state
			.items
			.get(item)
			.is_some_and(|i| i.status.is_terminal())
		{
			q.state.drop_idle_holds();
		}
		for (run, run_task) in runs_to_cancel {
			self.record_unconfirmed_end(UnconfirmedEnd {
				kind: EndKind::Run,
				id: run,
				task: run_task,
				requested_at: now,
				warned: false,
			});
			effects.push(Effect::CancelRun { run });
		}
		self.last_change_at = Some(now);
		dedup_effects(&mut effects);
		Ok(effects)
	}
}

impl Queue {
	/// An item bound to no Item Task starts a new attempt next, so it follows
	/// the latest revision again until that dispatch pins one (ADR 0260).
	fn release_ended_pins(&mut self) {
		for (id, exec) in &mut self.executions {
			if exec.pinned().is_some()
				&& self
					.state
					.items
					.get(id)
					.is_some_and(|row| row.child_task_id.is_none())
			{
				exec.unstart();
			}
		}
	}

	/// Change every participant that waits for `hold_id`, in the current attempt
	/// of every item, and show the same status on the item's execution.
	fn update_hold_waiters(
		&mut self,
		hold_id: Uuid,
		only: Option<&str>,
		mut update: impl FnMut(&mut AttemptParticipant),
	) {
		for (item, attempts) in &mut self.attempts {
			if only.is_some_and(|only| only != item) {
				continue;
			}
			let Some(attempt) = self
				.state
				.items
				.get(item)
				.and_then(|row| attempts.get_mut(&row.attempts))
			else {
				continue;
			};
			for (name, seat) in &mut attempt.participants {
				if !seat.held_by_hold_ids.contains(&hold_id) || seat.status.is_terminal() {
					continue;
				}
				update(seat);
				if let Some(shown) = self
					.executions
					.get_mut(item)
					.and_then(|exec| exec.participants.get_mut(name))
				{
					shown.status = seat.status;
					shown.wait_reason.clone_from(&seat.wait_reason);
				}
			}
		}
	}

	/// A participant that was refused again waits for the newer hold only. The item
	/// keeps the older one while another participant still waits for it.
	fn leave_older_holds(
		&mut self,
		item: &str,
		attempt: u32,
		participant: Option<&str>,
		hold: &ProfileHoldRecord,
	) {
		for old in self.state.older_holds(hold) {
			let mut waits = false;
			if let Some(record) = self
				.attempts
				.get_mut(item)
				.and_then(|m| m.get_mut(&attempt))
			{
				for (name, seat) in &mut record.participants {
					if Some(name.as_str()) == participant {
						seat.held_by_hold_ids.remove(&old);
					}
					waits |= !seat.status.is_terminal() && seat.held_by_hold_ids.contains(&old);
				}
			}
			if !waits {
				self.state.leave_older_hold(item, old);
			}
		}
	}

	/// Take `hold_id` from every participant that waits for it. A participant
	/// retries only when no other hold still stops it.
	fn release_hold_waiters(&mut self, hold_id: Uuid, only: Option<&str>) {
		let open: BTreeMap<Uuid, String> = self
			.state
			.profile_holds
			.iter()
			.map(|hold| (hold.hold_id, hold.reason.clone()))
			.collect();
		self.update_hold_waiters(hold_id, only, |seat| {
			seat.held_by_hold_ids.remove(&hold_id);
			if seat.held_by_hold_ids.is_empty() {
				seat.status = execution::ItemParticipantStatus::RetryPending;
				seat.wait_reason = None;
			} else {
				seat.wait_reason = seat
					.held_by_hold_ids
					.iter()
					.find_map(|id| open.get(id).cloned());
			}
		});
	}

	/// Show that items stopped waiting. An item without a slot keeps the phase
	/// `WaitingForRecovery` until `Readmitted`: its attempt continues under the
	/// document it started with. An item that kept its slot continues at once.
	fn resume_waits<'a>(&mut self, items: impl IntoIterator<Item = &'a str>) {
		for id in items {
			let Some(row) = self.state.items.get(id).filter(|row| !row.parked()) else {
				continue;
			};
			if let Some(exec) = self.executions.get_mut(id) {
				exec.last_error = None;
				if row.status == QueueItemStatus::Running {
					exec.phase = execution::ItemPhase::Running;
				}
			}
		}
	}

	/// Forget a request that was answered, or whose Run cannot use the answer.
	pub(super) fn end_reconciliation(&mut self, item: &str, request: Uuid) {
		self.state.close_reconciliation(item, request);
		self.resume_waits([item]);
	}

	/// Copy the status of one participant of `attempt` to the item's execution.
	fn show_seat(&mut self, item: &str, attempt: u32, participant: &str) {
		if let Some(seat) = self
			.attempts
			.get(item)
			.and_then(|m| m.get(&attempt))
			.and_then(|a| a.participants.get(participant))
			&& let Some(shown) = self
				.executions
				.get_mut(item)
				.and_then(|exec| exec.participants.get_mut(participant))
		{
			shown.status = seat.status;
			shown.wait_reason.clone_from(&seat.wait_reason);
		}
	}

	/// A waiting item keeps its slot while one of its other participants may
	/// still work (ADR 0252). Otherwise a second item could start next to that
	/// participant and exceed the limit a person set. A slot that was given back
	/// may be in use elsewhere, so an answer to one participant does not take it
	/// again while the item waits for another.
	pub(super) fn sync_slots(&mut self) {
		for (id, row) in &mut self.state.items {
			if row.status == QueueItemStatus::Running {
				row.keeps_slot = true;
				continue;
			}
			let attempt = self.attempts.get(id).and_then(|m| m.get(&row.attempts));
			let image_hold = self
				.executions
				.get(id)
				.is_some_and(|exec| exec.held_image_reader.is_some());
			row.keeps_slot = row.keeps_slot
				&& ((row.parked() && attempt.is_some_and(AttemptRecord::has_working_participant))
					|| (row.judgment_hold
						&& image_hold && attempt
						.is_some_and(AttemptRecord::has_active_working_seat)));
		}
	}

	fn correction_ready(&self, item: &str) -> bool {
		self.executions.get(item).is_some_and(|exec| {
			exec.phase == execution::ItemPhase::WaitingForCorrection
				&& !exec.pending_notices.is_empty()
		})
	}

	/// Corrections and resumed parked items become runnable when ready,
	/// competing with the other items in the queue's one order.
	fn next_runnable(&self, now: DateTime<Utc>) -> Option<&str> {
		self.state
			.next_runnable(|id| self.correction_ready(id), now)
	}

	/// The gate events one input leads to, with the corrections that are ready
	/// among the waiting items.
	pub fn decide_pilot(
		&self,
		queue: &crate::settlement::QueueId,
		input: &crate::settlement::PilotGateInput,
		now: DateTime<Utc>,
	) -> Result<Vec<crate::settlement::PilotGateEvent>, crate::settlement::GateRefusal> {
		self.state
			.decide_pilot_with_corrections(queue, input, |id| self.correction_ready(id), now)
	}
}

impl Queue {
	/// The gate events the queue's current rows lead to, with the corrections
	/// that are ready among the waiting items.
	pub fn observe_pilot(
		&self,
		queue: &crate::settlement::QueueId,
		config: crate::settlement::PilotGateConfig,
		endpoints: &crate::settlement::PilotEndpoints,
		occasion: crate::topology::work_queue::PilotOccasion,
		now: DateTime<Utc>,
	) -> Result<Vec<crate::settlement::PilotGateEvent>, crate::settlement::GateRefusal> {
		self.state.observe_pilot(
			queue,
			config,
			endpoints,
			occasion,
			|id| self.correction_ready(id),
			now,
		)
	}
}

// A dispatch may precede the first progress delta. Materialize its execution
// from the journaled item so later metadata keeps the attempt.
fn initial_execution(row: &QueueItemRecord) -> execution::ItemExecution {
	let mut exec = execution::ItemExecution::new(row.item_id.clone(), row.entries.clone());
	exec.phase = match row.status {
		QueueItemStatus::Pending if row.judgment_hold => execution::ItemPhase::JudgmentHold,
		QueueItemStatus::Pending if row.awaiting_correction => {
			execution::ItemPhase::WaitingForCorrection
		}
		QueueItemStatus::Pending => execution::ItemPhase::Pending,
		QueueItemStatus::Running => execution::ItemPhase::Running,
		QueueItemStatus::WaitingSignIn
		| QueueItemStatus::WaitingApiKey
		| QueueItemStatus::WaitingOutage
		| QueueItemStatus::NeedsReconciliation => execution::ItemPhase::WaitingForRecovery,
		QueueItemStatus::Completed => execution::ItemPhase::Completed,
		QueueItemStatus::Failed | QueueItemStatus::FoldConflict => execution::ItemPhase::Failed,
		QueueItemStatus::Cancelled => execution::ItemPhase::Cancelled,
	};

	exec
}

/// Everything a new attempt runs with, read from the revision in force now.
fn pin_revision(
	retired: bool,
	applied: &AppliedTopology,
	revision: u64,
	playbook_instructions: &BTreeMap<String, String>,
	row: &QueueItemRecord,
	queue: &str,
	item_task_id: Uuid,
) -> Result<execution::PinnedRevision, Refusal> {
	let slot = applied
		.document
		.load_balancing
		.iter()
		.find(|slot| slot.queue == queue)
		.ok_or(Refusal::UnknownQueue)?;
	Ok(execution::PinnedRevision {
		item_task_id,
		revision,
		document: applied.document.without_sources(),
		bindings: members_of(slot, &applied.bindings),
		playbook_instructions: members_of(slot, playbook_instructions),
		evidence_requirements: if retired {
			vec![]
		} else {
			slot.effective_evidence(&row.spec)
				.map_err(Refusal::Invalid)?
		},
	})
}

fn members_of<T: Clone>(
	slot: &crate::topology::LoadBalancing,
	all: &BTreeMap<String, T>,
) -> BTreeMap<String, T> {
	all.iter()
		.filter(|(id, _)| slot.members.contains(*id))
		.map(|(id, value)| (id.clone(), value.clone()))
		.collect()
}

fn start_attempt(q: &mut Queue, item: &str, pin: execution::PinnedRevision, retired: bool) {
	let row = &q.state.items[item];
	let prior = q
		.executions
		.get(item)
		.and_then(|e| e.predecessor.as_deref())
		.filter(|_| !q.attempts.contains_key(item))
		.unwrap_or(item);
	let inherited = q
		.attempts
		.get(prior)
		.and_then(|m| m.values().next_back())
		.map(|r| (r.judge_failures, r.judge_retry_at));
	let record = Queue::bind_attempt(
		q.attempts.entry(item.to_owned()).or_default(),
		row.attempts,
		pin.item_task_id,
	);
	let exec = q
		.executions
		.entry(item.to_owned())
		.or_insert_with(|| initial_execution(row));
	if retired {
		exec.retire_evidence_gates();
		if let Some((failures, deadline)) = inherited {
			record.judge_failures = failures;
			record.judge_retry_at = deadline;
		}
	}
	exec.phase = execution::ItemPhase::Running;
	exec.start_attempt(pin);
}

impl Outcome {
	/// Apply the classified outcome after the Journal has checked the running child Task.
	/// Apply the classified outcome to `state`.
	///
	/// Under ADR 0244, a tripped circuit breaker places the queue on hold
	/// rather than cancelling sibling items.
	pub fn settle_item(&self, state: &mut WorkQueueState, item: &str) -> Result<(), Refusal> {
		let attempts = state.items.get(item).ok_or(Refusal::UnknownItem)?.attempts;
		match self {
			Outcome::CapacityReturned => {
				state.record_capacity_return(item);
			}
			Outcome::Completed { summary, acp } => {
				state.record_success(item, summary.clone(), acp.clone());
			}
			Outcome::Conflict(error) => {
				state.record_fold_conflict(item, error.clone());
			}
			Outcome::Failed(error) => {
				let _ = state.record_logical_failure(item, error.clone());
			}
			Outcome::Refused(reason) => state.record_refusal(item, reason.clone()),
			Outcome::Retry(error) if attempts >= 3 => {
				let reason = format!(
					"Failed {} times for infrastructure reasons: {error}",
					attempts
				);
				let _ = state.record_logical_failure(item, reason);
			}
			Outcome::Retry(error) => {
				state.record_transient_failure(item, error.clone());
			}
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
			} => {
				state.record_acp_allowance_exhausted(
					item,
					profile,
					reset_at.clone(),
					reason.clone(),
				);
			}
			Outcome::Reconcile(reason) => {
				state.record_acp_unknown_disconnect(item, reason.clone());
			}
		}
		Ok(())
	}
}

impl State {
	pub(super) fn advance_items(&mut self, progress: &ItemProgress) -> Result<(), Refusal> {
		if progress.revision != self.revision {
			return Err(Refusal::StaleHolder);
		}
		if self.stopped.is_some() && progress.work.as_ref().is_some_and(|work| !work.is_empty()) {
			return Err(Refusal::Stopped);
		}
		self.advance_progress(&progress.queues)?;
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
		Ok(())
	}

	/// Only metadata can follow a stop. Keep the lifecycle fields and the pin
	/// already established by dispatch, Run bindings, settlement and stops.
	fn advance_progress(
		&mut self,
		queues: &BTreeMap<String, QueueProgress>,
	) -> Result<(), Refusal> {
		for (name, delta) in queues {
			let prior = self.queues.get_mut(name).ok_or(Refusal::UnknownQueue)?;
			for (id, exec_delta) in &delta.executions {
				if exec_delta.item_id != *id {
					return Err(Refusal::StaleHolder);
				}
				let row = prior.state.items.get(id).ok_or(Refusal::UnknownItem)?;
				let doc = prior
					.executions
					.get(id)
					.and_then(execution::ItemExecution::pinned_document)
					.or_else(|| self.topology.as_ref().map(|t| &t.document))
					.ok_or(Refusal::Unlinked)?;
				let slot = queued_slots(doc)
					.into_iter()
					.find(|s| s.queue == *name)
					.ok_or(Refusal::UnknownQueue)?;
				if !exec_delta.entries.is_subset(&slot.entries) {
					return Err(Refusal::Unlinked);
				}
				let target = prior
					.executions
					.entry(id.clone())
					.or_insert_with(|| initial_execution(row));
				if self.evidence_cutover.is_some() {
					for (reference, d) in &exec_delta.deliveries {
						match target.deliveries.get(reference) {
							Some(old)
								if old.producer != d.producer
									|| old.recipient != d.recipient
									|| !d.decisions.starts_with(&old.decisions) =>
							{
								return Err(Refusal::StaleHolder);
							}
							None => match d.producer.as_ref() {
								Some(p) => {
									let pin = target.pinned().ok_or(Refusal::StaleHolder)?;
									if p.agent_binding.is_latest()
										|| pin.bindings.get(&p.participant).map(|b| &b.agent)
											!= Some(&p.agent_binding) || p.attempt_id
										!= crate::settlement::AttemptId::for_queue_item(
											pin.item_task_id,
										) || p.run_id.is_nil() || p.task_id.is_nil()
									{
										return Err(Refusal::StaleHolder);
									}
								}
								None => {
									// Allow constrained recovery of historical pre-cutover
									// deliveries (`Delivery::legacy`) for already-completed
									// items without fabricating producer provenance or
									// follow-up eligibility (ADR 0274).
									if target.phase != execution::ItemPhase::Completed
										|| !d.decisions.is_empty() || d.verified_at_acceptance
										|| d.consumer_receipt.is_some()
									{
										return Err(Refusal::StaleHolder);
									}
								}
							},
							_ => {}
						}
					}
					if target
						.deliveries
						.keys()
						.any(|id| !exec_delta.deliveries.contains_key(id))
					{
						return Err(Refusal::StaleHolder);
					}
				}
				exec_delta.apply_to(target);
				if self.evidence_cutover.is_some() {
					target.retire_evidence_gates();
				}
			}
			prior.wave_waiters.clone_from(&delta.wave_waiters);
			prior.waiter.clone_from(&delta.waiter);
			prior.last_evaluated_at = delta.last_evaluated_at;
			prior.settled_trees.clone_from(&delta.settled_trees);
		}
		Ok(())
	}
}
