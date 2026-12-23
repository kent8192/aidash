//! In-memory lifecycle reconstruction. Replay never submits a cancellation,
//! retries a delivery, or issues a Task or Run transition.
use super::*;

impl Change {
	/// Empty queue maps have exactly the same wire representation in both
	/// formats. They cannot establish the writer generation on replay.
	pub fn requires_lifecycle_writer(&self) -> bool {
		use Change::*;
		match self {
			ItemsAdvanced(progress) => {
				matches!(&progress.queues, QueueDeltas::Progress(q) if !q.is_empty())
			}
			GuardedStop { .. }
			| QueuePassAdmitted { .. }
			| ItemDispatched { .. }
			| RunEnded { .. }
			| Readmitted { .. }
			| ItemMigrated { .. }
			| JudgeLease { .. }
			| JudgeFailed { .. }
			| ItemParticipantBound { .. }
			| ItemRunBound { .. }
			| ItemTaskEnded { .. }
			| ItemParticipantUpdated { .. }
			| ItemPhaseChanged { .. }
			| ProfileHoldOpened { .. }
			| ProfileHoldResolved { .. }
			| ItemReconciliationOpened { .. }
			| ItemReconciliationClosed { .. }
			| EndWarningRecorded { .. } => true,
			_ => false,
		}
	}
}

impl State {
	/// Whether the stream has crossed the boundary after which legacy
	/// snapshots would clobber lifecycle decisions.
	pub fn requires_lifecycle_writer(&self) -> bool {
		self.lifecycle_records
	}

	/// A legacy member stop has no RunEnded acknowledgement. Keep the
	/// cancellation effect for live decisions, but do not make completion
	/// of an old partial stop depend on an event it could never write.
	pub(super) fn track_partial_stop(&mut self, run: Uuid, task: Uuid, now: DateTime<Utc>) {
		if self.lifecycle_records {
			self.record_unconfirmed_end(UnconfirmedEnd {
				kind: EndKind::Run,
				id: run,
				task,
				requested_at: now,
				warned: false,
			});
		}
	}
}

impl Queue {
	/// Whether `task` is still the live Item Task of this attempt. A legacy
	/// snapshot without an attempt record knows no end.
	pub(super) fn item_task_live(&self, item: &str, attempt: u32, task: Uuid) -> bool {
		self.attempts
			.get(item)
			.and_then(|attempts| attempts.get(&attempt))
			.is_none_or(|record| record.item_task == task && !record.item_task_ended)
	}

	/// Taken, single dispatch and full legacy snapshots may each establish
	/// a child. Metadata for that child must keep its attempt intact.
	pub(super) fn bind_attempt(
		attempts: &mut BTreeMap<u32, AttemptRecord>,
		number: u32,
		task: Uuid,
	) -> &mut AttemptRecord {
		if attempts.get(&number).is_none_or(|a| a.item_task != task) {
			for prior in attempts.values_mut() {
				prior.item_task_ended = true;
			}
		}
		let record = attempts
			.entry(number)
			.or_insert_with(|| AttemptRecord::new(number, task));
		if record.item_task != task {
			// Capacity returns reuse the number. A late confirmation still
			// belongs to the original Run, not the replacement child.
			let runs = std::mem::take(&mut record.runs);
			*record = AttemptRecord::new(number, task);
			record.runs = runs;
		}
		record
	}
}

impl State {
	/// A legacy execution is a snapshot of the current seats. Only its
	/// last live bindings and outstanding cancellations need Run tracking.
	pub(super) fn restore_legacy_binding(&self, queue: &mut Queue, id: &str) {
		let row = &queue.state.items[id];
		let Some(task) = row.child_task_id else {
			return;
		};
		let attempt = Queue::bind_attempt(
			queue.attempts.entry(id.to_owned()).or_default(),
			row.attempts,
			task,
		);
		attempt.item_task_ended |= row.status.is_terminal();
		let Some(exec) = queue.executions.get(id) else {
			return;
		};
		// A full legacy delta may replace a seat without an explicit end.
		// Reconcile still needs the Task binding for every pending RunEnded.
		for (name, prior) in &attempt.participants {
			if let Some(run) = prior.run
				&& !self.has_unconfirmed_run_end(run)
				&& (attempt.item_task_ended
					|| exec.participants.get(name).is_none_or(|p| {
						p.task != prior.task || p.run != Some(run) || p.status.is_terminal()
					})) {
				attempt.runs.remove(&run);
			}
		}
		if attempt.item_task_ended {
			return;
		}
		attempt
			.participants
			.retain(|name, _| exec.participants.contains_key(name));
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
					held_by_hold_ids: BTreeSet::new(),
					reconciling: None,
					ended,
					waiting_for_reply: false,
				},
			);
		}
	}
}
