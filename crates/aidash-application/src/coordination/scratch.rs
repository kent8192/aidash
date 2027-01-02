//! The checkpoints of a Run's Scratch Space. Storage also holds bytes that no transaction ever
//! committed, and nothing in them tells so: only the ledger leads to what a recovery may use.
use super::*;
use aidash_domain::{
	CheckpointLedger, CheckpointPolicy, CheckpointPurpose, CheckpointRecord, EnvironmentEvent,
	RecoveryReport, RunPhase, SaveFailureKind, ScratchSettling, ScratchSpace, SettlingReason,
	StoredArchive,
	notice::Interrupt,
	run_environment::{CheckpointView, RecoveryView, SaveState, SaveView},
};

const LEDGER: &str = "scratch_ledger";
const SETTLING: &str = "scratch_settling";
const STOP_RETAINED: &str = "scratch_stop_retained";

pub(super) fn default_settling_until(now: DateTime<Utc>) -> DateTime<Utc> {
	let window = CheckpointPolicy::default().retry + ScratchSettling::MARGIN;
	let delta =
		chrono::Duration::from_std(window).unwrap_or_else(|_| chrono::Duration::seconds(360));
	now + delta
}

impl TaskState {
	pub fn scratch_ledger(&self, run: RunId) -> Result<CheckpointLedger> {
		Ok(self.kept(run, LEDGER)?.unwrap_or_default())
	}

	/// Bounded settling authority currently held by `run`, if any (ADR 0295 CK14/CK15).
	pub fn scratch_settling(&self, run: RunId) -> Result<Option<ScratchSettling>> {
		self.kept(run, SETTLING)
	}

	/// Whether `run` currently holds an unexpired settling window.
	pub fn is_settling(&self, run: RunId, now: DateTime<Utc>) -> bool {
		self.scratch_settling(run)
			.ok()
			.flatten()
			.is_some_and(|settling| !settling.is_expired(now))
	}

	/// Whether `auth` holds active settling authority for `reason` at `now`.
	pub fn is_settling_for(
		&self,
		auth: RunAuthority,
		reason: SettlingReason,
		now: DateTime<Utc>,
	) -> bool {
		self.scratch_settling(auth.run_id)
			.ok()
			.flatten()
			.is_some_and(|settling| {
				settling.reason == reason && settling.active(auth.generation, now)
			})
	}

	/// Whether an explicit stop's final checkpoint is retained until Task outcome delivery.
	pub fn stop_checkpoint_retained(&self, run: RunId) -> bool {
		self.kept::<bool>(run, STOP_RETAINED)
			.ok()
			.flatten()
			.unwrap_or(false)
	}

	/// Whether `run` has been quarantined due to malware detection (`IM35`).
	/// Quarantined Runs must never save a new checkpoint after detection or retain checkpoints on stop.
	pub fn is_malware_quarantined(&self, run: RunId) -> bool {
		self.is_image_malware_wait(run)
			|| self
				.scratch_ledger(run)
				.is_ok_and(|ledger| ledger.is_quarantined())
	}

	/// Storage namespace eligible for purge at `now`.
	///
	/// Respects both an active stop-settling window and retention of explicit-stop
	/// checkpoints until the Task's outcome has been delivered (`delivered_at`, ADR 0295 CK15),
	/// except when quarantined for malware (`IM35`).
	pub fn scratch_to_delete(&self, run: RunId, now: DateTime<Utc>) -> Option<ScratchSpace> {
		let task_run = self.runs.get(&run)?;
		let space = task_run.scratch_to_delete()?;
		if self.is_malware_quarantined(run) {
			return Some(space);
		}
		if self.is_settling(run, now) {
			return None;
		}
		let has_checkpoint = task_run.scratch_checkpoint_id.is_some()
			|| self
				.scratch_ledger(run)
				.ok()
				.is_some_and(|ledger| ledger.newest().is_some());
		if self.stop_checkpoint_retained(run) && has_checkpoint && self.delivered_at.is_none() {
			return None;
		}
		Some(space)
	}

	pub(crate) fn set_settling(&mut self, run: RunId, settling: ScratchSettling) -> Result<()> {
		self.keep(run, SETTLING, &settling)
	}

	pub(crate) fn clear_settling(&mut self, run: RunId) -> bool {
		self.contexts
			.get_mut(&run)
			.and_then(serde_json::Value::as_object_mut)
			.is_some_and(|context| context.remove(SETTLING).is_some())
	}

