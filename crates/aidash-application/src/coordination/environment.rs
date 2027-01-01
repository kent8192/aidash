//! Unified Run environment state and `recovery_details` view (ADR 0295).
//!
//! Keeps one [`RunEnvironment`] per Run under context key `"environment"` for
//! Run Monitoring, resume summaries, and the `recovery_details` builtin tool,
//! while recording structured [`EnvironmentEvent`] activities in `run_activities`.

use super::*;
use aidash_domain::{
	CheckpointPolicy, CheckpointPurpose, EnvironmentEvent, ImageIdentity, OsPackageChange,
	OsPackageManager, RecoveryReport, RunEnvironment,
	run_environment::{
		CheckpointView, DiskUse, MAX_ACTIVITY_PACKAGES, RecoveryStatus, RecoveryView, SaveState,
		SaveView, StorageUse,
	},
	scratch::RestoredCheckpoint,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const ENVIRONMENT: &str = "environment";
const PACKAGE_BASELINE: &str = "pod_package_baseline";
const POD_SEEDED: &str = "pod_seeded";
/// Maximum OS package events returned inline by `recovery_details`.
pub const MAX_RECOVERY_DETAILS_PACKAGES: usize = 1_000;

/// Durable record of the Execution Pod incarnation (`pod_generation`, `pod_uid`) whose
/// initial `/work` restore has completed so repeated same-generation `ensure` calls or
/// rebinds never attempt to re-seed a populated Pod (ADR 0295 R2-H1, R3-H2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeededPod {
	pub pod_generation: u64,
	pub pod_uid: String,
	/// True while the Pod ran a command whose `/work` changes have not yet been synced
	/// back into the Worker mirror (e.g. after `FilesRefused` or an interrupted sync
	/// refusal). Prevents `sync_to_pod` from re-uploading stale Worker files on the next
	/// command even after Worker failover (ADR 0295 R3-H2).
	#[serde(default)]
	pub mirror_unsynced: bool,
	/// True while a command ran on this Pod whose post-command OS package inventory has not
	/// yet been verified and committed against the stored baseline. Prevents a subsequent
	/// mutating command from executing if pre-command package observation fails (ADR 0295 R4-M2).
	#[serde(default)]
	pub packages_pending: bool,
}

/// Durable per-Pod OS package inventory baseline persisted in `context_state`
/// atomically with `run_package_events` so Worker failovers and DB write errors
/// never drop or double-count package deltas (ADR 0295 M1, L1, R3-M4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PodPackageBaseline {
	pub pod_generation: u64,
	/// Monotonic revision incremented on every committed baseline/event update for
	/// optimistic concurrency control across retries.
	#[serde(default)]
	pub revision: u64,
	/// Idempotency key of the last committed observation so retrying after a lost DB
	/// commit reply never duplicates `run_package_events` or `RunEnvironment.os_packages`.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub last_observation_id: Option<Uuid>,
	/// Gzip-compressed, base64-encoded JSON snapshot of the Pod's package inventory.
	pub snapshot_gz_b64: String,
}

/// Structured payload returned by the `recovery_details` builtin tool for both
/// internal models and external ACP harnesses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecoveryDetails {
	pub environment: RunEnvironment,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub recovery: Option<RecoveryReport>,
	#[serde(default)]
	pub excluded: Vec<String>,
	#[serde(default)]
	pub excluded_more: u32,
	#[serde(default)]
	pub os_packages: Vec<OsPackageChange>,
	#[serde(default)]
	pub os_packages_omitted: u32,
}

impl RecoveryDetails {
	/// Replace the inline `os_packages` list with the full chronological history
	/// read from `run_package_events`, bounding output to [`MAX_RECOVERY_DETAILS_PACKAGES`].
	pub fn set_package_history(&mut self, mut history: Vec<OsPackageChange>) {
		if history.len() > MAX_RECOVERY_DETAILS_PACKAGES {
			let omitted = history.len() - MAX_RECOVERY_DETAILS_PACKAGES;
			history.drain(..omitted);
			self.os_packages_omitted = u32::try_from(omitted).unwrap_or(u32::MAX);
		} else {
			self.os_packages_omitted = 0;
		}
		self.os_packages = history;
	}

