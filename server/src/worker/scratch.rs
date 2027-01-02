//! RunScratch owns generation-specific mounts, measured archives and fencing.
//! File tools only see the live volume, never a checkpoint or its parent.
use crate::Store;
use crate::store::execution_pods::RestoredSeedSource;
use aidash_application::{Error, OutsideTx, Result, ports::tools::SessionScope};
use aidash_domain::{
	CheckpointPolicy, CheckpointPurpose, CheckpointRecord, ExecutionGeneration, ForbiddenReason,
	RunAuthority, RunId, RunPodState, ScratchSpace,
};
use aidash_harness::recovery::{SaveError, ScratchStorage};
use aidash_integrations::{
	runner::{PodLease, RunnerRefusal, ScratchArchiveReadOptions},
	scratch::{RunScratch, SpoolPath},
};
use aidash_runner_protocol::{ExecutionPodErrorCode, FileWriteRequest};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use cap_std::{
	ambient_authority,
	fs::{Dir, OpenOptions},
};
use std::{
	collections::{BTreeSet, HashMap},
	io::{self, Read, Write},
	num::NonZeroU64,
	path::{Path, PathBuf},
	sync::{Arc, Mutex, OnceLock},
	time::{Duration, Instant},
};
use uuid::Uuid;

#[derive(Clone, Debug)]
struct PodAuthority {
	pod_generation: NonZeroU64,
	/// True only after `sync_from_pod` has brought the Worker's local mirror in sync
	/// with the Pod after the latest command settled (ADR 0295 R2-H2, R3-H2).
	worker_synced: bool,
	/// Latest `Periodic` checkpoint committed directly from the Pod while the Worker's
	/// local mirror (`live/<gen>`) stayed behind (`overlay_live = false`). Triggers a
	/// verified mirror remount if the Pod dies before `sync_from_pod` (ADR 0295 R3-H1).
	periodic_ahead: Option<CheckpointRecord>,
}

type RunLeaseKey = (RunId, ExecutionGeneration);

/// Runs whose Execution Pod currently holds authoritative `/work` state (`.git`, modes,
/// symlinks, mid-command writes) mapped to the exact `pod_generation` running the command.
fn pod_authoritative() -> &'static Mutex<HashMap<RunLeaseKey, PodAuthority>> {
	static MAP: OnceLock<Mutex<HashMap<RunLeaseKey, PodAuthority>>> = OnceLock::new();
	MAP.get_or_init(Mutex::default)
}

/// Paths modified locally by Agent file tools (`file_write`) in this execution generation
/// since the last settled Pod sync so `sync_to_pod` on an unsynced Pod uploads ONLY those
/// Agent edits without resurrecting files deleted inside the Pod (ADR 0295 R3-H2).
fn agent_dirty_paths() -> &'static Mutex<HashMap<RunLeaseKey, BTreeSet<String>>> {
	static MAP: OnceLock<Mutex<HashMap<RunLeaseKey, BTreeSet<String>>>> = OnceLock::new();
	MAP.get_or_init(Mutex::default)
}

/// Mid-lease checkpoint remounts performed after Pod death (`ended_the_pod` / `NodeLost`)
/// awaiting atomic `finalize_pod_seed` on the replacement Pod (ADR 0295 R3-H1).
fn mid_lease_restores() -> &'static Mutex<HashMap<RunLeaseKey, RestoredSeedSource>> {
	static MAP: OnceLock<Mutex<HashMap<RunLeaseKey, RestoredSeedSource>>> = OnceLock::new();
	MAP.get_or_init(Mutex::default)
}

type MountedRestore = (ExecutionGeneration, u64, CheckpointPurpose);

/// Minimal metadata for a `Periodic` checkpoint mounted at the start of a lease
/// (`ScratchStorage::mount`), keyed by `RunId` so each new generation overwrites the previous
/// one without accumulating entries across finished leases (ADR 0295 H-R3-02, L-R4-01).
fn mounted_restores() -> &'static Mutex<HashMap<RunId, MountedRestore>> {
	static MAP: OnceLock<Mutex<HashMap<RunId, MountedRestore>>> = OnceLock::new();
	MAP.get_or_init(Mutex::default)
}

fn peek_mounted_restore(auth: RunAuthority) -> Option<(u64, CheckpointPurpose)> {
	mounted_restores()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.get(&auth.run_id)
		.filter(|(generation, _, _)| *generation == auth.generation)
		.map(|&(_, step, purpose)| (step, purpose))
}

fn clear_mounted_restore(auth: RunAuthority) {
	let mut map = mounted_restores().lock().unwrap_or_else(|e| e.into_inner());
	if map
		.get(&auth.run_id)
		.is_some_and(|(generation, _, _)| *generation <= auth.generation)
	{
		map.remove(&auth.run_id);
	}
}

type MergedDirtyRecord = (NonZeroU64, Uuid);

/// Checkpoints produced by `checkpoint_from_pod_merging_dirty` where unflushed Agent edits
/// were merged locally over a suspended/non-writable Pod archive, so that Pod incarnation is
/// diverged from the checkpoint and MUST transition to `Releasing` atomically when that exact
/// checkpoint `record.id` commits rather than staying `Idle` for reuse (ADR 0295 R5-H1, R6-M1).
fn merged_dirty_checkpoints() -> &'static Mutex<HashMap<RunLeaseKey, MergedDirtyRecord>> {
	static MAP: OnceLock<Mutex<HashMap<RunLeaseKey, MergedDirtyRecord>>> = OnceLock::new();
	MAP.get_or_init(Mutex::default)
}

fn mark_merged_dirty_checkpoint(auth: RunAuthority, pod_generation: NonZeroU64, record_id: Uuid) {
	merged_dirty_checkpoints()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.insert((auth.run_id, auth.generation), (pod_generation, record_id));
}

pub(crate) fn peek_merged_dirty_pod(
	run_id: RunId,
	generation: ExecutionGeneration,
) -> Option<(NonZeroU64, Uuid)> {
	merged_dirty_checkpoints()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.get(&(run_id, generation))
		.copied()
}

pub(crate) fn clear_released_merged_pod(
	run_id: RunId,
	generation: ExecutionGeneration,
	pod_generation: NonZeroU64,
) {
	let key = (run_id, generation);
	merged_dirty_checkpoints()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.remove(&key);
	let mut auth_map = pod_authoritative()
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	let should_clear = auth_map
		.get(&key)
		.is_some_and(|entry| entry.pod_generation == pod_generation);
	if should_clear {
		auth_map.remove(&key);
		drop(auth_map);
		agent_dirty_paths()
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.remove(&key);
	}
}

pub(super) fn mark_pod_authoritative(auth: RunAuthority, pod_generation: NonZeroU64) {
	let key = (auth.run_id, auth.generation);
	let mut map = pod_authoritative()
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	match map.get_mut(&key) {
		Some(existing) if existing.pod_generation == pod_generation => {
			existing.worker_synced = false;
		}
		_ => {
			map.insert(
				key,
				PodAuthority {
					pod_generation,
					worker_synced: false,
					periodic_ahead: None,
				},
			);
		}
	}
	drop(map);
	agent_dirty_paths()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.remove(&key);
}

pub(super) fn note_periodic_ahead(
	auth: RunAuthority,
	pod_generation: NonZeroU64,
	record: CheckpointRecord,
) {
	let key = (auth.run_id, auth.generation);
	let mut map = pod_authoritative()
		.lock()
		.unwrap_or_else(|e| e.into_inner());
	match map.get_mut(&key) {
		Some(existing) if existing.pod_generation == pod_generation => {
			existing.periodic_ahead = Some(record);
		}
		_ => {
			map.insert(
				key,
				PodAuthority {
					pod_generation,
					worker_synced: false,
					periodic_ahead: Some(record),
				},
			);
		}
	}
}

