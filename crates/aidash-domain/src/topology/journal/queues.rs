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
	) -> Result<(Vec<Notice>, Vec<Effect>), Refusal> {
		use Change::*;
		let name = match change {
			Enqueued { queue, .. }
			| QueuePassEnqueued { queue, .. }
			| QueuePassAdmitted { queue, .. }
			| QueuePassRecorded { queue, .. }
			| QueueDelivered { queue, .. }
			| JudgmentHold { queue, .. }
			| ItemDispatched { queue, .. }
			| Taken { queue, .. }
			| Settled { queue, .. }
			| Evaluated { queue, .. }
			| LimitChanged { queue, .. }
			| HoldReleased { queue, .. }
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
				let mut exec =
					initial_execution(&q.state.items[&item.item_id], self.revision as i64);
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
				}
			}
			ItemDispatched {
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
				q.state.bind_child_task(item, *task, *thread);
				// Keep prior bindings on their attempt for late Run acknowledgements.
				// They cannot receive work or contribute evidence on the new Task.
				if q.attempts.contains_key(item)
					&& let Some(exec) = q.executions.get_mut(item)
				{
					if exec.phase.is_terminal() {
						let rev = exec.revision;
						exec.retry(rev);
					}
					exec.participants.clear();
					exec.judge_until = None;
					exec.judge_not_yet_attempts = 0;
					exec.last_error = None;
				}
				start_attempt(q, item, *task);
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
					start_attempt(q, item, *task);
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
				// Readmission uses the same recorded window and unified admission
				// decision as a fresh start. The host brings the item back, so a
				// correction needs no reply to be its own candidate.
				let next = q
					.state
					.next_runnable(|id| id == item || q.correction_ready(id), now);
				if next != Some(item.as_str())
					|| q.state.available_slots(DispatchAdmission {
						budget_refused: false,
						capacity_waiting: q.capacity_waiting,
						now,
					}) == 0
				{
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
				if let Some(exec) = q.executions.get_mut(item) {
					exec.phase = execution::ItemPhase::Running;
				}
				q.last_evaluated_at.get_or_insert(now);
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
				let judgeable = matches!(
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
						if exec.judge_generation != *generation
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
					row.status = QueueItemStatus::Pending;
					row.error = Some(error.clone());
					if let Some(exec) = q.executions.get_mut(item) {
						exec.phase = execution::ItemPhase::JudgmentHold;
						exec.last_error = Some(error.clone());
					}
					return Ok((
						vec![Notice {
							recipient: None,
							messages: vec![format!("Judgment Hold for {name}/{item}. {error}")],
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
					.and_then(|exec| exec.document.as_ref())
					.unwrap_or(doc);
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
				let exec = q
					.executions
					.entry(item.clone())
					.or_insert_with(|| initial_execution(row, self.revision as i64));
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
				let entries = row.entries.clone();
				let rev = self.revision as i64;
				let exec = q
					.executions
					.entry(item.clone())
					.or_insert_with(|| execution::ItemExecution::new(item.clone(), rev, entries));
				exec.phase = *phase;
				if *phase == execution::ItemPhase::WaitingForCorrection {
					if let Some(row) = q.state.items.get_mut(item) {
						row.status = QueueItemStatus::Pending;
						row.awaiting_correction = true;
					}
					if let Some(attempt_rec) =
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
			HoldReleased { sign_in, .. } => {
				if *sign_in {
					q.state.resume_after_sign_in();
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
			}
			_ => return Err(Refusal::UnknownQueue),
		}
		Ok((vec![], vec![]))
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
		if row.status != QueueItemStatus::Running
			|| row.judgment_hold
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
			record.judge_retry_at = None;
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
			row.attempts = row.attempts.saturating_add(1);
		}
		// The successor works in the same Item Output Folder.
		q.state.bind_child_task(item, task, None);
		start_attempt(q, item, task);
		if let Some(exec) = q.executions.get_mut(item) {
			// Seats bind again on the successor's Tasks; what they produced stays.
			exec.release_seats_for_migration();
			exec.judge_until = None;
			exec.judge_not_yet_attempts = 0;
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
			if (i.status != QueueItemStatus::Running && !fails_wait)
				|| i.child_task_id != Some(task)
			{
				return Err(Refusal::StaleHolder);
			}
			i.attempts
		};
		outcome.settle_item(&mut q.state, item)?;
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
			attempt_rec.judge_retry_at = None;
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
			row.keeps_slot = row.keeps_slot
				&& row.parked()
				&& self
					.attempts
					.get(id)
					.and_then(|m| m.get(&row.attempts))
					.is_some_and(AttemptRecord::has_working_participant);
		}
	}

	fn correction_ready(&self, item: &str) -> bool {
		self.executions.get(item).is_some_and(|exec| {
			exec.phase == execution::ItemPhase::WaitingForCorrection
				&& !exec.pending_notices.is_empty()
		})
	}

	/// Corrections become runnable when the pending delivery reaches the
	/// Journal, and compete with the other items in the queue's one order.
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

// A participant binding may precede the first progress delta. Materialize
// its execution from the journaled item so later metadata keeps the binding.
fn initial_execution(row: &QueueItemRecord, revision: i64) -> execution::ItemExecution {
	let mut exec =
		execution::ItemExecution::new(row.item_id.clone(), revision, row.entries.clone());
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

fn start_attempt(q: &mut Queue, item: &str, task: Uuid) {
	Queue::bind_attempt(
		q.attempts.entry(item.to_owned()).or_default(),
		q.state.items[item].attempts,
		task,
	);
	if let Some(exec) = q.executions.get_mut(item) {
		exec.phase = execution::ItemPhase::Running;
	}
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
	pub(super) fn advance_items(
		&mut self,
		progress: &ItemProgress,
		now: DateTime<Utc>,
	) -> Result<(), Refusal> {
		if progress.revision != self.revision {
			return Err(Refusal::StaleHolder);
		}
		if self.stopped.is_some() && progress.work.as_ref().is_some_and(|work| !work.is_empty()) {
			return Err(Refusal::Stopped);
		}
		match &progress.queues {
			QueueDeltas::Legacy(queues) if !queues.is_empty() => {
				if self.stopped.is_some() {
					return Err(Refusal::Stopped);
				}
				if self.requires_lifecycle_writer() {
					return Err(Refusal::Invalid(
						"Legacy item state after lifecycle records".into(),
					));
				}
				self.advance_legacy(queues, now)?;
			}
			QueueDeltas::Legacy(_) => {}
			QueueDeltas::Progress(queues) => self.advance_progress(queues)?,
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
		Ok(())
	}

	/// A legacy delta can introduce items and replace executions.
	fn advance_legacy(
		&mut self,
		queues: &BTreeMap<String, Queue>,
		now: DateTime<Utc>,
	) -> Result<(), Refusal> {
		let mut settled = false;
		let slots = std::cell::OnceCell::new();
		let current_slots = |doc: &Topology| {
			slots.get_or_init(|| {
				queued_slots(doc)
					.into_iter()
					.map(|slot| (slot.queue.clone(), slot))
					.collect::<BTreeMap<_, _>>()
			})
		};
		for (name, delta) in queues {
			if !delta.attempts.is_empty() {
				return Err(Refusal::StaleHolder);
			}
			// A failed transition always discards its working state. Move the
			// existing maps so a one-item event never clones its siblings.
			let prior = self.queues.remove(name).ok_or(Refusal::UnknownQueue)?;
			if &delta.state.queue != name || delta.state.wave_counter < prior.state.wave_counter {
				return Err(Refusal::StaleHolder);
			}
			if prior.state.stopped && !delta.state.stopped {
				return Err(Refusal::Stopped);
			}
			let mut next = delta.clone();
			next.attempts = prior.attempts;
			let mut records = prior.state.items;
			let mut executions = prior.executions;
			for (id, row) in std::mem::take(&mut next.state.items) {
				let old = records.get(&id);
				if row.item_id != id
					|| old.is_some_and(|o| {
						o.wave != row.wave || o.status.is_terminal() && o.status != row.status
					}) {
					return Err(Refusal::StaleHolder);
				}
				if old.is_none() {
					let slot = current_slots(self.document()?)
						.get(name)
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
				let current = self.document()?;
				let pinned;
				let slot = if let Some(doc) = &exec.document {
					pinned = queued_slots(doc).into_iter().find(|s| s.queue == *name);
					pinned.as_ref()
				} else {
					current_slots(current).get(name)
				}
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
			// Only the rows included in this delta can change the last legacy
			// binding. Retain attempts established by Taken and earlier waves.
			for id in delta
				.state
				.items
				.keys()
				.chain(delta.executions.keys())
				.collect::<BTreeSet<_>>()
			{
				self.restore_legacy_binding(&mut next, id);
			}
			self.queues.insert(name.clone(), next);
		}
		if settled {
			self.last_change_at = Some(now);
		}
		Ok(())
	}

	/// Only metadata can follow a stop. Keep the lifecycle fields already
	/// established by dispatch, Run bindings, settlement and stop records.
	fn advance_progress(
		&mut self,
		queues: &BTreeMap<String, QueueProgress>,
	) -> Result<(), Refusal> {
		for (name, delta) in queues {
			let prior = self.queues.get_mut(name).ok_or(Refusal::UnknownQueue)?;
			for (id, exec_delta) in &delta.executions {
				if exec_delta.item_id != *id
					|| exec_delta.revision < 0
					|| exec_delta.revision as u64 > self.revision
				{
					return Err(Refusal::StaleHolder);
				}
				let row = prior.state.items.get(id).ok_or(Refusal::UnknownItem)?;
				let doc = exec_delta
					.document
					.as_ref()
					.or_else(|| self.topology.as_ref().map(|t| &t.document));
				if let Some(doc) = doc {
					let slot = queued_slots(doc)
						.into_iter()
						.find(|s| s.queue == *name)
						.ok_or(Refusal::UnknownQueue)?;
					if !exec_delta.entries.is_subset(&slot.entries) {
						return Err(Refusal::Unlinked);
					}
				}
				let target = prior
					.executions
					.entry(id.clone())
					.or_insert_with(|| initial_execution(row, exec_delta.revision));
				exec_delta.apply_to(target);
			}
			prior.wave_waiters.clone_from(&delta.wave_waiters);
			prior.waiter.clone_from(&delta.waiter);
			prior.last_evaluated_at = delta.last_evaluated_at;
			prior.settled_trees.clone_from(&delta.settled_trees);
		}
		Ok(())
	}
}