	pub(crate) fn set_stop_checkpoint_retained(
		&mut self,
		run: RunId,
		retained: bool,
	) -> Result<()> {
		if retained {
			self.keep(run, STOP_RETAINED, &true)
		} else {
			if let Some(context) = self
				.contexts
				.get_mut(&run)
				.and_then(serde_json::Value::as_object_mut)
			{
				context.remove(STOP_RETAINED);
			}
			Ok(())
		}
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
			.is_some_and(|context| {
				context.remove(SETTLING);
				context.remove(STOP_RETAINED);
				context.remove(LEDGER).is_some()
			})
	}
}

impl WorkspaceState {
	/// Authorize a Run either under its active lease (`admit`) or under bounded settling
	/// authority (`SettlingReason::Pause` / `SettlingReason::Stop`).
	///
	/// Only checkpoint staging/commit/failure recording, settling heartbeats, Pod quiesce,
	/// and `leave_settled` may call this; tools, model calls, and Egress always use `admit`.
	pub fn admit_settling(&self, auth: RunAuthority, now: DateTime<Utc>) -> Result<&TaskRun> {
		let normal = self.admit(auth, now);
		if normal.is_ok() {
			return normal;
		}
		let state = self.task(auth.task_id)?;
		// Access revocation or malware quarantine immediately invalidates settling authority too.
		self.access(state.task.requester_identity_id)?;
		if state.is_malware_quarantined(auth.run_id) {
			return normal;
		}
		let run = state.run(auth.run_id)?;
		if let Some(settling) = state.scratch_settling(auth.run_id)?
			&& settling.active(auth.generation, now)
			&& run.authority() == auth
		{
			let valid_phase = match settling.reason {
				SettlingReason::Stop => run.phase == RunPhase::Stopped,
				SettlingReason::Pause => !run.phase.has_ended(),
			};
			if valid_phase {
				return Ok(run);
			}
		}
		normal
	}

	/// Ensure explicit-stop settling authority is active for `auth` when the Worker handles
	/// `Interrupt::Stopped` or `Stall::Stop`. Returns `true` if the Worker should capture a
	/// final `Release` checkpoint, or `false` if settling is no longer active (e.g., access
	/// revoked, expired, or superseded).
	pub fn begin_stop_settling(&mut self, auth: RunAuthority, now: DateTime<Utc>) -> Result<bool> {
		if self.admit(auth, now).is_ok() {
			self.interrupt(auth, Interrupt::Stopped, now)?;
			return Ok(self
				.task(auth.task_id)?
				.is_settling_for(auth, SettlingReason::Stop, now));
		}
		let state = self.task(auth.task_id)?;
		if self.access(state.task.requester_identity_id).is_err()
			|| state.is_malware_quarantined(auth.run_id)
		{
			return Ok(false);
		}
		let run = state.run(auth.run_id)?;
		Ok(run.authority() == auth
			&& run.phase == RunPhase::Stopped
			&& state.is_settling_for(auth, SettlingReason::Stop, now))
	}

	/// Release bounded settling authority once the final checkpoint commit or failure has been
	/// recorded (ADR 0295 CK15).
	pub fn leave_settled(&mut self, auth: RunAuthority, now: DateTime<Utc>) -> Result<bool> {
		let state = self.task(auth.task_id)?;
		let run = state.run(auth.run_id)?;
		if run.authority() != auth {
			return Err(aidash_domain::Error::from(
				aidash_domain::task::run::RunRefusal::Superseded,
			)
			.into());
		}
		let has_settling = state
			.scratch_settling(auth.run_id)?
			.is_some_and(|settling| settling.generation == auth.generation);
		if !has_settling {
			// Verify authority when no settling marker exists to clear.
			self.admit_settling(auth, now)?;
			return Ok(false);
		}
		Ok(self.task_mut(auth.task_id)?.clear_settling(auth.run_id))
	}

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

	/// Change the ledger under either the active lease or bounded settling authority.
	fn change_ledger_settling<T>(
		&mut self,
		auth: RunAuthority,
		now: DateTime<Utc>,
		change: impl FnOnce(&mut CheckpointLedger) -> T,
	) -> Result<T> {
		self.admit_settling(auth, now)?;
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
		self.change_ledger_settling(auth, now, |ledger| ledger.stage(archive, deleted))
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
			self.change_ledger_settling(auth, now, |ledger| {
				let changed = ledger
					.newest()
					.is_none_or(|prev| prev.sha256 != record.sha256);
				ledger.commit(record);
				let committed = ledger.newest().cloned().unwrap_or(fallback_record);
				(changed, ledger.retained_bytes(), committed)
			})?;
		self.scratch_run(auth)?
			.checkpoint_scratch_settling(&auth, id)?;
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
		let (emit_event, failure_snapshot) = self.change_ledger_settling(auth, now, |ledger| {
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
