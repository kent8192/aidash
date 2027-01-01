//! The checkpoints of a Run's Scratch Space. Storage also holds bytes that no transaction ever
//! committed, and nothing in them tells so: only the ledger leads to what a recovery may use.
use super::*;
use aidash_domain::{
	CheckpointLedger, CheckpointPolicy, CheckpointPurpose, CheckpointRecord, EnvironmentEvent,
	RecoveryReport, SaveFailureKind, StoredArchive,
	run_environment::{CheckpointView, RecoveryView, SaveState, SaveView},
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
		self.forget_pod_package_baseline(run);
		self.forget_seeded_pod(run);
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
	/// Updates the kept [`RunEnvironment`] and emits `CheckpointSaved` only when contents
	/// (`sha256`) changed so periodic identical ticks never spam the timeline (`UI.md`).
	pub fn commit_checkpoint(
		&mut self,
		auth: RunAuthority,
		record: CheckpointRecord,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.commit_checkpoint_with_quota(
			auth,
			record,
			CheckpointPolicy::default().quota_bytes,
			now,
		)
	}

	/// Same as [`Self::commit_checkpoint`] with the Deployment's configured `quota_bytes`.
	pub fn commit_checkpoint_with_quota(
		&mut self,
		auth: RunAuthority,
		record: CheckpointRecord,
		quota_bytes: u64,
		now: DateTime<Utc>,
	) -> Result<()> {
		if record.generation != auth.generation {
			return Err(Error::Conflict("checkpoint of another lease".into()));
		}
		let id = record.id;
		let fallback_record = record.clone();
		let (contents_changed, retained_bytes, committed) =
			self.change_ledger(auth, now, |ledger| {
				let changed = ledger
					.newest()
					.is_none_or(|prev| prev.sha256 != record.sha256);
				ledger.commit(record);
				let committed = ledger.newest().cloned().unwrap_or(fallback_record);
				(changed, ledger.retained_bytes(), committed)
			})?;
		self.scratch_run(auth)?.checkpoint_scratch(&auth, id, now)?;
		{
			let task = self.task_mut(auth.task_id)?;
			let mut env = task.environment(auth.run_id)?;
			// R2-L2: Use post-commit `ledger.newest()` so deduplicated Periodic copies keep
			// the Step/Release purpose promoted by the ledger across Monitoring and recovery_details.
			env.apply_checkpoint(&committed, retained_bytes, quota_bytes);
			task.keep_environment(auth.run_id, &env)?;
		}
		if contents_changed {
			self.record_activity(
				auth.task_id,
				auth.run_id,
				EnvironmentEvent::CheckpointSaved {
					id,
					purpose: committed.purpose,
					sha256: committed.sha256,
					bytes: committed.bytes,
					archive_bytes: committed.archive.size,
				}
				.to_new_activity(now),
			)?;
		}
		Ok(())
	}

	/// Note that the files could not be saved. `expired` once the environment goes without them.
	/// Emits `CheckpointFailed` only when the save state or cause changes (once per failure episode).
	pub fn checkpoint_failed(
		&mut self,
		auth: RunAuthority,
		kind: SaveFailureKind,
		purpose: CheckpointPurpose,
		expired: bool,
		now: DateTime<Utc>,
	) -> Result<()> {
		let reason_code = kind.code().to_owned();
		let (emit_event, failure_snapshot) = self.change_ledger(auth, now, |ledger| {
			let prev_code = ledger.failure().map(|f| f.kind.code());
			let prev_expired = ledger.failure().is_some_and(|f| f.expired);
			let changed = prev_code != Some(kind.code()) || (!prev_expired && expired);
			ledger.fail(kind, purpose, expired, now);
			(changed, ledger.failure().cloned())
		})?;
		{
			let task = self.task_mut(auth.task_id)?;
			let mut env = task.environment(auth.run_id)?;
			env.save = SaveView::from_failure(failure_snapshot.as_ref(), env.save.unsaved_since);
			task.keep_environment(auth.run_id, &env)?;
		}
		if emit_event {
			let gave_up = failure_snapshot
				.as_ref()
				.is_some_and(|f| SaveView::from_failure(Some(f), None).state == SaveState::Unsaved);
			self.record_activity(
				auth.task_id,
				auth.run_id,
				EnvironmentEvent::CheckpointFailed {
					reason: reason_code,
					purpose,
					gave_up,
				}
				.to_new_activity(now),
			)?;
		}
		Ok(())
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
		self.recover_scratch_with_facts(
			auth,
			intact,
			last_step,
			false,
			None,
			None,
			CheckpointPolicy::default().quota_bytes,
			now,
		)
	}

	/// Same as [`Self::recover_scratch`], enriching the [`RecoveryReport`] and kept
	/// [`RunEnvironment`] with Pod replacement, base image, and configured quota facts (ADR 0295 CK39, R2-L1).
	#[allow(clippy::too_many_arguments)]
	pub fn recover_scratch_with_facts(
		&mut self,
		auth: RunAuthority,
		intact: Option<Uuid>,
		last_step: u64,
		pod_replaced: bool,
		pod_replacement_reason: Option<String>,
		image_after: Option<String>,
		quota_bytes: u64,
		now: DateTime<Utc>,
	) -> Result<Option<RecoveryReport>> {
		let (prior_packages, image_before, prior_unsaved_since) = {
			let task = self.task(auth.task_id)?;
			let env = task.environment(auth.run_id)?;
			let img = env
				.base_image
				.as_ref()
				.map(|id| {
					id.digest
						.as_ref()
						.map_or_else(|| id.name.clone(), |d| format!("{}@{d}", id.name))
				})
				.or_else(|| {
					task.kept::<String>(auth.run_id, "execution_image")
						.ok()
						.flatten()
				});
			(env.os_packages.total_changes(), img, env.save.unsaved_since)
		};
		let (report, restored, post_newest, post_retained_bytes) =
			self.change_ledger(auth, now, |ledger| {
				let mut report =
					ledger.recover_with_unsaved(intact, last_step, prior_unsaved_since, now);
				if let Some(ref mut rep) = report {
					rep.apply_environment_facts(
						pod_replaced,
						pod_replacement_reason.clone(),
						image_before.clone(),
						image_after.clone().or(image_before.clone()),
						prior_packages,
					);
					ledger.set_recovery_for_generation(rep.clone(), auth.generation);
				}
				let newest = ledger.newest().cloned();
				let retained = ledger.retained_bytes();
				let restored = newest.as_ref().map(|record| record.id);
				(report, restored, newest, retained)
			})?;
		if restored != intact {
			return Err(Error::Conflict("checkpoint changed during recovery".into()));
		}
		// Rebuild kept RunEnvironment checkpoint/storage from the post-recovery ledger
		// so corrupt copies never leave stale timestamps or inflated bytes behind (M4, R2-L1).
		{
			let task = self.task_mut(auth.task_id)?;
			let mut env = task.environment(auth.run_id)?;
			env.checkpoint = post_newest.as_ref().map(|copy| CheckpointView {
				saved_at: copy.saved_at,
				bytes: copy.bytes,
				archive_bytes: copy.archive.size,
				purpose: copy.purpose,
			});
			env.storage.used_bytes = post_retained_bytes;
			env.storage.quota_bytes = quota_bytes;
			if let Some(ref rep) = report {
				env.recovery = RecoveryView::from_report(Some(rep));
				env.save = SaveView::default();
			}
			task.keep_environment(auth.run_id, &env)?;
		}
		let has_gap = report.as_ref().is_some_and(RecoveryReport::has_gap);
		self.scratch_run(auth)?
			.restore_scratch(&auth, restored, has_gap, now)?;
		if let Some(ref rep) = report {
			let view = RecoveryView::from_report(Some(rep));
			self.record_activity(
				auth.task_id,
				auth.run_id,
				EnvironmentEvent::ScratchRestored {
					status: view.status,
					checkpoint_at: rep.checkpoint.as_ref().map(|c| c.saved_at),
					gap: view.gap,
					rebuild_needed: view.rebuild_needed,
				}
				.to_new_activity(now),
			)?;
		}
		Ok(report)
	}
}