pub(super) fn mark_pod_worker_synced(auth: RunAuthority, pod_generation: NonZeroU64) {
	let key = (auth.run_id, auth.generation);
	pod_authoritative()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.insert(
			key,
			PodAuthority {
				pod_generation,
				worker_synced: true,
				periodic_ahead: None,
			},
		);
	agent_dirty_paths()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.remove(&key);
	mid_lease_restores()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.remove(&key);
	clear_mounted_restore(auth);
	merged_dirty_checkpoints()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.remove(&key);
}

pub(super) fn clear_pod_authoritative_only(auth: RunAuthority) {
	let key = (auth.run_id, auth.generation);
	pod_authoritative()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.remove(&key);
}

pub(super) fn reset_all_pod_tracking(auth: RunAuthority) {
	// Prune both the current generation and any stale older generations of this Run so
	// long-lived Runs never accumulate per-lease tracking entries (ADR 0295 L-R4-01).
	let keep = |(run_id, generation): &(RunId, ExecutionGeneration)| {
		*run_id != auth.run_id || *generation > auth.generation
	};
	pod_authoritative()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.retain(|k, _| keep(k));
	agent_dirty_paths()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.retain(|k, _| keep(k));
	mid_lease_restores()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.retain(|k, _| keep(k));
	clear_mounted_restore(auth);
	merged_dirty_checkpoints()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.retain(|k, _| keep(k));
}

fn remove_agent_dirty_path(auth: RunAuthority, path: &str) {
	if let Some(paths) = agent_dirty_paths()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.get_mut(&(auth.run_id, auth.generation))
	{
		paths.remove(path);
	}
}

fn authoritative_pod(auth: RunAuthority) -> Option<PodAuthority> {
	pod_authoritative()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.get(&(auth.run_id, auth.generation))
		.cloned()
}

/// Returns `Some(true)` if in-memory authority knows `pod_generation` has unsynced changes,
/// `Some(false)` if in-memory authority knows `pod_generation` is synced, or `None` if this
/// Worker has not yet run a command on `pod_generation` (caller falls back to durable DB flag).
pub(super) fn in_memory_pod_unsynced(
	auth: RunAuthority,
	pod_generation: NonZeroU64,
) -> Option<bool> {
	authoritative_pod(auth)
		.filter(|entry| entry.pod_generation == pod_generation)
		.map(|entry| !entry.worker_synced)
}

/// Return paths written locally by Agent file tools since the last settled Pod sync (R3-H2).
pub(super) fn pending_agent_dirty_paths(auth: RunAuthority) -> BTreeSet<String> {
	agent_dirty_paths()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.get(&(auth.run_id, auth.generation))
		.cloned()
		.unwrap_or_default()
}

pub(super) fn peek_mid_lease_restore(auth: RunAuthority) -> Option<RestoredSeedSource> {
	mid_lease_restores()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.get(&(auth.run_id, auth.generation))
		.cloned()
}

pub(super) fn clear_mid_lease_restore(auth: RunAuthority) {
	mid_lease_restores()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.remove(&(auth.run_id, auth.generation));
}

/// Refresh the Worker's local mirror (`live/<gen>`) from the newest verified checkpoint in
/// `scratch_ledger` when an Execution Pod dies mid-lease with uncommitted mirror lag (such as
/// a committed `Periodic` checkpoint or unsynced Pod deletions, ADR 0295 R3-H1).
///
/// Always clears `pod_authoritative` for `dead_pod_generation` so subsequent local checkpoints
/// or replacement Pod seeds never attempt to read the dead Pod or upload stale files.
pub(super) async fn refresh_mirror_on_pod_loss(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	dead_pod_generation: NonZeroU64,
) -> Result<Option<RestoredSeedSource>> {
	let key = (auth.run_id, auth.generation);
	let Some(authority) = authoritative_pod(auth) else {
		return Ok(peek_mid_lease_restore(auth));
	};
	if authority.pod_generation > dead_pod_generation {
		return Ok(peek_mid_lease_restore(auth));
	}
	let needs_remount = authority.periodic_ahead.is_some() || !authority.worker_synced;
	let mut restored_source = None;
	if needs_remount {
		let ledger = store
			.read_task(
				outside,
				auth.workspace_id,
				auth.task_id,
				move |state, now| {
					state.admit(auth, now)?;
					state.task(auth.task_id)?.scratch_ledger(auth.run_id)
				},
			)
			.await?;
		let scratch_store = storage(store)?;
		if !ledger.records().is_empty() {
			let mut chosen = None;
			for record in ledger.records() {
				if scratch_store.verify(outside, auth, record).await? {
					chosen = Some(record.clone());
					break;
				}
			}
			let fallback_used = chosen.as_ref().map(|r| r.id) != ledger.newest().map(|r| r.id);
			scratch_store
				.remount_from_checkpoint(outside, auth, chosen.as_ref())
				.await?;
			let restored_step = chosen.as_ref().map_or(0, |r| r.through_step);
			let intact_id = chosen.as_ref().map(|r| r.id);
			let last_step = ledger.newest().map_or(0, |r| r.through_step);
			store
				.transact_task(
					outside,
					auth.workspace_id,
					auth.task_id,
					move |state, now| {
						state.admit(auth, now)?;
						if fallback_used {
							let _ = state.recover_scratch(auth, intact_id, last_step, now)?;
						}
						aidash_harness::acp::cap_synced_turns(state, auth, restored_step, now)?;
						Ok(())
					},
				)
				.await?;
			let source = RestoredSeedSource {
				record: chosen,
				fallback_used,
			};
			mid_lease_restores()
				.lock()
				.unwrap_or_else(|e| e.into_inner())
				.insert(key, source.clone());
			restored_source = Some(source);
		} else {
			// H-R2-03: Even when no prior checkpoint exists, losing an unsynced Pod means the
			// Worker mirror reflects step 0 (not the lost turn/command). Record `record: None`
			// so a subsequent Release checkpoint never advances `through_step` past 0.
			scratch_store
				.remount_from_checkpoint(outside, auth, None)
				.await?;
			store
				.transact_task(
					outside,
					auth.workspace_id,
					auth.task_id,
					move |state, now| aidash_harness::acp::cap_synced_turns(state, auth, 0, now),
				)
				.await?;
			let source = RestoredSeedSource {
				record: None,
				fallback_used: false,
			};
			mid_lease_restores()
				.lock()
				.unwrap_or_else(|e| e.into_inner())
				.insert(key, source.clone());
			restored_source = Some(source);
		}
	}
	pod_authoritative()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.remove(&key);
	agent_dirty_paths()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.remove(&key);
	merged_dirty_checkpoints()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.remove(&key);
	// Clear stale durable flags on the dead Pod generation so subsequent local checkpoints
	// do not re-hydrate authority for a Pod that is already Releasing/Gone (R4-H2/R4-H3).
	let _ = store
		.set_seeded_pod_flags(outside, auth, dead_pod_generation, Some(false), Some(false))
		.await;
	Ok(restored_source.or_else(|| peek_mid_lease_restore(auth)))
}

