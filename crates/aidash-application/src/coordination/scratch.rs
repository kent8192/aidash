//! The checkpoints of a Run's Scratch Space. Storage also holds bytes that no transaction ever
//! committed, and nothing in them tells so: only the ledger leads to what a recovery may use.
use super::*;
use aidash_domain::{
	CheckpointLedger, CheckpointPolicy, CheckpointPurpose, CheckpointRecord, RecoveryReport,
	SaveFailureKind, StoredArchive,
};

const LEDGER: &str = "scratch_ledger";

impl TaskState {
	pub fn scratch_ledger(&self, run: RunId) -> Result<CheckpointLedger> {
		Ok(self.kept(run, LEDGER)?.unwrap_or_default())
	}

	/// Whether `run` is inside a bounded transient release-save retry window, during which stall
	/// reclamation must not retire the Run or purge its checkpoints.
	pub(crate) fn is_retrying_release_save(&self, run: RunId, now: DateTime<Utc>) -> bool {
		let Ok(ledger) = self.scratch_ledger(run) else {
			return false;
		};
		let Some(failure) = ledger.failure() else {
			return false;
		};
		let max_retry = chrono::Duration::from_std(CheckpointPolicy::MAX_RETRY).unwrap_or_default();
		failure.purpose == CheckpointPurpose::Release
			&& !failure.expired
			&& failure.kind.is_transient()
			&& failure
				.retrying_since
				.is_some_and(|since| now < since + max_retry)
	}

	/// Forget the checkpoints of a Run whose storage is purged. Returns whether any were kept.
	pub fn forget_scratch(&mut self, run: RunId) -> bool {
		self.contexts
			.get_mut(&run)
			.and_then(serde_json::Value::as_object_mut)
			.is_some_and(|context| context.remove(LEDGER).is_some())
	}
}

impl WorkspaceState {
	/// Change the ledger under the current lease. A stale Worker must never touch what its
	/// replacement goes on from.
	fn change_ledger<T>(
		&mut self,
		auth: RunAuthority,
		now: DateTime<Utc>,
		change: impl FnOnce(&mut CheckpointLedger) -> T,
	) -> Result<T> {
		self.admit(auth, now)?;
		let task = self.task_mut(auth.task_id)?;
		let mut ledger = task.scratch_ledger(auth.run_id)?;
		let changed = change(&mut ledger);
		task.keep(auth.run_id, LEDGER, &ledger)?;
		Ok(changed)
	}

	fn scratch_run(&mut self, auth: RunAuthority) -> Result<&mut TaskRun> {
		self.task_mut(auth.task_id)?
			.runs
			.get_mut(&auth.run_id)
			.ok_or_else(|| missing("Run"))
	}

	/// Name an upload before it starts, so that a purge finds it even if it dies. `deleted` are
	/// those that the caller has removed from storage.
	pub fn stage_checkpoint(
		&mut self,
		auth: RunAuthority,
		archive: StoredArchive,
		deleted: &[StoredArchive],
		now: DateTime<Utc>,
	) -> Result<()> {
		self.change_ledger(auth, now, |ledger| ledger.stage(archive, deleted))
	}

	/// Commit a stored checkpoint, with the step that it goes through if that commits too.
	pub fn commit_checkpoint(
		&mut self,
		auth: RunAuthority,
		record: CheckpointRecord,
		now: DateTime<Utc>,
	) -> Result<()> {
		if record.generation != auth.generation {
			return Err(Error::Conflict("checkpoint of another lease".into()));
		}
		let id = record.id;
		self.change_ledger(auth, now, |ledger| ledger.commit(record))?;
		Ok(self.scratch_run(auth)?.checkpoint_scratch(&auth, id, now)?)
	}

	/// Note that the files could not be saved. `expired` once the environment goes without them.
	pub fn checkpoint_failed(
		&mut self,
		auth: RunAuthority,
		kind: SaveFailureKind,
		purpose: CheckpointPurpose,
		expired: bool,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.change_ledger(auth, now, |ledger| ledger.fail(kind, purpose, expired, now))
	}

	/// The save failure that the Agent has not been told of yet.
	pub fn tell_checkpoint_failure(
		&mut self,
		auth: RunAuthority,
		now: DateTime<Utc>,
	) -> Result<Option<SaveFailureKind>> {
		if self
			.task(auth.task_id)?
			.scratch_ledger(auth.run_id)?
			.failure()
			.is_none_or(|failure| failure.told)
		{
			return Ok(None);
		}
		self.change_ledger(auth, now, CheckpointLedger::tell)
	}

	/// Go back to the checkpoint that storage found `intact`. `None` if nothing can be missing
	/// because the Run never had any files.
	pub fn recover_scratch(
		&mut self,
		auth: RunAuthority,
		intact: Option<Uuid>,
		last_step: u64,
		now: DateTime<Utc>,
	) -> Result<Option<RecoveryReport>> {
		let (report, restored) = self.change_ledger(auth, now, |ledger| {
			let report = ledger.recover(intact, last_step, now);
			(report, ledger.newest().map(|record| record.id))
		})?;
		if restored != intact {
			return Err(Error::Conflict("checkpoint changed during recovery".into()));
		}
		let has_gap = report.as_ref().is_some_and(RecoveryReport::has_gap);
		self.scratch_run(auth)?
			.restore_scratch(&auth, restored, has_gap, now)?;
		Ok(report)
	}
}
