//! In-memory lifecycle reconstruction. Replay never submits a cancellation,
//! retries a delivery, or issues a Task or Run transition.
use super::*;

impl Change {
	/// The rolling upgrade must reach every reader before the first writer
	/// uses these records. Even a single dispatch can require a new writer.
	pub fn requires_lifecycle_writer(&self) -> bool {
		use Change::*;
		match self {
			ItemsAdvanced(progress) => matches!(&progress.queues, QueueDeltas::Progress(_)),
			ItemDispatched { .. }
			| RunEnded { .. }
			| Readmitted { .. }
			| JudgeFailed { .. }
			| ItemParticipantBound { .. }
			| ItemRunBound { .. }
			| ItemTaskEnded { .. }
			| ItemParticipantUpdated { .. }
			| ItemPhaseChanged { .. }
			| EndWarningRecorded { .. } => true,
			_ => false,
		}
	}
}

impl State {
	pub fn requires_lifecycle_writer(&self) -> bool {
		self.lifecycle_records
	}

	/// Legacy streams can install the current child via either Taken or a
	/// full item delta. Seed live bindings once, from the last such snapshot.
	/// Completed legacy work needs no synthetic RunEnded confirmations.
	pub(super) fn begin_lifecycle_replay(&mut self) {
		self.lifecycle_records = true;
		for q in self.queues.values_mut() {
			for (id, row) in &q.state.items {
				let Some(task) = row.child_task_id else {
					continue;
				};
				let mut attempt = AttemptRecord::new(row.attempts, task);
				// Late Task confirmations still identify a completed legacy child.
				attempt.item_task_ended = row.status.is_terminal();
				if !attempt.item_task_ended
					&& let Some(exec) = q.executions.get(id)
				{
					for (name, p) in &exec.participants {
						let ended = p.status.is_terminal();
						if !ended && let Some(run) = p.run {
							attempt.runs.insert(
								run,
								RunRecord {
									run,
									task: p.task,
									ended_phase: None,
								},
							);
						}
						attempt.participants.insert(
							name.clone(),
							AttemptParticipant {
								task: p.task,
								run: p.run,
								status: p.status,
								wait_reason: p.wait_reason.clone(),
								ended,
								waiting_for_reply: false,
							},
						);
					}
				}
				q.attempts
					.entry(id.clone())
					.or_default()
					.insert(row.attempts, attempt);
			}
		}
	}

	pub(super) fn request_node_end(&mut self, task: Uuid, now: DateTime<Utc>) {
		self.record_unconfirmed_end(UnconfirmedEnd {
			kind: EndKind::Node,
			id: task,
			task,
			requested_at: now,
			warned: false,
		});
	}

	pub(super) fn request_run_end(&mut self, run: Uuid, task: Uuid, now: DateTime<Utc>) {
		if self.member_runs.get(&run).is_some_and(|r| !r.is_live()) {
			return;
		}
		self.record_unconfirmed_end(UnconfirmedEnd {
			kind: EndKind::Run,
			id: run,
			task,
			requested_at: now,
			warned: false,
		});
	}

	pub(super) fn cancel_closed_attempts(&mut self, now: DateTime<Utc>) {
		if !self.lifecycle_records {
			return;
		}
		let mut live_runs = Vec::new();
		for q in self.queues.values_mut() {
			for (id, row) in &mut q.state.items {
				if row.status != QueueItemStatus::Cancelled {
					continue;
				}
				row.awaiting_correction = false;
				row.judgment_hold = false;
				if let Some(attempts) = q.attempts.get_mut(id) {
					for attempt in attempts.values_mut() {
						attempt.item_task_ended = true;
						attempt.judge_retry_at = None;
						for part in attempt.participants.values_mut() {
							if !part.status.is_terminal() {
								part.status = execution::ItemParticipantStatus::Cancelled;
								part.wait_reason = None;
							}
							part.ended = true;
							part.waiting_for_reply = false;
						}
						live_runs.extend(
							attempt
								.runs
								.values()
								.filter(|r| r.is_live())
								.map(|r| (r.run, r.task)),
						);
					}
				}
				if let Some(exec) = q.executions.get_mut(id) {
					if !exec.phase.is_terminal() {
						exec.phase = execution::ItemPhase::Cancelled;
						exec.last_error.clone_from(&row.error);
						exec.open_requests.clear();
						exec.pending_notices.clear();
					}
					for part in exec.participants.values_mut() {
						if !part.status.is_terminal() {
							part.status = execution::ItemParticipantStatus::Cancelled;
							part.wait_reason = None;
						}
					}
				}
			}
		}
		for (run, task) in live_runs {
			self.request_run_end(run, task, now);
		}
	}