/// Before seeding a replacement/unseeded Pod (`pod_generation`), ensure the Worker mirror is
/// caught up if an older Pod incarnation died after committing a `Periodic` checkpoint or
/// while unsynced (ADR 0295 R3-H1).
pub(super) async fn prepare_mirror_for_initial_seed(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	new_pod_generation: NonZeroU64,
) -> Result<Option<RestoredSeedSource>> {
	if let Some(prev) = new_pod_generation
		.get()
		.checked_sub(1)
		.and_then(NonZeroU64::new)
		&& authoritative_pod(auth).is_some_and(|a| a.pod_generation <= prev)
	{
		return refresh_mirror_on_pod_loss(store, outside, auth, prev).await;
	}
	Ok(peek_mid_lease_restore(auth))
}

/// Throttle Pod temporary-disk sampling to at most once every 60 seconds per Run (ADR 0295 UI5).
fn disk_sample_times() -> &'static Mutex<HashMap<RunId, Instant>> {
	static TIMES: OnceLock<Mutex<HashMap<RunId, Instant>>> = OnceLock::new();
	TIMES.get_or_init(Mutex::default)
}

const DISK_SAMPLE_INTERVAL: Duration = Duration::from_secs(60);

/// A file for what does not stay in memory. It has no name, and is gone when it is closed. It lies
/// on the disk of the Scratch Spaces, because a Worker may write nowhere else.
pub(super) fn spool() -> io::Result<std::fs::File> {
	let dir = ["AIDASH_SCRATCH_DIR", "AIDASH_WORKER_SPOOL_DIR"]
		.into_iter()
		.find_map(std::env::var_os)
		.map_or_else(std::env::temp_dir, PathBuf::from);
	tempfile::tempfile_in(dir)
}

pub(super) fn checkpoint_interval() -> Result<Duration> {
	match std::env::var("AIDASH_CHECKPOINT_INTERVAL_SECONDS") {
		Ok(value) => value
			.parse::<u64>()
			.ok()
			.map(Duration::from_secs)
			.filter(|interval| {
				*interval >= CheckpointPolicy::MIN_INTERVAL
					&& *interval <= CheckpointPolicy::MAX_INTERVAL
			})
			.ok_or_else(|| {
				Error::Invalid(format!(
					"AIDASH_CHECKPOINT_INTERVAL_SECONDS must be an integer from {} to {}",
					CheckpointPolicy::MIN_INTERVAL.as_secs(),
					CheckpointPolicy::MAX_INTERVAL.as_secs()
				))
			}),
		Err(std::env::VarError::NotPresent) => Ok(CheckpointPolicy::default().interval),
		Err(error) => Err(Error::Invalid(error.to_string())),
	}
}

pub(crate) fn checkpoint_quota() -> Result<u64> {
	match std::env::var("AIDASH_CHECKPOINT_QUOTA_BYTES") {
		Ok(value) => value
			.parse::<u64>()
			.ok()
			.filter(|bytes| *bytes >= CheckpointPolicy::MIN_QUOTA_BYTES)
			.ok_or_else(|| {
				Error::Invalid(format!(
					"AIDASH_CHECKPOINT_QUOTA_BYTES must be an integer of at least {}",
					CheckpointPolicy::MIN_QUOTA_BYTES
				))
			}),
		Err(std::env::VarError::NotPresent) => Ok(CheckpointPolicy::default().quota_bytes),
		Err(error) => Err(Error::Invalid(error.to_string())),
	}
}

fn storage(store: &Store) -> Result<RunScratch<Store>> {
	let quota_bytes = checkpoint_quota()?;
	#[cfg(test)]
	if let Some(root) = &store.test_root {
		return Ok(RunScratch::new(
			Arc::new(store.clone()),
			root.path().join("scratch"),
			store.blobs.clone(),
			quota_bytes,
		));
	}
	let root = std::env::var_os("AIDASH_SCRATCH_DIR")
		.map(PathBuf::from)
		.unwrap_or_else(|| {
			std::env::var_os("AIDASH_WORKER_SPOOL_DIR")
				.map(PathBuf::from)
				.unwrap_or_else(std::env::temp_dir)
				.join("aidash-workspace-scratch")
		});
	Ok(RunScratch::new(
		Arc::new(store.clone()),
		root,
		store.blobs.clone(),
		quota_bytes,
	))
}

pub(super) async fn pack_live_for_pod(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	max_bytes: u64,
) -> std::result::Result<Option<SpoolPath>, SaveError> {
	storage(store)?
		.pack_live_for_pod(outside, auth, max_bytes)
		.await
}

pub(super) async fn prepare_pod_sync_spool(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
) -> Result<SpoolPath> {
	storage(store)?.prepare_pod_sync_spool(outside, auth).await
}

pub(super) async fn replace_live_from_archive(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	archive: SpoolPath,
	expected_sha256: String,
	max_bytes: u64,
) -> Result<()> {
	storage(store)?
		.replace_live_from_archive(outside, auth, archive, expected_sha256, max_bytes)
		.await
}

/// Sample `/work` + writable rootfs usage from a running Execution Pod (at most once per 60 s)
/// and persist it into `RunEnvironment.temporary_disk` for Run Monitoring (ADR 0295 UI5).
pub(super) async fn sample_pod_disk_usage(
	store: &Store,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	lease: &PodLease,
	auth: RunAuthority,
) {
	{
		let times = disk_sample_times()
			.lock()
			.unwrap_or_else(|e| e.into_inner());
		if times
			.get(&auth.run_id)
			.is_some_and(|last| last.elapsed() < DISK_SAMPLE_INTERVAL)
		{
			return;
		}
	}
	let usage = match runner
		.http
		.pod(lease)
		.scratch_usage(outside, auth.run_id.get())
		.await
	{
		Ok(usage) => usage,
		Err(error) => {
			if !RunnerRefusal::of(&error)
				.is_some_and(|r| r.code == ExecutionPodErrorCode::RouteNotFound)
			{
				tracing::debug!(run_id = %auth.run_id, %error, "failed to sample Pod disk usage");
			}
			return;
		}
	};
	disk_sample_times()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.insert(auth.run_id, Instant::now());
	let used_bytes = usage.bytes.saturating_add(usage.root_bytes);
	let root_bytes = usage.root_bytes;
	let limit_bytes = lease.capacity.storage_bytes;
	if let Err(error) = store
		.transact_task(
			outside,
			auth.workspace_id,
			auth.task_id,
			move |state, now| {
				state.record_disk_usage(auth, used_bytes, root_bytes, limit_bytes, now)
			},
		)
		.await
	{
		tracing::debug!(run_id = %auth.run_id, %error, "could not persist sampled Pod disk usage");
	}
}

/// Capture a verified Scratch checkpoint directly from the Run's Execution Pod and publish it
/// through [`RunScratch`] into [`BlobStore`] (ADR 0295 S3).
#[allow(clippy::too_many_arguments)]
pub(super) async fn checkpoint_from_pod(
	store: &Store,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	lease: &PodLease,
	auth: RunAuthority,
	through_step: u64,
	purpose: CheckpointPurpose,
	options: ScratchArchiveReadOptions,
	overlay_live: bool,
) -> std::result::Result<CheckpointRecord, SaveError> {
	let quota_bytes = checkpoint_quota()?;
	let scratch_store = storage(store)?;
	let spool = scratch_store
		.prepare_pod_archive_spool(outside, auth)
		.await?;
	let downloaded = match runner
		.http
		.pod(lease)
		.scratch_archive_read_with_options(outside, quota_bytes, options, spool.path())
		.await
	{
		Ok(downloaded) => downloaded,
		Err(error) => {
			drop(spool);
			if let Some(kind) =
				RunnerRefusal::of(&error).and_then(RunnerRefusal::scratch_save_failure)
			{
				return Err(SaveError::Refused(kind));
			}
			return Err(SaveError::Failed(error));
		}
	};
	let record = scratch_store
		.publish_pod_archive(outside, auth, through_step, purpose, spool, downloaded)
		.await?;
	if overlay_live {
		let skip = pending_agent_dirty_paths(auth);
		if let Err(error) = scratch_store
			.overlay_archive_into_live(outside, auth, &record, skip)
			.await
		{
			tracing::warn!(
				run_id = %auth.run_id,
				%error,
				"failed to overlay verified Pod archive onto Worker mirror"
			);
		}
	}
	sample_pod_disk_usage(store, outside, runner, lease, auth).await;
	Ok(record)
}

