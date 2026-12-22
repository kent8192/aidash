//! In-memory lifecycle reconstruction. Replay never submits a cancellation,
//! retries a delivery, or issues a Task or Run transition.
use super::*;

impl Change {
	/// Whether this change records an item or Run lifecycle, after which every
	/// Run cancellation of the stream is acknowledged by a `RunEnded`.
	pub fn requires_lifecycle_writer(&self) -> bool {
		use Change::*;
		match self {
			ItemsAdvanced(progress) => !progress.queues.is_empty(),
			GuardedStop { .. }
			| QueuePassAdmitted { .. }
			| ItemDispatched { .. }
			| RunEnded { .. }
			| Readmitted { .. }
			| JudgeLease { .. }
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
	/// Whether the stream already holds a lifecycle record.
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
	/// Record the attempt a dispatch starts for `task`.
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