	pub(super) fn apply_run_ended(
		&mut self,
		run: Uuid,
		task: Uuid,
		phase: crate::RunPhase,
	) -> Result<(), Refusal> {
		if !phase.is_terminal() {
			return Err(Refusal::Invalid(
				"RunEnded requires a terminal RunPhase".into(),
			));
		}
		if let Some(record) = self.member_runs.get_mut(&run) {
			if record.task != task {
				return Err(Refusal::StaleHolder);
			}
			if let Some(existing) = record.ended_phase {
				return if existing == phase {
					Ok(())
				} else {
					Err(Refusal::StaleHolder)
				};
			}
			record.ended_phase = Some(phase);
			self.confirm_end(EndKind::Run, run);
			for (id, member) in &mut self.members {
				if member.task == task && member.run == Some(run) {
					member.run_ended = true;
					if phase == crate::RunPhase::Completed
						&& !member.stopped && self.stopped.is_none()
						&& !self.work.waiting_for(id).is_empty()
					{
						member.waiting_for_reply = true;
					}
				}
			}
			for (member, _) in self.draining.values_mut() {
				if member.task == task && member.run == Some(run) {
					member.run_ended = true;
				}
			}
			return Ok(());
		}

		let (q, item_id, attempt_num) = self
			.queues
			.values_mut()
			.find_map(|q| {
				let (item, number) = q.attempts.iter().find_map(|(item, attempts)| {
					attempts.iter().find_map(|(&number, attempt)| {
						attempt.runs.contains_key(&run).then_some((item, number))
					})
				})?;
				let item = item.clone();
				Some((q, item, number))
			})
			.ok_or(Refusal::UnknownItem)?;
		let item_terminal = q
			.state
			.items
			.get(&item_id)
			.ok_or(Refusal::UnknownItem)?
			.status
			.is_terminal();
		let attempt_rec = q
			.attempts
			.get_mut(&item_id)
			.and_then(|m| m.get_mut(&attempt_num))
			.ok_or(Refusal::UnknownItem)?;
		let record = attempt_rec.runs.get_mut(&run).ok_or(Refusal::UnknownItem)?;
		if record.task != task {
			return Err(Refusal::StaleHolder);
		}
		if let Some(existing) = record.ended_phase {
			return if existing == phase {
				Ok(())
			} else {
				Err(Refusal::StaleHolder)
			};
		}
		record.ended_phase = Some(phase);
		let stopped = self.stopped.is_some() || q.state.stopped;
		for (seat, part) in &mut attempt_rec.participants {
			if part.task == task && part.run == Some(run) {
				let has_open_ask = q.executions.get(&item_id).is_some_and(|exec| {
					exec.open_requests
						.iter()
						.any(|req| req.asker == *seat && req.asker_task == task)
				});
				if phase == crate::RunPhase::Completed && !stopped && !item_terminal && has_open_ask
				{
					part.waiting_for_reply = true;
					part.ended = false;
					part.status = execution::ItemParticipantStatus::Waiting;
				} else {
					part.waiting_for_reply = false;
					part.ended = true;
					if !part.status.is_terminal() {
						part.status = match phase {
							crate::RunPhase::Completed => {
								execution::ItemParticipantStatus::Completed
							}
							crate::RunPhase::Failed => execution::ItemParticipantStatus::Failed,
							crate::RunPhase::Cancelled => {
								execution::ItemParticipantStatus::Cancelled
							}
							_ => unreachable!("checked terminal RunPhase above"),
						};
					}
				}
				if let Some(exec_part) = q
					.executions
					.get_mut(&item_id)
					.and_then(|e| e.participants.get_mut(seat))
					&& exec_part.task == task
				{
					exec_part.status = part.status;
					exec_part.wait_reason.clone_from(&part.wait_reason);
				}
			}
		}
		self.confirm_end(EndKind::Run, run);
		Ok(())
	}
}