/// Target Execution Pod resolved for a checkpoint read (or flush-then-read) under `auth`.
struct CheckpointPodTarget {
	runner: crate::registry::Runner,
	primary: PodLease,
	fallback: Option<PodLease>,
	pod_generation: NonZeroU64,
	/// `true` only when the Pod is actively `Running` and confirmed bound to `auth.generation`
	/// (never write via `file_write` to an `Idle`/suspended Pod or an older generation's Pod).
	can_write: bool,
}

async fn read_archive_with_fallback(
	outside: &mut OutsideTx,
	target: &CheckpointPodTarget,
	quota_bytes: u64,
	options: ScratchArchiveReadOptions,
	dest: &Path,
) -> Result<aidash_integrations::runner::DownloadedArchive> {
	let primary = target
		.runner
		.http
		.pod(&target.primary)
		.scratch_archive_read_with_options(outside, quota_bytes, options.clone(), dest)
		.await;
	match primary {
		Ok(downloaded) => Ok(downloaded),
		Err(ref err)
			if RunnerRefusal::of(err)
				.is_some_and(|r| r.code == ExecutionPodErrorCode::StaleGeneration)
				&& target.fallback.is_some() =>
		{
			let fallback = target.fallback.as_ref().expect("checked is_some");
			target
				.runner
				.http
				.pod(fallback)
				.scratch_archive_read_with_options(outside, quota_bytes, options, dest)
				.await
		}
		Err(err) => Err(err),
	}
}

/// Capture from a suspended or prior-generation `Idle` Execution Pod and merge pending local
/// Agent edits (`dirty_paths`) into the canonical archive before publishing so neither Pod
/// deletions nor Agent file edits are lost (ADR 0295 R4-H2, R5-H1, R5-H3).
#[allow(clippy::too_many_arguments)]
async fn checkpoint_from_pod_merging_dirty(
	store: &Store,
	outside: &mut OutsideTx,
	target: &CheckpointPodTarget,
	auth: RunAuthority,
	through_step: u64,
	purpose: CheckpointPurpose,
	dirty_paths: BTreeSet<String>,
) -> std::result::Result<CheckpointRecord, SaveError> {
	let quota_bytes = checkpoint_quota()?;
	let scratch_store = storage(store)?;
	let rules_modified = dirty_paths.contains(aidash_scratch_archive::RULES_FILE);
	// R5-H3, R7-H1 & R8-H1: Always try an unfiltered Pod archive FIRST before releasing the
	// diverged Pod so Pod-only checkpoint-excluded working files (such as `node_modules/kept.js`
	// after Worker failover) are captured into `live/<gen>` alongside local edits (CK5).
	// - When `.archiveignore` changed (`rules_modified`), unfiltered read is mandatory: propagate
	//   typed permanent refusals as `SaveError::Refused` (R6-M2 / CK26) and never fall back.
	// - On `CheckpointPurpose::Step`, NEVER fall back to a filtered archive and release the Pod
	//   when the unfiltered working tree cannot be captured (e.g. FIFO in an excluded dir), so
	//   Pod-only excluded files stay alive on the Pod during the lease (R8-H1).
	// - On `CheckpointPurpose::Release` (lease ending while Pod is suspended) with unchanged
	//   rules, fall back to a filtered archive ONLY on a permanent refusal so non-excluded work
	//   still checkpoints cleanly before lease end; propagate transient errors so retries capture
	//   the unfiltered tree.
	let raw_spool = scratch_store
		.prepare_pod_archive_spool(outside, auth)
		.await?;
	let raw_quota = target.primary.capacity.storage_bytes.max(quota_bytes);
	let raw_options = ScratchArchiveReadOptions {
		unfiltered: true,
		..ScratchArchiveReadOptions::default()
	};
	let (spool, downloaded, source_unfiltered) =
		match read_archive_with_fallback(outside, target, raw_quota, raw_options, raw_spool.path())
			.await
		{
			Ok(downloaded) => (raw_spool, downloaded, true),
			Err(raw_error) => {
				drop(raw_spool);
				let refusal = RunnerRefusal::of(&raw_error);
				let refusal_kind = refusal.and_then(RunnerRefusal::scratch_save_failure);
				let allow_filtered_fallback = purpose == CheckpointPurpose::Release
					&& !rules_modified
					&& refusal_kind
						.as_ref()
						.is_some_and(|kind| !kind.is_transient());
				if !allow_filtered_fallback {
					if let Some(kind) = refusal_kind {
						return Err(SaveError::Refused(kind));
					}
					if rules_modified {
						return Err(SaveError::Failed(Error::Unavailable(format!(
							"Cannot apply updated .archiveignore while Execution Pod is suspended: {raw_error}"
						))));
					}
					return Err(SaveError::Failed(raw_error));
				}
				let filtered_spool = scratch_store
					.prepare_pod_archive_spool(outside, auth)
					.await?;
				match read_archive_with_fallback(
					outside,
					target,
					quota_bytes,
					ScratchArchiveReadOptions::default(),
					filtered_spool.path(),
				)
				.await
				{
					Ok(downloaded) => (filtered_spool, downloaded, false),
					Err(error) => {
						drop(filtered_spool);
						if let Some(kind) =
							RunnerRefusal::of(&error).and_then(RunnerRefusal::scratch_save_failure)
						{
							return Err(SaveError::Refused(kind));
						}
						return Err(SaveError::Failed(error));
					}
				}
			}
		};
	// R6-H1 & R6-H2: `publish_pod_archive_merging_dirty` atomically updates `live/<gen>` with
	// the unfiltered merged tree (preserving Pod-only excluded files when `source_unfiltered`,
	// Worker-side excluded files like `env/input.txt`, and propagating any mirror-swap failure
	// before returning `Ok(record)`).
	let record = scratch_store
		.publish_pod_archive_merging_dirty(
			outside,
			auth,
			through_step,
			purpose,
			spool,
			downloaded,
			dirty_paths,
			source_unfiltered,
		)
		.await?;
	// R6-M1: Sample disk usage BEFORE recording `merged_dirty_checkpoints` and match strictly on
	// `record.id` in `prepare_pod_leaves` so a disk-usage transaction can never trigger early Pod
	// release before `record` itself commits.
	sample_pod_disk_usage(store, outside, &target.runner, &target.primary, auth).await;
	mark_merged_dirty_checkpoint(auth, target.pod_generation, record.id);
	Ok(record)
}