	/// Apply an already-bounded chronological slice and exact omitted count from storage.
	pub fn set_bounded_package_history(&mut self, history: Vec<OsPackageChange>, omitted: u32) {
		self.os_packages = history;
		self.os_packages_omitted = omitted;
	}
}

impl TaskState {
	pub fn environment(&self, run: RunId) -> Result<RunEnvironment> {
		Ok(self.kept(run, ENVIRONMENT)?.unwrap_or_default())
	}

	pub(crate) fn keep_environment(&mut self, run: RunId, env: &RunEnvironment) -> Result<()> {
		self.keep(run, ENVIRONMENT, env)
	}

	pub fn pod_package_baseline(&self, run: RunId) -> Result<Option<PodPackageBaseline>> {
		self.kept(run, PACKAGE_BASELINE)
	}

	pub(crate) fn keep_pod_package_baseline(
		&mut self,
		run: RunId,
		baseline: &PodPackageBaseline,
	) -> Result<()> {
		self.keep(run, PACKAGE_BASELINE, baseline)
	}

	pub fn forget_pod_package_baseline(&mut self, run: RunId) {
		if let Some(context) = self
			.contexts
			.get_mut(&run)
			.and_then(serde_json::Value::as_object_mut)
		{
			context.remove(PACKAGE_BASELINE);
		}
	}

	pub fn seeded_pod(&self, run: RunId) -> Result<Option<SeededPod>> {
		self.kept(run, POD_SEEDED)
	}

	pub fn keep_seeded_pod(&mut self, run: RunId, seeded: &SeededPod) -> Result<()> {
		self.keep(run, POD_SEEDED, seeded)
	}

	pub fn forget_seeded_pod(&mut self, run: RunId) {
		if let Some(context) = self
			.contexts
			.get_mut(&run)
			.and_then(serde_json::Value::as_object_mut)
		{
			context.remove(POD_SEEDED);
		}
	}

	/// Update a Run's kept [`RunEnvironment`] inside a transaction whose caller has
	/// already validated ownership or a matching open operation (for example delayed
	/// ACP turn completion after lease takeover, ADR 0295 R2-H4).
	pub(crate) fn update_environment<T>(
		&mut self,
		run: RunId,
		change: impl FnOnce(&mut RunEnvironment) -> T,
	) -> Result<T> {
		let mut env = self.environment(run)?;
		let out = change(&mut env);
		self.keep_environment(run, &env)?;
		Ok(out)
	}
}

impl WorkspaceState {
	fn change_environment<T>(
		&mut self,
		auth: RunAuthority,
		now: DateTime<Utc>,
		change: impl FnOnce(&mut RunEnvironment) -> T,
	) -> Result<T> {
		self.admit(auth, now)?;
		let task = self.task_mut(auth.task_id)?;
		let mut env = task.environment(auth.run_id)?;
		let out = change(&mut env);
		task.keep_environment(auth.run_id, &env)?;
		Ok(out)
	}

	/// Record the Run's pinned base image identity once (or update when replaced).
	pub fn pin_image(
		&mut self,
		auth: RunAuthority,
		reference: &str,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.admit(auth, now)?;
		self.pin_run_image(auth.task_id, auth.run_id, reference, now)
	}

	/// Record a Run's pinned base image inside an already-authorized Task transaction
	/// (for example during lease acquisition).
	pub fn pin_run_image(
		&mut self,
		task_id: TaskId,
		run_id: RunId,
		reference: &str,
		now: DateTime<Utc>,
	) -> Result<()> {
		let identity = ImageIdentity::from_reference(reference);
		let pinned = {
			let task = self.task_mut(task_id)?;
			let mut env = task.environment(run_id)?;
			if env.base_image.as_ref() == Some(&identity) {
				false
			} else {
				env.base_image = Some(identity.clone());
				task.keep_environment(run_id, &env)?;
				true
			}
		};
		if pinned {
			self.record_activity(
				task_id,
				run_id,
				EnvironmentEvent::ImagePinned { image: identity }.to_new_activity(now),
			)?;
		}
		Ok(())
	}

	/// Record a security or policy replacement of the Run's pinned base image.
	pub fn replace_image(
		&mut self,
		auth: RunAuthority,
		from_reference: &str,
		to_reference: &str,
		reason: &str,
		now: DateTime<Utc>,
	) -> Result<()> {
		let from = ImageIdentity::from_reference(from_reference);
		let to = ImageIdentity::from_reference(to_reference);
		self.change_environment(auth, now, |env| {
			env.base_image = Some(to.clone());
			env.image_replaced_at = Some(now);
		})?;
		self.record_activity(
			auth.task_id,
			auth.run_id,
			EnvironmentEvent::ImageReplaced {
				from,
				to,
				reason: reason.to_owned(),
			}
			.to_new_activity(now),
		)?;
		Ok(())
	}