#[allow(clippy::too_many_arguments)]
async fn checkpoint_from_pod_target(
	store: &Store,
	outside: &mut OutsideTx,
	target: &CheckpointPodTarget,
	auth: RunAuthority,
	through_step: u64,
	purpose: CheckpointPurpose,
	options: ScratchArchiveReadOptions,
	overlay_live: bool,
) -> std::result::Result<CheckpointRecord, SaveError> {
	let quota_bytes = checkpoint_quota()?;
	let scratch_store = storage(store)?;
	let spool = scratch_store
		.prepare_pod_archive_spool(outside, auth)
		.await?;
	let downloaded =
		match read_archive_with_fallback(outside, target, quota_bytes, options, spool.path()).await
		{
			Ok(downloaded) => downloaded,
			Err(error) => {
				drop(spool);
				if let Some(kind) =
					RunnerRefusal::of(&error).and_then(RunnerRefusal::scratch_save_failure)
				{
					return Err(SaveError::Refused(kind));
				}
				return Err(SaveError::Failed(error));
			}
		};
	let record = scratch_store
		.publish_pod_archive(outside, auth, through_step, purpose, spool, downloaded)
		.await?;
	if overlay_live {
		let skip = pending_agent_dirty_paths(auth);
		if let Err(error) = scratch_store
			.overlay_archive_into_live(outside, auth, &record, skip)
			.await
		{
			tracing::warn!(
				run_id = %auth.run_id,
				%error,
				"failed to overlay verified Pod archive onto Worker mirror"
			);
		}
	}
	sample_pod_disk_usage(store, outside, &target.runner, &target.primary, auth).await;
	Ok(record)
}

/// Push pending local Agent edits (`agent_dirty_paths`) onto a Running Execution Pod before
/// taking a Step checkpoint. Returns `Ok(true)` if all dirty files were flushed to the Pod, or
/// `Ok(false)` if the Pod is suspended / oversized / lacks `file_write` so the caller should
/// merge the remaining dirty files locally into the checkpoint archive (ADR 0295 R4-H2).
async fn try_flush_dirty_paths_to_pod(
	store: &Store,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	lease: &PodLease,
	auth: RunAuthority,
) -> std::result::Result<bool, SaveError> {
	const CHUNK_BYTES: usize = 1024 * 1024;
	const MAX_FILE_BYTES: usize = 64 * 1024 * 1024;

	let dirty = pending_agent_dirty_paths(auth);
	if dirty.is_empty() {
		return Ok(true);
	}
	let run = auth.run_id.to_string();
	for path in dirty {
		let path_read = path.clone();
		let loaded = in_volume(store, outside, auth, move |root| {
			let (dir, name) = match target(root, &path_read, false) {
				Ok(found) => found,
				Err(Error::NotFound(_)) => return Ok(None),
				Err(err) => return Err(err),
			};
			let meta = match dir.symlink_metadata(name) {
				Ok(meta) => meta,
				Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
				Err(err) => return Err(file_error(err)),
			};
			if !meta.is_file() {
				return Ok(None);
			}
			#[cfg(unix)]
			let mode = {
				use cap_std::fs::MetadataExt;
				meta.mode() & 0o777
			};
			#[cfg(not(unix))]
			let mode = 0o644u32;
			let bytes = read_regular(dir, name)?;
			Ok(Some((bytes, mode)))
		})
		.await
		.map_err(SaveError::Failed)?;
		let Some((bytes, mode)) = loaded else {
			remove_agent_dirty_path(auth, &path);
			continue;
		};
		if bytes.len() > MAX_FILE_BYTES {
			return Ok(false);
		}
		let mut offset = 0usize;
		loop {
			let end = (offset + CHUNK_BYTES).min(bytes.len());
			let final_chunk = end == bytes.len();
			match runner
				.http
				.pod(lease)
				.file_write(
					outside,
					&FileWriteRequest {
						scratch_space_id: run.clone(),
						run_id: run.clone(),
						path: path.clone(),
						data: STANDARD.encode(&bytes[offset..end]),
						offset: offset as u64,
						final_chunk,
						mode: Some(mode & 0o777),
					},
				)
				.await
			{
				Ok(written) if written.size == end as u64 => {}
				Ok(_) => {
					return Err(SaveError::Failed(Error::Conflict(
						"Incomplete Agent edit sync to Pod".into(),
					)));
				}
				Err(error)
					if RunnerRefusal::of(&error).is_some_and(|r| {
						matches!(
							r.code,
							ExecutionPodErrorCode::PodSuspended
								| ExecutionPodErrorCode::RouteNotFound
						)
					}) =>
				{
					return Ok(false);
				}
				Err(error) => return Err(SaveError::Failed(error)),
			}
			if final_chunk {
				break;
			}
			offset = end;
		}
		remove_agent_dirty_path(auth, &path);
	}
	Ok(true)
}

/// Hydrate in-memory `pod_authoritative` from durable `pod_seeded.mirror_unsynced` if this
/// Worker took over a lease with an unsynced Execution Pod (ADR 0295 R4-H3, R5-M1).
///
/// Propagates DB read errors rather than falling back to local Worker files; returns `Ok(None)`
/// only when no unsynced live Pod exists (`Releasing`/`Gone`/absent/synced).
async fn hydrate_unsynced_pod_authority(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
) -> Result<Option<PodAuthority>> {
	if let Some(existing) = authoritative_pod(auth) {
		return Ok(Some(existing));
	}
	let Some(seeded) = store
		.read_task(
			outside,
			auth.workspace_id,
			auth.task_id,
			move |state, now| {
				state.admit_settling(auth, now)?;
				state.task(auth.task_id)?.seeded_pod(auth.run_id)
			},
		)
		.await?
	else {
		return Ok(None);
	};
	if !seeded.mirror_unsynced {
		return Ok(None);
	}
	let Some(pod_generation) = NonZeroU64::new(seeded.pod_generation) else {
		return Ok(None);
	};
	// Only hydrate authority if that exact Pod incarnation is still alive (Starting/Running/Idle);
	// a Releasing/Gone Pod must not block local checkpoints after Pod loss.
	let Some(live_pod) = store
		.get_execution_pod(outside, auth.workspace_id, auth.run_id)
		.await?
	else {
		return Ok(None);
	};
	if live_pod.execution_generation > auth.generation {
		return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
	}
	if live_pod.pod_generation != pod_generation
		|| !matches!(
			live_pod.state,
			RunPodState::Starting | RunPodState::Running | RunPodState::Idle
		) {
		return Ok(None);
	}
	let hydrated = PodAuthority {
		pod_generation,
		worker_synced: false,
		periodic_ahead: None,
	};
	pod_authoritative()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.insert((auth.run_id, auth.generation), hydrated.clone());
	Ok(Some(hydrated))
}

async fn active_pod_for_checkpoint(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	expected_pod_gen: Option<NonZeroU64>,
) -> Result<Option<CheckpointPodTarget>> {
	let Some(runner) = crate::registry::Runner::for_agents(store).await? else {
		return Ok(None);
	};
	store
		.read_task(
			outside,
			auth.workspace_id,
			auth.task_id,
			move |state, now| {
				state.admit_settling(auth, now)?;
				Ok(())
			},
		)
		.await?;
	let Some(pod) = store
		.get_execution_pod(outside, auth.workspace_id, auth.run_id)
		.await?
	else {
		return Ok(None);
	};
	if !matches!(
		pod.state,
		RunPodState::Starting | RunPodState::Running | RunPodState::Idle
	) {
		return Ok(None);
	}
	if pod.execution_generation > auth.generation {
		return Err(Error::ForbiddenBecause(ForbiddenReason::AuthorityChanged));
	}
	if expected_pod_gen.is_some_and(|expected| pod.pod_generation != expected) {
		return Ok(None);
	}
	// R5-H2: Unify generation matching with `hydrate_unsynced_pod_authority` and
	// `WorkerExecutionPods::suspend`: a confirmed-suspended Idle (or crashed pre-rebind) Pod
	// bound to an earlier execution generation `< auth.generation` is still readable under
	// `Gate::Read` using its confirmed Runner binding, while writes (`file_write`) remain
	// restricted to a `Running` Pod confirmed bound to `auth.generation`.
	let (primary_gen, fallback_gen) = if pod.execution_generation == auth.generation {
		(
			auth.generation,
			pod.bound_execution_generation
				.filter(|&bound| bound != auth.generation),
		)
	} else {
		let primary_gen = pod
			.bound_execution_generation
			.unwrap_or(pod.execution_generation);
		let fallback_gen =
			(pod.execution_generation != primary_gen).then_some(pod.execution_generation);
		(primary_gen, fallback_gen)
	};
	let expires_at = chrono::Utc::now() + chrono::Duration::seconds(30);
	let lease_for = |generation| {
		crate::registry::pod_lease_for(
			SessionScope::Run(RunAuthority { generation, ..auth }),
			pod.pod_generation,
			expires_at,
		)
	};
	let primary = lease_for(primary_gen);
	let fallback = fallback_gen.map(lease_for);
	let can_write = pod.state == RunPodState::Running
		&& pod.execution_generation == auth.generation
		&& pod.bound_execution_generation == Some(auth.generation);
	Ok(Some(CheckpointPodTarget {
		runner,
		primary,
		fallback,
		pod_generation: pod.pod_generation,
		can_write,
	}))
}

#[async_trait]
impl ScratchStorage for Store {
	async fn is_mounted(&self, outside: &mut OutsideTx, auth: RunAuthority) -> Result<bool> {
		storage(self)?.is_mounted(outside, auth).await
	}
	async fn verify(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		record: &CheckpointRecord,
	) -> Result<bool> {
		storage(self)?.verify(outside, auth, record).await
	}
	async fn mount(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		record: Option<&CheckpointRecord>,
	) -> Result<()> {
		reset_all_pod_tracking(auth);
		storage(self)?.mount(outside, auth, record).await?;
		if let Some(record) = record
			&& record.purpose == CheckpointPurpose::Periodic
		{
			mounted_restores()
				.lock()
				.unwrap_or_else(|e| e.into_inner())
				.insert(
					auth.run_id,
					(auth.generation, record.through_step, record.purpose),
				);
		}
		Ok(())
	}
	async fn checkpoint(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		through_step: u64,
		purpose: CheckpointPurpose,
	) -> std::result::Result<CheckpointRecord, SaveError> {
		if let Some(authority) = hydrate_unsynced_pod_authority(self, outside, auth)
			.await
			.map_err(SaveError::Failed)?
		{
			// H1, R2-H2, R4-H2, R5-H1, R5-H2, R5-H3, R5-M1: Once a command was dispatched to the
			// Execution Pod, the Pod holds the authoritative `/work` tree. Never fall back to stale
			// Worker files on DB/Pod lookup errors, Pod disappearance, or a legacy Runner 404 before
			// `sync_from_pod` completes. Flush pending local Agent edits to a Running Pod bound to
			// this generation first, or merge them locally when capturing from a Suspended / Idle /
			// prior-generation Pod.
			let target =
				active_pod_for_checkpoint(self, outside, auth, Some(authority.pod_generation))
					.await
					.map_err(SaveError::Failed)?
					.ok_or_else(|| {
						SaveError::Failed(Error::Unavailable(
							"Authoritative Execution Pod is unavailable for checkpoint".into(),
						))
					})?;
			let dirty = pending_agent_dirty_paths(auth);
			let can_capture_direct = dirty.is_empty()
				|| (target.can_write
					&& try_flush_dirty_paths_to_pod(
						self,
						outside,
						&target.runner,
						&target.primary,
						auth,
					)
					.await?);
			let capture_result = if can_capture_direct {
				checkpoint_from_pod_target(
					self,
					outside,
					&target,
					auth,
					through_step,
					purpose,
					ScratchArchiveReadOptions::default(),
					true,
				)
				.await
			} else {
				let remaining = pending_agent_dirty_paths(auth);
				checkpoint_from_pod_merging_dirty(
					self,
					outside,
					&target,
					auth,
					through_step,
					purpose,
					remaining,
				)
				.await
			};
			match capture_result {
				Ok(record) => return Ok(record),
				Err(SaveError::Failed(ref err))
					if RunnerRefusal::of(err)
						.is_some_and(|r| r.code == ExecutionPodErrorCode::RouteNotFound) =>
				{
					if !authority.worker_synced {
						// Legacy Runner without `POST scratch/archive` before `sync_from_pod`:
						// never fall back to stale Worker files (R2-H2), and mark the missing
						// route as non-transient so release/stop settling does not retry a
						// permanent 404 for the full checkpoint retry window.
						return Err(SaveError::Failed(Error::NotFound(err.to_string())));
					}
					// Legacy Runner without `POST scratch/archive`: safe to use the Worker volume
					// ONLY because `sync_from_pod` already synchronized the latest settled command.
				}
				Err(err) => return Err(err),
			}
		}
		// H-R2-03 & H-R3-02: If the Worker mirror was rolled back to an older checkpoint after a
		// mid-lease Pod loss, never stamp `through_step` higher than what was actually restored
		// (and keep `Periodic` purpose if the restored copy was mid-step). Similarly, when an
		// immediate `Release` re-saves an unmodified `Periodic` checkpoint mounted at lease start
		// without advancing steps, keep `Periodic` so `ledger.commit()` never erases the gap.
		let (effective_step, effective_purpose) =
			if let Some(restored) = peek_mid_lease_restore(auth) {
				let cap = restored.record.as_ref().map_or(0, |r| r.through_step);
				let purpose = if restored
					.record
					.as_ref()
					.is_some_and(|r| r.purpose == CheckpointPurpose::Periodic)
				{
					CheckpointPurpose::Periodic
				} else {
					purpose
				};
				(through_step.min(cap), purpose)
			} else if purpose == CheckpointPurpose::Release
				&& let Some((mounted_step, mounted_purpose)) = peek_mounted_restore(auth)
				&& mounted_purpose == CheckpointPurpose::Periodic
				&& through_step <= mounted_step
			{
				(through_step.min(mounted_step), CheckpointPurpose::Periodic)
			} else {
				(through_step, purpose)
			};
		let record = storage(self)?
			.checkpoint(outside, auth, effective_step, effective_purpose)
			.await?;
		// M-R5-06: Only clear `mounted_restores` on a completed `Step` (or local write / Pod
		// sync / next lease `mount`). A `Release` checkpoint has not yet committed to the DB
		// when `checkpoint()` returns, so an interrupting Pause that takes another `Release`
		// copy in the same lease must still preserve the restored `Periodic` purpose.
		if effective_purpose == CheckpointPurpose::Step {
			clear_mounted_restore(auth);
		}
		if let Ok(Some(target)) = active_pod_for_checkpoint(self, outside, auth, None).await {
			sample_pod_disk_usage(self, outside, &target.runner, &target.primary, auth).await;
		}
		Ok(record)
	}
	async fn purge(&self, outside: &mut OutsideTx, space: ScratchSpace) -> Result<()> {
		disk_sample_times()
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.remove(&space.run_id);
		pod_authoritative()
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.retain(|(run_id, _), _| *run_id != space.run_id);
		agent_dirty_paths()
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.retain(|(run_id, _), _| *run_id != space.run_id);
		mid_lease_restores()
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.retain(|(run_id, _), _| *run_id != space.run_id);
		mounted_restores()
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.remove(&space.run_id);
		merged_dirty_checkpoints()
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.retain(|(run_id, _), _| *run_id != space.run_id);
		crate::registry::retire_run_pods(self, outside, space).await;
		crate::acp::purge(self, outside, space).await?;
		storage(self)?.purge(outside, space).await
	}
}