	/// Record OS package changes observed in the Run's Execution Pod: updates
	/// [`RunEnvironment::os_packages`] (capped at 20 recent entries) and appends
	/// one grouped `EnvironmentEvent::PackagesChanged` activity per package manager.
	pub fn record_packages(
		&mut self,
		auth: RunAuthority,
		changes: Vec<OsPackageChange>,
		now: DateTime<Utc>,
	) -> Result<()> {
		if changes.is_empty() {
			self.admit(auth, now)?;
			return Ok(());
		}
		self.change_environment(auth, now, |env| {
			env.os_packages.record(&changes, now);
		})?;
		{
			let task = self.task_mut(auth.task_id)?;
			for item in &changes {
				task.package_events.push((auth.run_id, item.clone()));
			}
		}
		let mut by_manager: BTreeMap<OsPackageManager, Vec<OsPackageChange>> = BTreeMap::new();
		for item in changes {
			by_manager.entry(item.manager).or_default().push(item);
		}
		for (manager, mut list) in by_manager {
			let omitted = if list.len() > MAX_ACTIVITY_PACKAGES {
				let extra = list.len() - MAX_ACTIVITY_PACKAGES;
				list.truncate(MAX_ACTIVITY_PACKAGES);
				u32::try_from(extra).unwrap_or(u32::MAX)
			} else {
				0
			};
			self.record_activity(
				auth.task_id,
				auth.run_id,
				EnvironmentEvent::PackagesChanged {
					manager,
					changes: list,
					omitted,
				}
				.to_new_activity(now),
			)?;
		}
		Ok(())
	}

	/// Atomically persist the Pod's latest OS package inventory baseline together with any
	/// observed package changes and `EnvironmentEvent::PackagesChanged` activities.
	///
	/// Uses `observation_id` for idempotent retry after a lost DB commit response and
	/// `expected_revision` for optimistic concurrency control (ADR 0295 R3-M4).
	pub fn record_pod_packages(
		&mut self,
		auth: RunAuthority,
		expected_revision: Option<u64>,
		observation_id: Uuid,
		mut baseline: PodPackageBaseline,
		changes: Vec<OsPackageChange>,
		now: DateTime<Utc>,
	) -> Result<u64> {
		self.admit(auth, now)?;
		let existing = self
			.task(auth.task_id)?
			.pod_package_baseline(auth.run_id)?
			.filter(|stored| stored.pod_generation == baseline.pod_generation);
		if let Some(stored) = existing.as_ref()
			&& stored.last_observation_id == Some(observation_id)
		{
			return Ok(stored.revision);
		}
		let current_rev = existing.as_ref().map(|stored| stored.revision);
		if current_rev != expected_revision {
			return Err(Error::Conflict(
				"Pod package baseline changed concurrently".into(),
			));
		}
		let next_rev = current_rev.unwrap_or(0).saturating_add(1);
		baseline.revision = next_rev;
		baseline.last_observation_id = Some(observation_id);
		let pod_gen = baseline.pod_generation;
		let task = self.task_mut(auth.task_id)?;
		task.keep_pod_package_baseline(auth.run_id, &baseline)?;
		if let Some(mut seeded) = task.seeded_pod(auth.run_id)?
			&& seeded.pod_generation == pod_gen
			&& seeded.packages_pending
		{
			seeded.packages_pending = false;
			task.keep_seeded_pod(auth.run_id, &seeded)?;
		}
		if !changes.is_empty() {
			self.record_packages(auth, changes, now)?;
		}
		Ok(next_rev)
	}