fn file_error(e: io::Error) -> Error {
	match e.kind() {
		io::ErrorKind::NotFound => Error::NotFound("private file".into()),
		io::ErrorKind::InvalidInput
		| io::ErrorKind::AlreadyExists
		| io::ErrorKind::NotADirectory => Error::Invalid("Invalid private file path".into()),
		_ => Error::Port(Box::new(e)),
	}
}

fn target<'a>(root: &Path, path: &'a str, create: bool) -> Result<(Dir, &'a str)> {
	aidash_domain::registry::rules::validate_path(path)?;
	if path
		.split('/')
		.next()
		.is_some_and(|name| name.eq_ignore_ascii_case(".aidash"))
		|| path.split('/').count() > 128
	{
		return Err(Error::Invalid(
			"Reserved or overly deep private path".into(),
		));
	}
	let mut dir = Dir::open_ambient_dir(root, ambient_authority()).map_err(file_error)?;
	let mut names = path.split('/');
	let file = names
		.next_back()
		.ok_or_else(|| Error::Invalid("Missing private file name".into()))?;
	for name in names {
		if create
			&& let Err(error) = dir.create_dir(name)
			&& error.kind() != io::ErrorKind::AlreadyExists
		{
			return Err(file_error(error));
		}
		if !dir.symlink_metadata(name).map_err(file_error)?.is_dir() {
			return Err(Error::Invalid("Expected a private directory".into()));
		}
		#[cfg(unix)]
		{
			use cap_std::fs::OpenOptionsExt;
			let mut options = OpenOptions::new();
			options
				.read(true)
				.custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW);
			dir = Dir::from_std_file(
				dir.open_with(name, &options)
					.map_err(file_error)?
					.into_std(),
			);
		}
		#[cfg(not(unix))]
		{
			dir = dir.open_dir(name).map_err(file_error)?;
		}
	}
	Ok((dir, file))
}

/// Work on the files of the Run. Its authority is checked before and after, however many there are.
async fn in_volume<T: Send + 'static>(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	work: impl FnOnce(&Path) -> Result<T> + Send + 'static,
) -> Result<T> {
	let root = volume(store, outside, auth).await?;
	let output = outside
		.exclusive(async || {
			tokio::task::spawn_blocking(move || work(&root))
				.await
				.map_err(|error| Error::Port(Box::new(error)))?
		})
		.await?;
	volume(store, outside, auth).await?;
	Ok(output)
}

fn read_regular(dir: Dir, name: &str) -> Result<Vec<u8>> {
	let mut options = OpenOptions::new();
	options.read(true);
	#[cfg(unix)]
	{
		use cap_std::fs::OpenOptionsExt;
		options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
	}
	let expected = dir.symlink_metadata(name).map_err(file_error)?;
	if !expected.is_file() {
		return Err(Error::Invalid("Expected a regular file".into()));
	}
	let mut file = dir.open_with(name, &options).map_err(file_error)?;
	let opened = file.metadata().map_err(file_error)?;
	if !opened.is_file() {
		return Err(Error::Invalid("Expected a regular file".into()));
	}
	#[cfg(unix)]
	{
		use cap_std::fs::MetadataExt;
		if opened.nlink() != 1 || opened.ino() != expected.ino() || opened.dev() != expected.dev() {
			return Err(Error::Invalid(
				"Expected a private file with one link".into(),
			));
		}
	}
	let mut bytes = Vec::new();
	file.read_to_end(&mut bytes).map_err(file_error)?;
	Ok(bytes)
}

pub(crate) async fn volume(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
) -> Result<PathBuf> {
	#[cfg(test)]
	store
		.volume_checks
		.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
	storage(store)?.volume(outside, auth).await
}

pub(crate) async fn read(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	path: &str,
) -> Result<Vec<u8>> {
	let path = path.to_owned();
	in_volume(store, outside, auth, move |root| {
		let (dir, name) = target(root, &path, false)?;
		read_regular(dir, name)
	})
	.await
}

fn write_regular(dir: Dir, name: &str, bytes: &[u8]) -> Result<()> {
	let pending = format!(".writing-{}", Uuid::new_v4());
	let mut file = dir
		.open_with(&pending, OpenOptions::new().create_new(true).write(true))
		.map_err(file_error)?;
	let result = (|| {
		file.write_all(bytes)?;
		file.sync_all()?;
		drop(file);
		dir.rename(&pending, &dir, name)
	})();
	if result.is_err() {
		let _ = dir.remove_file(&pending);
	}
	result.map_err(file_error)
}

pub(super) async fn save(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	path: &str,
	bytes: Vec<u8>,
) -> Result<()> {
	save_all(store, outside, auth, vec![(path.to_owned(), bytes)]).await
}

/// Save every file in turn from Agent file tools (`file_write`).
///
/// Clears `pod_authoritative` only when the Worker mirror is already synchronized with the
/// Pod; if the Pod currently holds unsynced changes (e.g. after `FilesRefused`), preserves
/// Pod authority and records the Agent-edited paths so the next command uploads ONLY these
/// edits without resurrecting Pod deletions (ADR 0295 R3-H2).
pub(super) async fn save_all(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	files: Vec<(String, Vec<u8>)>,
) -> Result<()> {
	if files.is_empty() {
		return Ok(());
	}
	let written_paths: Vec<String> = files.iter().map(|(path, _)| path.clone()).collect();
	let unsynced_pod = hydrate_unsynced_pod_authority(store, outside, auth)
		.await?
		.is_some_and(|a| !a.worker_synced);
	if !unsynced_pod {
		clear_pod_authoritative_only(auth);
	}
	in_volume(store, outside, auth, move |root| {
		files.iter().try_for_each(|(path, bytes)| {
			let (dir, name) = target(root, path, true)?;
			write_regular(dir, name, bytes)
		})
	})
	.await?;
	clear_mounted_restore(auth);
	agent_dirty_paths()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.entry((auth.run_id, auth.generation))
		.or_default()
		.extend(written_paths);
	Ok(())
}

/// Write Pod-synced files into the Worker mirror during legacy per-file `sync_from_pod`
/// WITHOUT clearing `pod_authoritative` mid-batch, so a Pause interrupting the sync still
/// captures from the suspended Pod instead of a partial Worker mirror (ADR 0295 R3-M1).
pub(super) async fn sync_save_all(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	files: Vec<(String, Vec<u8>)>,
) -> Result<()> {
	if files.is_empty() {
		return Ok(());
	}
	in_volume(store, outside, auth, move |root| {
		files.iter().try_for_each(|(path, bytes)| {
			let (dir, name) = target(root, path, true)?;
			write_regular(dir, name, bytes)
		})
	})
	.await
}

/// Remove one file, and every directory that it leaves empty. One that is gone already is fine.
fn remove_regular(root: &Path, path: &str) -> Result<()> {
	let removed = target(root, path, false).and_then(|(dir, name)| {
		if !dir.symlink_metadata(name).map_err(file_error)?.is_dir() {
			dir.remove_file(name).map_err(file_error)?;
		}
		Ok(())
	});
	match removed {
		Ok(()) | Err(Error::NotFound(_) | Error::Invalid(_)) => {}
		Err(error) => return Err(error),
	}
	let mut path = path;
	while let Some((parent, _)) = path.rsplit_once('/') {
		// The first directory with something in it stays, and all above it.
		if target(root, parent, false)
			.and_then(|(dir, name)| dir.remove_dir(name).map_err(file_error))
			.is_err()
		{
			break;
		}
		path = parent;
	}
	Ok(())
}

/// Remove stale files from the Worker mirror during legacy per-file `sync_from_pod`
/// WITHOUT clearing `pod_authoritative` mid-batch (ADR 0295 R3-M1).
pub(super) async fn sync_remove(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	paths: Vec<String>,
) -> Result<()> {
	if paths.is_empty() {
		return Ok(());
	}
	in_volume(store, outside, auth, move |root| {
		paths.iter().try_for_each(|path| remove_regular(root, path))
	})
	.await
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn removing_a_file_takes_the_directories_it_leaves_empty() {
		let root = tempfile::tempdir().unwrap();
		let root = root.path();
		for path in ["a/b/one", "a/two"] {
			let (dir, name) = target(root, path, true).unwrap();
			write_regular(dir, name, b"content").unwrap();
		}
		remove_regular(root, "a/b/one").unwrap();
		remove_regular(root, "a/b/one").unwrap();
		assert!(!root.join("a/b").exists() && root.join("a/two").exists());
		remove_regular(root, "a").unwrap();
		assert!(root.join("a/two").exists());
		remove_regular(root, "a/two").unwrap();
		assert!(!root.join("a").exists() && root.exists());
	}

	#[test]
	fn file_tools_stay_beneath_the_run_volume() {
		let root = tempfile::tempdir().unwrap();
		let root = root.path();
		let (dir, name) = target(root, "sub/path", true).unwrap();
		write_regular(dir, name, b"content").unwrap();
		let (dir, name) = target(root, "sub/path", false).unwrap();
		assert_eq!(read_regular(dir, name).unwrap(), b"content");
		for path in ["../escape", "/absolute", ".aidash/plugin-data/config"] {
			assert!(target(root, path, true).is_err());
		}
		#[cfg(unix)]
		{
			use std::os::unix::fs::symlink;
			symlink("sub", root.join("alias")).unwrap();
			assert!(target(root, "alias/file", true).is_err());
			symlink("sub/path", root.join("link")).unwrap();
			let (dir, name) = target(root, "link", false).unwrap();
			assert!(read_regular(dir, name).is_err());
			std::fs::hard_link(root.join("sub/path"), root.join("copy")).unwrap();
			let (dir, name) = target(root, "copy", false).unwrap();
			assert!(read_regular(dir, name).is_err());
		}
	}

	/// M-R5-06: Mounting a `Periodic` checkpoint and taking a `Release` copy that is interrupted
	/// by Pause BEFORE DB commit must keep `mounted_restores` intact so the second `Release` copy
	/// in the same lease STILL carries `CheckpointPurpose::Periodic` (and never upgrades an
	/// unmodified `Periodic` checkpoint to a clean `Release`). A `Step` checkpoint clears it.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn uncommitted_release_after_periodic_mount_preserves_periodic_purpose() {
		use aidash_application::ports::WorkspaceRepository as _;
		use aidash_domain::{
			CheckpointPurpose, TaskId,
			task::{GoalText, Leave, NewTask, TaskLimits},
		};
		use aidash_harness::recovery::ScratchStorage as _;

		let (_db, store, ws, owner) = crate::testing::workspace().await;
		let task_id = TaskId::from(Uuid::new_v4());
		crate::database::test_root(async |outside| {
			let agent = crate::testing::hire(&store, outside, ws, "scratch-m5-06", "Work.").await;
			let (run_id, auth) = store
				.transact(outside, ws, move |ws_state, now| {
					let new = NewTask {
						id: task_id,
						workspace_id: ws,
						requester: owner,
						title: "M-R5-06 release restore purpose".into(),
						goal: GoalText::parse("Keep periodic purpose across interrupted Release")?,
						limits: TaskLimits {
							initial_participants: 1,
							max_concurrency: 1,
							..Default::default()
						},
						duty_event_id: None,
					};
					let task = ws_state.start_task(new, &[agent], now)?;
					let run = *ws_state.task(task)?.runs.keys().next().unwrap();
					let auth = ws_state.acquire(
						task,
						run,
						"worker-m5-06-1",
						chrono::Duration::minutes(5),
						now,
					)?;
					Ok((run, auth))
				})
				.await
				.unwrap();

			// Create and record a baseline `Periodic` checkpoint at step 3.
			store.mount(outside, auth, None).await.unwrap();
			save(&store, outside, auth, "work.txt", b"mid-step".to_vec())
				.await
				.unwrap();
			let periodic = store
				.checkpoint(outside, auth, 3, CheckpointPurpose::Periodic)
				.await
				.unwrap();
			assert_eq!(periodic.purpose, CheckpointPurpose::Periodic);
			let local_vol = volume(&store, outside, auth).await.unwrap();
			let periodic_commit = periodic.clone();
			store
				.transact(outside, ws, move |ws_state, now| {
					ws_state.commit_checkpoint(auth, periodic_commit, now)?;
					ws_state.leave(auth, Leave::Yield {}, now)
				})
				.await
				.unwrap();
			// Wipe local Worker scratch volume so the next lease genuinely mounts `periodic`
			// from durable blob storage (simulating a replacement Worker).
			std::fs::remove_dir_all(local_vol.parent().unwrap()).unwrap();

			// Next lease mounts the `Periodic` checkpoint (step 3) and immediately starts a
			// `Release` checkpoint without modifying Scratch.
			let auth2 = store
				.transact(outside, ws, move |ws_state, now| {
					ws_state.acquire(
						task_id,
						run_id,
						"worker-m5-06-2",
						chrono::Duration::minutes(5),
						now,
					)
				})
				.await
				.unwrap();
			store.mount(outside, auth2, Some(&periodic)).await.unwrap();

			// First Release copy (before DB commit — e.g. interrupted by Pause).
			let first_release = store
				.checkpoint(outside, auth2, 3, CheckpointPurpose::Release)
				.await
				.unwrap();
			assert_eq!(
				first_release.purpose,
				CheckpointPurpose::Periodic,
				"first Release copy of unmodified Periodic mount must stay Periodic"
			);

			// Second Release copy in the SAME lease (Pause's `pause_yield()` after interrupting
			// the first uncommitted Release): MUST STILL preserve `Periodic`!
			let second_release = store
				.checkpoint(outside, auth2, 3, CheckpointPurpose::Release)
				.await
				.unwrap();
			assert_eq!(
				second_release.purpose,
				CheckpointPurpose::Periodic,
				"M-R5-06: second Release copy in the same lease must STILL stay Periodic"
			);

			// Once a real `Step` checkpoint completes, `mounted_restores` clears and a later
			// `Release` carries `CheckpointPurpose::Release`.
			let step_rec = store
				.checkpoint(outside, auth2, 4, CheckpointPurpose::Step)
				.await
				.unwrap();
			assert_eq!(step_rec.purpose, CheckpointPurpose::Step);
			let clean_release = store
				.checkpoint(outside, auth2, 4, CheckpointPurpose::Release)
				.await
				.unwrap();
			assert_eq!(clean_release.purpose, CheckpointPurpose::Release);
		})
		.await;
	}
}