	/// Update the Run's [`RecoveryReport`] and kept [`RunEnvironment`] when an Execution Pod
	/// is actually replaced (including mid-lease `NodeLost`/`PodDiscarded` replacement after
	/// initial restore), returning the updated report and Run role so the harness can inform
	/// the Agent on its next turn (ADR 0295 M5).
	pub fn note_pod_replaced(
		&mut self,
		auth: RunAuthority,
		reason: String,
		image_after: &str,
		now: DateTime<Utc>,
	) -> Result<(RecoveryReport, RunKind)> {
		let role = self.admit(auth, now)?.role_kind;
		let (prior_packages, image_before) = {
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
			(env.os_packages.total_changes(), img)
		};
		let task = self.task_mut(auth.task_id)?;
		let mut ledger = task.scratch_ledger(auth.run_id)?;
		let env_before = task.environment(auth.run_id)?;
		// R2-M7: Reuse an existing recovery report ONLY when it was recorded in this exact
		// execution generation with no newer checkpoint committed since; otherwise construct
		// a fresh report from the live newest checkpoint and current unsaved/failure state.
		let mut report = if ledger.recovery_generation() == Some(auth.generation)
			&& let Some(existing) = ledger.recovery()
		{
			existing.clone()
		} else {
			RecoveryReport {
				at: now,
				checkpoint: ledger.newest().map(|record| RestoredCheckpoint {
					saved_at: record.saved_at,
					purpose: record.purpose,
					through_step: record.through_step,
					excluded: record.excluded.clone(),
					excluded_more: record.excluded_more,
				}),
				last_step: ledger.newest().map_or(0, |record| record.through_step),
				fallback_used: false,
				failure: ledger.failure().map(|f| f.kind.clone()),
				unsaved_since: env_before.save.unsaved_since,
				pod_replaced: false,
				pod_replacement_reason: None,
				image_before: None,
				image_after: None,
				os_packages_changed: 0,
				rebuild_needed: false,
			}
		};
		report.at = now;
		let effective_after = if image_after.is_empty() {
			image_before.clone()
		} else {
			Some(image_after.to_owned())
		};
		report.apply_environment_facts(
			true,
			Some(reason),
			image_before,
			effective_after,
			prior_packages,
		);
		ledger.set_recovery_for_generation(report.clone(), auth.generation);
		task.keep(auth.run_id, "scratch_ledger", &ledger)?;
		let mut env = env_before;
		if !image_after.is_empty() {
			env.base_image = Some(ImageIdentity::from_reference(image_after));
		}
		env.recovery = RecoveryView::from_report(Some(&report));
		task.keep_environment(auth.run_id, &env)?;
		Ok((report, role))
	}

	/// Mirror an ACP `WorkCheckpoints` save into the unified [`RunEnvironment`] (ADR 0295 M6).
	/// Does not call `admit` so delayed completion reports for a matching open operation
	/// still commit cleanly after lease takeover (R2-H4).
	pub fn record_acp_work_saved(
		&mut self,
		auth: RunAuthority,
		saved_at: DateTime<Utc>,
		archive_bytes: u64,
		retained_bytes: u64,
		quota_bytes: u64,
		_now: DateTime<Utc>,
	) -> Result<()> {
		self.task_mut(auth.task_id)?
			.update_environment(auth.run_id, |env| {
				env.checkpoint = Some(CheckpointView {
					saved_at,
					bytes: archive_bytes,
					archive_bytes,
					purpose: CheckpointPurpose::Release,
				});
				env.storage = StorageUse {
					used_bytes: retained_bytes,
					quota_bytes,
				};
				env.save = SaveView::default();
			})
	}

	/// Mirror an ACP `WorkCheckpoints` save failure into the unified [`RunEnvironment`] (ADR 0295 M6).
	/// Does not call `admit` so delayed completion reports for a matching open operation
	/// still commit cleanly after lease takeover (R2-H4).
	pub fn record_acp_work_failed(&mut self, auth: RunAuthority, now: DateTime<Utc>) -> Result<()> {
		self.task_mut(auth.task_id)?
			.update_environment(auth.run_id, |env| {
				let since = env.save.since.unwrap_or(now);
				let unsaved = env.save.unsaved_since.unwrap_or(since);
				env.save = SaveView {
					state: SaveState::Unsaved,
					since: Some(since),
					reason: Some("storage".into()),
					unsaved_since: Some(unsaved),
				};
			})
	}

	/// Mirror an ACP `WorkCheckpoints` fallback/loss recovery into the unified [`RunEnvironment`] (ADR 0295 M6).
	pub fn record_acp_work_recovered(
		&mut self,
		auth: RunAuthority,
		restored: Option<(DateTime<Utc>, u64)>,
		retained_bytes: u64,
		quota_bytes: u64,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.task_mut(auth.task_id)?
			.update_environment(auth.run_id, |env| {
				env.checkpoint = restored.map(|(saved_at, size)| CheckpointView {
					saved_at,
					bytes: size,
					archive_bytes: size,
					purpose: CheckpointPurpose::Release,
				});
				env.storage = StorageUse {
					used_bytes: retained_bytes,
					quota_bytes,
				};
				env.save = SaveView::default();
				env.recovery = RecoveryView {
					status: if restored.is_some() {
						RecoveryStatus::Previous
					} else {
						RecoveryStatus::Lost
					},
					at: Some(now),
					gap: true,
					rebuild_needed: false,
				};
			})
	}

	/// Record sampled temporary Pod disk usage (no activity row emitted).
	pub fn record_disk_usage(
		&mut self,
		auth: RunAuthority,
		used_bytes: u64,
		root_bytes: u64,
		limit_bytes: u64,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.change_environment(auth, now, |env| {
			env.temporary_disk = Some(DiskUse {
				used_bytes,
				root_bytes,
				limit_bytes,
				measured_at: now,
			});
		})
	}

	/// Mark the earliest timestamp when `/work` diverged from the newest committed
	/// checkpoint (used by Monitoring to tell users how much work is unsaved).
	pub fn note_unsaved_change(&mut self, auth: RunAuthority, now: DateTime<Utc>) -> Result<()> {
		self.note_unsaved_change_at(auth, now, now)
	}

	/// Same as [`Self::note_unsaved_change`], preserving the original `observed_at`
	/// timestamp across retries after transient DB errors (ADR 0295 R2-M8).
	pub fn note_unsaved_change_at(
		&mut self,
		auth: RunAuthority,
		observed_at: DateTime<Utc>,
		now: DateTime<Utc>,
	) -> Result<()> {
		self.change_environment(auth, now, |env| {
			if env.save.unsaved_since.is_none() {
				env.save.unsaved_since = Some(observed_at);
			}
		})
	}

	/// Build the structured response for the `recovery_details` builtin tool using the
	/// default checkpoint quota.
	pub fn recovery_details(
		&self,
		auth: RunAuthority,
		now: DateTime<Utc>,
	) -> Result<RecoveryDetails> {
		self.recovery_details_with_quota(auth, CheckpointPolicy::default().quota_bytes, now)
	}

	/// Build the structured response for the `recovery_details` builtin tool using the
	/// Deployment's configured `quota_bytes` (ADR 0295 R2-L1).
	pub fn recovery_details_with_quota(
		&self,
		auth: RunAuthority,
		quota_bytes: u64,
		now: DateTime<Utc>,
	) -> Result<RecoveryDetails> {
		self.admit(auth, now)?;
		let task = self.task(auth.task_id)?;
		let mut environment = task.environment(auth.run_id)?;
		let ledger = task.scratch_ledger(auth.run_id)?;
		if environment.base_image.is_none()
			&& let Some(image) = task.kept::<String>(auth.run_id, "execution_image")?
		{
			environment.base_image = Some(ImageIdentity::from_reference(&image));
		}
		if environment.storage.used_bytes == 0 && ledger.retained_bytes() > 0 {
			environment.storage.used_bytes = ledger.retained_bytes();
		}
		environment.storage.quota_bytes = quota_bytes;
		if environment.save.state == SaveState::Saved
			&& let Some(failure) = ledger.failure()
		{
			environment.save =
				SaveView::from_failure(Some(failure), environment.save.unsaved_since);
		}
		if environment.recovery.status == RecoveryStatus::None
			&& let Some(report) = ledger.recovery()
		{
			environment.recovery = RecoveryView::from_report(Some(report));
		}
		let recovery = ledger.recovery().cloned();
		let (excluded, excluded_more) = if let Some(copy) = ledger.newest() {
			(copy.excluded.clone(), copy.excluded_more)
		} else if let Some(copy) = recovery.as_ref().and_then(|r| r.checkpoint.as_ref()) {
			(copy.excluded.clone(), copy.excluded_more)
		} else {
			(Vec::new(), 0)
		};
		let os_packages = environment.os_packages.recent.clone();
		Ok(RecoveryDetails {
			environment,
			recovery,
			excluded,
			excluded_more,
			os_packages,
			os_packages_omitted: 0,
		})
	}
}
