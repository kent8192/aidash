//! gVisor ExecutionPod command, Python, and enabled Plugin stdio MCP adapters for a leased Run.
use super::{binding::plugin_package, scratch};
use crate::Store;
use crate::store::execution_pods::RestoredSeedSource;
use aidash_application::{
	Error, OutsideTx, Result,
	coordination::{PodPackageBaseline, SeededPod},
	plugin_stdio::StdioSessions,
	ports::{
		WorkspaceRepository,
		tools::{PluginServer, SessionScope, StdioPluginHost, StdioPluginSessions},
	},
	tenants::TenantDirectory,
	worker_budget::{SpoolFile, WorkerSpool},
};
use aidash_domain::{
	CheckpointPolicy, CheckpointPurpose, ForbiddenReason, OsPackageChange, OsPackageManager,
	PackageChangeKind as DomainPackageChangeKind, PodReason, RunAuthority, RunKind,
	SaveFailureKind, agent_code,
	agent_plugin::{McpServer, PluginFile, schema_digest},
	agent_result::{AgentResult, Explain, Explanation, Quote, QuoteAuthor, SameCall},
	ids::{ExecutionGeneration, PluginId},
	provider::ToolSpec,
	statement,
};
use aidash_harness::recovery::SaveError;
use aidash_integrations::{
	runner::{
		PluginAccess, PluginAction, PodLease, RunnerRefusal, ScratchArchiveReadOptions, StdioHost,
	},
	scratch::SpoolPath,
};
use aidash_runner_protocol::{
	CommandCode, CommandRequest, CommandResult, EgressCredential, ExecutionPodErrorCode,
	FileManifestRequest, FileReadRequest, FileWriteRequest,
};
use aidash_scratch_archive::packages::{
	PackageChangeKind, PackageManager, PackageRecord, diff as diff_packages,
};
use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use flate2::{Compression, read::GzDecoder, write::GzEncoder};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use std::{
	collections::{BTreeMap, BTreeSet, HashMap},
	fs,
	io::{self, Read as _, Seek as _, Write as _},
	num::NonZeroU64,
	path::{Path, PathBuf},
	sync::{Arc, Mutex, OnceLock},
	time::{Duration, Instant},
};
use uuid::Uuid;

const CHUNK_BYTES: usize = 1024 * 1024;
const MAX_SYNC_FILE_BYTES: u64 = 64 * 1024 * 1024;
/// How much of a sync from the Pod stays in memory before it goes to the disk.
const SAVE_AT_BYTES: usize = if cfg!(test) { 1024 } else { 128 * 1024 * 1024 };
const POLL_INTERVAL: Duration = Duration::from_millis(300);
/// How long the file requests of one sync share a look at the Run, which reads its whole Workspace.
/// The Runner is asked for no more than 30 seconds on one lease either.
const LEASE_SHARED_FOR: Duration = Duration::from_secs(5);
/// How long the files of an ended command are asked for when the Runner cannot say whether their
/// Pod is gone or only out of reach.
const POD_LOSS_GRACE: Duration = Duration::from_secs(30);
const POD_LOSS_INTERVAL: Duration = Duration::from_secs(1);
/// Where the context of a Run keeps the command that was last sent to the Runner.
const POD_COMMAND: &str = "pod_command";

/// Result of `sync_to_pod`, separating the remote-matching inventory (used to skip unchanged
/// downloads) from the complete set of local regular file paths (used to detect Pod-side
/// deletions on legacy per-file `sync_from_pod`, ADR 0295 R4-M1).
#[derive(Default)]
struct SyncedToPod {
	known: Inventory,
	local_paths: BTreeSet<String>,
}

fn denied() -> Error {
	Error::ForbiddenBecause(ForbiddenReason::WrongScope)
}

/// Size and SHA-256 by path.
type Inventory = BTreeMap<String, (u64, String)>;
type LocalFiles = Vec<(String, Vec<u8>, String)>;
/// Stream-hashed metadata for one local regular file: `(rel_path, size, mode, sha256, abs_path)`.
type LocalFileMeta = Vec<(String, u64, u32, String, PathBuf)>;

/// Result of preparing an unfiltered archive of the Worker's live Scratch Space for a fresh Pod.
enum LiveArchive {
	Unsupported,
	Empty,
	Packed(SpoolPath),
}

fn walk_local_meta(root: &Path, current: &Path, out: &mut LocalFileMeta) -> Result<()> {
	#[cfg(unix)]
	use std::os::unix::fs::PermissionsExt;

	let entries = match fs::read_dir(current) {
		Ok(entries) => entries,
		Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
		Err(err) => return Err(Error::Port(Box::new(err))),
	};
	for entry in entries {
		let entry = entry.map_err(|err| Error::Port(Box::new(err)))?;
		let file_type = entry
			.file_type()
			.map_err(|err| Error::Port(Box::new(err)))?;
		if file_type.is_symlink() {
			continue;
		}
		let name = entry.file_name();
		let Some(name_str) = name.to_str() else {
			continue;
		};
		if name_str.eq_ignore_ascii_case(".aidash") || name_str.starts_with(".writing-") {
			continue;
		}
		let path = entry.path();
		if file_type.is_dir() {
			walk_local_meta(root, &path, out)?;
		} else if file_type.is_file() {
			let rel = path
				.strip_prefix(root)
				.map_err(|_| Error::Invalid("Invalid scratch path".into()))?
				.components()
				.map(|c| c.as_os_str().to_str().unwrap_or_default())
				.collect::<Vec<_>>()
				.join("/");
			if rel.is_empty() {
				continue;
			}
			let meta = entry.metadata().map_err(|err| Error::Port(Box::new(err)))?;
			let size = meta.len();
			#[cfg(unix)]
			let mode = meta.permissions().mode() & 0o777;
			#[cfg(not(unix))]
			let mode = 0o644;
			let mut file = fs::File::open(&path).map_err(|err| Error::Port(Box::new(err)))?;
			let mut hasher = Sha256::new();
			io::copy(&mut file, &mut hasher).map_err(|err| Error::Port(Box::new(err)))?;
			let digest = format!("{:x}", hasher.finalize());
			out.push((rel, size, mode, digest, path));
		}
	}
	Ok(())
}

fn collect_local_meta(root: &Path) -> Result<LocalFileMeta> {
	let mut out = Vec::new();
	walk_local_meta(root, root, &mut out)?;
	out.sort_by(|a, b| a.0.cmp(&b.0));
	Ok(out)
}

/// Fails with the first file over the limit: to leave it out would say that it is not here.
fn walk_local_dir(
	root: &Path,
	current: &Path,
	out: &mut LocalFiles,
) -> std::result::Result<(), SyncError> {
	let entries = match fs::read_dir(current) {
		Ok(entries) => entries,
		Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
		Err(err) => return Err(Error::Port(Box::new(err)).into()),
	};
	for entry in entries {
		let entry = entry.map_err(|err| Error::Port(Box::new(err)))?;
		let file_type = entry
			.file_type()
			.map_err(|err| Error::Port(Box::new(err)))?;
		if file_type.is_symlink() {
			continue;
		}
		let name = entry.file_name();
		let Some(name_str) = name.to_str() else {
			continue;
		};
		if name_str.eq_ignore_ascii_case(".aidash") || name_str.starts_with(".writing-") {
			continue;
		}
		let path = entry.path();
		if file_type.is_dir() {
			walk_local_dir(root, &path, out)?;
		} else if file_type.is_file() {
			let rel = path
				.strip_prefix(root)
				.map_err(|_| Error::Invalid("Invalid scratch path".into()))?
				.components()
				.map(|c| c.as_os_str().to_str().unwrap_or_default())
				.collect::<Vec<_>>()
				.join("/");
			if rel.is_empty() {
				continue;
			}
			let size = entry
				.metadata()
				.map_err(|err| Error::Port(Box::new(err)))?
				.len();
			if size > MAX_SYNC_FILE_BYTES {
				return Err(SyncError::TooLarge { path: rel, size });
			}
			let bytes = fs::read(&path).map_err(|err| Error::Port(Box::new(err)))?;
			let digest = format!("{:x}", Sha256::digest(&bytes));
			out.push((rel, bytes, digest));
		}
	}
	Ok(())
}

fn collect_local_files(root: &Path) -> std::result::Result<LocalFiles, SyncError> {
	let mut out = Vec::new();
	walk_local_dir(root, root, &mut out)?;
	out.sort_by(|a, b| a.0.cmp(&b.0));
	Ok(out)
}

/// Which Pod incarnation a command was sent to. It is saved before the command goes out, so
/// without it the command never did, unless [`PodExecution::started_in`] is missing too. A Run
/// makes one call at a time.
#[derive(Serialize, Deserialize)]
struct PodCommand {
	id: Uuid,
	pod_generation: NonZeroU64,
}

/// Result of attaching to the Run's Execution Pod, carrying the incarnation identity and
/// true replacement reason when `pod_generation > 1` (ADR 0295 R2-H1, R2-M7, R3-L2).
#[derive(Clone, Debug)]
struct EnsuredPod {
	pod_generation: NonZeroU64,
	pod_uid: String,
	replaced_reason: Option<PodReason>,
	image: String,
}

#[cfg(test)]
impl EnsuredPod {
	fn reused(pod_generation: NonZeroU64) -> Self {
		Self {
			pod_generation,
			pod_uid: String::new(),
			replaced_reason: None,
			image: String::new(),
		}
	}
}

/// Durable initial-restore and command-dispatch state for a Run's Execution Pod (R3-H3, R3-H2).
#[derive(Clone, Debug, Default)]
struct PodSeedState {
	seeded: Option<SeededPod>,
	last_command_pod_generation: Option<NonZeroU64>,
}

/// Stored OS package baseline paired with its optimistic-concurrency revision (R3-M4).
#[derive(Clone, Debug)]
struct LoadedPackageBaseline {
	records: Vec<PackageRecord>,
	revision: Option<u64>,
}

/// What a command in the Pod needs of its Run.
#[async_trait]
trait PodHost: Send + Sync {
	fn spool(&self) -> &Arc<WorkerSpool>;
	fn authority(&self) -> RunAuthority;
	/// A lease of the Pod incarnation `pod_generation`, as long as the Run holds its own authority.
	async fn lease(&self, outside: &mut OutsideTx, pod_generation: NonZeroU64) -> Result<PodLease>;
	/// Attach to (or create/rebind) the Run's Execution Pod.
	async fn ensure(
		&self,
		outside: &mut OutsideTx,
		runner: &crate::registry::Runner,
	) -> Result<EnsuredPod>;
	/// Durable seeding and last-dispatched Pod generation state (R3-H3, R3-H2).
	async fn pod_seed_state(&self, _outside: &mut OutsideTx) -> Result<PodSeedState> {
		Ok(PodSeedState::default())
	}
	/// Catch the Worker mirror up from the verified checkpoint ledger before packing an
	/// initial restore for a replacement Pod after mid-lease Pod loss (R3-H1).
	async fn prepare_mirror_for_initial_seed(
		&self,
		_outside: &mut OutsideTx,
		_pod_generation: NonZeroU64,
	) -> Result<Option<RestoredSeedSource>> {
		Ok(None)
	}
	/// Atomically persist `pod_seeded` together with any replacement `RecoveryReport`
	/// AFTER initial `/work` restore succeeds (R3-M6, R3-H1).
	async fn finalize_pod_seed(
		&self,
		_outside: &mut OutsideTx,
		_ensured: &EnsuredPod,
		_restored_source: Option<RestoredSeedSource>,
	) -> Result<()> {
		Ok(())
	}
	/// Refresh the Worker mirror from the verified checkpoint ledger, persist any known
	/// specific Pod-loss reason (such as `OutOfMemory`), and release authority when an
	/// Execution Pod dies mid-lease (R3-H1, R4-L1).
	async fn on_pod_lost_mid_lease(
		&self,
		_outside: &mut OutsideTx,
		_pod_generation: NonZeroU64,
		_why: Option<PodReason>,
	) -> Result<()> {
		Ok(())
	}
	/// Mark `pod_generation` as having unverified/uncommitted OS package changes (R4-M2).
	/// Record that `pod_generation` has unverified/uncommitted OS package changes in durable state
	/// so the next command must reconcile from a complete scan before executing (ADR 0295 R4-M2, R5-L1).
	async fn mark_package_reconcile_pending(
		&self,
		_outside: &mut OutsideTx,
		_pod_generation: NonZeroU64,
	) {
	}
	/// Clear pending OS package reconciliation for `pod_generation` once verified/committed.
	async fn clear_package_reconcile_pending(
		&self,
		_outside: &mut OutsideTx,
		_pod_generation: NonZeroU64,
	) {
	}
	/// Whether `pod_generation` has unverified/uncommitted OS package changes (R4-M2).
	async fn is_package_reconcile_pending(
		&self,
		_outside: &mut OutsideTx,
		_pod_generation: NonZeroU64,
	) -> Result<bool> {
		Ok(false)
	}
	/// Returns `Some(dirty_paths)` when `pod_generation` still holds unsynced changes from an
	/// earlier command (e.g. after `FilesRefused` or interrupted sync refusal), so `sync_to_pod`
	/// uploads ONLY Agent-edited files instead of resurrecting Pod deletions (R3-H2).
	fn unsynced_pod_dirty_paths(
		&self,
		_pod_generation: NonZeroU64,
		_durable_unsynced: bool,
	) -> Option<BTreeSet<String>> {
		None
	}
	async fn egress(&self, outside: &mut OutsideTx) -> Result<Option<EgressCredential>>;
	/// Whether the Tenant requires download inspection before installation.
	async fn inspect_downloads(&self, _outside: &mut OutsideTx) -> Result<bool> {
		Ok(false)
	}
	/// Map `(package_name, version_without_epoch)` -> newest `.deb` download URL recorded
	/// for this Run, used to enrich dpkg `Installed`/`Upgraded` events (EG19).
	async fn deb_download_sources(
		&self,
		_outside: &mut OutsideTx,
	) -> Result<BTreeMap<(String, String), String>> {
		Ok(BTreeMap::new())
	}
	/// The Pod incarnation `operation` was sent to.
	async fn sent_to(&self, outside: &mut OutsideTx, operation: Uuid)
	-> Result<Option<NonZeroU64>>;
	/// Remember that `operation` goes to the Pod incarnation `pod_generation`.
	async fn sending(
		&self,
		outside: &mut OutsideTx,
		operation: Uuid,
		pod_generation: NonZeroU64,
	) -> Result<()>;
	/// Mark `pod_generation` as holding the authoritative `/work` tree before dispatching a
	/// command so a mid-command Pause captures from the Pod instead of stale Worker files (H1).
	fn mark_pod_authoritative(&self, _pod_generation: NonZeroU64) {}
	async fn files(&self, outside: &mut OutsideTx) -> std::result::Result<LocalFiles, SyncError>;
	/// Stream-hashed file metadata (without loading >64 MiB files into RAM) for reused-Pod sync.
	async fn local_file_meta(&self, _outside: &mut OutsideTx) -> Result<Option<LocalFileMeta>> {
		Ok(None)
	}
	/// Pack the active Worker volume as an unfiltered gzip tar for seeding a fresh Pod (H4, H5, R3-M2).
	async fn pack_live_for_pod(
		&self,
		_outside: &mut OutsideTx,
		_max_bytes: u64,
	) -> std::result::Result<LiveArchive, SaveError> {
		Ok(LiveArchive::Unsupported)
	}
	/// Sync `/work` from the Pod back into the Worker mirror via unfiltered `POST scratch/archive`
	/// (preserving `.git`, symlinks, deleted symlinks, modes, `node_modules/`, and >64 MiB files).
	/// Returns `Ok(false)` when unsupported so legacy per-file sync runs instead.
	async fn sync_from_pod_archive(
		&self,
		_outside: &mut OutsideTx,
		_runner: &crate::registry::Runner,
		_lease: &PodLease,
	) -> Result<bool> {
		Ok(false)
	}
	async fn remove(&self, outside: &mut OutsideTx, paths: Vec<String>) -> Result<()>;
	async fn save(&self, outside: &mut OutsideTx, files: Vec<(String, Vec<u8>)>) -> Result<()>;
	fn checkpoint_interval(&self) -> Duration {
		scratch::checkpoint_interval().unwrap_or_else(|_| CheckpointPolicy::default().interval)
	}
	fn defer_step(&self) -> Duration {
		Duration::from_secs(5)
	}
	fn quiet_window_secs(&self) -> i64 {
		5
	}
	fn quota_bytes(&self) -> u64 {
		scratch::checkpoint_quota().unwrap_or_else(|_| CheckpointPolicy::default().quota_bytes)
	}
	async fn note_unsaved_change(
		&self,
		_outside: &mut OutsideTx,
		_observed_at: DateTime<Utc>,
	) -> Result<()> {
		Ok(())
	}
	async fn periodic_checkpoint(
		&self,
		_outside: &mut OutsideTx,
		_runner: &crate::registry::Runner,
		_lease: &PodLease,
		_expected_fingerprint: &str,
	) -> std::result::Result<(), SaveError> {
		Ok(())
	}
	async fn record_checkpoint_failure(
		&self,
		_outside: &mut OutsideTx,
		_kind: SaveFailureKind,
	) -> Result<()> {
		Ok(())
	}
	async fn load_package_baseline(
		&self,
		_outside: &mut OutsideTx,
		_pod_generation: NonZeroU64,
	) -> Result<Option<LoadedPackageBaseline>> {
		Ok(None)
	}
	async fn commit_pod_packages(
		&self,
		_outside: &mut OutsideTx,
		_pod_generation: NonZeroU64,
		expected_revision: Option<u64>,
		_observation_id: Uuid,
		_baseline: Vec<PackageRecord>,
		_changes: Vec<OsPackageChange>,
	) -> Result<u64> {
		Ok(expected_revision.unwrap_or(0).saturating_add(1))
	}
	async fn on_pod_command_settled(
		&self,
		_outside: &mut OutsideTx,
		_runner: &crate::registry::Runner,
		_lease: &PodLease,
	) -> Result<()> {
		Ok(())
	}
}

struct RunHost<'a> {
	store: &'a Store,
	auth: RunAuthority,
	judge: bool,
}

#[async_trait]
impl PodHost for RunHost<'_> {
	fn spool(&self) -> &Arc<WorkerSpool> {
		self.store.admission.spool()
	}
	fn authority(&self) -> RunAuthority {
		self.auth
	}

	async fn lease(&self, outside: &mut OutsideTx, pod_generation: NonZeroU64) -> Result<PodLease> {
		let Self { auth, judge, .. } = *self;
		self.store
			.read_workspace(outside, auth.workspace_id, move |state, now| {
				let run = state.admit(auth, now)?;
				if (run.role_kind == RunKind::GoalJudge) != judge {
					return Err(denied());
				}
				let expires_at = run
					.lease_expires_at
					.filter(|end| *end > now)
					.unwrap_or_else(|| now + chrono::Duration::minutes(1));
				Ok(crate::registry::pod_lease_for(
					SessionScope::Run(auth),
					pod_generation,
					expires_at,
				))
			})
			.await
	}

	async fn ensure(
		&self,
		outside: &mut OutsideTx,
		runner: &crate::registry::Runner,
	) -> Result<EnsuredPod> {
		let lease = self.lease(outside, NonZeroU64::MIN).await?;
		let (ensured, receipt, meta) = runner
			.ensure_pod_with_meta(self.store, outside, &lease, 4)
			.await?;
		Ok(EnsuredPod {
			pod_generation: ensured.pod_generation,
			pod_uid: receipt.pod_uid,
			replaced_reason: meta.replaced_reason,
			image: meta.image,
		})
	}

	async fn pod_seed_state(&self, outside: &mut OutsideTx) -> Result<PodSeedState> {
		let auth = self.auth;
		self.store
			.read_task(
				outside,
				auth.workspace_id,
				auth.task_id,
				move |state, now| {
					state.admit(auth, now)?;
					let task = state.task(auth.task_id)?;
					let seeded = task.seeded_pod(auth.run_id)?;
					let last_command_pod_generation = task
						.kept::<PodCommand>(auth.run_id, POD_COMMAND)?
						.map(|cmd| cmd.pod_generation);
					Ok(PodSeedState {
						seeded,
						last_command_pod_generation,
					})
				},
			)
			.await
	}

	async fn prepare_mirror_for_initial_seed(
		&self,
		outside: &mut OutsideTx,
		pod_generation: NonZeroU64,
	) -> Result<Option<RestoredSeedSource>> {
		scratch::prepare_mirror_for_initial_seed(self.store, outside, self.auth, pod_generation)
			.await
	}

	async fn finalize_pod_seed(
		&self,
		outside: &mut OutsideTx,
		ensured: &EnsuredPod,
		restored_source: Option<RestoredSeedSource>,
	) -> Result<()> {
		self.store
			.finalize_pod_seed(
				outside,
				self.auth,
				ensured.pod_generation,
				&ensured.pod_uid,
				ensured.replaced_reason.map(|reason| reason.as_str()),
				&ensured.image,
				restored_source,
			)
			.await?;
		scratch::clear_mid_lease_restore(self.auth);
		Ok(())
	}

	async fn on_pod_lost_mid_lease(
		&self,
		outside: &mut OutsideTx,
		pod_generation: NonZeroU64,
		why: Option<PodReason>,
	) -> Result<()> {
		// R4-L1: Persist confirmed Pod-loss cause (e.g. `OutOfMemory` from `ended_the_pod`)
		// immediately so a fast replacement `ensure` never downgrades it to `TerminationUnconfirmed`.
		if let Some(reason) = why
			&& let Err(error) = self
				.store
				.release_pod_for(outside, self.auth, Some(pod_generation), reason)
				.await
		{
			tracing::warn!(
				run_id = %self.auth.run_id,
				%error,
				"could not persist confirmed mid-lease Pod loss reason"
			);
		}
		scratch::refresh_mirror_on_pod_loss(self.store, outside, self.auth, pod_generation).await?;
		Ok(())
	}

	async fn mark_package_reconcile_pending(
		&self,
		outside: &mut OutsideTx,
		pod_generation: NonZeroU64,
	) {
		if let Err(error) = self
			.store
			.set_seeded_pod_flags(outside, self.auth, pod_generation, None, Some(true))
			.await
		{
			tracing::debug!(
				run_id = %self.auth.run_id,
				%error,
				"could not persist durable packages_pending flag"
			);
		}
	}

	async fn clear_package_reconcile_pending(
		&self,
		outside: &mut OutsideTx,
		pod_generation: NonZeroU64,
	) {
		if let Err(error) = self
			.store
			.set_seeded_pod_flags(outside, self.auth, pod_generation, None, Some(false))
			.await
		{
			tracing::debug!(
				run_id = %self.auth.run_id,
				%error,
				"could not clear durable packages_pending flag"
			);
		}
	}

	async fn is_package_reconcile_pending(
		&self,
		outside: &mut OutsideTx,
		pod_generation: NonZeroU64,
	) -> Result<bool> {
		let auth = self.auth;
		let seeded = self
			.store
			.read_task(
				outside,
				auth.workspace_id,
				auth.task_id,
				move |state, now| {
					state.admit(auth, now)?;
					state.task(auth.task_id)?.seeded_pod(auth.run_id)
				},
			)
			.await?;
		Ok(seeded.is_some_and(|s| s.pod_generation == pod_generation.get() && s.packages_pending))
	}

	fn unsynced_pod_dirty_paths(
		&self,
		pod_generation: NonZeroU64,
		durable_unsynced: bool,
	) -> Option<BTreeSet<String>> {
		let unsynced =
			scratch::in_memory_pod_unsynced(self.auth, pod_generation).unwrap_or(durable_unsynced);
		unsynced.then(|| scratch::pending_agent_dirty_paths(self.auth))
	}

	async fn egress(&self, outside: &mut OutsideTx) -> Result<Option<EgressCredential>> {
		// A Goal judge checks what the others made and has no network.
		if self.judge {
			return Ok(None);
		}
		crate::egress::pod_credential(self.store, outside, self.auth).await
	}

	async fn inspect_downloads(&self, outside: &mut OutsideTx) -> Result<bool> {
		if self.judge {
			return Ok(false);
		}
		let tenant = self
			.store
			.workspace_tenant(outside, self.auth.workspace_id)
			.await?;
		Ok(tenant.is_some_and(|t| {
			self.store
				.effective_dependency_policy(t)
				.inspect_before_install
		}))
	}

	async fn deb_download_sources(
		&self,
		outside: &mut OutsideTx,
	) -> Result<BTreeMap<(String, String), String>> {
		self.store.deb_download_sources(outside, self.auth).await
	}

	async fn sent_to(
		&self,
		outside: &mut OutsideTx,
		operation: Uuid,
	) -> Result<Option<NonZeroU64>> {
		let auth = self.auth;
		self.store
			.read_workspace(outside, auth.workspace_id, move |state, now| {
				state.admit(auth, now)?;
				let kept: Option<PodCommand> =
					state.task(auth.task_id)?.kept(auth.run_id, POD_COMMAND)?;
				Ok(kept
					.filter(|command| command.id == operation)
					.map(|command| command.pod_generation))
			})
			.await
	}

	async fn sending(
		&self,
		outside: &mut OutsideTx,
		operation: Uuid,
		pod_generation: NonZeroU64,
	) -> Result<()> {
		let auth = self.auth;
		let command = PodCommand {
			id: operation,
			pod_generation,
		};
		self.store
			.transact(outside, auth.workspace_id, move |state, now| {
				state.admit(auth, now)?;
				let task = state.task_mut(auth.task_id)?;
				task.keep(auth.run_id, POD_COMMAND, &command)?;
				// R3-H2 & R4-M2: Mark the seeded Pod mirror unsynced and OS package verification
				// pending in the same transaction as dispatching `POD_COMMAND` so Worker failover
				// after `FilesRefused` or failed package observation preserves both guards.
				if let Some(mut seeded) = task.seeded_pod(auth.run_id)?
					&& seeded.pod_generation == pod_generation.get()
					&& (!seeded.mirror_unsynced || !seeded.packages_pending)
				{
					seeded.mirror_unsynced = true;
					seeded.packages_pending = true;
					task.keep_seeded_pod(auth.run_id, &seeded)?;
				}
				Ok(())
			})
			.await
	}

	fn mark_pod_authoritative(&self, pod_generation: NonZeroU64) {
		scratch::mark_pod_authoritative(self.auth, pod_generation);
	}

	async fn files(&self, outside: &mut OutsideTx) -> std::result::Result<LocalFiles, SyncError> {
		let root = scratch::volume(self.store, outside, self.auth).await?;
		outside
			.exclusive(async || {
				tokio::task::spawn_blocking(move || collect_local_files(&root))
					.await
					.map_err(|err| Error::Port(Box::new(err)))?
			})
			.await
	}

	async fn local_file_meta(&self, outside: &mut OutsideTx) -> Result<Option<LocalFileMeta>> {
		let root = scratch::volume(self.store, outside, self.auth).await?;
		let meta = outside
			.exclusive(async || {
				tokio::task::spawn_blocking(move || collect_local_meta(&root))
					.await
					.map_err(|err| Error::Port(Box::new(err)))?
			})
			.await?;
		Ok(Some(meta))
	}

	async fn pack_live_for_pod(
		&self,
		outside: &mut OutsideTx,
		max_bytes: u64,
	) -> std::result::Result<LiveArchive, SaveError> {
		match scratch::pack_live_for_pod(self.store, outside, self.auth, max_bytes).await? {
			Some(spool) => Ok(LiveArchive::Packed(spool)),
			None => Ok(LiveArchive::Empty),
		}
	}

	async fn sync_from_pod_archive(
		&self,
		outside: &mut OutsideTx,
		runner: &crate::registry::Runner,
		lease: &PodLease,
	) -> Result<bool> {
		let spool = scratch::prepare_pod_sync_spool(self.store, outside, self.auth).await?;
		let max_bytes = lease.capacity.storage_bytes;
		let downloaded = match runner
			.http
			.pod(lease)
			.scratch_archive_read_with_options(
				outside,
				max_bytes,
				ScratchArchiveReadOptions {
					expected_fingerprint: None,
					require_quiet: false,
					unfiltered: true,
				},
				spool.path(),
			)
			.await
		{
			Ok(downloaded) => downloaded,
			Err(error) if is_route_unsupported(&error) => return Ok(false),
			Err(error) => return Err(error),
		};
		scratch::replace_live_from_archive(
			self.store,
			outside,
			self.auth,
			spool,
			downloaded.facts.sha256,
			max_bytes,
		)
		.await?;
		Ok(true)
	}

	async fn remove(&self, outside: &mut OutsideTx, paths: Vec<String>) -> Result<()> {
		scratch::sync_remove(self.store, outside, self.auth, paths).await
	}

	async fn save(&self, outside: &mut OutsideTx, files: Vec<(String, Vec<u8>)>) -> Result<()> {
		scratch::sync_save_all(self.store, outside, self.auth, files).await
	}

	async fn note_unsaved_change(
		&self,
		outside: &mut OutsideTx,
		observed_at: DateTime<Utc>,
	) -> Result<()> {
		let auth = self.auth;
		self.store
			.transact_task(
				outside,
				auth.workspace_id,
				auth.task_id,
				move |state, now| state.note_unsaved_change_at(auth, observed_at, now),
			)
			.await
	}

	async fn periodic_checkpoint(
		&self,
		outside: &mut OutsideTx,
		runner: &crate::registry::Runner,
		lease: &PodLease,
		expected_fingerprint: &str,
	) -> std::result::Result<(), SaveError> {
		let auth = self.auth;
		let quota = self.quota_bytes();
		let through_step = self
			.store
			.read_task(
				outside,
				auth.workspace_id,
				auth.task_id,
				move |state, now| {
					state.admit(auth, now)?;
					let task = state.task(auth.task_id)?;
					let from_more = task
						.kept::<Value>(auth.run_id, "harness_more")?
						.and_then(|v| v.get("as_of")?.get(1)?.as_u64());
					let from_acp = task
						.kept::<Value>(auth.run_id, "acp")?
						.and_then(|v| v.get("synced_turns")?.as_u64());
					let from_ledger = task
						.scratch_ledger(auth.run_id)?
						.newest()
						.map(|r| r.through_step);
					Ok(from_more.max(from_acp).max(from_ledger).unwrap_or(0))
				},
			)
			.await?;
		match scratch::checkpoint_from_pod(
			self.store,
			outside,
			runner,
			lease,
			auth,
			through_step,
			CheckpointPurpose::Periodic,
			ScratchArchiveReadOptions {
				expected_fingerprint: Some(expected_fingerprint.to_owned()),
				require_quiet: true,
				unfiltered: false,
			},
			false,
		)
		.await
		{
			Ok(record) => {
				let committed = record.clone();
				self.store
					.transact_task(
						outside,
						auth.workspace_id,
						auth.task_id,
						move |state, now| {
							state.commit_checkpoint_with_quota(auth, record.clone(), quota, now)
						},
					)
					.await?;
				// R3-H1: Record that this Periodic checkpoint is ahead of the Worker's local
				// mirror (`overlay_live = false`) so Pod loss remounts it before replacement.
				scratch::note_periodic_ahead(auth, lease.pod_generation, committed);
				Ok(())
			}
			Err(SaveError::Refused(kind)) if !kind.is_transient() => {
				let recorded = kind.clone();
				let _ = self
					.store
					.transact_task(
						outside,
						auth.workspace_id,
						auth.task_id,
						move |state, now| {
							state.checkpoint_failed(
								auth,
								recorded.clone(),
								CheckpointPurpose::Periodic,
								false,
								now,
							)
						},
					)
					.await;
				Err(SaveError::Refused(kind))
			}
			Err(err) => Err(err),
		}
	}

	async fn record_checkpoint_failure(
		&self,
		outside: &mut OutsideTx,
		kind: SaveFailureKind,
	) -> Result<()> {
		let auth = self.auth;
		self.store
			.transact_task(
				outside,
				auth.workspace_id,
				auth.task_id,
				move |state, now| {
					state.checkpoint_failed(
						auth,
						kind.clone(),
						CheckpointPurpose::Periodic,
						false,
						now,
					)
				},
			)
			.await
	}

	async fn load_package_baseline(
		&self,
		outside: &mut OutsideTx,
		pod_generation: NonZeroU64,
	) -> Result<Option<LoadedPackageBaseline>> {
		load_durable_package_baseline(self.store, outside, self.auth, pod_generation).await
	}

	async fn commit_pod_packages(
		&self,
		outside: &mut OutsideTx,
		pod_generation: NonZeroU64,
		expected_revision: Option<u64>,
		observation_id: Uuid,
		baseline: Vec<PackageRecord>,
		changes: Vec<OsPackageChange>,
	) -> Result<u64> {
		commit_durable_pod_packages(
			self.store,
			outside,
			self.auth,
			pod_generation,
			expected_revision,
			observation_id,
			&baseline,
			changes,
		)
		.await
	}

	async fn on_pod_command_settled(
		&self,
		outside: &mut OutsideTx,
		runner: &crate::registry::Runner,
		lease: &PodLease,
	) -> Result<()> {
		scratch::mark_pod_worker_synced(self.auth, lease.pod_generation);
		if let Err(error) = self
			.store
			.set_seeded_pod_flags(outside, self.auth, lease.pod_generation, Some(false), None)
			.await
		{
			tracing::debug!(
				run_id = %self.auth.run_id,
				%error,
				"could not clear durable pod mirror_unsynced flag"
			);
		}
		scratch::sample_pod_disk_usage(self.store, outside, runner, lease, self.auth).await;
		Ok(())
	}
}

#[derive(Serialize, Deserialize)]
struct StoredPackage {
	manager: String,
	name: String,
	version: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	source: Option<String>,
}

fn encode_package_baseline(
	pod_generation: NonZeroU64,
	records: &[PackageRecord],
) -> Result<PodPackageBaseline> {
	let stored: Vec<StoredPackage> = records
		.iter()
		.map(|r| StoredPackage {
			manager: r.manager.as_str().to_owned(),
			name: r.name.clone(),
			version: r.version.clone(),
			source: r.source.clone(),
		})
		.collect();
	let json = serde_json::to_vec(&stored)?;
	let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
	encoder
		.write_all(&json)
		.map_err(|err| Error::Port(Box::new(err)))?;
	let compressed = encoder.finish().map_err(|err| Error::Port(Box::new(err)))?;
	Ok(PodPackageBaseline {
		pod_generation: pod_generation.get(),
		revision: 0,
		last_observation_id: None,
		snapshot_gz_b64: STANDARD.encode(compressed),
	})
}

fn decode_package_baseline(encoded: &str) -> Result<Vec<PackageRecord>> {
	let compressed = STANDARD
		.decode(encoded)
		.map_err(|_| Error::Conflict("Invalid stored package baseline".into()))?;
	let mut decoder = GzDecoder::new(compressed.as_slice());
	let mut json = Vec::new();
	decoder
		.read_to_end(&mut json)
		.map_err(|err| Error::Port(Box::new(err)))?;
	let stored: Vec<StoredPackage> = serde_json::from_slice(&json)?;
	Ok(stored
		.into_iter()
		.filter_map(|pkg| {
			let manager = PackageManager::parse(&pkg.manager)?;
			Some(PackageRecord {
				manager,
				name: pkg.name,
				version: pkg.version,
				source: pkg.source,
			})
		})
		.collect())
}

async fn load_durable_package_baseline(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	pod_generation: NonZeroU64,
) -> Result<Option<LoadedPackageBaseline>> {
	let stored = store
		.read_task(
			outside,
			auth.workspace_id,
			auth.task_id,
			move |state, now| {
				state.admit(auth, now)?;
				state.task(auth.task_id)?.pod_package_baseline(auth.run_id)
			},
		)
		.await?;
	let Some(baseline) = stored.filter(|b| b.pod_generation == pod_generation.get()) else {
		return Ok(None);
	};
	let records = decode_package_baseline(&baseline.snapshot_gz_b64)?;
	Ok(Some(LoadedPackageBaseline {
		records,
		revision: Some(baseline.revision),
	}))
}

#[allow(clippy::too_many_arguments)]
async fn commit_durable_pod_packages(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	pod_generation: NonZeroU64,
	expected_revision: Option<u64>,
	observation_id: Uuid,
	baseline: &[PackageRecord],
	changes: Vec<OsPackageChange>,
) -> Result<u64> {
	let encoded = encode_package_baseline(pod_generation, baseline)?;
	store
		.transact_task(
			outside,
			auth.workspace_id,
			auth.task_id,
			move |state, now| {
				state.record_pod_packages(
					auth,
					expected_revision,
					observation_id,
					encoded.clone(),
					changes.clone(),
					now,
				)
			},
		)
		.await
}

fn is_route_unsupported(error: &Error) -> bool {
	RunnerRefusal::of(error)
		.is_some_and(|r| r.code == ExecutionPodErrorCode::RouteNotFound || r.status == 404)
}

fn is_permanent_scratch_refusal(error: &Error) -> bool {
	RunnerRefusal::of(error)
		.and_then(RunnerRefusal::scratch_save_failure)
		.is_some_and(|kind| !kind.is_transient())
}

#[derive(Clone, Debug)]
struct ObservedPackages {
	packages: Vec<PackageRecord>,
	present_managers: BTreeSet<PackageManager>,
}

fn decode_observed_packages(
	response: aidash_runner_protocol::task::PackageInventoryResponse,
) -> Option<ObservedPackages> {
	if !response.complete {
		return None;
	}
	let packages: Vec<PackageRecord> = response
		.packages
		.into_iter()
		.filter_map(|pkg| {
			let manager = PackageManager::parse(&pkg.manager)?;
			Some(PackageRecord {
				manager,
				name: pkg.name,
				version: pkg.version,
				source: pkg.source,
			})
		})
		.collect();
	let mut present_managers: BTreeSet<PackageManager> = response
		.present_managers
		.iter()
		.filter_map(|m| PackageManager::parse(m))
		.collect();
	// Back-compat for legacy/mock Runners that omit `present_managers` when packages are non-empty.
	if present_managers.is_empty() && !packages.is_empty() {
		for pkg in &packages {
			present_managers.insert(pkg.manager);
		}
	}
	Some(ObservedPackages {
		packages,
		present_managers,
	})
}

/// R2-M6: If any package manager observed in `before` disappeared from `after.present_managers`,
/// treat the observation as incomplete so a vanished DB never emits spurious `Removed` deltas.
fn has_missing_manager(before: &[PackageRecord], after: &ObservedPackages) -> bool {
	before
		.iter()
		.map(|pkg| pkg.manager)
		.collect::<BTreeSet<_>>()
		.into_iter()
		.any(|mgr| !after.present_managers.contains(&mgr))
}

fn to_domain_changes(
	deltas: Vec<aidash_scratch_archive::packages::PackageDelta>,
	at: DateTime<Utc>,
) -> Vec<OsPackageChange> {
	deltas
		.into_iter()
		.map(|delta| OsPackageChange {
			change: match delta.change {
				PackageChangeKind::Installed => DomainPackageChangeKind::Installed,
				PackageChangeKind::Upgraded => DomainPackageChangeKind::Upgraded,
				PackageChangeKind::Removed => DomainPackageChangeKind::Removed,
			},
			manager: match delta.manager {
				PackageManager::Dpkg => OsPackageManager::Dpkg,
				PackageManager::Apk => OsPackageManager::Apk,
				PackageManager::Rpm => OsPackageManager::Rpm,
			},
			name: delta.name,
			previous: delta.previous,
			version: delta.version,
			source: delta.source,
			at,
		})
		.collect()
}

/// Join recorded `.deb` download URLs onto dpkg `Installed`/`Upgraded` changes by comparing
/// `(name, version)` without epoch (EG19). Unmatched changes keep `source: None` (never guessed).
pub(crate) fn enrich_deb_sources(
	changes: &mut [OsPackageChange],
	sources: &BTreeMap<(String, String), String>,
) {
	if sources.is_empty() {
		return;
	}
	for change in changes {
		if change.manager != OsPackageManager::Dpkg
			|| !matches!(
				change.change,
				DomainPackageChangeKind::Installed | DomainPackageChangeKind::Upgraded
			) {
			continue;
		}
		if let Some(version) = change.version.as_deref() {
			let key = (
				change.name.clone(),
				aidash_domain::package_download::deb_version_without_epoch(version).to_owned(),
			);
			if let Some(url) = sources.get(&key) {
				change.source = Some(url.clone());
			}
		}
	}
}

enum PackageFetch {
	Observed(ObservedPackages),
	Unsupported,
	Failed,
}

async fn fetch_pod_packages(
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	lease: &PodLease,
) -> PackageFetch {
	match runner.http.pod(lease).packages(outside).await {
		Ok(reply) => match decode_observed_packages(reply) {
			Some(decoded) => PackageFetch::Observed(decoded),
			None => {
				tracing::warn!(
					run_id = %lease.scope.id(),
					"ignoring incomplete OS package inventory from Pod"
				);
				PackageFetch::Failed
			}
		},
		Err(error) if is_route_unsupported(&error) => PackageFetch::Unsupported,
		Err(error) => {
			tracing::debug!(run_id = %lease.scope.id(), %error, "failed to read Pod package inventory");
			PackageFetch::Failed
		}
	}
}

async fn commit_host_packages_with_retry(
	host: &dyn PodHost,
	outside: &mut OutsideTx,
	pod_generation: NonZeroU64,
	expected_revision: Option<u64>,
	baseline: Vec<PackageRecord>,
	changes: Vec<OsPackageChange>,
) -> Result<u64> {
	// R3-M4: Allocate ONE stable observation_id for the entire retry sequence so replaying
	// after a lost DB commit response short-circuits cleanly without duplicating events.
	let observation_id = Uuid::new_v4();
	let delays = [
		Duration::ZERO,
		Duration::from_millis(100),
		Duration::from_millis(250),
	];
	let mut last_err = None;
	for delay in delays {
		if !delay.is_zero() {
			tokio::time::sleep(delay).await;
		}
		match host
			.commit_pod_packages(
				outside,
				pod_generation,
				expected_revision,
				observation_id,
				baseline.clone(),
				changes.clone(),
			)
			.await
		{
			Ok(rev) => return Ok(rev),
			Err(error) if matches!(error, Error::Conflict(_)) || error.is_forbidden() => {
				return Err(error);
			}
			Err(error) => last_err = Some(error),
		}
	}
	Err(last_err.expect("at least one attempt"))
}

async fn observe_package_baseline(
	host: &dyn PodHost,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	lease: &PodLease,
	pod_generation: NonZeroU64,
) -> Result<Option<LoadedPackageBaseline>> {
	let existing = host.load_package_baseline(outside, pod_generation).await?;
	let reconcile_pending = host
		.is_package_reconcile_pending(outside, pod_generation)
		.await?;
	let fetched = fetch_pod_packages(outside, runner, lease).await;
	match (existing, fetched) {
		(saved, PackageFetch::Unsupported) => {
			if reconcile_pending {
				host.clear_package_reconcile_pending(outside, pod_generation)
					.await;
			}
			Ok(saved)
		}
		(Some(saved), PackageFetch::Failed) => {
			// R4-M2: When a prior command left pending/unverified package changes, refuse to
			// execute a new command until a complete inventory scan succeeds and reconciles it.
			if reconcile_pending {
				return Err(Error::Unavailable(
					"Cannot verify pending OS package changes before running next command".into(),
				));
			}
			Ok(Some(saved))
		}
		(None, PackageFetch::Failed) => {
			// R5-M2: On a Runner that supports `/packages`, never let the first command execute
			// blind without a baseline; otherwise packages installed by command #1 get absorbed
			// into command #2's initial baseline with no `Installed` history.
			Err(Error::Unavailable(
				"Cannot capture initial OS package baseline before running command".into(),
			))
		}
		(Some(saved), PackageFetch::Observed(live)) => {
			if has_missing_manager(&saved.records, &live) {
				tracing::warn!(
					run_id = %host.authority().run_id,
					"ignoring pre-command package scan missing a previously observed package manager DB"
				);
				if reconcile_pending {
					return Err(Error::Unavailable(
						"Incomplete OS package inventory while pending package changes await reconciliation"
							.into(),
					));
				}
				return Ok(Some(saved));
			}
			// R2-M5 & R3-M3: If a previous command's package commit failed transiently,
			// reconcile and commit that pending diff BEFORE the new command can mutate or
			// reverse it. Propagate failure when retries exhaust so a mutating command
			// (such as `apt remove`) never erases uncommitted package history!
			let pending = diff_packages(&saved.records, &live.packages);
			if !pending.is_empty() {
				let mut changes = to_domain_changes(pending, Utc::now());
				if let Ok(sources) = host.deb_download_sources(outside).await {
					enrich_deb_sources(&mut changes, &sources);
				}
				let rev = commit_host_packages_with_retry(
					host,
					outside,
					pod_generation,
					saved.revision,
					live.packages.clone(),
					changes,
				)
				.await?;
				host.clear_package_reconcile_pending(outside, pod_generation)
					.await;
				return Ok(Some(LoadedPackageBaseline {
					records: live.packages,
					revision: Some(rev),
				}));
			}
			if reconcile_pending {
				host.clear_package_reconcile_pending(outside, pod_generation)
					.await;
			}
			Ok(Some(saved))
		}
		(None, PackageFetch::Observed(live)) => {
			let rev = commit_host_packages_with_retry(
				host,
				outside,
				pod_generation,
				None,
				live.packages.clone(),
				Vec::new(),
			)
			.await?;
			host.clear_package_reconcile_pending(outside, pod_generation)
				.await;
			Ok(Some(LoadedPackageBaseline {
				records: live.packages,
				revision: Some(rev),
			}))
		}
	}
}

async fn capture_package_diff(
	host: &dyn PodHost,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	pod_generation: NonZeroU64,
	before: Option<LoadedPackageBaseline>,
) {
	let before = match before {
		Some(before) => before,
		None => match host.load_package_baseline(outside, pod_generation).await {
			Ok(Some(saved)) => saved,
			_ => return,
		},
	};
	let Ok(lease) = host.lease(outside, pod_generation).await else {
		host.mark_package_reconcile_pending(outside, pod_generation)
			.await;
		return;
	};
	let after = match fetch_pod_packages(outside, runner, &lease).await {
		PackageFetch::Observed(after) => after,
		PackageFetch::Unsupported => {
			host.clear_package_reconcile_pending(outside, pod_generation)
				.await;
			return;
		}
		PackageFetch::Failed => {
			host.mark_package_reconcile_pending(outside, pod_generation)
				.await;
			return;
		}
	};
	if has_missing_manager(&before.records, &after) {
		tracing::warn!(
			run_id = %host.authority().run_id,
			"ignoring incomplete post-command package scan missing a previously observed manager DB"
		);
		host.mark_package_reconcile_pending(outside, pod_generation)
			.await;
		return;
	}
	let deltas = diff_packages(&before.records, &after.packages);
	if deltas.is_empty() {
		host.clear_package_reconcile_pending(outside, pod_generation)
			.await;
		return;
	}
	let mut changes = to_domain_changes(deltas, Utc::now());
	if let Ok(sources) = host.deb_download_sources(outside).await {
		enrich_deb_sources(&mut changes, &sources);
	}
	// M1, R2-M5, R3-M4 & R4-M2: Baseline and events commit together with stable observation_id;
	// if commit still fails, mark reconciliation pending so the next command must reconcile
	// from a complete observation before executing.
	match commit_host_packages_with_retry(
		host,
		outside,
		pod_generation,
		before.revision,
		after.packages,
		changes,
	)
	.await
	{
		Ok(_) => {
			host.clear_package_reconcile_pending(outside, pod_generation)
				.await;
		}
		Err(error) => {
			host.mark_package_reconcile_pending(outside, pod_generation)
				.await;
			tracing::warn!(
				run_id = %host.authority().run_id,
				%error,
				"failed to commit OS package changes and updated baseline"
			);
		}
	}
}

/// Flush any final OS package changes observed on a Pod right after `pods/suspend`
/// (for example when a command was interrupted mid-install by Pause or timeout, or
/// after a Worker failover whose durable baseline lives in `context_state`).
pub(super) async fn sync_packages_if_tracked(
	store: &Store,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	lease: &PodLease,
	auth: RunAuthority,
	pod_generation: NonZeroU64,
) {
	let Ok(Some(before)) =
		load_durable_package_baseline(store, outside, auth, pod_generation).await
	else {
		return;
	};
	let PackageFetch::Observed(after) = fetch_pod_packages(outside, runner, lease).await else {
		return;
	};
	if has_missing_manager(&before.records, &after) {
		tracing::warn!(
			run_id = %auth.run_id,
			"ignoring incomplete post-suspend package scan missing a previously observed manager DB"
		);
		return;
	}
	let deltas = diff_packages(&before.records, &after.packages);
	if deltas.is_empty() {
		let _ = store
			.set_seeded_pod_flags(outside, auth, pod_generation, None, Some(false))
			.await;
		return;
	}
	let mut changes = to_domain_changes(deltas, Utc::now());
	if let Ok(sources) = store.deb_download_sources(outside, auth).await {
		enrich_deb_sources(&mut changes, &sources);
	}
	let observation_id = Uuid::new_v4();
	for delay in [
		Duration::ZERO,
		Duration::from_millis(100),
		Duration::from_millis(250),
	] {
		if !delay.is_zero() {
			tokio::time::sleep(delay).await;
		}
		match commit_durable_pod_packages(
			store,
			outside,
			auth,
			pod_generation,
			before.revision,
			observation_id,
			&after.packages,
			changes.clone(),
		)
		.await
		{
			Ok(_) => return,
			Err(error) if matches!(error, Error::Conflict(_)) || error.is_forbidden() => return,
			Err(error) => {
				tracing::debug!(run_id = %auth.run_id, %error, "could not record post-suspend OS package diff");
			}
		}
	}
}

/// The lease of the requests of one sync.
struct SyncLease {
	pod_generation: NonZeroU64,
	last: Option<(Instant, PodLease)>,
}

impl SyncLease {
	fn new(pod_generation: NonZeroU64) -> Self {
		Self {
			pod_generation,
			last: None,
		}
	}

	async fn current(&mut self, host: &dyn PodHost, outside: &mut OutsideTx) -> Result<PodLease> {
		if let Some((asked, lease)) = self.last
			&& asked.elapsed() < LEASE_SHARED_FOR
		{
			return Ok(lease);
		}
		self.fresh(host, outside).await
	}

	async fn fresh(&mut self, host: &dyn PodHost, outside: &mut OutsideTx) -> Result<PodLease> {
		let asked = Instant::now();
		let lease = host.lease(outside, self.pod_generation).await?;
		self.last = Some((asked, lease));
		Ok(lease)
	}
}

/// Every file in the Pod's Scratch Space. The Runner answers in pages, and only the whole list can
/// tell that a file is gone.
async fn remote_files(
	host: &dyn PodHost,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	leases: &mut SyncLease,
) -> Result<Inventory> {
	let mut files = Inventory::new();
	let mut after = None;
	loop {
		let lease = leases.current(host, outside).await?;
		let page = runner
			.http
			.pod(&lease)
			.file_manifest(
				outside,
				&FileManifestRequest {
					scratch_space_id: host.authority().run_id.to_string(),
					root: ".".into(),
					ignore_files: vec![],
					exclude: vec![".aidash/**".into()],
					include: vec![],
					max_files: None,
					after: after.clone(),
					missing_ok: true,
				},
			)
			.await?;
		let last = page.files.last().map(|file| file.path.clone());
		for file in page.files {
			let path = file.path.trim_start_matches("./").to_owned();
			files.insert(path, (file.size, file.sha256));
		}
		if !page.truncated {
			return Ok(files);
		}
		if last.is_none() || last == after {
			return Err(Error::Conflict("Incomplete file list of the Pod".into()));
		}
		after = last;
	}
}

/// Whether the Runner lists `path`, so that a file missing from its list is gone.
/// Keeps `.git/` in sync with the Execution Pod (ADR 0295 CK4).
fn is_listed(path: &str) -> bool {
	let mut parts = path.split('/');
	!path.is_empty()
		&& !parts
			.next()
			.is_some_and(|part| part.eq_ignore_ascii_case(".aidash"))
}

/// What the Scratch Space here has.
async fn inventory(
	host: &dyn PodHost,
	outside: &mut OutsideTx,
) -> std::result::Result<Inventory, SyncError> {
	let files = host.files(outside).await?;
	Ok(files
		.into_iter()
		.map(|(path, bytes, sha256)| (path, (bytes.len() as u64, sha256)))
		.collect())
}

fn read_local_file(path: PathBuf) -> io::Result<Vec<u8>> {
	fs::read(path)
}

/// Upload one regular file to the Execution Pod in 1 MiB chunks preserving its POSIX mode.
async fn upload_file_chunks(
	host: &dyn PodHost,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	leases: &mut SyncLease,
	path: &str,
	bytes: &[u8],
	mode: u32,
) -> std::result::Result<(), SyncError> {
	let run = host.authority().run_id.to_string();
	let mut offset = 0usize;
	loop {
		let end = (offset + CHUNK_BYTES).min(bytes.len());
		let final_chunk = end == bytes.len();
		let lease = leases.current(host, outside).await?;
		let written = runner
			.http
			.pod(&lease)
			.file_write(
				outside,
				&FileWriteRequest {
					scratch_space_id: run.clone(),
					run_id: run.clone(),
					path: path.to_owned(),
					data: STANDARD.encode(&bytes[offset..end]),
					offset: offset as u64,
					final_chunk,
					mode: Some(mode & 0o777),
				},
			)
			.await?;
		if written.size != end as u64 {
			return Err(Error::Conflict("Incomplete Scratch sync to Pod".into()).into());
		}
		if final_chunk {
			return Ok(());
		}
		offset = end;
	}
}

/// Bring the files here into the Pod. Returns what is the same on both sides then (plus the
/// complete set of local paths for legacy deletion detection). A file that only the Pod has is
/// not among it, because it still has to come here.
async fn sync_to_pod(
	host: &dyn PodHost,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	ensured: &EnsuredPod,
) -> std::result::Result<SyncedToPod, SyncError> {
	let mut leases = SyncLease::new(ensured.pod_generation);

	// R3-H3: Determine initial restore strictly from durable `(pod_seeded, last_command_pod_gen)`
	// instead of inferring from `reused` / `first_attach`, so crashes between `pod_attached`
	// and `finalize_pod_seed` (or lost PUT replies) still perform an idempotent full restore.
	let seed_state = host.pod_seed_state(outside).await?;
	let already_seeded = seed_state.seeded.as_ref().is_some_and(|s| {
		s.pod_generation == ensured.pod_generation.get()
			&& (s.pod_uid == ensured.pod_uid || ensured.pod_uid.is_empty())
	});
	let already_ran_on_pod = seed_state.last_command_pod_generation == Some(ensured.pod_generation);
	let needs_initial_restore = !already_seeded && !already_ran_on_pod;

	// H4, H5, R3-H1 & R3-M2: When attaching to an unseeded Pod, refresh the Worker mirror if
	// an older Pod died with newer Periodic checkpoints, then stream the unfiltered live tree
	// via `PUT scratch/archive` BEFORE enumerating files so `.git`, symlinks, POSIX modes,
	// `node_modules/`, and >64 MiB deliverables arrive intact.
	let mut restored_source = None;
	if needs_initial_restore {
		restored_source = host
			.prepare_mirror_for_initial_seed(outside, ensured.pod_generation)
			.await?;
		let lease = leases.current(host, outside).await?;
		match host
			.pack_live_for_pod(outside, lease.capacity.storage_bytes)
			.await
		{
			Ok(LiveArchive::Empty) => {
				host.finalize_pod_seed(outside, ensured, restored_source)
					.await?;
				return Ok(SyncedToPod::default());
			}
			Ok(LiveArchive::Packed(spool)) => {
				// R2-M3: Packing large archives can take >30 s; always refresh the lease
				// right before submitting the HTTP upload envelope.
				let fresh_lease = leases.fresh(host, outside).await?;
				// `replace: true` is safe and idempotent because no command has executed on
				// this incarnation before `finalize_pod_seed` commits.
				match runner
					.http
					.pod(&fresh_lease)
					.scratch_archive_write(
						outside,
						fresh_lease.capacity.storage_bytes,
						true,
						spool.path(),
					)
					.await
				{
					Ok(_) => {
						host.finalize_pod_seed(outside, ensured, restored_source)
							.await?;
						return Ok(SyncedToPod::default());
					}
					Err(error) if is_route_unsupported(&error) => {}
					Err(error) => return Err(error.into()),
				}
			}
			Ok(LiveArchive::Unsupported) => {}
			Err(SaveError::Refused(kind)) if !kind.is_transient() => {
				return Err(SyncError::Refused(format!(
					"{}: {}",
					kind.code(),
					kind.advice()
				)));
			}
			Err(SaveError::Refused(kind)) => {
				return Err(Error::Unavailable(format!(
					"Could not prepare Scratch archive for Pod ({})",
					kind.code()
				))
				.into());
			}
			Err(SaveError::Failed(error)) => return Err(error.into()),
		}
	}

	// R3-H2 & R4-M1: When the live Pod still holds unsynced changes from an earlier command (e.g.
	// `FilesRefused`, `TooLarge`, or interrupted sync refusal), NEVER upload untouched stale Worker
	// mirror files that would resurrect files deleted inside the Pod; upload ONLY Agent-edited
	// paths, while still returning the complete set of local paths so legacy per-file
	// `sync_from_pod` can remove Pod-deleted files from the Worker mirror.
	if !needs_initial_restore {
		let durable_unsynced = seed_state
			.seeded
			.as_ref()
			.is_some_and(|s| s.pod_generation == ensured.pod_generation.get() && s.mirror_unsynced);
		if let Some(dirty_paths) =
			host.unsynced_pod_dirty_paths(ensured.pod_generation, durable_unsynced)
		{
			let mut known = Inventory::new();
			let mut local_paths = BTreeSet::new();
			if let Some(meta) = host.local_file_meta(outside).await? {
				for (path, ..) in &meta {
					local_paths.insert(path.clone());
				}
				if !dirty_paths.is_empty() {
					let to_upload: Vec<_> = meta
						.into_iter()
						.filter(|(path, ..)| dirty_paths.contains(path))
						.collect();
					if let Some((path, size, ..)) = to_upload
						.iter()
						.find(|(_, size, ..)| *size > MAX_SYNC_FILE_BYTES)
					{
						return Err(SyncError::TooLarge {
							path: path.clone(),
							size: *size,
						});
					}
					for (path, size, mode, sha256, abs_path) in to_upload {
						let bytes = on_disk(outside, move || read_local_file(abs_path)).await?;
						upload_file_chunks(host, outside, runner, &mut leases, &path, &bytes, mode)
							.await?;
						known.insert(path, (size, sha256));
					}
				}
			}
			return Ok(SyncedToPod { known, local_paths });
		}
	}

	let remote = remote_files(host, outside, runner, &mut leases).await?;
	if let Some(meta) = host.local_file_meta(outside).await? {
		let mut known = Inventory::new();
		let mut to_upload = Vec::new();
		for (path, size, mode, sha256, abs_path) in meta {
			if remote.get(&path) == Some(&(size, sha256.clone())) {
				known.insert(path, (size, sha256));
			} else {
				to_upload.push((path, size, mode, sha256, abs_path));
			}
		}
		// Reject any oversized modified file BEFORE uploading anything to the Pod so a refused
		// sync never mutates remote files partially.
		if let Some((path, size, ..)) = to_upload
			.iter()
			.find(|(_, size, ..)| *size > MAX_SYNC_FILE_BYTES)
		{
			return Err(SyncError::TooLarge {
				path: path.clone(),
				size: *size,
			});
		}
		for (path, size, mode, sha256, abs_path) in to_upload {
			let bytes = on_disk(outside, move || read_local_file(abs_path)).await?;
			upload_file_chunks(host, outside, runner, &mut leases, &path, &bytes, mode).await?;
			known.insert(path, (size, sha256));
		}
		if needs_initial_restore {
			host.finalize_pod_seed(outside, ensured, restored_source)
				.await?;
		}
		let local_paths = known.keys().cloned().collect();
		return Ok(SyncedToPod { known, local_paths });
	}

	let local = host.files(outside).await?;
	let mut known = Inventory::new();
	for (path, bytes, sha256) in local {
		let size = bytes.len() as u64;
		if remote.get(&path) == Some(&(size, sha256.clone())) {
			known.insert(path, (size, sha256));
			continue;
		}
		upload_file_chunks(host, outside, runner, &mut leases, &path, &bytes, 0o644).await?;
		known.insert(path, (size, sha256));
	}
	if needs_initial_restore {
		host.finalize_pod_seed(outside, ensured, restored_source)
			.await?;
	}
	let local_paths = known.keys().cloned().collect();
	Ok(SyncedToPod { known, local_paths })
}

/// Why the files did not come from here to a Pod, or from there.
#[derive(Debug, thiserror::Error)]
enum SyncError {
	#[error(
		"{path} has {size} bytes. A file in the Scratch Space can have up to {MAX_SYNC_FILE_BYTES} \
		 bytes (64 MiB)."
	)]
	TooLarge { path: String, size: u64 },
	#[error("{0}")]
	Refused(String),
	#[error(transparent)]
	Other(#[from] Error),
}

/// Files from the Pod that wait on the disk until all of them are here.
struct Spooled {
	file: fs::File,
	// Release the bytes only after closing the file, including on cancellation.
	_quota: Option<SpoolFile>,
	/// The path and size of each, in order.
	files: Vec<(String, usize)>,
}

impl Spooled {
	fn write(files: Vec<(String, Vec<u8>)>, quota: Option<SpoolFile>) -> io::Result<Self> {
		let mut file = match &quota {
			Some(file) => {
				use std::os::unix::fs::OpenOptionsExt;
				fs::OpenOptions::new()
					.read(true)
					.write(true)
					.create_new(true)
					.mode(0o600)
					.open(file.path())?
			}
			None => scratch::spool()?,
		};
		let mut sizes = Vec::with_capacity(files.len());
		for (path, bytes) in files {
			file.write_all(&bytes)?;
			sizes.push((path, bytes.len()));
		}
		Ok(Self {
			file,
			files: sizes,
			_quota: quota,
		})
	}

	fn read(mut self) -> io::Result<Vec<(String, Vec<u8>)>> {
		self.file.rewind()?;
		self.files
			.into_iter()
			.map(|(path, size)| {
				let mut bytes = vec![0; size];
				self.file.read_exact(&mut bytes)?;
				Ok((path, bytes))
			})
			.collect()
	}
}

async fn on_disk<T: Send + 'static>(
	outside: &mut OutsideTx,
	work: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T> {
	outside
		.exclusive(async || {
			tokio::task::spawn_blocking(work)
				.await
				.map_err(|err| Error::Port(Box::new(err)))?
				.map_err(|err| Error::Port(Box::new(err)))
		})
		.await
}

/// Bring the files of the Pod of `pod_generation` here. Nothing changes here before all of them
/// have come, because the Pod can be lost at any time. If one is too large, nothing changes at all.
async fn sync_from_pod(
	host: &dyn PodHost,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	pod_generation: NonZeroU64,
	known: &Inventory,
) -> std::result::Result<(), SyncError> {
	sync_from_pod_with_local_paths(host, outside, runner, pod_generation, known, None).await
}

async fn sync_from_pod_with_local_paths(
	host: &dyn PodHost,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	pod_generation: NonZeroU64,
	known: &Inventory,
	local_paths: Option<&BTreeSet<String>>,
) -> std::result::Result<(), SyncError> {
	let run = host.authority().run_id.to_string();
	let mut leases = SyncLease::new(pod_generation);
	// H4 & H5: Prefer unfiltered streaming archive sync so `.git`, symlinks (including
	// deleted symlinks), POSIX modes, `node_modules/`, and >64 MiB files round-trip intact.
	let archive_lease = leases.current(host, outside).await?;
	if host
		.sync_from_pod_archive(outside, runner, &archive_lease)
		.await?
	{
		return Ok(());
	}
	let mut remote = remote_files(host, outside, runner, &mut leases).await?;
	remote.retain(|path, _| is_listed(path));
	if let Some((path, (size, _))) = remote
		.iter()
		.find(|(_, (size, _))| *size > MAX_SYNC_FILE_BYTES)
	{
		return Err(SyncError::TooLarge {
			path: path.clone(),
			size: *size,
		});
	}
	// R4-M1: Compute deletions against the full local file set (`local_paths`) when supplied
	// so unsynced legacy-Runner turns still remove Pod-deleted files from the Worker mirror.
	let stale: Vec<String> = match local_paths {
		Some(paths) => paths
			.iter()
			.filter(|path| is_listed(path) && !remote.contains_key(path.as_str()))
			.cloned()
			.collect(),
		None => known
			.keys()
			.filter(|path| is_listed(path) && !remote.contains_key(path.as_str()))
			.cloned()
			.collect(),
	};
	let mut spooled = Vec::new();
	let mut fetched = Vec::new();
	let mut held = 0;
	for (path, (size, sha256)) in remote {
		if known.get(&path) == Some(&(size, sha256)) {
			continue;
		}
		let mut bytes = Vec::with_capacity(size as usize);
		let mut offset = 0u64;
		loop {
			let lease = leases.current(host, outside).await?;
			let chunk = runner
				.http
				.pod(&lease)
				.file_read(
					outside,
					&FileReadRequest {
						scratch_space_id: run.clone(),
						path: path.clone(),
						offset: Some(offset),
						limit: CHUNK_BYTES as u32,
					},
				)
				.await?;
			let decoded = STANDARD
				.decode(&chunk.data)
				.map_err(|_| Error::Conflict("Invalid base64 chunk from Pod".into()))?;
			bytes.extend_from_slice(&decoded);
			if chunk.eof || chunk.next_offset >= chunk.size || decoded.is_empty() {
				break;
			}
			offset = chunk.next_offset;
		}
		held += bytes.len();
		fetched.push((path, bytes));
		if held >= SAVE_AT_BYTES {
			let files = std::mem::take(&mut fetched);
			// Earlier batches still hold their bytes. Waiting for them would deadlock.
			let spool = host.spool();
			let quota = if spool.directory().is_some() {
				Some(
					spool
						.try_create(
							&host.authority().workspace_id.to_string(),
							held as u64,
							"pod_sync",
						)
						.map_err(Error::from)?,
				)
			} else {
				None
			};
			spooled.push(on_disk(outside, move || Spooled::write(files, quota)).await?);
			held = 0;
		}
	}
	// Before anything is saved, because a directory may have taken the place of a file.
	host.remove(outside, stale).await?;
	host.save(outside, fetched).await?;
	for files in spooled {
		let files = on_disk(outside, move || files.read()).await?;
		host.save(outside, files).await?;
	}
	Ok(())
}

fn decode_stream(encoded: Option<&str>) -> String {
	let Some(raw) = encoded.filter(|s| !s.is_empty()) else {
		return String::new();
	};
	match STANDARD.decode(raw) {
		Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
		Err(_) => raw.to_owned(),
	}
}

fn ended_the_pod(result: &CommandResult) -> bool {
	result.error_code.as_deref() == Some("memory_limit_exceeded")
}

fn refused_with(error: &Error) -> Option<&ExecutionPodErrorCode> {
	RunnerRefusal::of(error).map(|refusal| &refusal.code)
}

/// Whether the Runner is sure that the command never started. Once nothing can start in its Pod any
/// more either, it can be sent again.
fn never_started(error: &Error) -> bool {
	refused_with(error) == Some(&ExecutionPodErrorCode::CommandNotFound)
}

/// The refusal of a command that the Runner will not take as the Agent wrote it. It has no record of
/// it then, and no Pod would take it either.
fn refused_as_invalid(error: &Error) -> Option<&RunnerRefusal> {
	use ExecutionPodErrorCode as Code;
	RunnerRefusal::of(error)
		.filter(|refusal| matches!(refusal.code, Code::InvalidRequest | Code::RequestTooLarge))
}

/// Whether the Runner has lost track of the command, which may have run.
fn is_untraceable(error: &Error) -> bool {
	refused_with(error) == Some(&ExecutionPodErrorCode::CommandConflict)
}

/// Whether the Pod itself is gone, and with it the files in it.
fn is_pod_gone(error: &Error) -> bool {
	use ExecutionPodErrorCode as Code;
	matches!(
		refused_with(error),
		Some(
			Code::StaleGeneration
				| Code::PodDiscarded
				| Code::PodInterrupted
				| Code::PodIdentityMissing
				| Code::NodeLost
				| Code::AdmissionUnverified
		)
	)
}

/// Whether the Runner cannot reach the Pod, which may be gone.
fn is_pod_out_of_reach(error: &Error) -> bool {
	use ExecutionPodErrorCode as Code;
	matches!(
		refused_with(error),
		Some(Code::RunnerUnavailable | Code::PodUnavailable)
	)
}

/// What an Agent is told about a command that did not end with its result and its files here.
enum Unsettled {
	/// A file that is here already. The command did not run.
	TooLargeToSend {
		words: String,
	},
	/// The live Scratch tree could not be packed for the Pod (e.g. too many files, FIFO, quota).
	RefusedToSend {
		words: String,
	},
	/// The Runner did not take the command, which did not run.
	Invalid {
		words: String,
	},
	OutcomeUnknown,
	FilesLost {
		result: Value,
	},
	FileTooLarge {
		words: String,
		result: Value,
	},
	FilesRefused {
		words: String,
		result: Value,
	},
}

impl Explain for Unsettled {
	fn explain(&self) -> Explanation {
		// The output of the command and the names of its files can hold anybody's words.
		let unrecorded = |words: String| Quote::new(QuoteAuthor::Unrecorded, words);
		match self {
			Self::TooLargeToSend { words } => Explanation::new(
				agent_code!("scratch_file_too_large"),
				statement!(
					"The command did not run, because a file in the Scratch Space is too large to be there for it. No file was changed. Make the file smaller or delete it with the file tools, and then call this again."
				),
				SameCall::FailsAgain,
			)
			.quoting(unrecorded(words.clone())),
			Self::RefusedToSend { words } => Explanation::new(
				agent_code!("command_files_refused"),
				statement!(
					"The command did not run, because the Scratch Space files could not be prepared for the Pod for the reason quoted here. No file was changed. Fix the reported issue with the file tools, and then call this again."
				),
				SameCall::FailsAgain,
			)
			.quoting(unrecorded(words.clone())),
			Self::Invalid { words } => Explanation::new(
				agent_code!("command_invalid"),
				statement!(
					"The command did not run, because the Runner refused the call as invalid. Its words are quoted here. Give cwd as a path relative to the Scratch Space, without a leading slash and without a .. part. Keep the command short, without NUL characters: put long code in a file and run that."
				),
				SameCall::FailsAgain,
			)
			.quoting(unrecorded(words.clone())),
			Self::OutcomeUnknown => Explanation::new(
				agent_code!("command_outcome_unknown"),
				statement!(
					"The Worker that sent this command was replaced, and the record of the command is lost. The command may have run in part or in full. It was not run again, and changes it made to files may be missing."
				),
				SameCall::Unknown,
			),
			Self::FilesLost { result } => Explanation::new(
				agent_code!("command_files_lost"),
				statement!(
					"The command ran, and its result is quoted here. The Pod that it ran in is gone, so changes it made to files may be missing. It was not run again."
				),
				SameCall::Unknown,
			)
			.quoting(unrecorded(result.to_string())),
			Self::FileTooLarge { words, result } => Explanation::new(
				agent_code!("scratch_file_too_large"),
				statement!(
					"The command ran, and its result is quoted here. It left a file that is too large to keep, so none of its changes to files were saved. The files are as they were before the command."
				),
				SameCall::Unknown,
			)
			.quoting(unrecorded(words.clone()))
			.quoting(unrecorded(result.to_string())),
			Self::FilesRefused { words, result } => Explanation::new(
				agent_code!("command_files_refused"),
				statement!(
					"The command ran, and its result is quoted here. Its changes to files could not all be saved, for the reason that is quoted too."
				),
				SameCall::Unknown,
			)
			.quoting(unrecorded(words.clone()))
			.quoting(unrecorded(result.to_string())),
		}
	}
}

fn format_command_result(result: &CommandResult) -> Value {
	json!({
		"status": result.status,
		"exit_code": result.exit_code,
		"stdout": decode_stream(result.stdout.as_deref()),
		"stderr": decode_stream(result.stderr.as_deref()),
		"truncated": result.truncated.unwrap_or(false),
		"error_code": result.error_code,
		"message": result.message,
	})
}

pub(super) struct PodExecution {
	pub auth: RunAuthority,
	pub judge: bool,
	pub operation_id: Uuid,
	pub code: String,
	pub cwd: Option<String>,
	pub timeout_seconds: Option<u32>,
	pub recovering: bool,
	/// See [`aidash_harness::Invocation::started_in`].
	pub started_in: Option<ExecutionGeneration>,
}

pub(super) async fn execute_command(
	store: &Store,
	outside: &mut OutsideTx,
	call: PodExecution,
) -> Result<AgentResult> {
	let runner = crate::registry::Runner::configured()
		.await?
		.ok_or_else(|| Error::Unavailable("Runner disabled".into()))?;
	let host = RunHost {
		store,
		auth: call.auth,
		judge: call.judge,
	};
	run_command(&host, outside, &runner, call).await
}

/// Run a command once, whichever Workers come and go meanwhile.
///
/// The Run attaches to its Execution Pod first (`host.ensure`), which suspends and rebinds a live
/// Pod from an earlier execution generation (terminating its processes and settling in-flight
/// commands as `interrupted`) or starts a fresh incarnation if the old one was discarded/released.
/// When recovering a command, we then check the journal of the incarnation it was sent to:
/// completed -> sync files (if same incarnation) and return; interrupted -> `OutcomeUnknown`;
/// `command_not_found` -> run it once now.
async fn run_command(
	host: &dyn PodHost,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	call: PodExecution,
) -> Result<AgentResult> {
	let operation = call.operation_id;
	let is_untracked = call.recovering && call.started_in.is_none();
	let sent_to = if call.recovering {
		host.sent_to(outside, operation).await?
	} else {
		None
	};
	let ensured = host.ensure(outside, runner).await?;
	let pod_generation = ensured.pod_generation;
	if let Some(sent_gen) = sent_to {
		match result_of(host, outside, runner, sent_gen, operation).await {
			Ok(result) if sent_gen == pod_generation => {
				return settle_same_pod(host, outside, runner, pod_generation, result).await;
			}
			Ok(result) => {
				if result.status == "interrupted"
					|| matches!(
						result.status.as_str(),
						"running" | "waiting" | "queued" | "starting" | "stopping"
					) {
					return Ok(AgentResult::uncertain(&Unsettled::OutcomeUnknown));
				}
				return Ok(without_files(&result));
			}
			Err(error) if never_started(&error) => {}
			Err(error)
				if is_untraceable(&error) || (sent_gen < pod_generation && is_pod_gone(&error)) =>
			{
				return Ok(AgentResult::uncertain(&Unsettled::OutcomeUnknown));
			}
			Err(error) => return Err(error),
		}
	}
	if is_untracked {
		return Ok(AgentResult::uncertain(&Unsettled::OutcomeUnknown));
	}
	let run = host.authority().run_id.to_string();
	let request = CommandRequest {
		operation_id: operation.to_string(),
		scratch_space_id: run.clone(),
		run_id: run,
		code: CommandCode::Script(call.code),
		expected_session_id: None,
		cwd: call.cwd,
		duty_thread_id: None,
		timeout_seconds: Some(call.timeout_seconds.unwrap_or(120).clamp(1, 300)),
		background: false,
		notify_on_exit: false,
		proxy_credential: host.egress(outside).await?,
		inspect_downloads: host.inspect_downloads(outside).await?,
	};
	let synced = match sync_to_pod(host, outside, runner, &ensured).await {
		Ok(synced) => synced,
		Err(error @ SyncError::TooLarge { .. }) => {
			let words = error.to_string();
			return Ok(AgentResult::rejected(&Unsettled::TooLargeToSend { words }));
		}
		Err(SyncError::Refused(words)) => {
			return Ok(AgentResult::rejected(&Unsettled::RefusedToSend { words }));
		}
		Err(SyncError::Other(ref error)) if is_permanent_scratch_refusal(error) => {
			let words = error.to_string();
			return Ok(AgentResult::rejected(&Unsettled::RefusedToSend { words }));
		}
		Err(SyncError::Other(error)) => return Err(error),
	};
	// R5-M2: Complete pre-command OS package baseline / prior-command reconciliation and
	// pre-command fingerprint BEFORE `host.sending` persists `POD_COMMAND` + `packages_pending = true`,
	// so `observe_package_baseline` distinguishes prior unverified commands from the one about to run.
	let pkg_lease = host.lease(outside, pod_generation).await?;
	let packages_before =
		observe_package_baseline(host, outside, runner, &pkg_lease, pod_generation).await?;
	// R2-M3: Re-fetch fresh lease after package scan (up to 45 s for RPM) and again after
	// pre-command fingerprint so `execute` never uses a stale lease envelope.
	let fp_lease = host.lease(outside, pod_generation).await?;
	// H2 & R2-M1: Capture the pre-command fingerprint BEFORE `execute` so files written immediately
	// after command start are detected on the very first periodic tick, and permanent rule/quota
	// refusals surface immediately (CK26).
	let (periodic_enabled, baseline_fingerprint) =
		initial_periodic_baseline(host, outside, runner, &fp_lease).await;
	host.sending(outside, operation, pod_generation).await?;
	let exec_lease = host.lease(outside, pod_generation).await?;
	// H1: Mark the Pod authoritative BEFORE `execute` so a Pause interrupting the command
	// captures from the suspended Pod rather than overwriting with stale Worker files.
	host.mark_pod_authoritative(pod_generation);
	let started = match runner
		.http
		.pod(&exec_lease)
		.execute(outside, &request)
		.await
	{
		Ok(started) => started,
		Err(error) => {
			if is_pod_gone(&error) {
				let _ = host
					.on_pod_lost_mid_lease(outside, pod_generation, None)
					.await;
			}
			// As an error of the call, every next Worker would send it again.
			let Some(refusal) = refused_as_invalid(&error) else {
				return Err(error);
			};
			let words = refusal.message.clone();
			return Ok(AgentResult::rejected(&Unsettled::Invalid { words }));
		}
	};
	let result = match until_ended(
		host,
		outside,
		runner,
		pod_generation,
		periodic_enabled,
		baseline_fingerprint,
		started,
	)
	.await
	{
		Ok(result) => result,
		Err(error) => {
			if is_pod_gone(&error) {
				let _ = host
					.on_pod_lost_mid_lease(outside, pod_generation, None)
					.await;
			}
			return Err(error);
		}
	};
	if result.status == "interrupted" {
		sync_interrupted_pod(host, outside, runner, pod_generation).await?;
		return Ok(AgentResult::uncertain(&Unsettled::OutcomeUnknown));
	}
	// The memory limit ended the whole Pod, so there is nothing to copy. Persist OutOfMemory
	// immediately and refresh the Worker mirror from any newer committed Periodic checkpoint
	// before returning (ADR 0295 R3-H1, R4-L1).
	if ended_the_pod(&result) {
		host.on_pod_lost_mid_lease(outside, pod_generation, Some(PodReason::OutOfMemory))
			.await?;
		return Ok(with_files(&result));
	}
	capture_package_diff(host, outside, runner, pod_generation, packages_before).await;
	match sync_from_pod_with_local_paths(
		host,
		outside,
		runner,
		pod_generation,
		&synced.known,
		Some(&synced.local_paths),
	)
	.await
	{
		Ok(()) => {
			if let Ok(settled_lease) = host.lease(outside, pod_generation).await {
				let _ = host
					.on_pod_command_settled(outside, runner, &settled_lease)
					.await;
			}
			Ok(with_files(&result))
		}
		Err(error) => not_saved(error, &result),
	}
}

async fn initial_periodic_baseline(
	host: &dyn PodHost,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	lease: &PodLease,
) -> (bool, Option<String>) {
	let quota_bytes = host.quota_bytes();
	match runner
		.http
		.pod(lease)
		.scratch_fingerprint(outside, quota_bytes)
		.await
	{
		Ok(fp) => {
			// R2-M1 defense-in-depth: even if a legacy/mock Runner does not enforce quota
			// inside `scratch_fingerprint`, surface quota excess immediately (CK26).
			if fp.bytes > quota_bytes {
				let _ = host
					.record_checkpoint_failure(
						outside,
						SaveFailureKind::QuotaExceeded {
							bytes: fp.bytes,
							limit: quota_bytes,
							largest: Vec::new(),
						},
					)
					.await;
			}
			(true, Some(fp.digest))
		}
		Err(error) if is_route_unsupported(&error) => (false, None),
		Err(error) => {
			if let Some(kind) =
				RunnerRefusal::of(&error).and_then(RunnerRefusal::scratch_save_failure)
				&& !kind.is_transient()
			{
				let _ = host.record_checkpoint_failure(outside, kind).await;
			}
			// Unknown baseline: allow the first quiet periodic tick to capture rather than skipping.
			(true, None)
		}
	}
}

async fn result_of(
	host: &dyn PodHost,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	pod_generation: NonZeroU64,
	operation: Uuid,
) -> Result<CommandResult> {
	let lease = host.lease(outside, pod_generation).await?;
	runner
		.http
		.pod(&lease)
		.result(outside, &operation.to_string())
		.await
}

/// Stateful periodic checkpoint tracker shared by internal commands (`until_ended`) and
/// External ACP turns (`AcpPodSession::tick_periodic`, ADR 0295 PL1/PL2/CK10).
struct PeriodicTracker {
	enabled: bool,
	last_saved_fingerprint: Option<String>,
	interval: Duration,
	defer_step: Duration,
	quiet_window: i64,
	quota_bytes: u64,
	unsaved_noted: bool,
	unsaved_first_seen: Option<DateTime<Utc>>,
	observed_dirty: Option<(String, Instant)>,
	next_periodic: Instant,
}

impl PeriodicTracker {
	fn new(host: &dyn PodHost, enabled: bool, last_saved_fingerprint: Option<String>) -> Self {
		let interval = host.checkpoint_interval();
		Self {
			enabled,
			last_saved_fingerprint,
			interval,
			defer_step: host.defer_step(),
			quiet_window: host.quiet_window_secs(),
			quota_bytes: host.quota_bytes(),
			unsaved_noted: false,
			unsaved_first_seen: None,
			observed_dirty: None,
			next_periodic: Instant::now() + interval,
		}
	}

	async fn tick(
		&mut self,
		host: &dyn PodHost,
		outside: &mut OutsideTx,
		runner: &crate::registry::Runner,
		pod_generation: NonZeroU64,
		lease: &PodLease,
	) -> Result<()> {
		if !self.enabled || Instant::now() < self.next_periodic {
			return Ok(());
		}
		match runner
			.http
			.pod(lease)
			.scratch_fingerprint(outside, self.quota_bytes)
			.await
		{
			Ok(fp) => {
				// R2-M1 defense-in-depth: report quota excess immediately even if the
				// fingerprint digest did not change since command start.
				if fp.bytes > self.quota_bytes {
					let _ = host
						.record_checkpoint_failure(
							outside,
							SaveFailureKind::QuotaExceeded {
								bytes: fp.bytes,
								limit: self.quota_bytes,
								largest: Vec::new(),
							},
						)
						.await;
					self.next_periodic = Instant::now() + self.interval;
					return Ok(());
				}
				if self.last_saved_fingerprint.as_deref() == Some(fp.digest.as_str()) {
					self.observed_dirty = None;
					self.next_periodic = Instant::now() + self.interval;
					return Ok(());
				}
				if self
					.observed_dirty
					.as_ref()
					.is_none_or(|(digest, _)| digest != &fp.digest)
				{
					self.observed_dirty = Some((fp.digest.clone(), Instant::now()));
				}
				// R2-M8: Preserve the first-observed timestamp across transient DB errors
				// and only mark `unsaved_noted = true` once persistence succeeds.
				let first_seen = *self.unsaved_first_seen.get_or_insert_with(Utc::now);
				if !self.unsaved_noted {
					match host.note_unsaved_change(outside, first_seen).await {
						Ok(()) => self.unsaved_noted = true,
						Err(error) => tracing::debug!(
							run_id = %host.authority().run_id,
							%error,
							"could not record unsaved_since; will retry on next tick"
						),
					}
				}
				// R2-M2: Enforce the full quiet window at millisecond precision (never
				// truncating sub-second mtimes) and wait for digest stability when no
				// mtime is reported (e.g. empty tree after deletion on a legacy mock).
				let quiet_ms = self.quiet_window.max(0).saturating_mul(1_000);
				let now_ms = Utc::now().timestamp_millis();
				let quiet_mtime = if quiet_ms == 0 {
					true
				} else if let Some(ms) = fp.newest_change_unix_ms {
					now_ms.saturating_sub(ms) >= quiet_ms
				} else if let Some(secs) = fp.newest_change_unix {
					let worst_ms = secs.saturating_mul(1_000).saturating_add(999);
					now_ms.saturating_sub(worst_ms) >= quiet_ms
				} else {
					self.observed_dirty.as_ref().is_some_and(|(_, since)| {
						since.elapsed() >= Duration::from_millis(quiet_ms as u64)
					})
				};
				let no_open_writers = fp.open_writers == Some(0);
				if !quiet_mtime || !no_open_writers {
					// CK10: defer capture at 5 s steps without recording a failure.
					self.next_periodic = Instant::now() + self.defer_step;
					return Ok(());
				}
				// R2-M3: Re-fetch fresh lease right before periodic archive capture.
				let save_lease = host.lease(outside, pod_generation).await?;
				match host
					.periodic_checkpoint(outside, runner, &save_lease, &fp.digest)
					.await
				{
					Ok(()) => {
						self.last_saved_fingerprint = Some(fp.digest);
						self.unsaved_noted = false;
						self.unsaved_first_seen = None;
						self.observed_dirty = None;
						self.next_periodic = Instant::now() + self.interval;
					}
					Err(SaveError::Failed(ref err)) if is_route_unsupported(err) => {
						self.enabled = false;
					}
					// H3: TOCTOU mismatch or newly opened writer defers 5 s without failure.
					Err(SaveError::Refused(SaveFailureKind::Unstable)) => {
						self.next_periodic = Instant::now() + self.defer_step;
					}
					Err(SaveError::Refused(kind)) if !kind.is_transient() => {
						self.next_periodic = Instant::now() + self.interval;
					}
					Err(_) => {
						self.next_periodic = Instant::now() + self.defer_step;
					}
				}
			}
			Err(error) if is_route_unsupported(&error) => {
				self.enabled = false;
			}
			Err(error) => {
				if let Some(kind) =
					RunnerRefusal::of(&error).and_then(RunnerRefusal::scratch_save_failure)
					&& !kind.is_transient()
				{
					let _ = host.record_checkpoint_failure(outside, kind).await;
					self.next_periodic = Instant::now() + self.interval;
				} else {
					self.next_periodic = Instant::now() + self.defer_step;
				}
			}
		}
		Ok(())
	}
}

/// Execution Pod session for one External ACP turn (`PL1`, `PL2`, `contracts.md` #8): shares
/// Pod ensuring, `/work` seeding, OS package tracking, authoritative Pod marking, periodic
/// checkpoints, and post-turn sync with internal model commands.
pub(crate) struct AcpPodSession<'a> {
	host: RunHost<'a>,
	runner: &'a crate::registry::Runner,
	pod_generation: NonZeroU64,
	synced: SyncedToPod,
	packages_before: Option<LoadedPackageBaseline>,
	periodic: PeriodicTracker,
}

impl<'a> AcpPodSession<'a> {
	pub(crate) async fn prepare(
		store: &'a Store,
		outside: &mut OutsideTx,
		runner: &'a crate::registry::Runner,
		auth: RunAuthority,
		judge: bool,
		operation: Uuid,
	) -> Result<Self> {
		let host = RunHost { store, auth, judge };
		let ensured = host.ensure(outside, runner).await?;
		let pod_generation = ensured.pod_generation;
		let synced = sync_to_pod(&host, outside, runner, &ensured)
			.await
			.map_err(|error| match error {
				SyncError::TooLarge { path, size } => Error::Invalid(format!(
					"{path} has {size} bytes, exceeding the 64 MiB Pod sync limit"
				)),
				SyncError::Refused(words) => Error::Invalid(words),
				SyncError::Other(err) => err,
			})?;
		let pkg_lease = host.lease(outside, pod_generation).await?;
		let packages_before =
			observe_package_baseline(&host, outside, runner, &pkg_lease, pod_generation).await?;
		let fp_lease = host.lease(outside, pod_generation).await?;
		let (periodic_enabled, baseline_fingerprint) =
			initial_periodic_baseline(&host, outside, runner, &fp_lease).await;
		host.sending(outside, operation, pod_generation).await?;
		host.mark_pod_authoritative(pod_generation);
		let periodic = PeriodicTracker::new(&host, periodic_enabled, baseline_fingerprint);
		Ok(Self {
			host,
			runner,
			pod_generation,
			synced,
			packages_before,
			periodic,
		})
	}

	pub(crate) fn pod_generation(&self) -> NonZeroU64 {
		self.pod_generation
	}

	pub(crate) async fn lease(&self, outside: &mut OutsideTx) -> Result<PodLease> {
		self.host.lease(outside, self.pod_generation).await
	}

	/// Egress credential for the ACP harness process (`aidash-harness-v1`: Workspace allowed hosts
	/// plus the harness's own `vendor_hosts`, ADR 0295 EG27).
	pub(crate) async fn harness_egress(
		&self,
		outside: &mut OutsideTx,
	) -> Result<Option<EgressCredential>> {
		if self.host.judge {
			return Ok(None);
		}
		crate::egress::harness_credential(self.host.store, outside, self.host.auth).await
	}

	/// Egress credential for the Sandbox container in a 2-container delegated turn
	/// (`aidash-run-v1`: Workspace allowed hosts only, never vendor hosts; ADR 0298).
	pub(crate) async fn sandbox_egress(
		&self,
		outside: &mut OutsideTx,
	) -> Result<Option<EgressCredential>> {
		self.host.egress(outside).await
	}

	pub(crate) async fn tick_periodic(
		&mut self,
		outside: &mut OutsideTx,
		lease: &PodLease,
	) -> Result<()> {
		self.periodic
			.tick(&self.host, outside, self.runner, self.pod_generation, lease)
			.await
	}

	pub(crate) async fn finish_pod_lost(self, outside: &mut OutsideTx, reason: Option<PodReason>) {
		let _ = self
			.host
			.on_pod_lost_mid_lease(outside, self.pod_generation, reason)
			.await;
	}

	pub(crate) async fn finish(self, outside: &mut OutsideTx) {
		capture_package_diff(
			&self.host,
			outside,
			self.runner,
			self.pod_generation,
			self.packages_before,
		)
		.await;
		match sync_from_pod_with_local_paths(
			&self.host,
			outside,
			self.runner,
			self.pod_generation,
			&self.synced.known,
			Some(&self.synced.local_paths),
		)
		.await
		{
			Ok(()) => {
				if let Ok(settled_lease) = self.host.lease(outside, self.pod_generation).await {
					let _ = self
						.host
						.on_pod_command_settled(outside, self.runner, &settled_lease)
						.await;
				}
			}
			Err(SyncError::Other(ref error)) if is_pod_gone(error) => {
				// Pod vanished during post-turn sync: run the same mid-lease loss recovery as
				// internal commands instead of marking the dead Pod authoritative (ADR 0295 H6).
				let _ = self
					.host
					.on_pod_lost_mid_lease(outside, self.pod_generation, None)
					.await;
			}
			Err(error) => {
				// Keep the Pod authoritative so the next Step/Release checkpoint captures `/work`
				// directly from the Pod volume even if raw mirror sync hit a refusal.
				let _ = self
					.host
					.store
					.set_seeded_pod_flags(
						outside,
						self.host.auth,
						self.pod_generation,
						Some(true),
						None,
					)
					.await;
				tracing::debug!(
					run_id = %self.host.authority().run_id,
					%error,
					"post-turn mirror sync from Execution Pod deferred to checkpoint"
				);
			}
		}
	}
}

pub(crate) fn is_pod_gone_error(error: &Error) -> bool {
	is_pod_gone(error)
}

async fn until_ended(
	host: &dyn PodHost,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	pod_generation: NonZeroU64,
	periodic_enabled: bool,
	last_saved_fingerprint: Option<String>,
	mut result: CommandResult,
) -> Result<CommandResult> {
	let mut periodic = PeriodicTracker::new(host, periodic_enabled, last_saved_fingerprint);

	while matches!(
		result.status.as_str(),
		"running" | "waiting" | "queued" | "starting" | "stopping"
	) {
		tokio::time::sleep(POLL_INTERVAL).await;
		let lease = host.lease(outside, pod_generation).await?;
		result = runner
			.http
			.pod(&lease)
			.result(outside, &result.operation_id)
			.await?;
		if !matches!(
			result.status.as_str(),
			"running" | "waiting" | "queued" | "starting" | "stopping"
		) {
			break;
		}
		periodic
			.tick(host, outside, runner, pod_generation, &lease)
			.await?;
	}
	Ok(result)
}

fn with_files(result: &CommandResult) -> AgentResult {
	AgentResult::Done {
		data: format_command_result(result),
	}
}

fn without_files(result: &CommandResult) -> AgentResult {
	if ended_the_pod(result) {
		return with_files(result);
	}
	AgentResult::uncertain(&Unsettled::FilesLost {
		result: format_command_result(result),
	})
}

/// What the Agent learns if the files cannot come here. As an error of the call, these would read as
/// if the command had not run. Any other error stays one, and the next attempt asks again.
fn not_saved(error: SyncError, result: &CommandResult) -> Result<AgentResult> {
	use aidash_domain::Error as Rule;
	let words = error.to_string();
	let result = format_command_result(result);
	let why = match error {
		SyncError::TooLarge { .. } => Unsettled::FileTooLarge { words, result },
		SyncError::Refused(_) => Unsettled::FilesRefused { words, result },
		// R2-H5: Permanent archive refusals (e.g. >200k files in node_modules, quota,
		// unsupported file, invalid rules) must settle the completed command so the Agent
		// can clean up instead of looping on reconcile forever.
		SyncError::Other(ref err) if is_permanent_scratch_refusal(err) => {
			Unsettled::FilesRefused { words, result }
		}
		SyncError::Other(
			Error::Conflict(_)
			| Error::Invalid(_)
			| Error::Domain(Rule::Conflict(_) | Rule::Invalid(_)),
		) => Unsettled::FilesRefused { words, result },
		SyncError::Other(error) => return Err(error),
	};
	Ok(AgentResult::failed(&why, true))
}

/// R2-H3: After an `interrupted` command on a surviving Pod incarnation, replace the Worker's
/// local scratch mirror from the Pod's raw archive so deletions made before interruption are
/// reflected locally and never resurrected by the next command's `sync_to_pod`.
async fn sync_interrupted_pod(
	host: &dyn PodHost,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	pod_generation: NonZeroU64,
) -> Result<()> {
	capture_package_diff(host, outside, runner, pod_generation, None).await;
	let since = Instant::now();
	loop {
		let lease = host.lease(outside, pod_generation).await?;
		match host.sync_from_pod_archive(outside, runner, &lease).await {
			Ok(true) => {
				let _ = host.on_pod_command_settled(outside, runner, &lease).await;
				return Ok(());
			}
			Ok(false) => return Ok(()),
			Err(error) if is_pod_gone(&error) => {
				host.on_pod_lost_mid_lease(outside, pod_generation, None)
					.await?;
				return Ok(());
			}
			Err(error) if is_permanent_scratch_refusal(&error) => {
				tracing::warn!(
					run_id = %host.authority().run_id,
					%error,
					"could not sync interrupted Pod archive due to permanent archive refusal"
				);
				return Ok(());
			}
			Err(error) if is_pod_out_of_reach(&error) => {
				if since.elapsed() >= POD_LOSS_GRACE {
					return Ok(());
				}
				tokio::time::sleep(POD_LOSS_INTERVAL).await;
			}
			Err(error) => return Err(error),
		}
	}
}

/// Finish a command that ran in the active Pod incarnation `pod_generation`.
async fn settle_same_pod(
	host: &dyn PodHost,
	outside: &mut OutsideTx,
	runner: &crate::registry::Runner,
	pod_generation: NonZeroU64,
	result: CommandResult,
) -> Result<AgentResult> {
	host.mark_pod_authoritative(pod_generation);
	let result = match until_ended(host, outside, runner, pod_generation, true, None, result).await
	{
		Ok(result) => result,
		Err(error) => {
			if is_pod_gone(&error) {
				let _ = host
					.on_pod_lost_mid_lease(outside, pod_generation, None)
					.await;
			}
			return Err(error);
		}
	};
	if result.status == "interrupted" {
		sync_interrupted_pod(host, outside, runner, pod_generation).await?;
		return Ok(AgentResult::uncertain(&Unsettled::OutcomeUnknown));
	}
	if ended_the_pod(&result) {
		host.on_pod_lost_mid_lease(outside, pod_generation, Some(PodReason::OutOfMemory))
			.await?;
		return Ok(with_files(&result));
	}
	capture_package_diff(host, outside, runner, pod_generation, None).await;
	let since = Instant::now();
	let mut known: Option<Inventory> = None;
	loop {
		// H5: Try unfiltered archive sync before enumerating local files (which rejects >64 MiB).
		let archive_synced = match host.lease(outside, pod_generation).await {
			Ok(lease) => host.sync_from_pod_archive(outside, runner, &lease).await,
			Err(error) => Err(error),
		};
		let synced = match archive_synced {
			Ok(true) => Ok(()),
			Ok(false) => {
				if known.is_none() {
					match inventory(host, outside).await {
						Ok(found) => known = Some(found),
						Err(error) => return not_saved(error, &result),
					}
				}
				sync_from_pod(
					host,
					outside,
					runner,
					pod_generation,
					known.as_ref().expect("known initialized"),
				)
				.await
			}
			Err(error) => Err(SyncError::Other(error)),
		};
		match synced {
			Ok(()) => {
				if let Ok(settled_lease) = host.lease(outside, pod_generation).await {
					let _ = host
						.on_pod_command_settled(outside, runner, &settled_lease)
						.await;
				}
				return Ok(with_files(&result));
			}
			Err(SyncError::Other(error)) if is_pod_gone(&error) => {
				host.on_pod_lost_mid_lease(outside, pod_generation, None)
					.await?;
				break;
			}
			Err(SyncError::Other(error)) if is_pod_out_of_reach(&error) => {
				if since.elapsed() >= POD_LOSS_GRACE {
					break;
				}
				tokio::time::sleep(POD_LOSS_INTERVAL).await;
			}
			Err(error) => return not_saved(error, &result),
		}
	}
	Ok(without_files(&result))
}

struct MissingPython;

impl aidash_domain::agent_result::Explain for MissingPython {
	fn explain(&self) -> aidash_domain::agent_result::Explanation {
		aidash_domain::agent_result::Explanation::new(
			aidash_domain::agent_code!("python_missing"),
			aidash_domain::statement!(
				"This image has no python3. Install it or choose another image."
			),
			aidash_domain::agent_result::SameCall::FailsAgain,
		)
	}
}

pub(super) async fn execute_python(
	store: &Store,
	outside: &mut OutsideTx,
	mut call: PodExecution,
) -> Result<AgentResult> {
	let auth = call.auth;
	let has_python = store
		.read_task(outside, auth.workspace_id, auth.task_id, move |state, _| {
			Ok(state
				.task(auth.task_id)?
				.pinned_image(auth.run_id)?
				.is_none_or(|pinned| pinned.has_python))
		})
		.await?;
	if !has_python {
		return Ok(AgentResult::failed(&MissingPython, false));
	}
	let encoded = STANDARD.encode(call.code.as_bytes());
	call.code = format!(
		"python3 -c \"import base64; exec(compile(base64.b64decode('{encoded}'), '<code_interpreter>', 'exec'), {{'__name__': '__main__'}}) \""
	);
	execute_command(store, outside, call).await
}

type SessionKey = (Uuid, Uuid, Uuid, i64, PluginId);

fn stdio_pool() -> &'static Mutex<HashMap<SessionKey, Arc<StdioSessions>>> {
	static POOL: OnceLock<Mutex<HashMap<SessionKey, Arc<StdioSessions>>>> = OnceLock::new();
	POOL.get_or_init(Mutex::default)
}

/// Evict the exact generation even when the slot future is cancelled.
pub(super) struct PluginLease(pub RunAuthority);
impl PluginLease {
	fn take_sessions(&self) -> Vec<Arc<StdioSessions>> {
		let auth = self.0;
		stdio_pool()
			.lock()
			.unwrap_or_else(|e| e.into_inner())
			.extract_if(|&(ws, task, run, generation, _), _| {
				(ws, task, run, generation)
					== (
						auth.workspace_id.get(),
						auth.task_id.get(),
						auth.run_id.get(),
						auth.generation.get(),
					)
			})
			.map(|(_, session)| session)
			.collect()
	}
	pub(super) async fn close(self, outside: &mut OutsideTx) {
		for session in self.take_sessions() {
			if let Err(error) = session.close(outside).await {
				tracing::debug!(%error,"Run Plugin session was already unavailable");
			}
		}
	}
}
impl Drop for PluginLease {
	fn drop(&mut self) {
		drop(self.take_sessions());
	}
}

struct RunPluginAccess {
	store: Store,
	auth: RunAuthority,
	plugin_id: PluginId,
	runner: crate::registry::Runner,
	ensured: tokio::sync::Mutex<Option<(Uuid, std::num::NonZeroU64)>>,
}

fn pod_ensure_target(
	ensured: Option<(Uuid, std::num::NonZeroU64)>,
	lease: &PodLease,
	action: &PluginAction<'_>,
) -> Option<(Uuid, std::num::NonZeroU64)> {
	if matches!(action, PluginAction::Stop(_)) {
		return None;
	}
	let target = (lease.pod_id, lease.pod_generation);
	(ensured != Some(target)).then_some(target)
}

#[async_trait]
impl PluginAccess for RunPluginAccess {
	async fn admit(
		&self,
		outside: &mut OutsideTx,
		scope: SessionScope,
		server: &PluginServer,
		action: PluginAction<'_>,
	) -> Result<(PodLease, Option<EgressCredential>)> {
		if scope != SessionScope::Run(self.auth) {
			return Err(denied());
		}
		if matches!(action, PluginAction::Stop(_)) {
			let cached_gen = self.ensured.lock().await.map(|(_, pod_gen)| pod_gen);
			let pod_gen = match cached_gen {
				Some(pod_gen) => pod_gen,
				None => self
					.store
					.get_execution_pod(outside, self.auth.workspace_id, self.auth.run_id)
					.await?
					.map_or(NonZeroU64::MIN, |pod| pod.pod_generation),
			};
			let lease = crate::registry::pod_lease_for(
				scope,
				pod_gen,
				chrono::Utc::now() + chrono::Duration::minutes(1),
			);
			return Ok((lease, None));
		}
		let id_str = self.plugin_id.to_string();
		let auth = self.auth;
		let expires_at = self
			.store
			.read_workspace(outside, auth.workspace_id, move |state, now| {
				let run = state.participant(auth, now)?;
				if !state.definition(run)?.agent.uses.plugins.contains(&id_str) {
					return Err(denied());
				}
				Ok(run
					.lease_expires_at
					.filter(|end| *end > now)
					.unwrap_or_else(|| now + chrono::Duration::minutes(1)))
			})
			.await?;
		let (loaded, _) = plugin_package(&self.store, outside, auth, self.plugin_id).await?;
		if loaded.manifest.name != server.plugin
			|| loaded.digest != server.digest
			|| !loaded.servers.contains_key(&server.server)
		{
			return Err(denied());
		}
		let current_gen = self
			.store
			.get_execution_pod(outside, auth.workspace_id, auth.run_id)
			.await?
			.map_or(NonZeroU64::MIN, |pod| pod.pod_generation);
		let mut lease = crate::registry::pod_lease_for(scope, current_gen, expires_at);
		let mut ensured = self.ensured.lock().await;
		if pod_ensure_target(*ensured, &lease, &action).is_some() {
			let (actual, _) = self
				.runner
				.ensure_pod(&self.store, outside, &lease, 4)
				.await?;
			*ensured = Some((actual.pod_id, actual.pod_generation));
			lease = actual;
		}
		Ok((lease, None))
	}
}

fn sanitize_ident(raw: &str) -> String {
	raw.chars()
		.map(|c| {
			if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
				c
			} else {
				'_'
			}
		})
		.collect()
}

pub(super) fn mcp_tool_name(server: &str, tool: &str) -> String {
	let candidate = format!("mcp__{}__{}", sanitize_ident(server), sanitize_ident(tool));
	if candidate.len() <= 64 {
		candidate
	} else {
		let hash = format!("{:x}", Sha256::digest(candidate.as_bytes()));
		format!("{}_{}", &candidate[..55], &hash[..8])
	}
}

async fn sessions_for(
	store: &Store,
	auth: RunAuthority,
	plugin_id: PluginId,
	files: Vec<PluginFile>,
) -> Result<Option<Arc<StdioSessions>>> {
	let Some(runner) = crate::registry::Runner::configured().await? else {
		return Ok(None);
	};
	let key = (
		auth.workspace_id.get(),
		auth.task_id.get(),
		auth.run_id.get(),
		auth.generation.get(),
		plugin_id,
	);
	if let Some(existing) = stdio_pool()
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.get(&key)
		.cloned()
	{
		return Ok(Some(existing));
	}
	let scope = SessionScope::Run(auth);
	let host: Arc<dyn StdioPluginHost> = Arc::new(StdioHost::new(
		scope,
		files,
		runner.http.clone(),
		Arc::new(RunPluginAccess {
			store: store.clone(),
			auth,
			plugin_id,
			runner,
			ensured: tokio::sync::Mutex::new(None),
		}),
	)?);
	let created = Arc::new(StdioSessions::bind(scope, host));
	let mut guard = stdio_pool().lock().unwrap_or_else(|e| e.into_inner());
	Ok(Some(guard.entry(key).or_insert_with(|| created).clone()))
}

pub(super) async fn list_plugin_mcp_tools(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	plugin_id: PluginId,
) -> Result<Vec<ToolSpec>> {
	let (loaded, files) = plugin_package(store, outside, auth, plugin_id).await?;
	let has_stdio = loaded
		.servers
		.values()
		.any(|s| matches!(s, McpServer::Stdio(_)));
	if !has_stdio {
		return Ok(Vec::new());
	}
	let Some(sessions) = sessions_for(store, auth, plugin_id, files).await? else {
		return Ok(Vec::new());
	};
	let mut specs = Vec::new();
	for (server_name, server_cfg) in &loaded.servers {
		let McpServer::Stdio(stdio_cfg) = server_cfg else {
			continue;
		};
		let server_ref = PluginServer {
			plugin: loaded.manifest.name.clone(),
			digest: loaded.digest.clone(),
			server: server_name.clone(),
		};
		let listed = StdioPluginSessions::list(
			sessions.as_ref(),
			outside,
			auth.run_id.get(),
			&server_ref,
			stdio_cfg,
		)
		.await?;
		for tool in listed {
			specs.push(ToolSpec {
				name: mcp_tool_name(server_name.as_str(), &tool.name),
				description: tool.description.unwrap_or_else(|| {
					format!("Plugin {} MCP tool {}", loaded.manifest.name, tool.name)
				}),
				parameters: tool.input_schema,
			});
		}
	}
	Ok(specs)
}

pub(super) async fn call_plugin_mcp_tool(
	store: &Store,
	outside: &mut OutsideTx,
	auth: RunAuthority,
	invocation_id: Uuid,
	bound_name: &str,
	arguments: Value,
) -> Result<Option<AgentResult>> {
	let plugin_ids = store
		.read_workspace(outside, auth.workspace_id, move |state, now| {
			let current = state.participant(auth, now)?;
			Ok(state.definition(current)?.agent.uses.plugins)
		})
		.await?;
	for raw_id in plugin_ids {
		let plugin_id: PluginId = raw_id.parse().map_err(|_| denied())?;
		let (loaded, files) = match plugin_package(store, outside, auth, plugin_id).await {
			Ok(package) => package,
			// An Administrator turned it off, or removed it.
			Err(Error::NotFound(_)) => continue,
			Err(error) => return Err(error),
		};
		if !loaded
			.servers
			.values()
			.any(|s| matches!(s, McpServer::Stdio(_)))
		{
			continue;
		}
		let Some(sessions) = sessions_for(store, auth, plugin_id, files).await? else {
			continue;
		};
		for (server_name, server_cfg) in &loaded.servers {
			let McpServer::Stdio(stdio_cfg) = server_cfg else {
				continue;
			};
			let server_ref = PluginServer {
				plugin: loaded.manifest.name.clone(),
				digest: loaded.digest.clone(),
				server: server_name.clone(),
			};
			let listed = StdioPluginSessions::list(
				sessions.as_ref(),
				outside,
				auth.run_id.get(),
				&server_ref,
				stdio_cfg,
			)
			.await?;
			if let Some(target) = listed
				.iter()
				.find(|t| mcp_tool_name(server_name.as_str(), &t.name) == bound_name)
			{
				let digest = schema_digest(&target.input_schema);
				let answer = StdioPluginSessions::call(
					sessions.as_ref(),
					outside,
					auth.run_id.get(),
					&server_ref,
					stdio_cfg,
					&target.name,
					&digest,
					false,
					arguments,
					&invocation_id.to_string(),
				)
				.await?;
				return Ok(Some(AgentResult::from_transport(answer)));
			}
		}
	}
	Ok(None)
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_domain::ids::{ExecutionGeneration, RunId, TaskId, WorkspaceId};
	use chrono::Utc;
	use std::{collections::VecDeque, num::NonZeroU64};

	mod command_tests;

	fn sample_lease(execution_generation: i64, pod_generation: u64) -> PodLease {
		let auth = RunAuthority {
			workspace_id: WorkspaceId::from(Uuid::from_u128(1)),
			task_id: TaskId::from(Uuid::from_u128(2)),
			run_id: RunId::from(Uuid::from_u128(3)),
			generation: ExecutionGeneration::try_from(execution_generation).unwrap(),
		};
		crate::registry::pod_lease_for(
			SessionScope::Run(auth),
			NonZeroU64::new(pod_generation).unwrap(),
			Utc::now(),
		)
	}

	#[test]
	fn pod_ensure_runs_before_plugin_file_upload_and_re_ensures_only_on_new_generation() {
		let gen1 = sample_lease(1, 1);
		let expected_gen1 = (gen1.pod_id, NonZeroU64::new(1).unwrap());
		assert_eq!(
			pod_ensure_target(None, &gen1, &PluginAction::Check),
			Some(expected_gen1)
		);
		assert_eq!(
			pod_ensure_target(Some(expected_gen1), &gen1, &PluginAction::Check),
			None
		);
		assert_eq!(
			pod_ensure_target(
				Some(expected_gen1),
				&gen1,
				&PluginAction::Start(Uuid::from_u128(9))
			),
			None
		);
		assert_eq!(
			pod_ensure_target(None, &gen1, &PluginAction::Stop(Uuid::from_u128(9))),
			None
		);

		let gen2 = sample_lease(2, 2);
		let expected_gen2 = (gen2.pod_id, NonZeroU64::new(2).unwrap());
		assert_eq!(
			pod_ensure_target(Some(expected_gen1), &gen2, &PluginAction::Check),
			Some(expected_gen2)
		);
	}

	/// Regression: a timeout of the lookup ran the command a second time.
	#[test]
	fn a_recovered_command_starts_again_only_if_the_runner_never_had_it() {
		let refusal = |code: &str, status| {
			Error::Port(Box::new(RunnerRefusal {
				route: "/v2/commands/result".into(),
				status,
				code: code.into(),
				message: String::new(),
				detail: None,
				trace_id: None,
			}))
		};
		assert!(never_started(&refusal("command_not_found", 409)));
		for error in [
			refusal("command_conflict", 409),
			refusal("runner_unavailable", 503),
			refusal("stale_generation", 409),
			Error::Port(Box::new(aidash_integrations::runner::RunnerTimeout {
				route: "/v2/commands/result".into(),
				seconds: 60,
			})),
			Error::Unavailable("connection reset".into()),
		] {
			assert!(!never_started(&error), "{error}");
		}
	}

	/// The status of a command, or why there is none.
	type Answer = std::result::Result<&'static str, &'static str>;

	/// The Runner, and the Scratch Space of the one Pod incarnation that lives. It lists two files
	/// at a time.
	#[derive(Default)]
	struct Pod {
		files: Mutex<BTreeMap<String, Vec<u8>>>,
		/// Files with a size that no test wants to hold.
		huge: Mutex<BTreeMap<String, u64>>,
		/// The file whose reading ends the Pod.
		lost_at: Mutex<Option<String>>,
		/// Active `pod_generation` incarnation. Rebinding the same `pod_generation` preserves files.
		live: Mutex<u64>,
		/// What each `pod_generation` knows of its commands. None once it is lost.
		journal: Mutex<Option<BTreeMap<(u64, String), Value>>>,
		/// What the next questions for a result get, whatever the journal has: a status or a refusal.
		next_answers: Mutex<VecDeque<Answer>>,
		/// What happened, in order.
		log: Mutex<Vec<String>>,
	}

	impl Pod {
		const PAGE: usize = 2;

		/// One whose journal is there from the start.
		fn recording() -> Arc<Self> {
			let pod = Self::default();
			*pod.journal.lock().unwrap() = Some(BTreeMap::new());
			Arc::new(pod)
		}

		fn note(&self, what: String) {
			self.log.lock().unwrap().push(what);
		}

		fn log(&self) -> Vec<String> {
			std::mem::take(&mut *self.log.lock().unwrap())
		}

		fn commands(
			&self,
			action: &str,
			at: u64,
			ask: &Value,
		) -> std::result::Result<Value, &'static str> {
			let mut live = self.live.lock().unwrap();
			if action == "pods/ensure" {
				self.note(format!("ensure {at}"));
				if at < *live {
					return Err("stale_generation");
				}
				let reused = *live == at;
				if at > *live {
					self.files.lock().unwrap().clear();
					*live = at;
				} else if let Some(journal) = self.journal.lock().unwrap().as_mut() {
					// Rebinding suspends first, settling any active commands as `interrupted`.
					for ((pod_gen, _), entry) in journal.iter_mut() {
						if *pod_gen == at
							&& matches!(
								entry["status"].as_str(),
								Some("running" | "waiting" | "queued" | "starting" | "stopping")
							) {
							entry["status"] = json!("interrupted");
						}
					}
				}
				return Ok(json!({
					"protocol": "aidash-runner/3",
					"pod": "pod",
					"claim": "claim",
					"pod_uid": format!("uid-{at}"),
					"node": "node-1",
					"reused": reused,
				}));
			}
			if action != "commands/submit" && action != "commands/result" {
				return Err("route_not_found");
			}
			let id = ask["operation_id"].as_str().unwrap().to_owned();
			let mut journal = self.journal.lock().unwrap();
			if action == "commands/result" {
				self.note(format!("ask {at}"));
				if let Some(answer) = self.next_answers.lock().unwrap().pop_front() {
					return answer.map(|status| json!({"operation_id": id, "status": status}));
				}
				let journal = journal.as_ref().ok_or("command_conflict")?;
				return journal.get(&(at, id)).cloned().ok_or("command_not_found");
			}
			if ask["cwd"]
				.as_str()
				.is_some_and(|path| path.starts_with('/'))
			{
				self.note(format!("refuse {at}"));
				return Err("invalid_request");
			}
			self.note(format!("run {at}"));
			if at != *live {
				return Err("stale_generation");
			}
			let mut files = self.files.lock().unwrap();
			files.remove("old.txt");
			files.insert("made.txt".into(), format!("made on {at}").into_bytes());
			let result = json!({
				"operation_id": id,
				"status": "completed",
				"exit_code": 0,
				"stdout": STANDARD.encode(format!("ran on {at}")),
			});
			let journal = journal.get_or_insert_default();
			journal.insert((at, id), result.clone());
			Ok(result)
		}

		fn answer(
			&self,
			action: &str,
			at: u64,
			ask: &Value,
		) -> std::result::Result<Value, &'static str> {
			let Some(action) = action.strip_prefix("files/") else {
				return self.commands(action, at, ask);
			};
			let live = *self.live.lock().unwrap();
			if live != 0 && live != at {
				return Err("stale_generation");
			}
			let mut files = self.files.lock().unwrap();
			Ok(match action {
				"manifest" => {
					let huge = self.huge.lock().unwrap();
					let after = ask["after"].as_str().unwrap_or_default();
					let mut left = files.iter().filter(|(path, _)| path.as_str() > after);
					let page: Vec<_> = left
						.by_ref()
						.take(Self::PAGE)
						.map(|(path, bytes)| {
							let sha256 = format!("{:x}", Sha256::digest(bytes));
							let size = huge.get(path).copied().unwrap_or(bytes.len() as u64);
							json!({"path": path, "size": size, "sha256": sha256})
						})
						.collect();
					json!({"files": page, "skipped_symlinks": [], "truncated": left.next().is_some()})
				}
				"write" => {
					let bytes = STANDARD.decode(ask["data"].as_str().unwrap()).unwrap();
					let size = bytes.len();
					assert_eq!((&ask["offset"], &ask["final"]), (&json!(0), &json!(true)));
					files.insert(ask["path"].as_str().unwrap().into(), bytes);
					json!({"size": size})
				}
				"read" => {
					let path = ask["path"].as_str().unwrap();
					if self.lost_at.lock().unwrap().as_deref() == Some(path) {
						files.clear();
						*self.live.lock().unwrap() = at + 1;
						return Err("stale_generation");
					}
					let bytes = &files[path];
					let size = bytes.len();
					json!({"data": STANDARD.encode(bytes), "size": size, "next_offset": size, "eof": true})
				}
				"usage" => json!({"bytes": 0, "root_bytes": 0}),
				other => panic!("unexpected {other}"),
			})
		}
	}

	/// A Runner in front of `pod`, for as long as the other two are kept.
	async fn runner_of(
		pod: &Arc<Pod>,
	) -> (
		crate::registry::Runner,
		aidash_integrations::runner::fixture::Fixture,
		reinhardt_test::msw::MockServiceWorker,
	) {
		use aidash_integrations::runner::{RunnerHttp, fixture::Fixture};
		use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};

		let upstream = MockServiceWorker::new();
		for action in [
			"files/manifest",
			"files/read",
			"files/write",
			"pods/ensure",
			"commands/submit",
			"commands/result",
		] {
			let pod = pod.clone();
			let route = regex::Regex::new(&format!("/{action}$")).unwrap();
			upstream.handle(rest::post(route).respond_with(move |request| {
				let ask: Value = request.body_json().unwrap();
				let at = ask["placement"]["pod_generation"].as_u64().unwrap();
				match pod.answer(action, at, &ask) {
					Ok(answer) => MockResponse::json(answer),
					Err(code) => {
						let status = if code == "invalid_request" { 400 } else { 409 };
						MockResponse::json(json!({"code": code, "message": code}))
							.with_status(status)
					}
				}
			}));
		}
		for legacy_missing in [
			"scratch/archive",
			"scratch/fingerprint",
			"packages",
			"files/usage",
		] {
			let route = regex::Regex::new(&format!("/{legacy_missing}$")).unwrap();
			upstream.handle(rest::post(route.clone()).respond_with(|_| {
				MockResponse::json(json!({
					"code": "route_not_found",
					"message": "legacy mock Runner"
				}))
				.with_status(404)
			}));
			if legacy_missing == "scratch/archive" {
				upstream.handle(rest::put(route).respond_with(|_| {
					MockResponse::json(json!({
						"code": "route_not_found",
						"message": "legacy mock Runner"
					}))
					.with_status(404)
				}));
			}
		}
		upstream.start().await;
		let front = Fixture::new(&upstream.url()).await;
		let runner = crate::registry::Runner::at(RunnerHttp {
			endpoint: front.endpoint.clone(),
			tls: front.tls(),
		});
		(runner, front, upstream)
	}

	/// A Run without a database, whose Scratch Space and Pod incarnation outlive its Workers.
	struct Worker {
		spool: Arc<WorkerSpool>,
		generation: i64,
		pod_generation: Arc<Mutex<NonZeroU64>>,
		pod: Arc<Pod>,
		files: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
		sent: Arc<Mutex<Option<(Uuid, NonZeroU64)>>>,
		started_in: Option<ExecutionGeneration>,
	}

	impl Worker {
		fn first(pod: &Arc<Pod>) -> Self {
			let files = [("kept.txt", "kept"), ("old.txt", "old")]
				.map(|(path, text)| (path.to_owned(), text.as_bytes().to_vec()));
			Self {
				spool: WorkerSpool::disabled(),
				generation: 1,
				pod_generation: Arc::new(Mutex::new(NonZeroU64::MIN)),
				pod: pod.clone(),
				files: Arc::new(Mutex::new(files.into())),
				sent: Arc::default(),
				started_in: Some(ExecutionGeneration::try_from(1).unwrap()),
			}
		}

		/// The Worker that takes the Run over on the same Pod incarnation.
		fn next(&self) -> Self {
			Self {
				spool: self.spool.clone(),
				generation: self.generation + 1,
				pod_generation: self.pod_generation.clone(),
				pod: self.pod.clone(),
				files: self.files.clone(),
				sent: self.sent.clone(),
				started_in: self.started_in,
			}
		}

		/// Simulate the Execution Pod being replaced (incarnation advances).
		fn replace_pod(&self) -> NonZeroU64 {
			let mut guard = self.pod_generation.lock().unwrap();
			let next = guard.checked_add(1).unwrap();
			*guard = next;
			next
		}

		fn texts(&self) -> Vec<(String, String)> {
			let files = self.files.lock().unwrap();
			files
				.iter()
				.map(|(path, bytes)| (path.clone(), String::from_utf8(bytes.clone()).unwrap()))
				.collect()
		}
	}

	#[async_trait]
	impl PodHost for Worker {
		fn spool(&self) -> &Arc<WorkerSpool> {
			&self.spool
		}
		fn authority(&self) -> RunAuthority {
			let SessionScope::Run(auth) = sample_lease(self.generation, 1).scope else {
				unreachable!()
			};
			auth
		}

		async fn lease(&self, _: &mut OutsideTx, pod_generation: NonZeroU64) -> Result<PodLease> {
			let end = Utc::now() + chrono::Duration::minutes(1);
			Ok(crate::registry::pod_lease_for(
				SessionScope::Run(self.authority()),
				pod_generation,
				end,
			))
		}

		async fn ensure(
			&self,
			outside: &mut OutsideTx,
			runner: &crate::registry::Runner,
		) -> Result<EnsuredPod> {
			let pod_gen = *self.pod_generation.lock().unwrap();
			let lease = self.lease(outside, pod_gen).await?;
			let pod = runner.http.pod(&lease);
			let receipt = pod
				.ensure(outside, &runner.image, 4, None, "test-tenant")
				.await?;
			Ok(EnsuredPod {
				pod_generation: pod_gen,
				pod_uid: receipt.pod_uid,
				replaced_reason: None,
				image: runner.image.clone(),
			})
		}

		async fn egress(&self, _: &mut OutsideTx) -> Result<Option<EgressCredential>> {
			Ok(None)
		}

		async fn sent_to(&self, _: &mut OutsideTx, operation: Uuid) -> Result<Option<NonZeroU64>> {
			let sent = *self.sent.lock().unwrap();
			Ok(sent.filter(|(id, _)| *id == operation).map(|(_, at)| at))
		}

		async fn sending(
			&self,
			_: &mut OutsideTx,
			operation: Uuid,
			pod_generation: NonZeroU64,
		) -> Result<()> {
			self.pod.note(format!("sending {}", pod_generation.get()));
			*self.sent.lock().unwrap() = Some((operation, pod_generation));
			Ok(())
		}

		async fn files(&self, _: &mut OutsideTx) -> std::result::Result<LocalFiles, SyncError> {
			let files = self.files.lock().unwrap();
			Ok(files
				.iter()
				.map(|(path, bytes)| {
					let sha256 = format!("{:x}", Sha256::digest(bytes));
					(path.clone(), bytes.clone(), sha256)
				})
				.collect())
		}

		async fn remove(&self, _: &mut OutsideTx, paths: Vec<String>) -> Result<()> {
			let mut files = self.files.lock().unwrap();
			files.retain(|path, _| !paths.contains(path));
			Ok(())
		}

		async fn save(&self, _: &mut OutsideTx, files: Vec<(String, Vec<u8>)>) -> Result<()> {
			self.files.lock().unwrap().extend(files);
			Ok(())
		}
	}

	const OPERATION: Uuid = Uuid::from_u128(9);

	async fn command(
		worker: &Worker,
		runner: &crate::registry::Runner,
		recovering: bool,
	) -> Result<AgentResult> {
		command_in(worker, runner, None, recovering).await
	}

	async fn command_in(
		worker: &Worker,
		runner: &crate::registry::Runner,
		cwd: Option<&str>,
		recovering: bool,
	) -> Result<AgentResult> {
		crate::database::test_root(async |outside| {
			let call = PodExecution {
				auth: worker.authority(),
				judge: false,
				operation_id: OPERATION,
				code: "make".into(),
				cwd: cwd.map(str::to_owned),
				timeout_seconds: None,
				recovering,
				started_in: worker.started_in,
			};
			run_command(worker, outside, runner, call).await
		})
		.await
	}

	/// The code of a call whose outcome is not certain, and what is quoted to the Agent.
	fn uncertain(result: &AgentResult) -> (&'static str, String) {
		let AgentResult::Uncertain { error, .. } = result else {
			panic!("{result:?}")
		};
		let mut authors = error.quotes().iter().map(Quote::author);
		assert!(authors.all(|by| *by == QuoteAuthor::Unrecorded));
		let quotes: Vec<_> = error.quotes().iter().map(Quote::text).collect();
		(error.code().as_str(), quotes.join(" "))
	}

	fn stdout(result: &AgentResult) -> &str {
		let AgentResult::Done { data } = result else {
			panic!("{result:?}")
		};
		data["stdout"].as_str().unwrap()
	}

	fn owned(files: &[(&str, &str)]) -> Vec<(String, String)> {
		files
			.iter()
			.map(|(path, text)| ((*path).into(), (*text).into()))
			.collect()
	}

	const BEFORE: [(&str, &str); 2] = [("kept.txt", "kept"), ("old.txt", "old")];

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_command_that_ended_before_the_takeover_gives_its_result_and_files_on_reused_pod() {
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let first = Worker::first(&pod);
		let files = first.files.lock().unwrap().clone();
		command(&first, &runner, false).await.unwrap();
		let order = ["ensure 1", "sending 1", "run 1"];
		assert_eq!(pod.log(), order, "it is known before it is sent");
		// The Worker ended before it brought the files here.
		*first.files.lock().unwrap() = files;

		let second = first.next();
		let result = command(&second, &runner, true).await.unwrap();
		assert_eq!(stdout(&result), "ran on 1");
		assert_eq!(
			pod.log(),
			["ensure 1", "ask 1"],
			"rebinds the reused Pod and fetches result without re-running"
		);
		let after = [("kept.txt", "kept"), ("made.txt", "made on 1")];
		assert_eq!(second.texts(), owned(&after));
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn an_in_flight_command_interrupted_on_rebind_returns_outcome_unknown() {
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let first = Worker::first(&pod);
		crate::database::test_root(async |outside| {
			let ensured = first.ensure(outside, &runner).await.unwrap();
			first
				.sending(outside, OPERATION, ensured.pod_generation)
				.await
				.unwrap();
		})
		.await;
		pod.journal.lock().unwrap().as_mut().unwrap().insert(
			(1, OPERATION.to_string()),
			json!({"operation_id": OPERATION, "status": "running"}),
		);
		pod.log();

		let second = first.next();
		let result = command(&second, &runner, true).await.unwrap();
		assert_eq!(uncertain(&result).0, "command_outcome_unknown");
		assert_eq!(pod.log(), ["ensure 1", "ask 1"]);
		assert_eq!(second.texts(), owned(&BEFORE));
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_command_that_never_arrived_runs_once_after_attaching() {
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let first = Worker::first(&pod);
		crate::database::test_root(async |outside| {
			let ensured = first.ensure(outside, &runner).await.unwrap();
			first
				.sending(outside, OPERATION, ensured.pod_generation)
				.await
				.unwrap();
		})
		.await;
		pod.log();

		let second = first.next();
		let result = command(&second, &runner, true).await.unwrap();
		assert_eq!(stdout(&result), "ran on 1");
		let order = ["ensure 1", "ask 1", "sending 1", "run 1"];
		assert_eq!(pod.log(), order);
		let after = [("kept.txt", "kept"), ("made.txt", "made on 1")];
		assert_eq!(second.texts(), owned(&after));

		// The next Worker finds it where it ran.
		let result = command(&second.next(), &runner, true).await.unwrap();
		assert_eq!(stdout(&result), "ran on 1");
		assert_eq!(pod.log(), ["ensure 1", "ask 1"]);
	}

	#[rstest::rstest]
	#[case::the_first_of_its_run(None)]
	#[case::after_another_one(Some((Uuid::from_u128(8), NonZeroU64::MIN)))]
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_command_that_was_never_sent_runs_without_asking_for_it(
		#[case] kept: Option<(Uuid, NonZeroU64)>,
	) {
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let worker = Worker::first(&pod).next();
		*worker.sent.lock().unwrap() = kept;
		let result = command(&worker, &runner, true).await.unwrap();
		assert_eq!(stdout(&result), "ran on 1");
		assert_eq!(pod.log(), ["ensure 1", "sending 1", "run 1"]);
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn an_untracked_command_from_a_former_version_does_not_run_again() {
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let mut worker = Worker::first(&pod);
		worker.started_in = None;
		let result = command(&worker.next(), &runner, true).await.unwrap();
		assert_eq!(uncertain(&result).0, "command_outcome_unknown");
		assert_eq!(pod.log(), ["ensure 1"]);
		assert_eq!(worker.texts(), owned(&BEFORE));
	}

	#[rstest::rstest]
	#[case::pod_discarded(Err("pod_discarded"))]
	#[case::stale_generation(Err("stale_generation"))]
	#[case::command_conflict(Err("command_conflict"))]
	#[case::interrupted(Ok("interrupted"))]
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_command_on_a_replaced_pod_without_a_terminal_result_returns_outcome_unknown(
		#[case] answer: Answer,
	) {
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let first = Worker::first(&pod);
		*first.sent.lock().unwrap() = Some((OPERATION, NonZeroU64::MIN));
		let second = first.next();
		second.replace_pod();
		pod.next_answers.lock().unwrap().push_back(answer);
		let result = command(&second, &runner, true).await.unwrap();
		assert_eq!(uncertain(&result).0, "command_outcome_unknown");
		assert_eq!(pod.log(), ["ensure 2", "ask 1"]);
		assert_eq!(second.texts(), owned(&BEFORE));
	}

	/// The Worker after it settles the command then, and this one has nothing to say about it.
	#[rstest::rstest]
	#[case::after_attaching(&[Err("stale_generation")], &["ensure 1", "ask 1"])]
	#[case::while_it_waits(&[Ok("running"), Err("stale_generation")], &["ensure 1", "ask 1", "ask 1"])]
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_worker_that_is_itself_replaced_does_not_call_the_outcome_unknown(
		#[case] answers: &[Answer],
		#[case] order: &[&str],
	) {
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let second = Worker::first(&pod).next();
		*second.sent.lock().unwrap() = Some((OPERATION, NonZeroU64::MIN));
		pod.next_answers.lock().unwrap().extend(answers);
		let error = command(&second, &runner, true).await.unwrap_err();
		let refusal = refused_with(&error);
		assert_eq!(refusal, Some(&ExecutionPodErrorCode::StaleGeneration));
		assert_eq!(pod.log(), order);
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_command_without_its_journal_does_not_run_again() {
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let first = Worker::first(&pod);
		let files = first.files.lock().unwrap().clone();
		command(&first, &runner, false).await.unwrap();
		*first.files.lock().unwrap() = files;
		*pod.journal.lock().unwrap() = None;
		pod.log();

		let second = first.next();
		let result = command(&second, &runner, true).await.unwrap();
		assert_eq!(uncertain(&result).0, "command_outcome_unknown");
		assert_eq!(pod.log(), ["ensure 1", "ask 1"]);
		assert_eq!(second.texts(), owned(&BEFORE));
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_command_whose_pod_was_replaced_says_that_its_files_are_lost() {
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let first = Worker::first(&pod);
		let files = first.files.lock().unwrap().clone();
		command(&first, &runner, false).await.unwrap();
		*first.files.lock().unwrap() = files;
		let second = first.next();
		second.replace_pod();
		pod.log();

		let result = command(&second, &runner, true).await.unwrap();
		let (code, quoted) = uncertain(&result);
		assert_eq!(code, "command_files_lost");
		assert!(quoted.contains("ran on 1"), "{quoted}");
		assert_eq!(pod.log(), ["ensure 2", "ask 1"]);
		assert_eq!(second.texts(), owned(&BEFORE));
	}

	/// Regression: the old name of a renamed file was deleted here, and a first batch saved, before
	/// the file had come under its new name.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_pod_that_is_lost_while_its_files_are_read_changes_nothing_here() {
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let first = Worker::first(&pod);
		let files = first.files.lock().unwrap().clone();
		command(&first, &runner, false).await.unwrap();
		*first.files.lock().unwrap() = files;
		{
			// It ran `mv old.txt renamed.txt`, and made more than stays in memory.
			let mut there = pod.files.lock().unwrap();
			assert!(!there.contains_key("old.txt"));
			there.insert("made.txt".into(), vec![b'x'; SAVE_AT_BYTES]);
			there.insert("renamed.txt".into(), b"old".to_vec());
		}
		*pod.lost_at.lock().unwrap() = Some("renamed.txt".into());
		pod.log();

		let second = first.next();
		let result = command(&second, &runner, true).await.unwrap();
		let (code, quoted) = uncertain(&result);
		assert_eq!(code, "command_files_lost");
		assert!(quoted.contains("ran on 1"), "{quoted}");
		assert_eq!(pod.log(), ["ensure 1", "ask 1"]);
		assert_eq!(second.texts(), owned(&BEFORE));
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn files_that_do_not_stay_in_memory_arrive_whole() {
		let pod = Arc::new(Pod::default());
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let mut worker = Worker::first(&pod);
		let dir = tempfile::tempdir().unwrap();
		let needed = (SAVE_AT_BYTES * 4 + SAVE_AT_BYTES / 2) as u64;
		worker.spool = WorkerSpool::new(dir.path().to_owned(), needed).unwrap();
		let there: BTreeMap<String, Vec<u8>> = [
			("a", SAVE_AT_BYTES / 2),
			("b", 0),
			("c", SAVE_AT_BYTES),
			("d", 3 * SAVE_AT_BYTES),
			("e", 7),
		]
		.map(|(path, size)| (path.to_owned(), path.repeat(size).into_bytes()))
		.into();
		pod.files.lock().unwrap().clone_from(&there);
		crate::database::test_root(async |outside| {
			let known = inventory(&worker, outside).await.unwrap();
			let pod_gen = NonZeroU64::MIN;
			let other = worker.spool.try_create("other", 1, "test").unwrap();
			let before = worker.texts();
			let error=sync_from_pod(&worker, outside, &runner, pod_gen, &known).await.unwrap_err();
assert!(matches!(&error,SyncError::Other(Error::Unavailable(reason)) if reason.contains("worker_spool")),"{error:?}");
			assert_eq!(worker.texts(), before);
			assert_eq!(worker.spool.snapshot().used_bytes, 1);
			assert_eq!(dir.path().read_dir().unwrap().count(), 0);
			drop(other);
			sync_from_pod(&worker, outside, &runner, pod_gen, &known)
				.await
				.unwrap();
		})
		.await;
		assert_eq!(*worker.files.lock().unwrap(), there);
		assert_eq!(worker.spool.snapshot().used_bytes, 0);
		assert_eq!(dir.path().read_dir().unwrap().count(), 0);
	}

	/// Regression: the refusal ended the call as an error. So every next Worker sent the same
	/// command again, and the Agent never read why.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_command_that_the_runner_refuses_as_invalid_is_answered_to_the_agent() {
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let first = Worker::first(&pod);
		let result = command_in(&first, &runner, Some("/etc"), false).await;
		assert_eq!(pod.log(), ["ensure 1", "sending 1", "refuse 1"]);
		let refused = |result: Result<AgentResult>| {
			let AgentResult::Rejected { error, .. } = result.unwrap() else {
				panic!("the command was not rejected")
			};
			assert_eq!(error.code().as_str(), "command_invalid");
			assert_eq!(error.may_have_run(), Some(false));
			let quotes = error.quotes();
			assert_eq!(quotes.len(), 1);
			assert_eq!(*quotes[0].author(), QuoteAuthor::Unrecorded);
			assert_eq!(quotes[0].text(), "invalid_request");
		};
		refused(result);
		assert_eq!(first.texts(), owned(&BEFORE));

		// The Worker ended before it kept that answer.
		let result = command_in(&first.next(), &runner, Some("/etc"), true).await;
		let order = ["ensure 1", "ask 1", "sending 1", "refuse 1"];
		assert_eq!(pod.log(), order);
		refused(result);
	}

	/// Regression: such a file was left out, and the former one deleted, without a word.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_file_over_the_limit_is_named_and_changes_nothing_here() {
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let worker = Worker::first(&pod);
		// The command also deletes old.txt, and grows a file that was here before.
		let size = MAX_SYNC_FILE_BYTES + 1;
		pod.huge.lock().unwrap().insert("made.txt".into(), size);
		worker
			.files
			.lock()
			.unwrap()
			.insert("made.txt".into(), b"small".to_vec());
		let before = worker.texts();

		let result = command(&worker, &runner, false).await.unwrap();
		let AgentResult::Failed { error, .. } = &result else {
			panic!("{result:?}")
		};
		assert_eq!(error.code().as_str(), "scratch_file_too_large");
		assert_eq!(error.may_have_run(), Some(true));
		let mut authors = error.quotes().iter().map(Quote::author);
		assert!(authors.all(|by| *by == QuoteAuthor::Unrecorded));
		let quoted: Vec<_> = error.quotes().iter().map(Quote::text).collect();
		let words = format!(
			"made.txt has {size} bytes. A file in the Scratch Space can have up to 67108864 bytes (64 MiB)."
		);
		assert_eq!(quoted[0], words);
		assert!(quoted[1].contains("ran on 1"), "{quoted:?}");
		assert_eq!(worker.texts(), before);

		// Once it is small enough, everything comes, also what only the Pod has.
		pod.huge.lock().unwrap().clear();
		pod.files
			.lock()
			.unwrap()
			.insert("only-there.txt".into(), b"there".to_vec());
		command(&worker, &runner, false).await.unwrap();
		let after = [
			("kept.txt", "kept"),
			("made.txt", "made on 1"),
			("only-there.txt", "there"),
		];
		assert_eq!(worker.texts(), owned(&after));
	}

	/// Regression: the Agent read that nothing had run.
	#[test]
	fn files_that_are_refused_after_a_command_do_not_deny_that_it_ran() {
		let result: CommandResult = serde_json::from_value(json!({
			"operation_id": OPERATION,
			"status": "completed",
			"exit_code": 3,
		}))
		.unwrap();
		let refused = SyncError::Other(Error::Invalid("Invalid private path".into()));
		let AgentResult::Failed { error, .. } = not_saved(refused, &result).unwrap() else {
			panic!("the call ended")
		};
		assert_eq!(error.code().as_str(), "command_files_refused");
		assert_eq!(error.may_have_run(), Some(true));
		let mut authors = error.quotes().iter().map(Quote::author);
		assert!(authors.all(|by| *by == QuoteAuthor::Unrecorded));
		let quoted: Vec<_> = error.quotes().iter().map(Quote::text).collect();
		assert!(quoted[0].contains("Invalid private path"), "{quoted:?}");
		assert!(quoted[1].contains("\"exit_code\":3"), "{quoted:?}");
		let outage = SyncError::Other(Error::Unavailable("connection reset".into()));
		not_saved(outage, &result).unwrap_err();
	}

	/// A Run at work with an empty Scratch Space.
	async fn run_at_work(
		store: &Store,
		outside: &mut OutsideTx,
		ws: WorkspaceId,
		person: aidash_domain::ids::IdentityId,
	) -> RunAuthority {
		use aidash_domain::task::{GoalText, NewTask, TaskLimits};
		use aidash_harness::recovery::ScratchStorage;

		let agent = crate::testing::hire(store, outside, ws, "writer", "Tidy the files.").await;
		let auth = store
			.transact(outside, ws, |state, now| {
				let new = NewTask {
					id: Uuid::new_v4().into(),
					workspace_id: ws,
					requester: person,
					title: "Tidy".into(),
					goal: GoalText::parse("Tidy the files.")?,
					limits: TaskLimits {
						initial_participants: 1,
						..Default::default()
					},
					duty_event_id: None,
				};
				let task = state.start_task(new, &[agent], now)?;
				let run = *state.task(task)?.runs.keys().next().unwrap();
				state.acquire(task, run, "worker", chrono::Duration::minutes(5), now)
			})
			.await
			.unwrap();
		store.mount(outside, auth, None).await.unwrap();
		auth
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn pod_command_file_deletion_and_rename_remove_stale_local_scratch_files_across_paged_manifests()
	 {
		use crate::database::test_root;

		let (_db, store, ws, person) = crate::testing::workspace().await;
		let pod = Arc::new(Pod::default());
		let (runner, _front, _upstream) = runner_of(&pod).await;
		test_root(async |outside| {
			let auth = run_at_work(&store, outside, ws, person).await;
			let host = host_of(&store, auth);
			let before = [
				("a.txt", "a"),
				("b/old.txt", "moves"),
				("c.txt", "c"),
				("d.txt", "goes"),
				("z.txt", "last page"),
			];
			for (path, text) in before {
				scratch::save(&store, outside, auth, path, text.into())
					.await
					.unwrap();
			}
			let synced = sync_to_pod(
				&host,
				outside,
				&runner,
				&EnsuredPod::reused(NonZeroU64::MIN),
			)
			.await
			.unwrap();
			assert_eq!(synced.known.len(), before.len());
			{
				let mut files = pod.files.lock().unwrap();
				assert_eq!(files.len(), before.len());
				// rm d.txt; mv b/old.txt new.txt; echo changed > z.txt
				files.remove("d.txt").unwrap();
				let moved = files.remove("b/old.txt").unwrap();
				files.insert("new.txt".into(), moved);
				files.insert("z.txt".into(), b"changed".to_vec());
			}
			sync_from_pod(&host, outside, &runner, NonZeroU64::MIN, &synced.known)
				.await
				.unwrap();
			let left: Vec<_> = host
				.files(outside)
				.await
				.unwrap()
				.into_iter()
				.map(|(path, bytes, _)| (path, String::from_utf8(bytes).unwrap()))
				.collect();
			let expected = [
				("a.txt", "a"),
				("c.txt", "c"),
				("new.txt", "moves"),
				("z.txt", "changed"),
			]
			.map(|(path, text)| (path.to_owned(), text.to_owned()));
			assert_eq!(left, expected);
			let root = scratch::volume(&store, outside, auth).await.unwrap();
			assert!(!root.join("b").exists(), "the emptied directory goes too");
		})
		.await;
	}

	/// Regression: a file that had grown past the limit here was left out of the sync, so the small
	/// one that the Pod still had came back over it.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_file_that_grew_over_the_limit_here_stops_the_command_and_stays() {
		let (_db, store, ws, person) = crate::testing::workspace().await;
		let pod = Pod::recording();
		let (runner, _front, _upstream) = runner_of(&pod).await;
		crate::database::test_root(async |outside| {
			let auth = run_at_work(&store, outside, ws, person).await;
			let host = host_of(&store, auth);
			let before = [("sub/x.bin", "small"), ("kept.txt", "kept")];
			for (path, text) in before {
				scratch::save(&store, outside, auth, path, text.into())
					.await
					.unwrap();
			}
			*pod.live.lock().unwrap() = 1;
			sync_to_pod(&host, outside, &runner, &EnsuredPod::reused(NonZeroU64::MIN))
				.await
				.unwrap();
			let there = pod.files.lock().unwrap().clone();

			let size = MAX_SYNC_FILE_BYTES + 1;
			let root = scratch::volume(&store, outside, auth).await.unwrap();
			let grown = root.join("sub/x.bin");
			fs::write(&grown, "grown").unwrap();
			let file = fs::File::options().write(true).open(&grown).unwrap();
			file.set_len(size).unwrap();
			fs::write(root.join("kept.txt"), "changed here").unwrap();
			let call = PodExecution {
				auth,
				judge: false,
				operation_id: OPERATION,
				code: "make".into(),
				cwd: None,
				timeout_seconds: None,
				recovering: false,
				started_in: Some(auth.generation),
			};
			let result = run_command(&host, outside, &runner, call).await;
			assert_eq!(fs::metadata(&grown).unwrap().len(), size);
			assert!(!pod.log().iter().any(|what| what.starts_with("run")));
			assert_eq!(*pod.files.lock().unwrap(), there, "nothing went to the Pod");
			assert_eq!(host.sent_to(outside, OPERATION).await.unwrap(), None);

			let result = result.unwrap();
			let AgentResult::Rejected { error, .. } = &result else {
				panic!("{result:?}")
			};
			assert_eq!(error.code().as_str(), "scratch_file_too_large");
			assert_eq!(error.may_have_run(), Some(false));
			let quotes = error.quotes();
			assert_eq!(quotes.len(), 1);
			assert_eq!(*quotes[0].author(), QuoteAuthor::Unrecorded);
			let words = format!(
				"sub/x.bin has {size} bytes. A file in the Scratch Space can have up to 67108864 bytes (64 MiB)."
			);
			assert_eq!(quotes[0].text(), words);
		})
		.await;
	}

	fn host_of(store: &Store, auth: RunAuthority) -> RunHost<'_> {
		RunHost {
			store,
			auth,
			judge: false,
		}
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn the_context_of_the_run_keeps_where_a_command_went() {
		let (_db, store, ws, person) = crate::testing::workspace().await;
		crate::database::test_root(async |outside| {
			let auth = run_at_work(&store, outside, ws, person).await;
			let host = host_of(&store, auth);
			assert_eq!(host.sent_to(outside, OPERATION).await.unwrap(), None);
			host.sending(outside, OPERATION, NonZeroU64::MIN)
				.await
				.unwrap();
			let sent = host.sent_to(outside, OPERATION).await.unwrap();
			assert_eq!(sent, Some(NonZeroU64::MIN));
			let other = host.sent_to(outside, Uuid::from_u128(8)).await.unwrap();
			assert_eq!(other, None);
			let kept: Option<Value> = store
				.read_workspace(outside, ws, move |state, _| {
					state.task(auth.task_id)?.kept(auth.run_id, "pod_command")
				})
				.await
				.unwrap();
			let expected = json!({"id": OPERATION, "pod_generation": 1});
			assert_eq!(kept, Some(expected));

			// A Worker that lost the Run records nothing, and gets no lease of any Pod.
			let generation = auth.generation.next().unwrap();
			let stranger = host_of(&store, RunAuthority { generation, ..auth });
			stranger
				.sending(outside, OPERATION, NonZeroU64::MIN)
				.await
				.unwrap_err();
			stranger
				.lease(outside, NonZeroU64::MIN)
				.await
				.err()
				.unwrap();
		})
		.await;
	}

	fn many(content: &str) -> BTreeMap<String, Vec<u8>> {
		(0..12)
			.map(|at| (format!("out/{at:02}.txt"), content.as_bytes().to_vec()))
			.collect()
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_sync_waits_for_no_lock_of_somebody_else() {
		use crate::database::test_root;

		let (_db, store, ws, person) = crate::testing::workspace().await;
		let pod = Arc::new(Pod::default());
		let (runner, _front, _upstream) = runner_of(&pod).await;
		let auth = test_root(async |outside| {
			let auth = run_at_work(&store, outside, ws, person).await;
			scratch::save(&store, outside, auth, "mine.txt", b"mine".to_vec())
				.await
				.unwrap();
			auth
		})
		.await;
		let host = host_of(&store, auth);
		let rival = crate::testing::rival(&store, ws).await;
		test_root(async |outside| {
			let limit = Duration::from_secs(20);
			tokio::time::timeout(limit, scratch::volume(&store, outside, auth))
				.await
				.expect("a look at the volume waited for the lock")
				.unwrap();
			let synced = tokio::time::timeout(
				limit,
				sync_to_pod(
					&host,
					outside,
					&runner,
					&EnsuredPod::reused(NonZeroU64::MIN),
				),
			)
			.await
			.expect("a sync to the Pod waited for the lock")
			.unwrap();
			assert!(pod.files.lock().unwrap().contains_key("mine.txt"));
			*pod.files.lock().unwrap() = many("made");
			let back = sync_from_pod(&host, outside, &runner, NonZeroU64::MIN, &synced.known);
			tokio::time::timeout(limit, back)
				.await
				.expect("a sync from the Pod waited for the lock")
				.unwrap();
			let left = host.files(outside).await.unwrap();
			let left: BTreeMap<_, _> = left.into_iter().map(|file| (file.0, file.1)).collect();
			assert_eq!(left, many("made"));
		})
		.await;
		rival.rollback().await.unwrap();
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn a_sync_of_many_files_checks_the_volume_twice_and_stays_in_it() {
		use crate::database::test_root;
		use std::sync::atomic::Ordering::Relaxed;

		let (_db, store, ws, person) = crate::testing::workspace().await;
		let pod = Arc::new(Pod::default());
		let (runner, _front, _upstream) = runner_of(&pod).await;
		test_root(async |outside| {
			let auth = run_at_work(&store, outside, ws, person).await;
			let host = host_of(&store, auth);
			let nothing = Inventory::new();
			*pod.files.lock().unwrap() = many("made");
			store.volume_checks.store(0, Relaxed);
			sync_from_pod(&host, outside, &runner, NonZeroU64::MIN, &nothing)
				.await
				.unwrap();
			assert_eq!(store.volume_checks.load(Relaxed), 2);
			let root = scratch::volume(&store, outside, auth).await.unwrap();
			assert_eq!(fs::read_dir(root.join("out")).unwrap().count(), 12);

			// A name from the Pod never leads out of the volume.
			let elsewhere = tempfile::tempdir().unwrap();
			#[cfg(unix)]
			std::os::unix::fs::symlink(elsewhere.path(), root.join("link")).unwrap();
			for path in ["link/file", "../file"] {
				*pod.files.lock().unwrap() = [(path.to_owned(), b"escape".to_vec())].into();
				sync_from_pod(&host, outside, &runner, NonZeroU64::MIN, &nothing)
					.await
					.unwrap_err();
			}
			assert_eq!(fs::read_dir(elsewhere.path()).unwrap().count(), 0);
			assert!(!root.parent().unwrap().join("file").exists());

			// Nor does a file arrive under an authority that no longer holds.
			let stranger = RunAuthority {
				generation: ExecutionGeneration::try_from(auth.generation.get() + 1).unwrap(),
				..auth
			};
			let late = vec![("late.txt".to_owned(), b"late".to_vec())];
			scratch::save_all(&store, outside, stranger, late)
				.await
				.unwrap_err();
			assert!(!root.join("late.txt").exists());
		})
		.await;
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn periodic_checkpoint_defers_while_writers_open_commits_when_quiet_and_records_package_diff()
	 {
		use aidash_integrations::runner::{RunnerHttp, fixture::Fixture};
		use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
		use std::collections::VecDeque;
		use std::sync::atomic::{AtomicUsize, Ordering};

		assert!(is_listed(".git/HEAD"));
		assert!(!is_listed(".aidash/plugins/a"));

		let now_unix = Utc::now().timestamp();
		let fingerprints = Arc::new(Mutex::new(VecDeque::from([
			// Baseline before polling loop
			json!({"digest": "fp-0", "newest_change_unix": now_unix - 30, "bytes": 10, "open_writers": 0}),
			// Poll 1: unchanged -> skip
			json!({"digest": "fp-0", "newest_change_unix": now_unix - 30, "bytes": 10, "open_writers": 0}),
			// Poll 2: changed, writer open -> note unsaved, defer
			json!({"digest": "fp-1", "newest_change_unix": now_unix - 30, "bytes": 20, "open_writers": 1}),
			// Poll 3: changed, mtime too fresh -> still defer
			json!({"digest": "fp-1", "newest_change_unix": now_unix, "bytes": 20, "open_writers": 0}),
			// Poll 4: changed, quiet and no open writers -> save periodic checkpoint!
			json!({"digest": "fp-1", "newest_change_unix": now_unix - 20, "bytes": 20, "open_writers": 0}),
		])));
		let packages = Arc::new(Mutex::new(VecDeque::from([
			json!({"packages": [
				{"manager": "dpkg", "name": "openssl", "version": "3.0.1", "source": "deb.debian.org/debian bookworm/main"}
			]}),
			json!({"packages": [
				{"manager": "dpkg", "name": "openssl", "version": "3.0.2", "source": "deb.debian.org/debian bookworm/main"},
				{"manager": "dpkg", "name": "curl", "version": "8.5.0", "source": "deb.debian.org/debian bookworm/main"}
			]}),
		])));
		let statuses = Arc::new(Mutex::new(VecDeque::from([
			"running",
			"running",
			"running",
			"running",
			"completed",
		])));

		let server = MockServiceWorker::new();
		let route = regex::Regex::new("/v3/tasks/[0-9a-f-]+/(.+)$").unwrap();
		{
			let fingerprints = fingerprints.clone();
			let packages = packages.clone();
			let statuses = statuses.clone();
			server.handle(rest::post(route).respond_with(move |req| {
				let action = req
					.url
					.split_once("/v3/tasks/")
					.and_then(|(_, rest)| rest.split_once('/'))
					.map(|(_, action)| action.split('?').next().unwrap_or(action))
					.unwrap_or_default();
				match action {
					"pods/ensure" => MockResponse::json(json!({
						"protocol": "aidash-runner/3",
						"pod": "pod",
						"claim": "claim",
						"pod_uid": "uid-1",
						"node": "node-1",
						"reused": false
					})),
					"files/manifest" => MockResponse::json(json!({
						"files": [],
						"skipped_symlinks": [],
						"truncated": false
					})),
					"commands/submit" => MockResponse::json(json!({
						"operation_id": OPERATION,
						"status": "running"
					})),
					"commands/result" => {
						let status = statuses.lock().unwrap().pop_front().unwrap_or("completed");
						MockResponse::json(json!({
							"operation_id": OPERATION,
							"status": status,
							"exit_code": if status == "completed" { json!(0) } else { json!(null) }
						}))
					}
					"scratch/fingerprint" => {
						let reply = fingerprints
							.lock()
							.unwrap()
							.pop_front()
							.unwrap_or_else(|| {
								json!({"digest": "fp-1", "newest_change_unix": now_unix - 20, "bytes": 20, "open_writers": 0})
							});
						MockResponse::json(reply)
					}
					"packages" => {
						let reply = packages
							.lock()
							.unwrap()
							.pop_front()
							.unwrap_or_else(|| json!({"packages": []}));
						MockResponse::json(reply)
					}
					other => MockResponse::json(json!({
						"code": "route_not_found",
						"message": format!("unhandled {other}")
					}))
					.with_status(404),
				}
			}));
		}
		server.start().await;
		let front = Fixture::new(&server.url()).await;
		let runner = crate::registry::Runner::at(RunnerHttp {
			endpoint: front.endpoint.clone(),
			tls: front.tls(),
		});

		struct PeriodicHost {
			spool: Arc<WorkerSpool>,
			auth: RunAuthority,
			unsaved_notes: AtomicUsize,
			periodic_saves: AtomicUsize,
			baseline: Mutex<Option<(NonZeroU64, Vec<PackageRecord>)>>,
			recorded_packages: Mutex<Vec<OsPackageChange>>,
		}
		#[async_trait]
		impl PodHost for PeriodicHost {
			fn spool(&self) -> &Arc<WorkerSpool> {
				&self.spool
			}
			fn authority(&self) -> RunAuthority {
				self.auth
			}
			async fn lease(
				&self,
				_: &mut OutsideTx,
				pod_generation: NonZeroU64,
			) -> Result<PodLease> {
				Ok(crate::registry::pod_lease_for(
					SessionScope::Run(self.auth),
					pod_generation,
					Utc::now() + chrono::Duration::minutes(1),
				))
			}
			async fn ensure(
				&self,
				outside: &mut OutsideTx,
				runner: &crate::registry::Runner,
			) -> Result<EnsuredPod> {
				let lease = self.lease(outside, NonZeroU64::MIN).await?;
				let receipt = runner
					.http
					.pod(&lease)
					.ensure(outside, &runner.image, 4, None, "test-tenant")
					.await?;
				Ok(EnsuredPod {
					pod_generation: NonZeroU64::MIN,
					pod_uid: receipt.pod_uid,
					replaced_reason: None,
					image: runner.image.clone(),
				})
			}
			async fn egress(&self, _: &mut OutsideTx) -> Result<Option<EgressCredential>> {
				Ok(None)
			}
			async fn sent_to(&self, _: &mut OutsideTx, _: Uuid) -> Result<Option<NonZeroU64>> {
				Ok(None)
			}
			async fn sending(&self, _: &mut OutsideTx, _: Uuid, _: NonZeroU64) -> Result<()> {
				Ok(())
			}
			async fn files(&self, _: &mut OutsideTx) -> std::result::Result<LocalFiles, SyncError> {
				Ok(Vec::new())
			}
			async fn remove(&self, _: &mut OutsideTx, _: Vec<String>) -> Result<()> {
				Ok(())
			}
			async fn save(&self, _: &mut OutsideTx, _: Vec<(String, Vec<u8>)>) -> Result<()> {
				Ok(())
			}
			fn checkpoint_interval(&self) -> Duration {
				Duration::from_millis(1)
			}
			fn defer_step(&self) -> Duration {
				Duration::from_millis(1)
			}
			async fn note_unsaved_change(&self, _: &mut OutsideTx, _: DateTime<Utc>) -> Result<()> {
				self.unsaved_notes.fetch_add(1, Ordering::SeqCst);
				Ok(())
			}
			async fn periodic_checkpoint(
				&self,
				_: &mut OutsideTx,
				_: &crate::registry::Runner,
				_: &PodLease,
				_: &str,
			) -> std::result::Result<(), SaveError> {
				self.periodic_saves.fetch_add(1, Ordering::SeqCst);
				Ok(())
			}
			async fn load_package_baseline(
				&self,
				_: &mut OutsideTx,
				pod_generation: NonZeroU64,
			) -> Result<Option<LoadedPackageBaseline>> {
				Ok(self
					.baseline
					.lock()
					.unwrap()
					.as_ref()
					.filter(|(g, _)| *g == pod_generation)
					.map(|(_, pkgs)| LoadedPackageBaseline {
						records: pkgs.clone(),
						revision: Some(1),
					}))
			}
			async fn commit_pod_packages(
				&self,
				_: &mut OutsideTx,
				pod_generation: NonZeroU64,
				expected_revision: Option<u64>,
				_: Uuid,
				baseline: Vec<PackageRecord>,
				changes: Vec<OsPackageChange>,
			) -> Result<u64> {
				*self.baseline.lock().unwrap() = Some((pod_generation, baseline));
				self.recorded_packages.lock().unwrap().extend(changes);
				Ok(expected_revision.unwrap_or(0) + 1)
			}
		}

		let auth = RunAuthority {
			workspace_id: Uuid::new_v4().into(),
			task_id: Uuid::new_v4().into(),
			run_id: Uuid::new_v4().into(),
			generation: ExecutionGeneration::try_from(1).unwrap(),
		};
		let host = PeriodicHost {
			spool: WorkerSpool::disabled(),
			auth,
			unsaved_notes: AtomicUsize::new(0),
			periodic_saves: AtomicUsize::new(0),
			baseline: Mutex::new(None),
			recorded_packages: Mutex::new(Vec::new()),
		};
		let result = crate::database::test_root(async |outside| {
			run_command(
				&host,
				outside,
				&runner,
				PodExecution {
					auth,
					judge: false,
					operation_id: OPERATION,
					code: "apt-get install -y curl".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth.generation),
				},
			)
			.await
		})
		.await
		.unwrap();
		assert!(matches!(result, AgentResult::Done { .. }));
		assert_eq!(host.unsaved_notes.load(Ordering::SeqCst), 1);
		assert_eq!(host.periodic_saves.load(Ordering::SeqCst), 1);
		let recorded = host.recorded_packages.lock().unwrap().clone();
		assert_eq!(recorded.len(), 2);
		assert!(recorded.iter().any(|c| {
			c.name == "curl"
				&& c.change == DomainPackageChangeKind::Installed
				&& c.version.as_deref() == Some("8.5.0")
		}));
		assert!(recorded.iter().any(|c| {
			c.name == "openssl"
				&& c.change == DomainPackageChangeKind::Upgraded
				&& c.previous.as_deref() == Some("3.0.1")
				&& c.version.as_deref() == Some("3.0.2")
		}));
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn pre_command_baseline_catches_immediate_writes_defers_unstable_and_reports_permanent_refusal()
	 {
		use aidash_integrations::runner::{RunnerHttp, fixture::Fixture};
		use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
		use std::collections::VecDeque;
		use std::sync::atomic::{AtomicUsize, Ordering};

		let now_unix = Utc::now().timestamp();
		let calls = Arc::new(Mutex::new(Vec::<String>::new()));
		let fingerprints = Arc::new(Mutex::new(VecDeque::from([
			// Pre-command baseline BEFORE commands/submit (H2).
			(
				200,
				json!({"digest": "a".repeat(64), "newest_change_unix": now_unix - 30, "bytes": 10, "open_writers": 0}),
			),
			// First tick: file written immediately after command start -> MUST save (H2).
			(
				200,
				json!({"digest": "b".repeat(64), "newest_change_unix": now_unix - 20, "bytes": 20, "open_writers": 0}),
			),
			// Second tick after Unstable deferral -> retries and succeeds (H3).
			(
				200,
				json!({"digest": "b".repeat(64), "newest_change_unix": now_unix - 20, "bytes": 20, "open_writers": 0}),
			),
			// Second run: permanent invalid_rules on pre-command baseline -> immediate failure (CK26 / H2).
			(
				422,
				json!({"code": "scratch_archive_invalid_rules", "message": "bad rule", "detail": {"kind": "invalid_rules", "line": 3}}),
			),
		])));
		let statuses = Arc::new(Mutex::new(VecDeque::from([
			"running",
			"running",
			"completed",
			"completed",
		])));

		let server = MockServiceWorker::new();
		let route = regex::Regex::new("/v3/tasks/[0-9a-f-]+/(.+)$").unwrap();
		{
			let calls = calls.clone();
			let fingerprints = fingerprints.clone();
			let statuses = statuses.clone();
			server.handle(rest::post(route).respond_with(move |req| {
				let action = req
					.url
					.split_once("/v3/tasks/")
					.and_then(|(_, rest)| rest.split_once('/'))
					.map(|(_, action)| action.split('?').next().unwrap_or(action))
					.unwrap_or_default()
					.to_owned();
				calls.lock().unwrap().push(action.clone());
				match action.as_str() {
					"pods/ensure" => MockResponse::json(json!({
						"protocol": "aidash-runner/3",
						"pod": "pod",
						"claim": "claim",
						"pod_uid": "uid-1",
						"node": "node-1",
						"reused": false
					})),
					"files/manifest" => MockResponse::json(json!({
						"files": [],
						"skipped_symlinks": [],
						"truncated": false
					})),
					"commands/submit" => MockResponse::json(json!({
						"operation_id": OPERATION,
						"status": "running"
					})),
					"commands/result" => {
						let status = statuses.lock().unwrap().pop_front().unwrap_or("completed");
						MockResponse::json(json!({
							"operation_id": OPERATION,
							"status": status,
							"exit_code": if status == "completed" { json!(0) } else { json!(null) }
						}))
					}
					"scratch/fingerprint" => {
						let (code, body) = fingerprints.lock().unwrap().pop_front().unwrap_or((
							200,
							json!({"digest": "b".repeat(64), "newest_change_unix": now_unix - 20, "bytes": 20, "open_writers": 0}),
						));
						MockResponse::json(body).with_status(code)
					}
					"packages" => MockResponse::json(json!({"complete": true, "packages": []})),
					other => MockResponse::json(json!({
						"code": "route_not_found",
						"message": format!("unhandled {other}")
					}))
					.with_status(404),
				}
			}));
		}
		server.start().await;
		let front = Fixture::new(&server.url()).await;
		let runner = crate::registry::Runner::at(RunnerHttp {
			endpoint: front.endpoint.clone(),
			tls: front.tls(),
		});

		struct Host {
			spool: Arc<WorkerSpool>,
			auth: RunAuthority,
			attempts: AtomicUsize,
			committed: AtomicUsize,
			expected_fps: Mutex<Vec<String>>,
			failures: Mutex<Vec<SaveFailureKind>>,
		}
		#[async_trait]
		impl PodHost for Host {
			fn spool(&self) -> &Arc<WorkerSpool> {
				&self.spool
			}
			fn authority(&self) -> RunAuthority {
				self.auth
			}
			async fn lease(
				&self,
				_: &mut OutsideTx,
				pod_generation: NonZeroU64,
			) -> Result<PodLease> {
				Ok(crate::registry::pod_lease_for(
					SessionScope::Run(self.auth),
					pod_generation,
					Utc::now() + chrono::Duration::minutes(1),
				))
			}
			async fn ensure(
				&self,
				outside: &mut OutsideTx,
				runner: &crate::registry::Runner,
			) -> Result<EnsuredPod> {
				let lease = self.lease(outside, NonZeroU64::MIN).await?;
				let receipt = runner
					.http
					.pod(&lease)
					.ensure(outside, &runner.image, 4, None, "test-tenant")
					.await?;
				Ok(EnsuredPod {
					pod_generation: NonZeroU64::MIN,
					pod_uid: receipt.pod_uid,
					replaced_reason: None,
					image: runner.image.clone(),
				})
			}
			async fn egress(&self, _: &mut OutsideTx) -> Result<Option<EgressCredential>> {
				Ok(None)
			}
			async fn sent_to(&self, _: &mut OutsideTx, _: Uuid) -> Result<Option<NonZeroU64>> {
				Ok(None)
			}
			async fn sending(&self, _: &mut OutsideTx, _: Uuid, _: NonZeroU64) -> Result<()> {
				Ok(())
			}
			async fn files(&self, _: &mut OutsideTx) -> std::result::Result<LocalFiles, SyncError> {
				Ok(Vec::new())
			}
			async fn remove(&self, _: &mut OutsideTx, _: Vec<String>) -> Result<()> {
				Ok(())
			}
			async fn save(&self, _: &mut OutsideTx, _: Vec<(String, Vec<u8>)>) -> Result<()> {
				Ok(())
			}
			fn checkpoint_interval(&self) -> Duration {
				Duration::from_millis(1)
			}
			fn defer_step(&self) -> Duration {
				Duration::from_millis(1)
			}
			async fn periodic_checkpoint(
				&self,
				_: &mut OutsideTx,
				_: &crate::registry::Runner,
				_: &PodLease,
				expected_fingerprint: &str,
			) -> std::result::Result<(), SaveError> {
				self.expected_fps
					.lock()
					.unwrap()
					.push(expected_fingerprint.to_owned());
				let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
				if attempt == 0 {
					// First attempt simulates TOCTOU mismatch -> must defer without failure!
					return Err(SaveError::Refused(SaveFailureKind::Unstable));
				}
				self.committed.fetch_add(1, Ordering::SeqCst);
				Ok(())
			}
			async fn record_checkpoint_failure(
				&self,
				_: &mut OutsideTx,
				kind: SaveFailureKind,
			) -> Result<()> {
				self.failures.lock().unwrap().push(kind);
				Ok(())
			}
		}

		let auth = RunAuthority {
			workspace_id: Uuid::new_v4().into(),
			task_id: Uuid::new_v4().into(),
			run_id: Uuid::new_v4().into(),
			generation: ExecutionGeneration::try_from(1).unwrap(),
		};
		let host = Host {
			spool: WorkerSpool::disabled(),
			auth,
			attempts: AtomicUsize::new(0),
			committed: AtomicUsize::new(0),
			expected_fps: Mutex::new(Vec::new()),
			failures: Mutex::new(Vec::new()),
		};
		crate::database::test_root(async |outside| {
			run_command(
				&host,
				outside,
				&runner,
				PodExecution {
					auth,
					judge: false,
					operation_id: OPERATION,
					code: "echo fast > out.txt && sleep 1".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth.generation),
				},
			)
			.await
			.unwrap();
		})
		.await;
		let seq = calls.lock().unwrap().clone();
		let fp_pos = seq
			.iter()
			.position(|a| a == "scratch/fingerprint")
			.expect("baseline fingerprint called");
		let submit_pos = seq
			.iter()
			.position(|a| a == "commands/submit")
			.expect("command submitted");
		assert!(
			fp_pos < submit_pos,
			"baseline fingerprint must run BEFORE commands/submit: {seq:?}"
		);
		assert_eq!(host.attempts.load(Ordering::SeqCst), 2);
		assert_eq!(host.committed.load(Ordering::SeqCst), 1);
		assert_eq!(
			*host.expected_fps.lock().unwrap(),
			vec!["b".repeat(64), "b".repeat(64)]
		);
		assert!(host.failures.lock().unwrap().is_empty());

		// Second command sees permanent InvalidRules on pre-command baseline -> records immediately.
		crate::database::test_root(async |outside| {
			run_command(
				&host,
				outside,
				&runner,
				PodExecution {
					auth,
					judge: false,
					operation_id: Uuid::new_v4(),
					code: "true".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth.generation),
				},
			)
			.await
			.unwrap();
		})
		.await;
		assert_eq!(
			*host.failures.lock().unwrap(),
			vec![SaveFailureKind::InvalidRules { line: Some(3) }]
		);
	}

	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn real_run_host_handles_mid_command_pause_large_archives_and_durable_packages() {
		use aidash_domain::{
			CheckpointPurpose, RuntimeKind,
			task::{GoalText, NewTask, TaskLimits},
		};
		use aidash_harness::recovery::ScratchStorage as _;
		use aidash_integrations::runner::{RunnerHttp, fixture::Fixture};
		use aidash_scratch_archive::{
			Options as ArchiveOptions, read as read_archive, write as write_archive,
		};
		use http_body_util::{BodyExt, Full};
		use hyper::{Method, Request, Response, StatusCode, body::Bytes, service::service_fn};
		use hyper_util::rt::TokioIo;
		use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

		#[derive(Clone)]
		struct FakeRunnerState {
			pod_work: PathBuf,
			pod_uid: Arc<Mutex<String>>,
			pod_reused: Arc<AtomicBool>,
			put_count: Arc<AtomicUsize>,
			pkg_reply: Arc<Mutex<Value>>,
			fail_node_lost: Arc<AtomicBool>,
			archive_404: Arc<AtomicBool>,
			archive_too_many_files: Arc<AtomicBool>,
			result_status: Arc<Mutex<String>>,
		}

		fn json_response(status: StatusCode, body: Value) -> Response<Full<Bytes>> {
			Response::builder()
				.status(status)
				.header("content-type", "application/json")
				.body(Full::new(Bytes::from(serde_json::to_vec(&body).unwrap())))
				.unwrap()
		}

		async fn handle_request(
			st: FakeRunnerState,
			req: Request<hyper::body::Incoming>,
		) -> std::result::Result<Response<Full<Bytes>>, std::convert::Infallible> {
			let method = req.method().clone();
			let path = req.uri().path().to_owned();
			let replace = req
				.headers()
				.get("x-aidash-task-request")
				.and_then(|v| v.to_str().ok())
				.and_then(|s| STANDARD.decode(s).ok())
				.and_then(|b| serde_json::from_slice::<Value>(&b).ok())
				.and_then(|v| v["replace"].as_bool())
				.unwrap_or(false);
			let action = path
				.split_once("/v3/tasks/")
				.and_then(|(_, rest)| rest.split_once('/'))
				.map(|(_, action)| action.to_owned())
				.unwrap_or_default();
			let body = req.into_body().collect().await.unwrap().to_bytes();

			if method == Method::PUT && action == "scratch/archive" {
				st.put_count.fetch_add(1, Ordering::SeqCst);
				if replace {
					aidash_scratch_archive::empty(&st.pod_work).unwrap();
				} else if fs::read_dir(&st.pod_work).unwrap().next().is_some() {
					return Ok(json_response(
						StatusCode::UNPROCESSABLE_ENTITY,
						json!({
							"code": "scratch_archive_unstable",
							"message": "work directory is not empty",
							"detail": {"kind": "unstable"}
						}),
					));
				}
				let sha256 =
					read_archive(body.as_ref(), &st.pod_work, &ArchiveOptions::raw(2 << 30))
						.expect("valid gzip archive in PUT scratch/archive");
				return Ok(json_response(
					StatusCode::OK,
					json!({"bytes": 0, "sha256": sha256}),
				));
			}

			let resp = match action.as_str() {
				"pods/ensure" => {
					if st.fail_node_lost.swap(false, Ordering::SeqCst) {
						json_response(
							StatusCode::CONFLICT,
							json!({
								"code": "node_lost",
								"message": "node disappeared"
							}),
						)
					} else {
						let reused = st.pod_reused.load(Ordering::SeqCst);
						let uid = st.pod_uid.lock().unwrap().clone();
						json_response(
							StatusCode::OK,
							json!({
								"protocol": "aidash-runner/3",
								"pod": "pod",
								"claim": "claim",
								"pod_uid": uid,
								"node": "node-1",
								"reused": reused
							}),
						)
					}
				}
				"pods/retire" => json_response(StatusCode::OK, json!({"stopped": [1]})),
				"files/manifest" => {
					let meta = collect_local_meta(&st.pod_work).unwrap();
					let files: Vec<Value> = meta
						.into_iter()
						.map(
							|(path, size, _, sha256, _)| json!({"path": path, "size": size, "sha256": sha256}),
						)
						.collect();
					json_response(
						StatusCode::OK,
						json!({
							"files": files,
							"skipped_symlinks": [],
							"truncated": false
						}),
					)
				}
				"files/usage" => {
					json_response(StatusCode::OK, json!({"bytes": 1024, "root_bytes": 512}))
				}
				"scratch/fingerprint" => {
					match aidash_scratch_archive::fingerprint(
						&st.pod_work,
						&ArchiveOptions::work(2 << 30),
					) {
						Ok(fp) => json_response(
							StatusCode::OK,
							json!({
								"digest": fp.digest,
								"newest_change_unix": Utc::now().timestamp() - 30,
								"newest_change_unix_ms": Utc::now().timestamp_millis() - 30_000,
								"bytes": fp.bytes,
								"open_writers": 0,
								"excluded": fp.excluded,
								"excluded_more": fp.excluded_more
							}),
						),
						Err(aidash_scratch_archive::ArchiveError::InvalidRules { line }) => {
							json_response(
								StatusCode::UNPROCESSABLE_ENTITY,
								json!({
									"code": "scratch_archive_invalid_rules",
									"message": "invalid .archiveignore",
									"detail": {"kind": "invalid_rules", "line": line}
								}),
							)
						}
						Err(other) => panic!("unexpected fingerprint error: {other}"),
					}
				}
				"scratch/archive" => {
					if st.archive_404.load(Ordering::SeqCst) {
						json_response(
							StatusCode::NOT_FOUND,
							json!({"code": "route_not_found", "message": "legacy runner"}),
						)
					} else if st.archive_too_many_files.load(Ordering::SeqCst) {
						json_response(
							StatusCode::UNPROCESSABLE_ENTITY,
							json!({
								"code": "scratch_archive_too_many_files",
								"message": "too many files in work tree",
								"detail": {"kind": "too_many_files", "limit": 200000}
							}),
						)
					} else {
						let req_json: Value = serde_json::from_slice(&body).unwrap();
						let unfiltered = req_json["unfiltered"].as_bool().unwrap_or(false);
						let opts = if unfiltered {
							ArchiveOptions::raw(2 << 30)
						} else {
							ArchiveOptions::work(2 << 30)
						};
						let mut gzip = Vec::new();
						let written = write_archive(&st.pod_work, &opts, &mut gzip).unwrap();
						let facts = aidash_runner_protocol::task::ScratchArchiveFacts {
							sha256: written.sha256,
							bytes: written.bytes,
							fingerprint: written.fingerprint,
							excluded: written.excluded,
							excluded_more: written.excluded_more,
						};
						let encoded = STANDARD.encode(serde_json::to_vec(&facts).unwrap());
						Response::builder()
							.status(StatusCode::OK)
							.header("content-type", "application/gzip")
							.header("x-aidash-archive-facts", encoded)
							.body(Full::new(Bytes::from(gzip)))
							.unwrap()
					}
				}
				"packages" => json_response(StatusCode::OK, st.pkg_reply.lock().unwrap().clone()),
				"commands/submit" => json_response(
					StatusCode::OK,
					json!({
						"operation_id": OPERATION,
						"status": "completed",
						"exit_code": 0
					}),
				),
				"commands/result" => {
					let status = st.result_status.lock().unwrap().clone();
					json_response(
						StatusCode::OK,
						json!({
							"operation_id": OPERATION,
							"status": status,
							"exit_code": if status == "completed" { json!(0) } else { Value::Null }
						}),
					)
				}
				other => json_response(
					StatusCode::NOT_FOUND,
					json!({
						"code": "route_not_found",
						"message": format!("unhandled {other}")
					}),
				),
			};
			Ok(resp)
		}

		let (_db, mut store, ws, person) = crate::testing::workspace().await;
		let pod_work = tempfile::tempdir().unwrap();
		let pod_uid = Arc::new(Mutex::new("uid-p1".to_owned()));
		let pod_reused = Arc::new(AtomicBool::new(false));
		let put_count = Arc::new(AtomicUsize::new(0));
		let pkg_reply = Arc::new(Mutex::new(json!({
			"complete": true,
			"present_managers": ["dpkg"],
			"packages": [{"manager": "dpkg", "name": "base", "version": "1.0"}]
		})));
		let fail_node_lost = Arc::new(AtomicBool::new(false));
		let archive_404 = Arc::new(AtomicBool::new(false));
		let archive_too_many_files = Arc::new(AtomicBool::new(false));
		let result_status = Arc::new(Mutex::new("completed".to_owned()));

		let state = FakeRunnerState {
			pod_work: pod_work.path().to_path_buf(),
			pod_uid: pod_uid.clone(),
			pod_reused: pod_reused.clone(),
			put_count: put_count.clone(),
			pkg_reply: pkg_reply.clone(),
			fail_node_lost: fail_node_lost.clone(),
			archive_404: archive_404.clone(),
			archive_too_many_files: archive_too_many_files.clone(),
			result_status: result_status.clone(),
		};
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		let server_task = tokio::spawn(async move {
			loop {
				let Ok((stream, _)) = listener.accept().await else {
					break;
				};
				let st = state.clone();
				tokio::spawn(async move {
					let svc = service_fn(move |req| handle_request(st.clone(), req));
					let _ = hyper::server::conn::http1::Builder::new()
						.serve_connection(TokioIo::new(stream), svc)
						.await;
				});
			}
		});
		let front = Fixture::new(&format!("http://{addr}")).await;
		let runner = crate::registry::Runner::at(RunnerHttp {
			endpoint: front.endpoint.clone(),
			tls: front.tls(),
		});
		store.runner = Some(runner.clone());

		let auth = crate::database::test_root(async |outside| {
			let agent = crate::testing::hire(&store, outside, ws, "worker-agent", "Work.").await;
			store
				.transact(outside, ws, move |state, now| {
					let new = NewTask {
						id: Uuid::new_v4().into(),
						workspace_id: ws,
						requester: person,
						title: "S3 Round 2".into(),
						goal: GoalText::parse("Verify H1, H4, H5, M1, M2, M5.")?,
						limits: TaskLimits {
							initial_participants: 1,
							max_concurrency: 1,
							..Default::default()
						},
						duty_event_id: None,
					};
					let task = state.start_task(new, &[agent], now)?;
					let run = *state.task(task)?.runs.keys().next().unwrap();
					state.acquire(task, run, "w1", chrono::Duration::minutes(5), now)
				})
				.await
				.unwrap()
		})
		.await;

		crate::database::test_root(async |outside| {
			store.mount(outside, auth, None).await.unwrap();
			let live = scratch::volume(&store, outside, auth).await.unwrap();

			// H4 & H5: Seed Worker live/<gen> with 65 MiB deliverable, 0o755 git hook,
			// symlink, node_modules, and broken .archiveignore.
			fs::create_dir_all(live.join("target")).unwrap();
			let large = live.join("target/artifact.bin");
			fs::File::create(&large)
				.unwrap()
				.set_len(65 * 1024 * 1024)
				.unwrap();
			fs::create_dir_all(live.join(".git/hooks")).unwrap();
			fs::write(live.join(".git/hooks/pre-commit"), b"#!/bin/sh\n").unwrap();
			#[cfg(unix)]
			{
				use std::os::unix::fs::{PermissionsExt, symlink};
				fs::set_permissions(
					live.join(".git/hooks/pre-commit"),
					fs::Permissions::from_mode(0o755),
				)
				.unwrap();
				symlink("target/artifact.bin", live.join("entry")).unwrap();
				symlink("gone", live.join("stale-link")).unwrap();
			}
			fs::create_dir_all(live.join("node_modules/pkg")).unwrap();
			fs::write(live.join("node_modules/pkg/index.js"), b"mod").unwrap();
			fs::write(live.join(".archiveignore"), b"[broken\n").unwrap();

			let host = RunHost {
				store: &store,
				auth,
				judge: false,
			};
			// Command 1 on fresh Pod (`uid-p1`, `reused = false`): PUT scratch/archive seeds everything!
			let res = run_command(
				&host,
				outside,
				&runner,
				PodExecution {
					auth,
					judge: false,
					operation_id: OPERATION,
					code: "true".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth.generation),
				},
			)
			.await
			.unwrap();
			assert!(matches!(res, AgentResult::Done { .. }));
			assert_eq!(put_count.load(Ordering::SeqCst), 1);
			assert_eq!(
				fs::metadata(pod_work.path().join("target/artifact.bin"))
					.unwrap()
					.len(),
				65 * 1024 * 1024
			);
			#[cfg(unix)]
			{
				use std::os::unix::fs::PermissionsExt;
				assert_eq!(
					fs::metadata(pod_work.path().join(".git/hooks/pre-commit"))
						.unwrap()
						.permissions()
						.mode() & 0o777,
					0o755
				);
			}

			// R2-H1: Second command on the SAME Pod (`uid-p1`, same generation) MUST NOT
			// re-PUT scratch/archive even if `reused` stays `false`, because durable `pod_seeded`
			// tracks `(pod_generation, pod_uid)`.
			#[cfg(unix)]
			fs::remove_file(pod_work.path().join("stale-link")).unwrap();
			fs::File::create(pod_work.path().join("target/out2.bin"))
				.unwrap()
				.set_len(65 * 1024 * 1024)
				.unwrap();

			let res2 = run_command(
				&host,
				outside,
				&runner,
				PodExecution {
					auth,
					judge: false,
					operation_id: Uuid::new_v4(),
					code: "true".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth.generation),
				},
			)
			.await
			.unwrap();
			assert!(matches!(res2, AgentResult::Done { .. }));
			assert_eq!(put_count.load(Ordering::SeqCst), 1);
			let live2 = scratch::volume(&store, outside, auth).await.unwrap();
			assert_eq!(
				fs::metadata(live2.join("target/out2.bin")).unwrap().len(),
				65 * 1024 * 1024
			);
			assert!(live2.join("stale-link").symlink_metadata().is_err());

			// R2-H5: Permanent `scratch_archive_too_many_files` during sync_from_pod MUST settle
			// the completed command as `AgentResult::Failed` (`FilesRefused`), NOT return Err!
			archive_too_many_files.store(true, Ordering::SeqCst);
			let res_too_many = run_command(
				&host,
				outside,
				&runner,
				PodExecution {
					auth,
					judge: false,
					operation_id: Uuid::new_v4(),
					code: "true".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth.generation),
				},
			)
			.await
			.unwrap();
			assert!(matches!(res_too_many, AgentResult::Failed { .. }));
			archive_too_many_files.store(false, Ordering::SeqCst);

			// R2-H3: Interrupted command on surviving Pod where Pod deleted a file (`deleted-in-pod.txt`)
			// MUST sync raw archive into Worker mirror so the deleted file is removed locally and
			// never resurrected by the next command!
			fs::write(live2.join("deleted-in-pod.txt"), b"from-old-checkpoint").unwrap();
			assert!(!pod_work.path().join("deleted-in-pod.txt").exists());
			let interrupted_op = Uuid::new_v4();
			let pod_row = store
				.get_execution_pod(outside, ws, auth.run_id)
				.await
				.unwrap()
				.unwrap();
			host.sending(outside, interrupted_op, pod_row.pod_generation)
				.await
				.unwrap();
			*result_status.lock().unwrap() = "interrupted".to_owned();
			pod_reused.store(true, Ordering::SeqCst);
			let interrupted_res = run_command(
				&host,
				outside,
				&runner,
				PodExecution {
					auth,
					judge: false,
					operation_id: interrupted_op,
					code: "true".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: true,
					started_in: Some(auth.generation),
				},
			)
			.await
			.unwrap();
			assert_eq!(uncertain(&interrupted_res).0, "command_outcome_unknown");
			assert!(!live2.join("deleted-in-pod.txt").exists());
			*result_status.lock().unwrap() = "completed".to_owned();

			// Fix .archiveignore before Release checkpoint capture test below.
			fs::write(pod_work.path().join(".archiveignore"), b"*.tmp\n").unwrap();

			// M1, M2 & R2-M6: Incomplete inventory (`complete: false`) OR a scan whose previously
			// observed manager (`dpkg`) disappeared from `present_managers` must emit 0 removals.
			*pkg_reply.lock().unwrap() = json!({"complete": false, "packages": []});
			let lease = crate::registry::pod_lease_for(
				SessionScope::Run(auth),
				pod_row.pod_generation,
				Utc::now() + chrono::Duration::minutes(1),
			);
			sync_packages_if_tracked(
				&store,
				outside,
				&runner,
				&lease,
				auth,
				pod_row.pod_generation,
			)
			.await;
			*pkg_reply.lock().unwrap() = json!({
				"complete": true,
				"present_managers": [],
				"packages": []
			});
			sync_packages_if_tracked(
				&store,
				outside,
				&runner,
				&lease,
				auth,
				pod_row.pod_generation,
			)
			.await;
			let (hist0, _) = store.package_history(outside, auth, 100).await.unwrap();
			assert!(hist0.is_empty());

			// Complete post-suspend inventory captures diff from the durable DB baseline.
			*pkg_reply.lock().unwrap() = json!({
				"complete": true,
				"present_managers": ["dpkg"],
				"packages": [
					{"manager": "dpkg", "name": "base", "version": "1.0"},
					{"manager": "dpkg", "name": "jq", "version": "1.7"}
				]
			});
			sync_packages_if_tracked(
				&store,
				outside,
				&runner,
				&lease,
				auth,
				pod_row.pod_generation,
			)
			.await;
			let (hist1, _) = store.package_history(outside, auth, 100).await.unwrap();
			assert_eq!(hist1.len(), 1);
			assert_eq!(hist1[0].name, "jq");

			// R2-H2: Mid-command Pause when a legacy Runner returns 404 on `POST scratch/archive`
			// BEFORE `sync_from_pod` (`worker_synced = false`) MUST fail checkpoint instead of
			// silently saving stale Worker files!
			fs::remove_file(pod_work.path().join("target/artifact.bin")).unwrap();
			fs::remove_file(pod_work.path().join("target/out2.bin")).unwrap();
			fs::write(pod_work.path().join("mid-command.txt"), b"from-paused-pod").unwrap();
			fs::write(live2.join("stale-worker.txt"), b"stale").unwrap();
			scratch::mark_pod_authoritative(auth, pod_row.pod_generation);
			archive_404.store(true, Ordering::SeqCst);
			assert!(
				store
					.checkpoint(outside, auth, 1, CheckpointPurpose::Release)
					.await
					.is_err()
			);
			archive_404.store(false, Ordering::SeqCst);

			// H1: With modern Runner, Release checkpoint captures the authoritative Pod directly.
			let released = store
				.checkpoint(outside, auth, 1, CheckpointPurpose::Release)
				.await
				.unwrap();
			let expected_sha = aidash_scratch_archive::write(
				pod_work.path(),
				&ArchiveOptions::work(2 << 30),
				io::sink(),
			)
			.unwrap()
			.sha256;
			assert_eq!(released.sha256, expected_sha);
			store
				.transact_task(outside, ws, auth.task_id, move |state, now| {
					state.commit_checkpoint(auth, released.clone(), now)
				})
				.await
				.unwrap();

			// If the authoritative Pod disappears (Gone), Store::checkpoint MUST fail instead of
			// silently falling back to stale Worker files!
			store
				.pod_gone(
					outside,
					aidash_domain::ScratchSpace {
						workspace_id: ws,
						task_id: auth.task_id,
						run_id: auth.run_id,
					},
					pod_row.pod_generation,
					Some(auth.generation),
					aidash_domain::PodReason::PodLost,
					false,
				)
				.await
				.unwrap();
			assert!(
				store
					.checkpoint(outside, auth, 1, CheckpointPurpose::Release)
					.await
					.is_err()
			);

			// R2-M7 & R2-H1: Mid-lease NodeLost replacement during `run_command` restores `/work`
			// onto the new Pod (`uid-p3`) FIRST, then records a fresh RecoveryReport from the
			// latest committed checkpoint (`pod_replaced = true`, `rebuild_needed = true`).
			let (p2, _) = store
				.attach_pod(outside, auth, &runner.image, RuntimeKind::Gvisor)
				.await
				.unwrap();
			store
				.pod_retired(outside, auth, p2.pod_generation, pod_row.pod_generation)
				.await
				.unwrap();
			store
				.pod_attached(
					outside,
					auth,
					p2.pod_generation,
					Some("uid-p2".into()),
					Some("n1".into()),
					false,
				)
				.await
				.unwrap();
			*pod_uid.lock().unwrap() = "uid-p3".to_owned();
			pod_reused.store(false, Ordering::SeqCst);
			fail_node_lost.store(true, Ordering::SeqCst);
			// Clean live2 oversized files before replacement command to keep test fast.
			let _ = fs::remove_file(live2.join("target/artifact.bin"));
			let _ = fs::remove_file(live2.join("target/out2.bin"));
			let puts_before = put_count.load(Ordering::SeqCst);
			let res_replaced = run_command(
				&host,
				outside,
				&runner,
				PodExecution {
					auth,
					judge: false,
					operation_id: Uuid::new_v4(),
					code: "true".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth.generation),
				},
			)
			.await
			.unwrap();
			assert!(matches!(res_replaced, AgentResult::Done { .. }));
			assert_eq!(put_count.load(Ordering::SeqCst), puts_before + 1);
			let details = store
				.read_task(outside, ws, auth.task_id, move |state, now| {
					state.recovery_details(auth, now)
				})
				.await
				.unwrap();
			let rec = details
				.recovery
				.expect("RecoveryReport created after replacement restore");
			assert!(rec.pod_replaced);
			assert_eq!(rec.pod_replacement_reason.as_deref(), Some("pod_lost"));
			assert!(rec.rebuild_needed);
			assert!(!rec.fallback_used);
		})
		.await;
		server_task.abort();
	}

	/// Regression test covering R2-M1 (quota excess on initial fingerprint),
	/// R2-M2 (millisecond quiet window — 4.5 s defers, 5.1 s commits),
	/// R2-M5 (pre-command reconciliation recovers an install whose DB commit failed before a remove),
	/// and R2-M8 (`note_unsaved_change` transient failure retries preserving first-seen timestamp).
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn round2_periodic_quota_subsecond_quiet_unsaved_retry_and_package_reconcile() {
		use aidash_integrations::runner::{RunnerHttp, fixture::Fixture};
		use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
		use std::collections::VecDeque;
		use std::sync::atomic::{AtomicUsize, Ordering};

		let now_ms = Utc::now().timestamp_millis();
		let fingerprints = Arc::new(Mutex::new(VecDeque::from([
			// Initial pre-command fingerprint: over quota (R2-M1) -> recorded immediately!
			json!({
				"digest": "0".repeat(64),
				"newest_change_unix_ms": now_ms - 30_000,
				"bytes": 5_000,
				"open_writers": 0
			}),
			// Tick 1: within quota, changed digest, 4.5 s ago (R2-M2: MUST defer!) and
			// first `note_unsaved_change` fails transiently (R2-M8: MUST retry on Tick 2!).
			json!({
				"digest": "1".repeat(64),
				"newest_change_unix": (now_ms - 4_500) / 1_000,
				"newest_change_unix_ms": now_ms - 4_500,
				"bytes": 100,
				"open_writers": 0
			}),
			// Tick 2: 6 s ago -> quiet, `note_unsaved_change` retries & succeeds with Tick 1's timestamp,
			// periodic checkpoint commits!
			json!({
				"digest": "1".repeat(64),
				"newest_change_unix": (now_ms - 6_000) / 1_000,
				"newest_change_unix_ms": now_ms - 6_000,
				"bytes": 100,
				"open_writers": 0
			}),
		])));
		let statuses = Arc::new(Mutex::new(VecDeque::from([
			"running",
			"running",
			"completed",
		])));
		// R2-M5 sequence across 2 commands:
		// Cmd 1 before: [base]; Cmd 1 after: [base, jq] (DB commit fails!).
		// Cmd 2 before (observe_package_baseline): [base, jq] -> reconciles & commits Installed(jq)!
		// Cmd 2 after: [base] -> commits Removed(jq)!
		let packages = Arc::new(Mutex::new(VecDeque::from([
			json!({"complete": true, "present_managers": ["dpkg"], "packages": [{"manager": "dpkg", "name": "base", "version": "1.0"}]}),
			json!({"complete": true, "present_managers": ["dpkg"], "packages": [
				{"manager": "dpkg", "name": "base", "version": "1.0"},
				{"manager": "dpkg", "name": "jq", "version": "1.7"}
			]}),
			json!({"complete": true, "present_managers": ["dpkg"], "packages": [
				{"manager": "dpkg", "name": "base", "version": "1.0"},
				{"manager": "dpkg", "name": "jq", "version": "1.7"}
			]}),
			json!({"complete": true, "present_managers": ["dpkg"], "packages": [{"manager": "dpkg", "name": "base", "version": "1.0"}]}),
		])));

		let server = MockServiceWorker::new();
		let path_re = regex::Regex::new(r"/v3/tasks/[^/]+/(.+)$").unwrap();
		{
			let fingerprints = fingerprints.clone();
			let statuses = statuses.clone();
			let packages = packages.clone();
			server.handle(rest::post(path_re).respond_with(move |req| {
				let suffix = req.url.rsplit_once("/v3/tasks/").unwrap().1;
				let action = suffix.split_once('/').unwrap().1;
				match action {
					"pods/ensure" => MockResponse::json(json!({
						"protocol": "aidash-runner/3",
						"pod": "pod",
						"claim": "claim",
						"pod_uid": "uid-r2",
						"node": "n1",
						"reused": true
					})),
					"files/manifest" => MockResponse::json(json!({
						"files": [], "skipped_symlinks": [], "truncated": false
					})),
					"commands/submit" => {
						let status = if statuses.lock().unwrap().is_empty() {
							"completed"
						} else {
							"running"
						};
						MockResponse::json(json!({
							"operation_id": OPERATION,
							"status": status,
							"exit_code": if status == "completed" { json!(0) } else { Value::Null }
						}))
					}
					"commands/result" => {
						let st = statuses.lock().unwrap().pop_front().unwrap_or("completed");
						MockResponse::json(json!({
							"operation_id": OPERATION,
							"status": st,
							"exit_code": if st == "completed" { json!(0) } else { Value::Null }
						}))
					}
					"scratch/fingerprint" => {
						let fp = fingerprints.lock().unwrap().pop_front().unwrap_or_else(|| {
							json!({
								"digest": "1".repeat(64),
								"newest_change_unix_ms": now_ms - 6_000,
								"bytes": 100,
								"open_writers": 0
							})
						});
						MockResponse::json(fp)
					}
					"packages" => {
						let reply = packages.lock().unwrap().pop_front().unwrap_or_else(
							|| json!({"complete": true, "present_managers": ["dpkg"], "packages": []}),
						);
						MockResponse::json(reply)
					}
					other => MockResponse::json(json!({
						"code": "route_not_found",
						"message": format!("unhandled {other}")
					}))
					.with_status(404),
				}
			}));
		}
		server.start().await;
		let front = Fixture::new(&server.url()).await;
		let runner = crate::registry::Runner::at(RunnerHttp {
			endpoint: front.endpoint.clone(),
			tls: front.tls(),
		});

		struct R2Host {
			spool: Arc<WorkerSpool>,
			auth: RunAuthority,
			unsaved_attempts: AtomicUsize,
			unsaved_timestamps: Mutex<Vec<DateTime<Utc>>>,
			periodic_saves: AtomicUsize,
			failures: Mutex<Vec<SaveFailureKind>>,
			baseline: Mutex<Option<(NonZeroU64, Vec<PackageRecord>)>>,
			fail_next_pkg_commits: AtomicUsize,
			recorded_packages: Mutex<Vec<OsPackageChange>>,
		}
		#[async_trait]
		impl PodHost for R2Host {
			fn spool(&self) -> &Arc<WorkerSpool> {
				&self.spool
			}
			fn authority(&self) -> RunAuthority {
				self.auth
			}
			async fn lease(
				&self,
				_: &mut OutsideTx,
				pod_generation: NonZeroU64,
			) -> Result<PodLease> {
				Ok(crate::registry::pod_lease_for(
					SessionScope::Run(self.auth),
					pod_generation,
					Utc::now() + chrono::Duration::minutes(1),
				))
			}
			async fn ensure(
				&self,
				outside: &mut OutsideTx,
				runner: &crate::registry::Runner,
			) -> Result<EnsuredPod> {
				let lease = self.lease(outside, NonZeroU64::MIN).await?;
				let receipt = runner
					.http
					.pod(&lease)
					.ensure(outside, &runner.image, 4, None, "test-tenant")
					.await?;
				Ok(EnsuredPod {
					pod_generation: NonZeroU64::MIN,
					pod_uid: receipt.pod_uid,
					replaced_reason: None,
					image: runner.image.clone(),
				})
			}
			async fn egress(&self, _: &mut OutsideTx) -> Result<Option<EgressCredential>> {
				Ok(None)
			}
			async fn sent_to(&self, _: &mut OutsideTx, _: Uuid) -> Result<Option<NonZeroU64>> {
				Ok(None)
			}
			async fn sending(&self, _: &mut OutsideTx, _: Uuid, _: NonZeroU64) -> Result<()> {
				Ok(())
			}
			async fn files(&self, _: &mut OutsideTx) -> std::result::Result<LocalFiles, SyncError> {
				Ok(Vec::new())
			}
			async fn remove(&self, _: &mut OutsideTx, _: Vec<String>) -> Result<()> {
				Ok(())
			}
			async fn save(&self, _: &mut OutsideTx, _: Vec<(String, Vec<u8>)>) -> Result<()> {
				Ok(())
			}
			fn checkpoint_interval(&self) -> Duration {
				Duration::from_millis(1)
			}
			fn defer_step(&self) -> Duration {
				Duration::from_millis(1)
			}
			fn quota_bytes(&self) -> u64 {
				1_024
			}
			async fn note_unsaved_change(
				&self,
				_: &mut OutsideTx,
				observed_at: DateTime<Utc>,
			) -> Result<()> {
				let n = self.unsaved_attempts.fetch_add(1, Ordering::SeqCst);
				self.unsaved_timestamps.lock().unwrap().push(observed_at);
				if n == 0 {
					return Err(Error::Unavailable("transient db error".into()));
				}
				Ok(())
			}
			async fn periodic_checkpoint(
				&self,
				_: &mut OutsideTx,
				_: &crate::registry::Runner,
				_: &PodLease,
				_: &str,
			) -> std::result::Result<(), SaveError> {
				self.periodic_saves.fetch_add(1, Ordering::SeqCst);
				Ok(())
			}
			async fn record_checkpoint_failure(
				&self,
				_: &mut OutsideTx,
				kind: SaveFailureKind,
			) -> Result<()> {
				self.failures.lock().unwrap().push(kind);
				Ok(())
			}
			async fn load_package_baseline(
				&self,
				_: &mut OutsideTx,
				pod_generation: NonZeroU64,
			) -> Result<Option<LoadedPackageBaseline>> {
				Ok(self
					.baseline
					.lock()
					.unwrap()
					.as_ref()
					.filter(|(g, _)| *g == pod_generation)
					.map(|(_, pkgs)| LoadedPackageBaseline {
						records: pkgs.clone(),
						revision: Some(1),
					}))
			}
			async fn commit_pod_packages(
				&self,
				_: &mut OutsideTx,
				pod_generation: NonZeroU64,
				expected_revision: Option<u64>,
				_: Uuid,
				baseline: Vec<PackageRecord>,
				changes: Vec<OsPackageChange>,
			) -> Result<u64> {
				if !changes.is_empty() {
					let left = self.fail_next_pkg_commits.load(Ordering::SeqCst);
					if left > 0 {
						self.fail_next_pkg_commits.fetch_sub(1, Ordering::SeqCst);
						return Err(Error::Unavailable("db blip".into()));
					}
				}
				*self.baseline.lock().unwrap() = Some((pod_generation, baseline));
				self.recorded_packages.lock().unwrap().extend(changes);
				Ok(expected_revision.unwrap_or(0) + 1)
			}
		}

		let auth = RunAuthority {
			workspace_id: Uuid::new_v4().into(),
			task_id: Uuid::new_v4().into(),
			run_id: Uuid::new_v4().into(),
			generation: ExecutionGeneration::try_from(1).unwrap(),
		};
		let spool_dir = tempfile::tempdir().unwrap();
		let host = R2Host {
			spool: WorkerSpool::new(spool_dir.path().to_path_buf(), 1 << 20).unwrap(),
			auth,
			unsaved_attempts: AtomicUsize::new(0),
			unsaved_timestamps: Mutex::new(Vec::new()),
			periodic_saves: AtomicUsize::new(0),
			failures: Mutex::new(Vec::new()),
			baseline: Mutex::new(None),
			// Fail all 3 retry attempts of Command 1's post-command package commit (R2-M5)!
			fail_next_pkg_commits: AtomicUsize::new(3),
			recorded_packages: Mutex::new(Vec::new()),
		};

		crate::database::test_root(async |outside| {
			// Command 1: initial quota excess, 4.5 s defer + unsaved_since retry, 6 s commit,
			// and failed post-command package commit of `jq`.
			run_command(
				&host,
				outside,
				&runner,
				PodExecution {
					auth,
					judge: false,
					operation_id: OPERATION,
					code: "apt install jq".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth.generation),
				},
			)
			.await
			.unwrap();

			// Command 2 (`apt remove jq`): pre-command reconciliation MUST flush Installed(jq)
			// first, then post-command records Removed(jq)!
			run_command(
				&host,
				outside,
				&runner,
				PodExecution {
					auth,
					judge: false,
					operation_id: Uuid::new_v4(),
					code: "apt remove jq".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth.generation),
				},
			)
			.await
			.unwrap();
		})
		.await;

		// R2-M1: initial over-quota fingerprint recorded immediately.
		assert!(matches!(
			host.failures.lock().unwrap().first(),
			Some(SaveFailureKind::QuotaExceeded {
				bytes: 5_000,
				limit: 1_024,
				..
			})
		));
		// R2-M2: 4.5 s tick deferred; 6 s tick committed exactly once.
		assert_eq!(host.periodic_saves.load(Ordering::SeqCst), 1);
		// R2-M8: failed first `note_unsaved_change` was retried with the exact same timestamp!
		let ts = host.unsaved_timestamps.lock().unwrap();
		assert_eq!(ts.len(), 2);
		assert_eq!(ts[0], ts[1]);
		// R2-M5: BOTH Installed(jq) and Removed(jq) were preserved despite Cmd 1 DB failure!
		let pkgs = host.recorded_packages.lock().unwrap();
		assert_eq!(pkgs.len(), 2);
		assert_eq!(pkgs[0].name, "jq");
		assert_eq!(pkgs[0].change, DomainPackageChangeKind::Installed);
		assert_eq!(pkgs[1].name, "jq");
		assert_eq!(pkgs[1].change, DomainPackageChangeKind::Removed);
	}

	/// End-to-end regression test on real `Store` + `RunScratch` + HTTP Runner covering
	/// R3-H1 (Periodic checkpoint + OOM remounts Worker mirror and seeds replacement with B),
	/// R3-H2 (unsynced Pod after FilesRefused uploads only Agent-edited files, never resurrecting deletions),
	/// R3-H3 (crash after `pod_attached` before `finalize_pod_seed` still runs full `PUT scratch/archive`),
	/// R3-M1 (legacy per-file `sync_save_all`/`sync_remove` preserves `pod_authoritative`),
	/// R3-M2 (local Worker packing refusal returns typed `AgentResult::Rejected`, not `Err(Port)`),
	/// R3-M6 (atomic `finalize_pod_seed` propagates error without marking seeded),
	/// and R3-L2 (`RunPod.replaced_reason` preserves `out_of_memory` across `attach`/`attached`).
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn round3_periodic_oom_remount_unsynced_mirror_crash_seed_and_atomic_replace() {
		use aidash_domain::{
			CheckpointPurpose, PodReason, RuntimeKind,
			task::{GoalText, NewTask, TaskLimits},
		};
		use aidash_harness::recovery::ScratchStorage as _;
		use aidash_integrations::runner::{RunnerHttp, fixture::Fixture};
		use aidash_scratch_archive::{
			Options as ArchiveOptions, read as read_archive, write as write_archive,
		};
		use http_body_util::{BodyExt, Full};
		use hyper::{Method, Request, Response, StatusCode, body::Bytes, service::service_fn};
		use hyper_util::rt::TokioIo;
		use std::collections::VecDeque;
		use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

		type StatusQueue = Arc<Mutex<VecDeque<(String, Option<String>)>>>;
		type PendingWrite = Arc<Mutex<Option<(String, Vec<u8>)>>>;

		#[derive(Clone)]
		struct R3RunnerState {
			pod_work: Arc<Mutex<PathBuf>>,
			pod_uid: Arc<Mutex<String>>,
			pod_reused: Arc<AtomicBool>,
			put_count: Arc<AtomicUsize>,
			file_writes: Arc<Mutex<Vec<String>>>,
			archive_too_many_files: Arc<AtomicBool>,
			file_write_suspended: Arc<AtomicBool>,
			cmd_statuses: StatusQueue,
			on_poll_write: PendingWrite,
			on_submit_delete: Arc<Mutex<Option<String>>>,
		}

		fn json_response(status: StatusCode, body: Value) -> Response<Full<Bytes>> {
			Response::builder()
				.status(status)
				.header("content-type", "application/json")
				.body(Full::new(Bytes::from(serde_json::to_vec(&body).unwrap())))
				.unwrap()
		}

		async fn handle_request(
			st: R3RunnerState,
			req: Request<hyper::body::Incoming>,
		) -> std::result::Result<Response<Full<Bytes>>, std::convert::Infallible> {
			let method = req.method().clone();
			let path = req.uri().path().to_owned();
			let replace = req
				.headers()
				.get("x-aidash-task-request")
				.and_then(|v| v.to_str().ok())
				.and_then(|s| STANDARD.decode(s).ok())
				.and_then(|b| serde_json::from_slice::<Value>(&b).ok())
				.and_then(|v| v["replace"].as_bool())
				.unwrap_or(false);
			let action = path
				.split_once("/v3/tasks/")
				.and_then(|(_, rest)| rest.split_once('/'))
				.map(|(_, action)| action.to_owned())
				.unwrap_or_default();
			let body = req.into_body().collect().await.unwrap().to_bytes();
			let work_dir = st.pod_work.lock().unwrap().clone();

			if method == Method::PUT && action == "scratch/archive" {
				st.put_count.fetch_add(1, Ordering::SeqCst);
				if replace {
					aidash_scratch_archive::empty(&work_dir).unwrap();
				}
				let sha256 = read_archive(body.as_ref(), &work_dir, &ArchiveOptions::raw(2 << 30))
					.expect("valid gzip archive in PUT scratch/archive");
				return Ok(json_response(
					StatusCode::OK,
					json!({"bytes": 0, "sha256": sha256}),
				));
			}

			let resp = match action.as_str() {
				"pods/ensure" => {
					let reused = st.pod_reused.load(Ordering::SeqCst);
					let uid = st.pod_uid.lock().unwrap().clone();
					json_response(
						StatusCode::OK,
						json!({
							"protocol": "aidash-runner/3",
							"pod": "pod",
							"claim": "claim",
							"pod_uid": uid,
							"node": "node-1",
							"reused": reused
						}),
					)
				}
				"pods/retire" => json_response(StatusCode::OK, json!({"stopped": [1]})),
				"files/manifest" => {
					let meta = collect_local_meta(&work_dir).unwrap();
					let files: Vec<Value> = meta
						.into_iter()
						.map(
							|(path, size, _, sha256, _)| json!({"path": path, "size": size, "sha256": sha256}),
						)
						.collect();
					json_response(
						StatusCode::OK,
						json!({"files": files, "skipped_symlinks": [], "truncated": false}),
					)
				}
				"files/write" => {
					if st.file_write_suspended.load(Ordering::SeqCst) {
						json_response(
							StatusCode::CONFLICT,
							json!({
								"code": "pod_suspended",
								"message": "Pod is suspended"
							}),
						)
					} else {
						let v: Value = serde_json::from_slice(&body).unwrap();
						let rel = v["path"].as_str().unwrap().to_owned();
						let raw = STANDARD.decode(v["data"].as_str().unwrap()).unwrap();
						st.file_writes.lock().unwrap().push(rel.clone());
						let dest = work_dir.join(&rel);
						if let Some(parent) = dest.parent() {
							fs::create_dir_all(parent).unwrap();
						}
						fs::write(dest, &raw).unwrap();
						json_response(StatusCode::OK, json!({"size": raw.len()}))
					}
				}
				"files/usage" => {
					json_response(StatusCode::OK, json!({"bytes": 512, "root_bytes": 256}))
				}
				"packages" => json_response(
					StatusCode::OK,
					json!({"complete": true, "present_managers": ["dpkg"], "packages": []}),
				),
				"scratch/fingerprint" => {
					let fp = aidash_scratch_archive::fingerprint(
						&work_dir,
						&ArchiveOptions::work(2 << 30),
					)
					.unwrap();
					json_response(
						StatusCode::OK,
						json!({
							"digest": fp.digest,
							"newest_change_unix": Utc::now().timestamp() - 30,
							"newest_change_unix_ms": Utc::now().timestamp_millis() - 30_000,
							"bytes": fp.bytes,
							"open_writers": 0,
							"excluded": fp.excluded,
							"excluded_more": fp.excluded_more
						}),
					)
				}
				"scratch/archive" => {
					if st.archive_too_many_files.load(Ordering::SeqCst) {
						json_response(
							StatusCode::UNPROCESSABLE_ENTITY,
							json!({
								"code": "scratch_archive_too_many_files",
								"message": "too many files",
								"detail": {"kind": "too_many_files", "limit": 200000}
							}),
						)
					} else {
						let req_json: Value = serde_json::from_slice(&body).unwrap();
						let unfiltered = req_json["unfiltered"].as_bool().unwrap_or(false);
						let opts = if unfiltered {
							ArchiveOptions::raw(2 << 30)
						} else {
							ArchiveOptions::work(2 << 30)
						};
						let mut buf = Vec::new();
						let written = write_archive(&work_dir, &opts, &mut buf).unwrap();
						let facts = json!({
							"sha256": written.sha256,
							"fingerprint": written.fingerprint,
							"bytes": written.bytes,
							"excluded": written.excluded,
							"excluded_more": written.excluded_more
						});
						Response::builder()
							.status(StatusCode::OK)
							.header("content-type", "application/gzip")
							.header(
								"x-aidash-archive-facts",
								STANDARD.encode(serde_json::to_vec(&facts).unwrap()),
							)
							.body(Full::new(Bytes::from(buf)))
							.unwrap()
					}
				}
				"commands/submit" => {
					let req_json: Value = serde_json::from_slice(&body).unwrap();
					let op = req_json["operation_id"].as_str().unwrap().to_owned();
					let (status, error_code) = st
						.cmd_statuses
						.lock()
						.unwrap()
						.pop_front()
						.unwrap_or_else(|| ("completed".to_owned(), None));
					if status == "running"
						&& let Some((name, bytes)) = st.on_poll_write.lock().unwrap().take()
					{
						fs::write(work_dir.join(name), bytes).unwrap();
					}
					if let Some(name) = st.on_submit_delete.lock().unwrap().take() {
						fs::remove_file(work_dir.join(name)).unwrap();
					}
					json_response(
						StatusCode::OK,
						json!({
							"operation_id": op,
							"status": status,
							"exit_code": if status == "completed" { json!(0) } else { Value::Null },
							"error_code": error_code
						}),
					)
				}
				"commands/result" => {
					let req_json: Value = serde_json::from_slice(&body).unwrap();
					let op = req_json["operation_id"].as_str().unwrap().to_owned();
					let (status, error_code) = st
						.cmd_statuses
						.lock()
						.unwrap()
						.pop_front()
						.unwrap_or_else(|| ("completed".to_owned(), None));
					json_response(
						StatusCode::OK,
						json!({
							"operation_id": op,
							"status": status,
							"exit_code": if status == "completed" { json!(0) } else { Value::Null },
							"error_code": error_code
						}),
					)
				}
				other => json_response(
					StatusCode::NOT_FOUND,
					json!({"code": "route_not_found", "message": format!("unhandled {other}")}),
				),
			};
			Ok(resp)
		}

		let pod_work_1 = tempfile::tempdir().unwrap();
		let pod_work_2 = tempfile::tempdir().unwrap();
		let pod_work_3 = tempfile::tempdir().unwrap();
		let pod_work = Arc::new(Mutex::new(pod_work_1.path().to_path_buf()));
		let pod_uid = Arc::new(Mutex::new("uid-p1".to_owned()));
		let pod_reused = Arc::new(AtomicBool::new(true));
		let put_count = Arc::new(AtomicUsize::new(0));
		let file_writes = Arc::new(Mutex::new(Vec::new()));
		let archive_too_many_files = Arc::new(AtomicBool::new(false));
		let file_write_suspended = Arc::new(AtomicBool::new(false));
		let cmd_statuses = Arc::new(Mutex::new(VecDeque::new()));
		let on_poll_write = Arc::new(Mutex::new(None));
		let on_submit_delete = Arc::new(Mutex::new(None));

		let state = R3RunnerState {
			pod_work: pod_work.clone(),
			pod_uid: pod_uid.clone(),
			pod_reused: pod_reused.clone(),
			put_count: put_count.clone(),
			file_writes: file_writes.clone(),
			archive_too_many_files: archive_too_many_files.clone(),
			file_write_suspended: file_write_suspended.clone(),
			cmd_statuses: cmd_statuses.clone(),
			on_poll_write: on_poll_write.clone(),
			on_submit_delete: on_submit_delete.clone(),
		};

		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		let server_task = tokio::spawn(async move {
			loop {
				let Ok((stream, _)) = listener.accept().await else {
					break;
				};
				let st = state.clone();
				tokio::spawn(async move {
					let _ = hyper::server::conn::http1::Builder::new()
						.serve_connection(
							TokioIo::new(stream),
							service_fn(move |req| handle_request(st.clone(), req)),
						)
						.await;
				});
			}
		});
		let front = Fixture::new(&format!("http://{addr}")).await;
		let runner = crate::registry::Runner::at(RunnerHttp {
			endpoint: front.endpoint.clone(),
			tls: front.tls(),
		});

		let (_db, mut store, ws, owner) = crate::testing::workspace().await;
		store.runner = Some(runner.clone());
		let task_id = aidash_domain::TaskId::from(Uuid::new_v4());
		let runner_image = runner.image.clone();
		let auth = crate::database::test_root(async |outside| {
			let agent = crate::testing::hire(&store, outside, ws, "worker-r3-agent", "Work.").await;
			store
				.transact(outside, ws, move |ws_state, now| {
					let new = NewTask {
						id: task_id,
						workspace_id: ws,
						requester: owner,
						title: "R3 regression".into(),
						goal: GoalText::parse("Verify R3 fixes")?,
						limits: TaskLimits {
							initial_participants: 1,
							max_concurrency: 1,
							..Default::default()
						},
						duty_event_id: None,
					};
					let task = ws_state.start_task(new, &[agent], now)?;
					let run = *ws_state.task(task)?.runs.keys().next().unwrap();
					ws_state
						.task_mut(task)?
						.keep(run, "execution_image", &runner_image)?;
					ws_state.acquire(task, run, "worker-r3", chrono::Duration::minutes(5), now)
				})
				.await
				.unwrap()
		})
		.await;

		// Fast periodic interval host wrapper delegating everything else to real `RunHost`.
		struct FastRunHost<'a> {
			inner: RunHost<'a>,
		}
		#[async_trait]
		impl PodHost for FastRunHost<'_> {
			fn spool(&self) -> &Arc<WorkerSpool> {
				self.inner.spool()
			}
			fn authority(&self) -> RunAuthority {
				self.inner.authority()
			}
			async fn lease(&self, o: &mut OutsideTx, g: NonZeroU64) -> Result<PodLease> {
				self.inner.lease(o, g).await
			}
			async fn ensure(
				&self,
				o: &mut OutsideTx,
				r: &crate::registry::Runner,
			) -> Result<EnsuredPod> {
				self.inner.ensure(o, r).await
			}
			async fn pod_seed_state(&self, o: &mut OutsideTx) -> Result<PodSeedState> {
				self.inner.pod_seed_state(o).await
			}
			async fn prepare_mirror_for_initial_seed(
				&self,
				o: &mut OutsideTx,
				g: NonZeroU64,
			) -> Result<Option<RestoredSeedSource>> {
				self.inner.prepare_mirror_for_initial_seed(o, g).await
			}
			async fn finalize_pod_seed(
				&self,
				o: &mut OutsideTx,
				e: &EnsuredPod,
				s: Option<RestoredSeedSource>,
			) -> Result<()> {
				self.inner.finalize_pod_seed(o, e, s).await
			}
			async fn on_pod_lost_mid_lease(
				&self,
				o: &mut OutsideTx,
				g: NonZeroU64,
				why: Option<PodReason>,
			) -> Result<()> {
				self.inner.on_pod_lost_mid_lease(o, g, why).await
			}
			async fn mark_package_reconcile_pending(&self, o: &mut OutsideTx, g: NonZeroU64) {
				self.inner.mark_package_reconcile_pending(o, g).await;
			}
			async fn clear_package_reconcile_pending(&self, o: &mut OutsideTx, g: NonZeroU64) {
				self.inner.clear_package_reconcile_pending(o, g).await;
			}
			async fn is_package_reconcile_pending(
				&self,
				o: &mut OutsideTx,
				g: NonZeroU64,
			) -> Result<bool> {
				self.inner.is_package_reconcile_pending(o, g).await
			}
			fn unsynced_pod_dirty_paths(&self, g: NonZeroU64, d: bool) -> Option<BTreeSet<String>> {
				self.inner.unsynced_pod_dirty_paths(g, d)
			}
			async fn egress(&self, o: &mut OutsideTx) -> Result<Option<EgressCredential>> {
				self.inner.egress(o).await
			}
			async fn sent_to(&self, o: &mut OutsideTx, op: Uuid) -> Result<Option<NonZeroU64>> {
				self.inner.sent_to(o, op).await
			}
			async fn sending(&self, o: &mut OutsideTx, op: Uuid, g: NonZeroU64) -> Result<()> {
				self.inner.sending(o, op, g).await
			}
			fn mark_pod_authoritative(&self, g: NonZeroU64) {
				self.inner.mark_pod_authoritative(g);
			}
			async fn files(&self, o: &mut OutsideTx) -> std::result::Result<LocalFiles, SyncError> {
				self.inner.files(o).await
			}
			async fn local_file_meta(&self, o: &mut OutsideTx) -> Result<Option<LocalFileMeta>> {
				self.inner.local_file_meta(o).await
			}
			async fn pack_live_for_pod(
				&self,
				o: &mut OutsideTx,
				m: u64,
			) -> std::result::Result<LiveArchive, SaveError> {
				self.inner.pack_live_for_pod(o, m).await
			}
			async fn sync_from_pod_archive(
				&self,
				o: &mut OutsideTx,
				r: &crate::registry::Runner,
				l: &PodLease,
			) -> Result<bool> {
				self.inner.sync_from_pod_archive(o, r, l).await
			}
			async fn remove(&self, o: &mut OutsideTx, p: Vec<String>) -> Result<()> {
				self.inner.remove(o, p).await
			}
			async fn save(&self, o: &mut OutsideTx, f: Vec<(String, Vec<u8>)>) -> Result<()> {
				self.inner.save(o, f).await
			}
			fn checkpoint_interval(&self) -> Duration {
				Duration::from_millis(1)
			}
			fn defer_step(&self) -> Duration {
				Duration::from_millis(1)
			}
			async fn note_unsaved_change(&self, o: &mut OutsideTx, t: DateTime<Utc>) -> Result<()> {
				self.inner.note_unsaved_change(o, t).await
			}
			async fn periodic_checkpoint(
				&self,
				o: &mut OutsideTx,
				r: &crate::registry::Runner,
				l: &PodLease,
				fp: &str,
			) -> std::result::Result<(), SaveError> {
				self.inner.periodic_checkpoint(o, r, l, fp).await
			}
			async fn record_checkpoint_failure(
				&self,
				o: &mut OutsideTx,
				k: SaveFailureKind,
			) -> Result<()> {
				self.inner.record_checkpoint_failure(o, k).await
			}
			async fn load_package_baseline(
				&self,
				o: &mut OutsideTx,
				g: NonZeroU64,
			) -> Result<Option<LoadedPackageBaseline>> {
				self.inner.load_package_baseline(o, g).await
			}
			async fn commit_pod_packages(
				&self,
				o: &mut OutsideTx,
				g: NonZeroU64,
				rev: Option<u64>,
				obs: Uuid,
				b: Vec<PackageRecord>,
				c: Vec<OsPackageChange>,
			) -> Result<u64> {
				self.inner.commit_pod_packages(o, g, rev, obs, b, c).await
			}
			async fn on_pod_command_settled(
				&self,
				o: &mut OutsideTx,
				r: &crate::registry::Runner,
				l: &PodLease,
			) -> Result<()> {
				self.inner.on_pod_command_settled(o, r, l).await
			}
		}

		crate::database::test_root(async |outside| {
			store.mount(outside, auth, None).await.unwrap();
			let live = scratch::volume(&store, outside, auth).await.unwrap();
			fs::write(live.join("a.txt"), b"from-A").unwrap();
			// Commit baseline Step checkpoint A so ledger is populated.
			let ck_a = store
				.checkpoint(outside, auth, 1, CheckpointPurpose::Step)
				.await
				.unwrap();
			store
				.transact_task(outside, ws, task_id, move |state, now| {
					state.commit_checkpoint(auth, ck_a.clone(), now)
				})
				.await
				.unwrap();

			// R3-H3: Persist `pod_attached` (uid-p1) WITHOUT calling `finalize_pod_seed`,
			// simulating a crash between `ensure` and initial archive restore; next `ensure`
			// reports `reused = true`, yet `run_command` MUST still perform full PUT restore!
			let (p1, _) = store
				.attach_pod(outside, auth, &runner.image, RuntimeKind::Gvisor)
				.await
				.unwrap();
			store
				.pod_attached(
					outside,
					auth,
					p1.pod_generation,
					Some("uid-p1".into()),
					Some("node-1".into()),
					false,
				)
				.await
				.unwrap();

			let host = FastRunHost {
				inner: RunHost {
					store: &store,
					auth,
					judge: false,
				},
			};
			let res1 = run_command(
				&host,
				outside,
				&runner,
				PodExecution {
					auth,
					judge: false,
					operation_id: Uuid::new_v4(),
					code: "true".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth.generation),
				},
			)
			.await
			.unwrap();
			assert!(matches!(res1, AgentResult::Done { .. }));
			assert_eq!(put_count.load(Ordering::SeqCst), 1);
			assert_eq!(
				fs::read(pod_work_1.path().join("a.txt")).unwrap(),
				b"from-A"
			);

			// R3-M1: Legacy per-file `host.save`/`host.remove` during sync_from_pod MUST NOT
			// clear `pod_authoritative` before `on_pod_command_settled`.
			scratch::mark_pod_authoritative(auth, p1.pod_generation);
			host.save(outside, vec![("partial.txt".into(), b"half".to_vec())])
				.await
				.unwrap();
			assert_eq!(
				scratch::in_memory_pod_unsynced(auth, p1.pod_generation),
				Some(true)
			);
			host.remove(outside, vec!["partial.txt".into()])
				.await
				.unwrap();
			assert_eq!(
				scratch::in_memory_pod_unsynced(auth, p1.pod_generation),
				Some(true)
			);
			scratch::mark_pod_worker_synced(auth, p1.pod_generation);

			// R3-H1 & R3-L2: Command 2 writes `b.txt = "from-B"` on Pod 1, commits a Periodic
			// checkpoint (leaving Worker mirror at A), then dies with `memory_limit_exceeded`!
			*on_poll_write.lock().unwrap() = Some(("b.txt".into(), b"from-B".to_vec()));
			*cmd_statuses.lock().unwrap() = VecDeque::from([
				("running".into(), None),
				("running".into(), None),
				("failed".into(), Some("memory_limit_exceeded".into())),
			]);
			let res2 = run_command(
				&host,
				outside,
				&runner,
				PodExecution {
					auth,
					judge: false,
					operation_id: Uuid::new_v4(),
					code: "oom".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth.generation),
				},
			)
			.await
			.unwrap();
			assert!(matches!(res2, AgentResult::Done { .. }));
			// Worker mirror MUST already be remounted to B right after `ended_the_pod`!
			let live_after_oom = scratch::volume(&store, outside, auth).await.unwrap();
			assert_eq!(fs::read(live_after_oom.join("b.txt")).unwrap(), b"from-B");
			// Step checkpoint right after OOM must succeed without failing on dead Pod 1
			// and keep B as newest!
			let ck_step = store
				.checkpoint(outside, auth, 2, CheckpointPurpose::Step)
				.await
				.unwrap();
			let b_saved_at = store
				.read_task(outside, ws, task_id, move |state, _| {
					Ok(state
						.task(task_id)?
						.scratch_ledger(auth.run_id)?
						.newest()
						.unwrap()
						.saved_at)
				})
				.await
				.unwrap();
			assert_eq!(
				ck_step.sha256,
				store
					.read_task(outside, ws, task_id, move |state, _| {
						Ok(state
							.task(task_id)?
							.scratch_ledger(auth.run_id)?
							.newest()
							.unwrap()
							.sha256
							.clone())
					})
					.await
					.unwrap()
			);

			// R4-L1: Do NOT manually call `store.pod_gone(OutOfMemory)` — `ended_the_pod` MUST
			// have persisted `Releasing(OutOfMemory)` immediately so Command 3 replaces Pod 1
			// with `replaced_reason == out_of_memory` without waiting for observations!
			let pod1_after_oom = store
				.get_execution_pod(outside, ws, auth.run_id)
				.await
				.unwrap()
				.unwrap();
			assert_eq!(pod1_after_oom.state, aidash_domain::RunPodState::Releasing);
			assert_eq!(pod1_after_oom.reason, PodReason::OutOfMemory);
			*pod_work.lock().unwrap() = pod_work_2.path().to_path_buf();
			*pod_uid.lock().unwrap() = "uid-p2".to_owned();
			pod_reused.store(false, Ordering::SeqCst);

			let res3 = run_command(
				&host,
				outside,
				&runner,
				PodExecution {
					auth,
					judge: false,
					operation_id: Uuid::new_v4(),
					code: "echo ok".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth.generation),
				},
			)
			.await
			.unwrap();
			assert!(matches!(res3, AgentResult::Done { .. }));
			assert_eq!(put_count.load(Ordering::SeqCst), 2);
			// Replacement Pod 2 MUST have received B (NOT stale A)!
			assert_eq!(
				fs::read(pod_work_2.path().join("b.txt")).unwrap(),
				b"from-B"
			);
			// R3-L2, R4-L1 & R3-H1: RecoveryReport records true `out_of_memory` reason and B's timestamp!
			let details = store
				.read_task(outside, ws, task_id, move |state, now| {
					state.recovery_details(auth, now)
				})
				.await
				.unwrap();
			let rec = details
				.recovery
				.expect("RecoveryReport recorded atomically on replacement Pod seed");
			assert!(rec.pod_replaced);
			assert_eq!(rec.pod_replacement_reason.as_deref(), Some("out_of_memory"));
			assert_eq!(rec.checkpoint.as_ref().unwrap().saved_at, b_saved_at);

			// R3-H2 & R4-H2: Command 4 deletes `b.txt` inside Pod 2 during execution and hits
			// permanent `FilesRefused` during sync_from_pod; Worker mirror still has stale `b.txt`
			// and `mirror_unsynced = true`.
			*on_submit_delete.lock().unwrap() = Some("b.txt".into());
			archive_too_many_files.store(true, Ordering::SeqCst);
			let res4 = run_command(
				&host,
				outside,
				&runner,
				PodExecution {
					auth,
					judge: false,
					operation_id: Uuid::new_v4(),
					code: "rm b.txt".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth.generation),
				},
			)
			.await
			.unwrap();
			assert!(matches!(res4, AgentResult::Failed { .. }));
			assert!(live_after_oom.join("b.txt").exists());
			let seed_after_refusal = host.pod_seed_state(outside).await.unwrap().seeded.unwrap();
			assert!(seed_after_refusal.mirror_unsynced);

			// R4-H2 (Step on Running Pod): Agent edits existing `a.txt` and creates `fix.txt`
			// while Pod 2 is unsynced, then Harness immediately runs `Store::checkpoint(Step)`.
			// Step checkpoint MUST flush both edits to Pod 2, keep `b.txt` deleted, and NOT
			// overwrite `live/<gen>/a.txt` with old Pod contents!
			archive_too_many_files.store(false, Ordering::SeqCst);
			scratch::save(&store, outside, auth, "a.txt", b"agent-edited".to_vec())
				.await
				.unwrap();
			scratch::save(&store, outside, auth, "fix.txt", b"helper".to_vec())
				.await
				.unwrap();
			file_writes.lock().unwrap().clear();
			let step_after_edit = store
				.checkpoint(outside, auth, 3, CheckpointPurpose::Step)
				.await
				.unwrap();
			assert_eq!(
				fs::read(pod_work_2.path().join("a.txt")).unwrap(),
				b"agent-edited"
			);
			assert_eq!(
				fs::read(pod_work_2.path().join("fix.txt")).unwrap(),
				b"helper"
			);
			assert!(!pod_work_2.path().join("b.txt").exists());
			assert_eq!(
				fs::read(live_after_oom.join("a.txt")).unwrap(),
				b"agent-edited"
			);
			let expected_step_sha = aidash_scratch_archive::write(
				pod_work_2.path(),
				&ArchiveOptions::work(2 << 30),
				io::sink(),
			)
			.unwrap()
			.sha256;
			assert_eq!(step_after_edit.sha256, expected_step_sha);

			// R4-H2 (Release on Suspended Pod): Agent saves `paused_edit.txt`, then Pod is
			// suspended (`file_write` returns `409 pod_suspended`). Release checkpoint MUST merge
			// `paused_edit.txt` locally into the archive and preserve it in `live/<gen>`!
			scratch::save(
				&store,
				outside,
				auth,
				"paused_edit.txt",
				b"during-pause".to_vec(),
			)
			.await
			.unwrap();
			file_write_suspended.store(true, Ordering::SeqCst);
			let rel_merged = store
				.checkpoint(outside, auth, 3, CheckpointPurpose::Release)
				.await
				.unwrap();
			file_write_suspended.store(false, Ordering::SeqCst);
			assert_eq!(
				fs::read(live_after_oom.join("paused_edit.txt")).unwrap(),
				b"during-pause"
			);
			// Verify `rel_merged` differs from `pod_work_2` alone (because it includes `paused_edit.txt`).
			assert_ne!(rel_merged.sha256, expected_step_sha);

			// R4-H3: Simulate Worker failover (clear in-memory `pod_authoritative` while durable
			// `mirror_unsynced = true` remains in DB), then Agent performs TWO `scratch::save`
			// calls (`multi1.txt`, `multi2.txt`). Next command MUST upload BOTH (plus pending
			// `paused_edit.txt`) and NEVER resurrect deleted `b.txt` on Pod 2!
			scratch::clear_pod_authoritative_only(auth);
			scratch::save(&store, outside, auth, "multi1.txt", b"one".to_vec())
				.await
				.unwrap();
			scratch::save(&store, outside, auth, "multi2.txt", b"two".to_vec())
				.await
				.unwrap();
			file_writes.lock().unwrap().clear();
			let res5 = run_command(
				&host,
				outside,
				&runner,
				PodExecution {
					auth,
					judge: false,
					operation_id: Uuid::new_v4(),
					code: "cleanup".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth.generation),
				},
			)
			.await
			.unwrap();
			assert!(matches!(res5, AgentResult::Done { .. }));
			let mut uploaded = file_writes.lock().unwrap().clone();
			uploaded.sort();
			assert_eq!(
				uploaded,
				vec![
					"multi1.txt".to_owned(),
					"multi2.txt".to_owned(),
					"paused_edit.txt".to_owned()
				]
			);
			assert!(!pod_work_2.path().join("b.txt").exists());
			assert_eq!(
				fs::read(pod_work_2.path().join("multi1.txt")).unwrap(),
				b"one"
			);
			assert_eq!(
				fs::read(pod_work_2.path().join("multi2.txt")).unwrap(),
				b"two"
			);
			assert_eq!(
				fs::read(pod_work_2.path().join("paused_edit.txt")).unwrap(),
				b"during-pause"
			);
			let live_synced = scratch::volume(&store, outside, auth).await.unwrap();
			assert!(!live_synced.join("b.txt").exists());
			assert_eq!(fs::read(live_synced.join("multi1.txt")).unwrap(), b"one");
			assert_eq!(fs::read(live_synced.join("multi2.txt")).unwrap(), b"two");
			assert!(
				!host
					.pod_seed_state(outside)
					.await
					.unwrap()
					.seeded
					.unwrap()
					.mirror_unsynced
			);

			// R3-M6: `finalize_pod_seed` with stale authority fails atomically without mutating
			// `pod_seeded`.
			let stale = RunAuthority {
				generation: auth.generation.next().unwrap(),
				..auth
			};
			assert!(
				store
					.finalize_pod_seed(
						outside,
						stale,
						NonZeroU64::new(9).unwrap(),
						"uid-stale",
						Some("pod_lost"),
						&runner.image,
						None,
					)
					.await
					.is_err()
			);
			assert_eq!(
				host.pod_seed_state(outside)
					.await
					.unwrap()
					.seeded
					.unwrap()
					.pod_uid,
				"uid-p2"
			);

			// R3-M2: Local packing refusal (FIFO in live volume) during initial seed of Pod 3
			// returns `Ok(AgentResult::Rejected)` (`command_files_refused`), NOT `Err(Port)`!
			#[cfg(unix)]
			{
				store
					.pod_gone(
						outside,
						aidash_domain::ScratchSpace {
							workspace_id: ws,
							task_id,
							run_id: auth.run_id,
						},
						NonZeroU64::new(2).unwrap(),
						Some(auth.generation),
						PodReason::PodLost,
						false,
					)
					.await
					.unwrap();
				*pod_work.lock().unwrap() = pod_work_3.path().to_path_buf();
				*pod_uid.lock().unwrap() = "uid-p3".to_owned();
				let fifo_path = live_synced.join("bad.fifo");
				let c_path = std::ffi::CString::new(fifo_path.to_str().unwrap()).unwrap();
				assert_eq!(unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) }, 0);
				let res6 = run_command(
					&host,
					outside,
					&runner,
					PodExecution {
						auth,
						judge: false,
						operation_id: Uuid::new_v4(),
						code: "true".into(),
						cwd: None,
						timeout_seconds: None,
						recovering: false,
						started_in: Some(auth.generation),
					},
				)
				.await
				.unwrap();
				let _ = fs::remove_file(&fifo_path);
				assert!(
					matches!(res6, AgentResult::Rejected { .. }),
					"expected typed AgentResult::Rejected on local FIFO refusal, got {res6:?}"
				);
			}
		})
		.await;
		server_task.abort();
	}

	/// Regression test covering R3-M3 (exhausted pre-command package reconcile retries block the
	/// next mutating command instead of erasing history) and R3-M4 (all retries of a package commit
	/// carry one constant `observation_id`).
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn round3_package_reconcile_exhaustion_blocks_command_and_retry_keeps_observation_id() {
		use aidash_integrations::runner::{RunnerHttp, fixture::Fixture};
		use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
		use std::collections::VecDeque;
		use std::sync::atomic::{AtomicUsize, Ordering};

		let submitted = Arc::new(AtomicUsize::new(0));
		let packages = Arc::new(Mutex::new(VecDeque::from([
			// Cmd 1 before: [base]
			Some(
				json!({"complete": true, "present_managers": ["dpkg"], "packages": [{"manager": "dpkg", "name": "base", "version": "1.0"}]}),
			),
			// Cmd 1 after: [base, jq] (commit fails 3x -> marks reconcile pending!)
			Some(
				json!({"complete": true, "present_managers": ["dpkg"], "packages": [
					{"manager": "dpkg", "name": "base", "version": "1.0"},
					{"manager": "dpkg", "name": "jq", "version": "1.7"}
				]}),
			),
			// R4-M2: Cmd 2 attempt 0 before: `/packages` returns 503 transient failure -> MUST abort before submit!
			None,
			// Cmd 2 attempt 1 before: [base, jq] (reconcile commit fails 3x -> MUST abort before submit!)
			Some(
				json!({"complete": true, "present_managers": ["dpkg"], "packages": [
					{"manager": "dpkg", "name": "base", "version": "1.0"},
					{"manager": "dpkg", "name": "jq", "version": "1.7"}
				]}),
			),
			// Cmd 2 attempt 2 before: [base, jq] (reconcile succeeds!)
			Some(
				json!({"complete": true, "present_managers": ["dpkg"], "packages": [
					{"manager": "dpkg", "name": "base", "version": "1.0"},
					{"manager": "dpkg", "name": "jq", "version": "1.7"}
				]}),
			),
			// Cmd 2 attempt 2 after: [base] (Removed(jq) succeeds!)
			Some(
				json!({"complete": true, "present_managers": ["dpkg"], "packages": [{"manager": "dpkg", "name": "base", "version": "1.0"}]}),
			),
		])));

		let server = MockServiceWorker::new();
		let path_re = regex::Regex::new(r"/v3/tasks/[^/]+/(.+)$").unwrap();
		{
			let submitted = submitted.clone();
			let packages = packages.clone();
			server.handle(rest::post(path_re).respond_with(move |req| {
				let suffix = req.url.rsplit_once("/v3/tasks/").unwrap().1;
				let action = suffix.split_once('/').unwrap().1;
				match action {
					"pods/ensure" => MockResponse::json(json!({
						"protocol": "aidash-runner/3",
						"pod": "pod",
						"claim": "claim",
						"pod_uid": "uid-r3-pkg",
						"node": "n1",
						"reused": true
					})),
					"files/manifest" => MockResponse::json(json!({
						"files": [], "skipped_symlinks": [], "truncated": false
					})),
					"commands/submit" => {
						submitted.fetch_add(1, Ordering::SeqCst);
						MockResponse::json(json!({
							"operation_id": OPERATION,
							"status": "completed",
							"exit_code": 0
						}))
					}
					"packages" => match packages.lock().unwrap().pop_front().unwrap() {
						Some(reply) => MockResponse::json(reply),
						None => MockResponse::json(json!({
							"code": "pod_unavailable",
							"message": "transient package read error"
						}))
						.with_status(503),
					},
					other => MockResponse::json(json!({
						"code": "route_not_found",
						"message": format!("unhandled {other}")
					}))
					.with_status(404),
				}
			}));
		}
		server.start().await;
		let front = Fixture::new(&server.url()).await;
		let runner = crate::registry::Runner::at(RunnerHttp {
			endpoint: front.endpoint.clone(),
			tls: front.tls(),
		});

		struct R3PkgHost {
			spool: Arc<WorkerSpool>,
			auth: RunAuthority,
			baseline: Mutex<Option<(NonZeroU64, Vec<PackageRecord>, u64)>>,
			reconcile_pending: Mutex<bool>,
			fail_next_commits: AtomicUsize,
			seen_observation_ids: Mutex<Vec<Uuid>>,
			recorded_packages: Mutex<Vec<OsPackageChange>>,
		}
		#[async_trait]
		impl PodHost for R3PkgHost {
			fn spool(&self) -> &Arc<WorkerSpool> {
				&self.spool
			}
			fn authority(&self) -> RunAuthority {
				self.auth
			}
			async fn mark_package_reconcile_pending(&self, _: &mut OutsideTx, _: NonZeroU64) {
				*self.reconcile_pending.lock().unwrap() = true;
			}
			async fn clear_package_reconcile_pending(&self, _: &mut OutsideTx, _: NonZeroU64) {
				*self.reconcile_pending.lock().unwrap() = false;
			}
			async fn is_package_reconcile_pending(
				&self,
				_: &mut OutsideTx,
				_: NonZeroU64,
			) -> Result<bool> {
				Ok(*self.reconcile_pending.lock().unwrap())
			}
			async fn lease(&self, _: &mut OutsideTx, g: NonZeroU64) -> Result<PodLease> {
				Ok(crate::registry::pod_lease_for(
					SessionScope::Run(self.auth),
					g,
					Utc::now() + chrono::Duration::minutes(1),
				))
			}
			async fn ensure(
				&self,
				outside: &mut OutsideTx,
				runner: &crate::registry::Runner,
			) -> Result<EnsuredPod> {
				let lease = self.lease(outside, NonZeroU64::MIN).await?;
				let receipt = runner
					.http
					.pod(&lease)
					.ensure(outside, &runner.image, 4, None, "test-tenant")
					.await?;
				Ok(EnsuredPod {
					pod_generation: NonZeroU64::MIN,
					pod_uid: receipt.pod_uid,
					replaced_reason: None,
					image: runner.image.clone(),
				})
			}
			async fn egress(&self, _: &mut OutsideTx) -> Result<Option<EgressCredential>> {
				Ok(None)
			}
			async fn sent_to(&self, _: &mut OutsideTx, _: Uuid) -> Result<Option<NonZeroU64>> {
				Ok(None)
			}
			async fn sending(&self, _: &mut OutsideTx, _: Uuid, _: NonZeroU64) -> Result<()> {
				*self.reconcile_pending.lock().unwrap() = true;
				Ok(())
			}
			async fn files(&self, _: &mut OutsideTx) -> std::result::Result<LocalFiles, SyncError> {
				Ok(Vec::new())
			}
			async fn remove(&self, _: &mut OutsideTx, _: Vec<String>) -> Result<()> {
				Ok(())
			}
			async fn save(&self, _: &mut OutsideTx, _: Vec<(String, Vec<u8>)>) -> Result<()> {
				Ok(())
			}
			async fn load_package_baseline(
				&self,
				_: &mut OutsideTx,
				pod_generation: NonZeroU64,
			) -> Result<Option<LoadedPackageBaseline>> {
				Ok(self
					.baseline
					.lock()
					.unwrap()
					.as_ref()
					.filter(|(g, _, _)| *g == pod_generation)
					.map(|(_, pkgs, rev)| LoadedPackageBaseline {
						records: pkgs.clone(),
						revision: Some(*rev),
					}))
			}
			async fn commit_pod_packages(
				&self,
				_: &mut OutsideTx,
				pod_generation: NonZeroU64,
				expected_revision: Option<u64>,
				observation_id: Uuid,
				baseline: Vec<PackageRecord>,
				changes: Vec<OsPackageChange>,
			) -> Result<u64> {
				if !changes.is_empty() {
					self.seen_observation_ids
						.lock()
						.unwrap()
						.push(observation_id);
					let left = self.fail_next_commits.load(Ordering::SeqCst);
					if left > 0 {
						self.fail_next_commits.fetch_sub(1, Ordering::SeqCst);
						return Err(Error::Unavailable("db down".into()));
					}
				}
				let next_rev = expected_revision.unwrap_or(0) + 1;
				*self.baseline.lock().unwrap() = Some((pod_generation, baseline, next_rev));
				self.recorded_packages.lock().unwrap().extend(changes);
				Ok(next_rev)
			}
		}

		let auth = RunAuthority {
			workspace_id: Uuid::new_v4().into(),
			task_id: Uuid::new_v4().into(),
			run_id: Uuid::new_v4().into(),
			generation: ExecutionGeneration::try_from(1).unwrap(),
		};
		let host = R3PkgHost {
			spool: WorkerSpool::disabled(),
			auth,
			baseline: Mutex::new(None),
			reconcile_pending: Mutex::new(false),
			// Fail Cmd 1's 3 retries AND Cmd 2 attempt 1's 3 reconcile retries (6 total)!
			fail_next_commits: AtomicUsize::new(6),
			seen_observation_ids: Mutex::new(Vec::new()),
			recorded_packages: Mutex::new(Vec::new()),
		};

		crate::database::test_root(async |outside| {
			// Cmd 1 (`apt install jq`) runs, post-command commit fails 3x with 1 observation_id.
			run_command(
				&host,
				outside,
				&runner,
				PodExecution {
					auth,
					judge: false,
					operation_id: OPERATION,
					code: "apt install jq".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth.generation),
				},
			)
			.await
			.unwrap();
			assert_eq!(submitted.load(Ordering::SeqCst), 1);

			// R4-M2: Cmd 2 attempt 0 (`apt remove jq`): pre-command `/packages` fails with 503
			// while reconcile is pending -> MUST return Err WITHOUT submitting `apt remove jq`!
			let obs_err = run_command(
				&host,
				outside,
				&runner,
				PodExecution {
					auth,
					judge: false,
					operation_id: Uuid::new_v4(),
					code: "apt remove jq".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth.generation),
				},
			)
			.await
			.unwrap_err();
			assert!(matches!(obs_err, Error::Unavailable(_)));
			assert_eq!(submitted.load(Ordering::SeqCst), 1);

			// Cmd 2 attempt 1 (`apt remove jq`): reconcile fails 3x -> MUST return Err WITHOUT
			// submitting `apt remove jq`!
			let err = run_command(
				&host,
				outside,
				&runner,
				PodExecution {
					auth,
					judge: false,
					operation_id: Uuid::new_v4(),
					code: "apt remove jq".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth.generation),
				},
			)
			.await
			.unwrap_err();
			assert!(matches!(err, Error::Unavailable(_)));
			assert_eq!(submitted.load(Ordering::SeqCst), 1);

			// Cmd 2 attempt 2: DB is back -> reconcile flushes Installed(jq), then Cmd 2 runs
			// and records Removed(jq)!
			run_command(
				&host,
				outside,
				&runner,
				PodExecution {
					auth,
					judge: false,
					operation_id: Uuid::new_v4(),
					code: "apt remove jq".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth.generation),
				},
			)
			.await
			.unwrap();
			assert_eq!(submitted.load(Ordering::SeqCst), 2);
		})
		.await;

		// R3-M4: All 3 retries of Cmd 1 shared one observation_id, and all 3 retries of
		// Cmd 2 attempt 1 shared one observation_id.
		let obs = host.seen_observation_ids.lock().unwrap();
		assert_eq!(obs.len(), 8); // 3 (Cmd1) + 3 (Cmd2-fail) + 1 (Cmd2-reconcile) + 1 (Cmd2-remove)
		assert_eq!(obs[0], obs[1]);
		assert_eq!(obs[1], obs[2]);
		assert_eq!(obs[3], obs[4]);
		assert_eq!(obs[4], obs[5]);
		assert_ne!(obs[0], obs[3]);

		// R3-M3: Both Installed(jq) and Removed(jq) were preserved!
		let pkgs = host.recorded_packages.lock().unwrap();
		assert_eq!(pkgs.len(), 2);
		assert_eq!(pkgs[0].name, "jq");
		assert_eq!(pkgs[0].change, DomainPackageChangeKind::Installed);
		assert_eq!(pkgs[1].name, "jq");
		assert_eq!(pkgs[1].change, DomainPackageChangeKind::Removed);
	}

	/// Regression test covering R4-H1 (corrupt Periodic B fallback -> real Harness Step A'
	/// commit with a new UUID -> replacement Pod 2 `finalize_pod_seed` MUST keep A' in the ledger
	/// instead of wiping it!) and R4-M1 (legacy 404-archive Runner removes Pod-deleted `old.txt`
	/// from Worker mirror after an earlier >64 MiB refusal clears).
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn round4_corrupt_periodic_fallback_survives_step_commit_and_legacy_runner_deletes_stale()
	{
		use aidash_application::ports::blob_store::{FencedBlobs as _, StorageGeneration};
		use aidash_domain::{
			CheckpointPurpose, PodReason,
			capabilities::Digest,
			task::{GoalText, NewTask, TaskLimits},
		};
		use aidash_harness::recovery::ScratchStorage as _;
		use aidash_integrations::runner::{RunnerHttp, fixture::Fixture};
		use aidash_scratch_archive::{
			Options as ArchiveOptions, read as read_archive, write as write_archive,
		};
		use http_body_util::{BodyExt, Full};
		use hyper::{Method, Request, Response, StatusCode, body::Bytes, service::service_fn};
		use hyper_util::rt::TokioIo;
		use std::sync::atomic::{AtomicBool, Ordering};

		#[derive(Clone)]
		struct R4State {
			pod_work: Arc<Mutex<PathBuf>>,
			pod_uid: Arc<Mutex<String>>,
			legacy_archive_404: Arc<AtomicBool>,
			on_submit: Arc<Mutex<Option<String>>>,
		}

		fn json_resp(status: StatusCode, body: Value) -> Response<Full<Bytes>> {
			Response::builder()
				.status(status)
				.header("content-type", "application/json")
				.body(Full::new(Bytes::from(serde_json::to_vec(&body).unwrap())))
				.unwrap()
		}

		async fn handle(
			st: R4State,
			req: Request<hyper::body::Incoming>,
		) -> std::result::Result<Response<Full<Bytes>>, std::convert::Infallible> {
			let method = req.method().clone();
			let path = req.uri().path().to_owned();
			let action = path
				.split_once("/v3/tasks/")
				.and_then(|(_, rest)| rest.split_once('/'))
				.map(|(_, action)| action.to_owned())
				.unwrap_or_default();
			let body = req.into_body().collect().await.unwrap().to_bytes();
			let work_dir = st.pod_work.lock().unwrap().clone();

			if action == "scratch/archive" && st.legacy_archive_404.load(Ordering::SeqCst) {
				return Ok(json_resp(
					StatusCode::NOT_FOUND,
					json!({"code": "route_not_found", "message": "legacy runner"}),
				));
			}

			if method == Method::PUT && action == "scratch/archive" {
				aidash_scratch_archive::empty(&work_dir).unwrap();
				let sha256 =
					read_archive(body.as_ref(), &work_dir, &ArchiveOptions::raw(2 << 30)).unwrap();
				return Ok(json_resp(
					StatusCode::OK,
					json!({"bytes": 0, "sha256": sha256}),
				));
			}

			let resp = match action.as_str() {
				"pods/ensure" => json_resp(
					StatusCode::OK,
					json!({
						"protocol": "aidash-runner/3",
						"pod": "pod",
						"claim": "claim",
						"pod_uid": st.pod_uid.lock().unwrap().clone(),
						"node": "node-1",
						"reused": false
					}),
				),
				"pods/retire" => json_resp(StatusCode::OK, json!({"stopped": [1]})),
				"files/manifest" => {
					let meta = collect_local_meta(&work_dir).unwrap();
					let files: Vec<Value> = meta
						.into_iter()
						.map(
							|(path, size, _, sha256, _)| json!({"path": path, "size": size, "sha256": sha256}),
						)
						.collect();
					json_resp(
						StatusCode::OK,
						json!({"files": files, "skipped_symlinks": [], "truncated": false}),
					)
				}
				"files/write" => {
					let v: Value = serde_json::from_slice(&body).unwrap();
					let rel = v["path"].as_str().unwrap();
					let raw = STANDARD.decode(v["data"].as_str().unwrap()).unwrap();
					let dest = work_dir.join(rel);
					if let Some(p) = dest.parent() {
						fs::create_dir_all(p).unwrap();
					}
					fs::write(dest, &raw).unwrap();
					json_resp(StatusCode::OK, json!({"size": raw.len()}))
				}
				"files/read" => {
					let v: Value = serde_json::from_slice(&body).unwrap();
					let rel = v["path"].as_str().unwrap();
					let raw = fs::read(work_dir.join(rel)).unwrap();
					json_resp(
						StatusCode::OK,
						json!({
							"data": STANDARD.encode(&raw),
							"size": raw.len(),
							"next_offset": raw.len(),
							"eof": true
						}),
					)
				}
				"files/usage" => json_resp(StatusCode::OK, json!({"bytes": 512, "root_bytes": 64})),
				"packages" => json_resp(
					StatusCode::NOT_FOUND,
					json!({"code": "route_not_found", "message": "unused"}),
				),
				"scratch/fingerprint" => {
					let fp = aidash_scratch_archive::fingerprint(
						&work_dir,
						&ArchiveOptions::work(2 << 30),
					)
					.unwrap();
					json_resp(
						StatusCode::OK,
						json!({
							"digest": fp.digest,
							"newest_change_unix": Utc::now().timestamp() - 30,
							"newest_change_unix_ms": Utc::now().timestamp_millis() - 30_000,
							"bytes": fp.bytes,
							"open_writers": 0
						}),
					)
				}
				"scratch/archive" => {
					let req_json: Value = serde_json::from_slice(&body).unwrap();
					let unfiltered = req_json["unfiltered"].as_bool().unwrap_or(false);
					let opts = if unfiltered {
						ArchiveOptions::raw(2 << 30)
					} else {
						ArchiveOptions::work(2 << 30)
					};
					let mut buf = Vec::new();
					let written = write_archive(&work_dir, &opts, &mut buf).unwrap();
					let facts = json!({
						"sha256": written.sha256,
						"fingerprint": written.fingerprint,
						"bytes": written.bytes,
						"excluded": written.excluded,
						"excluded_more": written.excluded_more
					});
					Response::builder()
						.status(StatusCode::OK)
						.header("content-type", "application/gzip")
						.header(
							"x-aidash-archive-facts",
							STANDARD.encode(serde_json::to_vec(&facts).unwrap()),
						)
						.body(Full::new(Bytes::from(buf)))
						.unwrap()
				}
				"commands/submit" => {
					let req_json: Value = serde_json::from_slice(&body).unwrap();
					let op = req_json["operation_id"].as_str().unwrap().to_owned();
					match st.on_submit.lock().unwrap().take().as_deref() {
						Some("delete_and_oversize") => {
							fs::remove_file(work_dir.join("old.txt")).unwrap();
							fs::File::create(work_dir.join("huge.bin"))
								.unwrap()
								.set_len(MAX_SYNC_FILE_BYTES + 1)
								.unwrap();
						}
						Some("remove_oversize") => {
							fs::remove_file(work_dir.join("huge.bin")).unwrap();
						}
						_ => {}
					}
					json_resp(
						StatusCode::OK,
						json!({"operation_id": op, "status": "completed", "exit_code": 0}),
					)
				}
				other => json_resp(
					StatusCode::NOT_FOUND,
					json!({"code": "route_not_found", "message": format!("unhandled {other}")}),
				),
			};
			Ok(resp)
		}

		let pod_work_1 = tempfile::tempdir().unwrap();
		let pod_work_2 = tempfile::tempdir().unwrap();
		let pod_work = Arc::new(Mutex::new(pod_work_1.path().to_path_buf()));
		let pod_uid = Arc::new(Mutex::new("uid-r4-1".to_owned()));
		let legacy_archive_404 = Arc::new(AtomicBool::new(false));
		let on_submit = Arc::new(Mutex::new(None));
		let st = R4State {
			pod_work: pod_work.clone(),
			pod_uid: pod_uid.clone(),
			legacy_archive_404: legacy_archive_404.clone(),
			on_submit: on_submit.clone(),
		};

		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		let server_task = tokio::spawn(async move {
			loop {
				let Ok((stream, _)) = listener.accept().await else {
					break;
				};
				let st = st.clone();
				tokio::spawn(async move {
					let _ = hyper::server::conn::http1::Builder::new()
						.serve_connection(
							TokioIo::new(stream),
							service_fn(move |req| handle(st.clone(), req)),
						)
						.await;
				});
			}
		});
		let front = Fixture::new(&format!("http://{addr}")).await;
		let runner = crate::registry::Runner::at(RunnerHttp {
			endpoint: front.endpoint.clone(),
			tls: front.tls(),
		});
		let (_db, mut store, ws, owner) = crate::testing::workspace().await;
		store.runner = Some(runner.clone());
		let task_id = aidash_domain::TaskId::from(Uuid::new_v4());
		let runner_image = runner.image.clone();
		let auth = crate::database::test_root(async |outside| {
			let agent = crate::testing::hire(&store, outside, ws, "worker-r4-agent", "Work.").await;
			store
				.transact(outside, ws, move |ws_state, now| {
					let new = NewTask {
						id: task_id,
						workspace_id: ws,
						requester: owner,
						title: "R4 regression".into(),
						goal: GoalText::parse("Verify R4-H1 and R4-M1")?,
						limits: TaskLimits {
							initial_participants: 1,
							max_concurrency: 1,
							..Default::default()
						},
						duty_event_id: None,
					};
					let task = ws_state.start_task(new, &[agent], now)?;
					let run = *ws_state.task(task)?.runs.keys().next().unwrap();
					ws_state
						.task_mut(task)?
						.keep(run, "execution_image", &runner_image)?;
					ws_state.acquire(task, run, "worker-r4", chrono::Duration::minutes(5), now)
				})
				.await
				.unwrap()
		})
		.await;

		crate::database::test_root(async |outside| {
			store.mount(outside, auth, None).await.unwrap();
			let live = scratch::volume(&store, outside, auth).await.unwrap();
			fs::write(live.join("a.txt"), b"from-A").unwrap();
			fs::write(live.join("old.txt"), b"delete-me").unwrap();
			let ck_a = store
				.checkpoint(outside, auth, 1, CheckpointPurpose::Step)
				.await
				.unwrap();
			store
				.transact_task(outside, ws, task_id, move |state, now| {
					state.commit_checkpoint(auth, ck_a.clone(), now)
				})
				.await
				.unwrap();

			// Seed Pod 1 and commit Periodic B directly from Pod 1 (leaving Worker mirror at A).
			let host = RunHost {
				store: &store,
				auth,
				judge: false,
			};
			let _ = run_command(
				&host,
				outside,
				&runner,
				PodExecution {
					auth,
					judge: false,
					operation_id: Uuid::new_v4(),
					code: "init".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth.generation),
				},
			)
			.await
			.unwrap();
			fs::write(pod_work_1.path().join("b.txt"), b"from-B").unwrap();
			let fp_b = aidash_scratch_archive::fingerprint(
				pod_work_1.path(),
				&ArchiveOptions::work(2 << 30),
			)
			.unwrap();
			let lease1 = host.lease(outside, NonZeroU64::MIN).await.unwrap();
			host.periodic_checkpoint(outside, &runner, &lease1, &fp_b.digest)
				.await
				.unwrap();

			// Corrupt Periodic B in BOTH local cache AND BlobStore!
			let b_record = store
				.read_task(outside, ws, task_id, move |state, _| {
					Ok(state
						.task(task_id)?
						.scratch_ledger(auth.run_id)?
						.newest()
						.unwrap()
						.clone())
				})
				.await
				.unwrap();
			let cache_b = store
				.test_root
				.as_ref()
				.unwrap()
				.path()
				.join("scratch")
				.join(ws.to_string())
				.join(task_id.to_string())
				.join(auth.run_id.to_string())
				.join("archives")
				.join(&b_record.archive.sha256);
			fs::write(&cache_b, b"corrupt-bytes").unwrap();
			let b_digest: Digest = b_record.archive.sha256.parse().unwrap();
			store
				.blobs
				.delete_generation(
					outside,
					ws,
					b_digest,
					StorageGeneration::from_column(b_record.archive.generation).unwrap(),
				)
				.await
				.unwrap();

			// Trigger mid-lease OOM on Pod 1 -> falls back to A and drops damaged B from ledger.
			host.on_pod_lost_mid_lease(outside, NonZeroU64::MIN, Some(PodReason::OutOfMemory))
				.await
				.unwrap();

			// R4-H1: Harness now commits Step A' with a NEW UUID (replacing A's UUID in ledger!).
			let ck_a_prime = store
				.checkpoint(outside, auth, 2, CheckpointPurpose::Step)
				.await
				.unwrap();
			let a_prime_id = ck_a_prime.id;
			store
				.transact_task(outside, ws, task_id, move |state, now| {
					state.commit_checkpoint(auth, ck_a_prime.clone(), now)
				})
				.await
				.unwrap();

			// Switch to replacement Pod 2 (`finalize_pod_seed` runs).
			*pod_work.lock().unwrap() = pod_work_2.path().to_path_buf();
			*pod_uid.lock().unwrap() = "uid-r4-2".to_owned();
			let res = run_command(
				&host,
				outside,
				&runner,
				PodExecution {
					auth,
					judge: false,
					operation_id: Uuid::new_v4(),
					code: "verify".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth.generation),
				},
			)
			.await
			.unwrap();
			assert!(matches!(res, AgentResult::Done { .. }));
			assert_eq!(
				fs::read(pod_work_2.path().join("a.txt")).unwrap(),
				b"from-A"
			);
			assert!(!pod_work_2.path().join("b.txt").exists());
			// CRITICAL R4-H1 assertion: A' MUST still be in the ledger (NEVER wiped by finalize_pod_seed)!
			let ledger_after = store
				.read_task(outside, ws, task_id, move |state, _| {
					state.task(task_id)?.scratch_ledger(auth.run_id)
				})
				.await
				.unwrap();
			assert_eq!(ledger_after.records().len(), 1);
			assert_eq!(ledger_after.newest().unwrap().id, a_prime_id);
			let rec = ledger_after.recovery().unwrap();
			assert!(rec.pod_replaced);
			assert!(rec.fallback_used);
			assert_eq!(rec.pod_replacement_reason.as_deref(), Some("out_of_memory"));

			// R4-M1: Legacy Runner (404 on scratch/archive) — Cmd deletes `old.txt` and creates
			// >64 MiB `huge.bin` -> per-file sync fails with `TooLarge` (`mirror_unsynced = true`,
			// `old.txt` remains in Worker mirror). Next Cmd deletes `huge.bin` -> per-file
			// `sync_from_pod` MUST remove `old.txt` from Worker mirror!
			legacy_archive_404.store(true, Ordering::SeqCst);
			*on_submit.lock().unwrap() = Some("delete_and_oversize".into());
			let res_oversize = run_command(
				&host,
				outside,
				&runner,
				PodExecution {
					auth,
					judge: false,
					operation_id: Uuid::new_v4(),
					code: "rm old.txt && truncate -s 65M huge.bin".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth.generation),
				},
			)
			.await
			.unwrap();
			assert!(matches!(res_oversize, AgentResult::Failed { .. }));
			let live_unsynced = scratch::volume(&store, outside, auth).await.unwrap();
			assert!(live_unsynced.join("old.txt").exists());

			*on_submit.lock().unwrap() = Some("remove_oversize".into());
			let res_cleanup = run_command(
				&host,
				outside,
				&runner,
				PodExecution {
					auth,
					judge: false,
					operation_id: Uuid::new_v4(),
					code: "rm huge.bin".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth.generation),
				},
			)
			.await
			.unwrap();
			assert!(matches!(res_cleanup, AgentResult::Done { .. }));
			assert!(!pod_work_2.path().join("old.txt").exists());
			let live_final = scratch::volume(&store, outside, auth).await.unwrap();
			assert!(
				!live_final.join("old.txt").exists(),
				"R4-M1: deleted old.txt must be removed from Worker mirror on legacy Runner"
			);
			assert_eq!(fs::read(live_final.join("a.txt")).unwrap(), b"from-A");
		})
		.await;
		server_task.abort();
	}

	/// End-to-end Round 5 regression covering real execution generation handover:
	/// - R5-M2 / R5-L1: initial `/packages` 503 blocks command #1 instead of running blind without
	///   a baseline, and `sending` sets durable `packages_pending = true` AFTER pre-command scan.
	/// - R5-H2: G1 leaves an unsynced Pod `Idle`; real generation handover to G2 (`file_save`
	///   before any shell command) succeeds in checkpointing from G1's confirmed Idle Pod binding.
	/// - R5-H3: `.archiveignore` edited while suspended fails safely if unfiltered archive read is
	///   unavailable, and re-includes `!node_modules/kept.js` when unfiltered archive succeeds.
	/// - R5-H1: committing a merged-dirty Release checkpoint atomically transitions the diverged
	///   Pod to `Releasing` (overriding `PodLeave::Idle`), so real Worker handover to G3 creates
	///   Pod 2 seeded with G2's merged edits instead of reusing stale Pod 1.
	/// - R5-M1: DB errors in `hydrate_unsynced_pod_authority` propagate rather than falling back
	///   to local Worker files.
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn round5_merged_release_releases_pod_idle_prior_gen_save_archiveignore_and_pkg_baseline()
	{
		use aidash_domain::{
			CheckpointPurpose, PodLeave, RunPodState,
			task::{GoalText, Leave, NewTask, TaskLimits},
		};
		use aidash_harness::recovery::ScratchStorage as _;
		use aidash_integrations::runner::{RunnerHttp, fixture::Fixture};
		use aidash_scratch_archive::{
			Options as ArchiveOptions, read as read_archive, write as write_archive,
		};
		use http_body_util::{BodyExt, Full};
		use hyper::{Method, Request, Response, StatusCode, body::Bytes, service::service_fn};
		use hyper_util::rt::TokioIo;
		use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

		#[derive(Clone)]
		struct R5State {
			pod_work: Arc<Mutex<PathBuf>>,
			pod_uid: Arc<Mutex<String>>,
			bound_exec_gen: Arc<AtomicU32>,
			pkg_503: Arc<AtomicBool>,
			pkg_installed: Arc<AtomicBool>,
			submit_count: Arc<AtomicU32>,
			raw_refuse_files: Arc<AtomicBool>,
			archive_seen_exec_gens: Arc<Mutex<Vec<i64>>>,
		}

		fn json_resp(status: StatusCode, body: Value) -> Response<Full<Bytes>> {
			Response::builder()
				.status(status)
				.header("content-type", "application/json")
				.body(Full::new(Bytes::from(serde_json::to_vec(&body).unwrap())))
				.unwrap()
		}

		async fn handle(
			st: R5State,
			req: Request<hyper::body::Incoming>,
		) -> std::result::Result<Response<Full<Bytes>>, std::convert::Infallible> {
			let method = req.method().clone();
			let path = req.uri().path().to_owned();
			let action = path
				.split_once("/v3/tasks/")
				.and_then(|(_, rest)| rest.split_once('/'))
				.map(|(_, action)| action.to_owned())
				.unwrap_or_default();
			let body = req.into_body().collect().await.unwrap().to_bytes();
			let work_dir = st.pod_work.lock().unwrap().clone();

			if method == Method::PUT && action == "scratch/archive" {
				aidash_scratch_archive::empty(&work_dir).unwrap();
				let sha256 =
					read_archive(body.as_ref(), &work_dir, &ArchiveOptions::raw(2 << 30)).unwrap();
				return Ok(json_resp(
					StatusCode::OK,
					json!({"bytes": 0, "sha256": sha256}),
				));
			}

			let resp = match action.as_str() {
				"pods/ensure" => {
					let v: Value = serde_json::from_slice(&body).unwrap();
					let tgen = v["placement"]["task_generation"].as_u64().unwrap_or(1);
					st.bound_exec_gen.store(tgen as u32, Ordering::SeqCst);
					json_resp(
						StatusCode::OK,
						json!({
							"protocol": "aidash-runner/3",
							"pod": "pod-r5",
							"claim": "claim-r5",
							"pod_uid": st.pod_uid.lock().unwrap().clone(),
							"node": "node-r5",
							"reused": false
						}),
					)
				}
				"pods/suspend" => json_resp(
					StatusCode::OK,
					json!({"outcome": "suspended", "terminated": 0}),
				),
				"pods/retire" => json_resp(StatusCode::OK, json!({"stopped": [1]})),
				"files/manifest" => {
					let meta = collect_local_meta(&work_dir).unwrap();
					let files: Vec<Value> = meta
						.into_iter()
						.map(
							|(path, size, _, sha256, _)| json!({"path": path, "size": size, "sha256": sha256}),
						)
						.collect();
					json_resp(
						StatusCode::OK,
						json!({"files": files, "skipped_symlinks": [], "truncated": false}),
					)
				}
				"files/write" => {
					let v: Value = serde_json::from_slice(&body).unwrap();
					let rel = v["path"]
						.as_str()
						.or_else(|| v["request"]["path"].as_str())
						.unwrap();
					let data = v["data"]
						.as_str()
						.or_else(|| v["request"]["data"].as_str())
						.unwrap();
					let raw = STANDARD.decode(data).unwrap();
					let dest = work_dir.join(rel);
					if let Some(p) = dest.parent() {
						fs::create_dir_all(p).unwrap();
					}
					fs::write(dest, &raw).unwrap();
					json_resp(StatusCode::OK, json!({"size": raw.len()}))
				}
				"packages" => {
					if st.pkg_503.load(Ordering::SeqCst) {
						json_resp(
							StatusCode::SERVICE_UNAVAILABLE,
							json!({
								"code": "pod_unavailable",
								"message": "temporary 503 on packages"
							}),
						)
					} else {
						let mut pkgs = vec![json!({
							"manager": "dpkg",
							"name": "curl",
							"version": "8.0.0",
							"source": "http://deb.debian.org/debian"
						})];
						if st.pkg_installed.load(Ordering::SeqCst) {
							pkgs.push(json!({
								"manager": "dpkg",
								"name": "jq",
								"version": "1.7.1",
								"source": "http://deb.debian.org/debian"
							}));
						}
						json_resp(
							StatusCode::OK,
							json!({"packages": pkgs, "complete": true, "present_managers": ["dpkg"]}),
						)
					}
				}
				"scratch/fingerprint" => json_resp(
					StatusCode::NOT_FOUND,
					json!({"code": "route_not_found", "message": "unused"}),
				),
				"files/usage" => json_resp(StatusCode::OK, json!({"bytes": 128, "root_bytes": 64})),
				"scratch/archive" => {
					let v: Value = serde_json::from_slice(&body).unwrap();
					let req_gen = v["placement"]["task_generation"].as_i64().unwrap_or(0);
					st.archive_seen_exec_gens.lock().unwrap().push(req_gen);
					let cur_bound = i64::from(st.bound_exec_gen.load(Ordering::SeqCst));
					if req_gen != cur_bound {
						return Ok(json_resp(
							StatusCode::CONFLICT,
							json!({
								"code": "stale_generation",
								"message": "mismatched task_generation on Pod"
							}),
						));
					}
					let unfiltered = v["request"]["unfiltered"]
						.as_bool()
						.or_else(|| v["unfiltered"].as_bool())
						.unwrap_or(false);
					if unfiltered && st.raw_refuse_files.load(Ordering::SeqCst) {
						return Ok(json_resp(
							StatusCode::UNPROCESSABLE_ENTITY,
							json!({
								"code": "scratch_archive_unsupported_file",
								"message": "FIFO in node_modules",
								"detail": {"path": "node_modules/fifo"}
							}),
						));
					}
					let opts = if unfiltered {
						ArchiveOptions::raw(2 << 30)
					} else {
						ArchiveOptions::work(2 << 30)
					};
					let mut buf = Vec::new();
					let written = write_archive(&work_dir, &opts, &mut buf).unwrap();
					let facts = json!({
						"sha256": written.sha256,
						"fingerprint": written.fingerprint,
						"bytes": written.bytes,
						"excluded": written.excluded,
						"excluded_more": written.excluded_more,
					});
					Response::builder()
						.status(StatusCode::OK)
						.header("content-type", "application/gzip")
						.header(
							"x-aidash-archive-facts",
							STANDARD.encode(serde_json::to_vec(&facts).unwrap()),
						)
						.body(Full::new(Bytes::from(buf)))
						.unwrap()
				}
				"commands/submit" => {
					let v: Value = serde_json::from_slice(&body).unwrap();
					let op = v["operation_id"]
						.as_str()
						.or_else(|| v["request"]["operation_id"].as_str())
						.unwrap()
						.to_owned();
					st.submit_count.fetch_add(1, Ordering::SeqCst);
					let code = v["code"]
						.as_str()
						.or_else(|| v["code"]["script"].as_str())
						.or_else(|| v["request"]["code"].as_str())
						.unwrap_or("");
					if code == "apt install jq" {
						st.pkg_installed.store(true, Ordering::SeqCst);
					}
					json_resp(
						StatusCode::OK,
						json!({"operation_id": op, "status": "completed", "exit_code": 0}),
					)
				}
				other => json_resp(
					StatusCode::NOT_FOUND,
					json!({"code": "route_not_found", "message": format!("unhandled {other}")}),
				),
			};
			Ok(resp)
		}

		let pod_work_1 = tempfile::tempdir().unwrap();
		let pod_work_2 = tempfile::tempdir().unwrap();
		fs::create_dir_all(pod_work_1.path().join("node_modules")).unwrap();
		fs::write(
			pod_work_1.path().join("node_modules/kept.js"),
			b"reincluded",
		)
		.unwrap();
		fs::write(pod_work_1.path().join("base.txt"), b"from-pod1").unwrap();

		let pod_work = Arc::new(Mutex::new(pod_work_1.path().to_path_buf()));
		let pod_uid = Arc::new(Mutex::new("uid-r5-1".to_owned()));
		let bound_exec_gen = Arc::new(AtomicU32::new(1));
		let pkg_503 = Arc::new(AtomicBool::new(true));
		let pkg_installed = Arc::new(AtomicBool::new(false));
		let submit_count = Arc::new(AtomicU32::new(0));
		let raw_refuse_files = Arc::new(AtomicBool::new(false));
		let archive_seen_exec_gens = Arc::new(Mutex::new(Vec::<i64>::new()));

		let st = R5State {
			pod_work: pod_work.clone(),
			pod_uid: pod_uid.clone(),
			bound_exec_gen: bound_exec_gen.clone(),
			pkg_503: pkg_503.clone(),
			pkg_installed: pkg_installed.clone(),
			submit_count: submit_count.clone(),
			raw_refuse_files: raw_refuse_files.clone(),
			archive_seen_exec_gens: archive_seen_exec_gens.clone(),
		};

		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let addr = listener.local_addr().unwrap();
		let server_task = tokio::spawn(async move {
			loop {
				let Ok((stream, _)) = listener.accept().await else {
					break;
				};
				let st = st.clone();
				tokio::spawn(async move {
					let _ = hyper::server::conn::http1::Builder::new()
						.serve_connection(
							TokioIo::new(stream),
							service_fn(move |req| handle(st.clone(), req)),
						)
						.await;
				});
			}
		});
		let front = Fixture::new(&format!("http://{addr}")).await;
		let runner = crate::registry::Runner::at(RunnerHttp {
			endpoint: front.endpoint.clone(),
			tls: front.tls(),
		});
		let (_db, mut store, ws, owner) = crate::testing::workspace().await;
		store.runner = Some(runner.clone());
		let task_id = aidash_domain::TaskId::from(Uuid::new_v4());
		let runner_image = runner.image.clone();

		let auth1 = crate::database::test_root(async |outside| {
			let agent = crate::testing::hire(&store, outside, ws, "worker-r5-agent", "Work.").await;
			store
				.transact(outside, ws, move |ws_state, now| {
					let new = NewTask {
						id: task_id,
						workspace_id: ws,
						requester: owner,
						title: "R5 handover regression".into(),
						goal: GoalText::parse("Verify R5-H1, R5-H2, R5-H3, R5-M1, R5-M2")?,
						limits: TaskLimits {
							initial_participants: 1,
							max_concurrency: 1,
							..Default::default()
						},
						duty_event_id: None,
					};
					let task = ws_state.start_task(new, &[agent], now)?;
					let run = *ws_state.task(task)?.runs.keys().next().unwrap();
					ws_state
						.task_mut(task)?
						.keep(run, "execution_image", &runner_image)?;
					ws_state.acquire(task, run, "worker-r5-1", chrono::Duration::minutes(5), now)
				})
				.await
				.unwrap()
		})
		.await;

		crate::database::test_root(async |outside| {
			store.mount(outside, auth1, None).await.unwrap();
			let host1 = RunHost {
				store: &store,
				auth: auth1,
				judge: false,
			};

			// R5-M2 (Part 1): First command on a fresh Pod when `/packages` returns 503 MUST fail
			// with `Unavailable` BEFORE submitting any command or marking `packages_pending = true`.
			let err_503 = run_command(
				&host1,
				outside,
				&runner,
				PodExecution {
					auth: auth1,
					judge: false,
					operation_id: Uuid::new_v4(),
					code: "apt install jq".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth1.generation),
				},
			)
			.await
			.unwrap_err();
			assert!(matches!(err_503, Error::Unavailable(_)));
			assert_eq!(submit_count.load(Ordering::SeqCst), 0);
			assert!(
				!host1
					.is_package_reconcile_pending(outside, NonZeroU64::MIN)
					.await
					.unwrap()
			);

			// R5-M2 (Part 2): Once `/packages` responds, command #1 captures initial baseline,
			// installs `jq`, commits `Installed jq`, and clears durable `packages_pending`.
			pkg_503.store(false, Ordering::SeqCst);
			let res1 = run_command(
				&host1,
				outside,
				&runner,
				PodExecution {
					auth: auth1,
					judge: false,
					operation_id: Uuid::new_v4(),
					code: "apt install jq".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth1.generation),
				},
			)
			.await
			.unwrap();
			assert!(matches!(res1, AgentResult::Done { .. }));
			assert!(
				!host1
					.is_package_reconcile_pending(outside, NonZeroU64::MIN)
					.await
					.unwrap()
			);
			let env_after_pkg = store
				.read_task(outside, ws, task_id, move |state, _| {
					state.task(task_id)?.environment(auth1.run_id)
				})
				.await
				.unwrap();
			assert_eq!(env_after_pkg.os_packages.total_changes(), 1);
			assert_eq!(env_after_pkg.os_packages.recent[0].name, "jq");

			// Command #2 hits `UnsupportedFile` on raw archive sync -> durable `mirror_unsynced = true`.
			raw_refuse_files.store(true, Ordering::SeqCst);
			let res2 = run_command(
				&host1,
				outside,
				&runner,
				PodExecution {
					auth: auth1,
					judge: false,
					operation_id: Uuid::new_v4(),
					code: "touch fifo-in-node-modules".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth1.generation),
				},
			)
			.await
			.unwrap();
			assert!(matches!(res2, AgentResult::Failed { .. }));
			assert!(
				host1
					.pod_seed_state(outside)
					.await
					.unwrap()
					.seeded
					.unwrap()
					.mirror_unsynced
			);

			// G1 saves a clean Release checkpoint (no dirty edits) and yields -> Pod 1 enters `Idle`
			// bound to G1 (`execution_generation = 1`, `bound_execution_generation = Some(1)`).
			let rel1 = store
				.checkpoint(outside, auth1, 2, CheckpointPurpose::Release)
				.await
				.unwrap();
			assert_eq!(rel1.excluded, vec!["node_modules/".to_owned()]);
			let rel1_commit = rel1.clone();
			store
				.transact_task(outside, ws, task_id, move |state, now| {
					state.commit_checkpoint(auth1, rel1_commit.clone(), now)?;
					state.leave(auth1, Leave::Yield, now)?;
					state.note_pod_leave(auth1, PodLeave::Idle)
				})
				.await
				.unwrap();
			let pod_idle = store
				.get_execution_pod(outside, ws, auth1.run_id)
				.await
				.unwrap()
				.unwrap();
			assert_eq!(pod_idle.state, RunPodState::Idle);
			assert_eq!(pod_idle.execution_generation, auth1.generation);
			assert_eq!(pod_idle.bound_execution_generation, Some(auth1.generation));

			// R5-M1: A DB error during `hydrate_unsynced_pod_authority` (here simulated by a stale
			// authority failing `admit` inside `read_task`) MUST propagate rather than falling back
			// to local Worker files.
			assert!(
				store
					.checkpoint(outside, auth1, 2, CheckpointPurpose::Step)
					.await
					.is_err()
			);
			assert!(
				scratch::save(&store, outside, auth1, "stale.txt", b"no".to_vec())
					.await
					.is_err()
			);

			// REAL execution generation handover: Worker 2 acquires G2 (`auth2 > auth1`) and mounts
			// `rel1` fresh (no in-memory G1 state). G2 does NOT run any shell command yet!
			let auth2 = store
				.transact_task(outside, ws, task_id, move |state, now| {
					state.acquire(
						task_id,
						auth1.run_id,
						"worker-r5-2",
						chrono::Duration::minutes(5),
						now,
					)
				})
				.await
				.unwrap();
			assert!(auth2.generation > auth1.generation);
			assert!(!store.is_mounted(outside, auth2).await.unwrap());
			assert!(store.verify(outside, auth2, &rel1).await.unwrap());
			let rel1_id = rel1.id;
			store
				.transact_task(outside, ws, task_id, move |state, now| {
					let _ = state.recover_scratch(auth2, Some(rel1_id), 2, now)?;
					Ok(())
				})
				.await
				.unwrap();
			store.mount(outside, auth2, Some(&rel1)).await.unwrap();

			// R8-H1 + R6-H1 + R6-M1: On G2 (against unsynced Idle Pod 1 bound to G1, while
			// `raw_refuse_files = true` simulates a FIFO blocking unfiltered archive read):
			// 1. Save an excluded working file `env/input.txt`.
			// 2. `Step` checkpoint MUST refuse with `SaveError::Refused(UnsupportedFile)` instead
			//    of falling back to a filtered archive and releasing Pod 1 mid-lease (R8-H1).
			//    Pod 1 remains `Idle` (keeping Pod-only `node_modules/kept.js` intact) and
			//    `env/input.txt` stays readable locally.
			// 3. `Release` checkpoint (lease end, unchanged `.archiveignore`) falls back to the
			//    filtered archive, produces the same SHA-256 as `rel1`, keeps `env/input.txt`
			//    readable (R6-H1), and an unrelated `record_disk_usage` before commit does NOT
			//    release Pod 1 early despite identical SHA-256 (R6-M1)!
			scratch::save(
				&store,
				outside,
				auth2,
				"env/input.txt",
				b"local-env-secret".to_vec(),
			)
			.await
			.unwrap();
			let err_step_fifo = store
				.checkpoint(outside, auth2, 3, CheckpointPurpose::Step)
				.await
				.unwrap_err();
			assert!(
				matches!(
					err_step_fifo,
					aidash_harness::recovery::SaveError::Refused(
						aidash_domain::SaveFailureKind::UnsupportedFile { .. }
					)
				),
				"R8-H1: merged Step save must fail instead of falling back to filtered and releasing Pod 1, got {err_step_fifo:?}"
			);
			assert_eq!(
				store
					.get_execution_pod(outside, ws, auth2.run_id)
					.await
					.unwrap()
					.unwrap()
					.state,
				RunPodState::Idle
			);
			let rel_same_sha = store
				.checkpoint(outside, auth2, 3, CheckpointPurpose::Release)
				.await
				.unwrap();
			assert_eq!(rel_same_sha.sha256, rel1.sha256);
			assert_ne!(rel_same_sha.id, rel1.id);
			assert_eq!(
				scratch::read(&store, outside, auth2, "env/input.txt")
					.await
					.unwrap(),
				b"local-env-secret",
				"R6-H1: excluded working file must remain readable after merged Release checkpoint"
			);
			store
				.transact_task(outside, ws, task_id, move |state, now| {
					state.record_disk_usage(auth2, 256, 64, 1 << 30, now)
				})
				.await
				.unwrap();
			let pod_still_idle = store
				.get_execution_pod(outside, ws, auth2.run_id)
				.await
				.unwrap()
				.unwrap();
			assert_eq!(
				pod_still_idle.state,
				RunPodState::Idle,
				"R6-M1: same-SHA prior checkpoint must not trigger premature Pod release before record.id commits"
			);

			// R5-H2 + R7-H1: G2 edits ONLY a normal file (`g2_edit.txt`, NO `.archiveignore` edit
			// yet!) while Pod 1 is `Idle` on G1 and `node_modules/kept.js` exists ONLY on Pod 1
			// (NOT in `live/G2`!). Committing this Step checkpoint captures Pod 1's unfiltered tree
			// (including `node_modules/kept.js`) into `live/G2` BEFORE releasing Pod 1!
			raw_refuse_files.store(false, Ordering::SeqCst);
			scratch::save(&store, outside, auth2, "g2_edit.txt", b"from-g2".to_vec())
				.await
				.unwrap();
			archive_seen_exec_gens.lock().unwrap().clear();
			let step_merged = store
				.checkpoint(outside, auth2, 3, CheckpointPurpose::Step)
				.await
				.unwrap();
			assert_eq!(
				*archive_seen_exec_gens.lock().unwrap(),
				vec![auth1.generation.get()],
				"R5-H2: checkpoint against prior-gen Idle Pod must read with G1's confirmed binding"
			);
			assert_eq!(
				step_merged.excluded,
				vec!["env/".to_owned(), "node_modules/".to_owned()]
			);
			assert_eq!(
				scratch::read(&store, outside, auth2, "env/input.txt")
					.await
					.unwrap(),
				b"local-env-secret"
			);

			// R5-H1 + R7-H1: Commit merged-dirty Step checkpoint -> Pod 1 transitions to `Releasing`,
			// while BOTH `env/input.txt` (Worker-side excluded) AND `node_modules/kept.js`
			// (Pod-only excluded!) remain intact in `live/G2`!
			let step_merged_commit = step_merged.clone();
			store
				.transact_task(outside, ws, task_id, move |state, now| {
					state.commit_checkpoint(auth2, step_merged_commit.clone(), now)
				})
				.await
				.unwrap();
			let pod_after_merge = store
				.get_execution_pod(outside, ws, auth2.run_id)
				.await
				.unwrap()
				.unwrap();
			assert_eq!(
				pod_after_merge.state,
				RunPodState::Releasing,
				"R5-H1: Pod diverged by merged-dirty Step checkpoint must transition to Releasing"
			);
			assert_eq!(
				scratch::read(&store, outside, auth2, "env/input.txt")
					.await
					.unwrap(),
				b"local-env-secret"
			);
			assert_eq!(
				scratch::read(&store, outside, auth2, "node_modules/kept.js")
					.await
					.unwrap(),
				b"reincluded",
				"R7-H1: Pod-only excluded file must survive Step commit that releases Pod 1"
			);

			// R7-H1 + R5-H3: AFTER Pod 1 is already `Releasing`, G2 edits `.archiveignore` to
			// `!node_modules/` AND saves `after_step.txt`. The Release checkpoint MUST re-include
			// `node_modules/kept.js` from `live/G2`!
			scratch::save(
				&store,
				outside,
				auth2,
				".archiveignore",
				b"!node_modules/\n".to_vec(),
			)
			.await
			.unwrap();
			scratch::save(
				&store,
				outside,
				auth2,
				"after_step.txt",
				b"second-edit".to_vec(),
			)
			.await
			.unwrap();
			let rel2 = store
				.checkpoint(outside, auth2, 4, CheckpointPurpose::Release)
				.await
				.unwrap();
			assert_eq!(rel2.excluded, vec!["env/".to_owned()]);
			let rel2_commit = rel2.clone();
			store
				.transact_task(outside, ws, task_id, move |state, now| {
					state.commit_checkpoint(auth2, rel2_commit.clone(), now)?;
					state.leave(auth2, Leave::Yield, now)?;
					state.note_pod_leave(auth2, PodLeave::Idle)
				})
				.await
				.unwrap();
			assert_eq!(
				store
					.get_execution_pod(outside, ws, auth2.run_id)
					.await
					.unwrap()
					.unwrap()
					.state,
				RunPodState::Releasing
			);

			// REAL execution generation handover to Worker 3 (`auth3`): mounts `rel2` fresh and runs
			// a shell command -> creates Pod 2 (`pod_generation = 2`) seeded with `g2_edit.txt`,
			// `after_step.txt`, and `node_modules/kept.js` (stale Pod 1 is NEVER reused!).
			let auth3 = store
				.transact_task(outside, ws, task_id, move |state, now| {
					state.acquire(
						task_id,
						auth1.run_id,
						"worker-r5-3",
						chrono::Duration::minutes(5),
						now,
					)
				})
				.await
				.unwrap();
			assert!(!store.is_mounted(outside, auth3).await.unwrap());
			assert!(store.verify(outside, auth3, &rel2).await.unwrap());
			let rel2_id = rel2.id;
			store
				.transact_task(outside, ws, task_id, move |state, now| {
					let _ = state.recover_scratch(auth3, Some(rel2_id), 4, now)?;
					Ok(())
				})
				.await
				.unwrap();
			store.mount(outside, auth3, Some(&rel2)).await.unwrap();
			let live3 = scratch::volume(&store, outside, auth3).await.unwrap();
			assert_eq!(fs::read(live3.join("g2_edit.txt")).unwrap(), b"from-g2");
			assert_eq!(
				fs::read(live3.join("after_step.txt")).unwrap(),
				b"second-edit"
			);
			assert_eq!(
				fs::read(live3.join("node_modules/kept.js")).unwrap(),
				b"reincluded"
			);
			assert_eq!(fs::read(live3.join("base.txt")).unwrap(), b"from-pod1");

			*pod_work.lock().unwrap() = pod_work_2.path().to_path_buf();
			*pod_uid.lock().unwrap() = "uid-r5-2".to_owned();
			let host3 = RunHost {
				store: &store,
				auth: auth3,
				judge: false,
			};
			let res3 = run_command(
				&host3,
				outside,
				&runner,
				PodExecution {
					auth: auth3,
					judge: false,
					operation_id: Uuid::new_v4(),
					code: "verify-pod2".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth3.generation),
				},
			)
			.await
			.unwrap();
			assert!(matches!(res3, AgentResult::Done { .. }));
			let pod2 = store
				.get_execution_pod(outside, ws, auth3.run_id)
				.await
				.unwrap()
				.unwrap();
			assert_eq!(pod2.pod_generation.get(), 2);
			assert_eq!(
				fs::read(pod_work_2.path().join("g2_edit.txt")).unwrap(),
				b"from-g2"
			);
			assert_eq!(
				fs::read(pod_work_2.path().join("after_step.txt")).unwrap(),
				b"second-edit"
			);
			assert_eq!(
				fs::read(pod_work_2.path().join("node_modules/kept.js")).unwrap(),
				b"reincluded"
			);
			assert_eq!(
				fs::read(pod_work_2.path().join("base.txt")).unwrap(),
				b"from-pod1"
			);

			// R6-M2: On an unsynced suspended Pod 2 where unfiltered archive read returns permanent
			// `UnsupportedFile`, modifying `.archiveignore` MUST return typed permanent
			// `SaveError::Refused(UnsupportedFile)` (CK26, no 5-minute Release retry!).
			raw_refuse_files.store(true, Ordering::SeqCst);
			let res4 = run_command(
				&host3,
				outside,
				&runner,
				PodExecution {
					auth: auth3,
					judge: false,
					operation_id: Uuid::new_v4(),
					code: "create-fifo-on-pod2".into(),
					cwd: None,
					timeout_seconds: None,
					recovering: false,
					started_in: Some(auth3.generation),
				},
			)
			.await
			.unwrap();
			assert!(matches!(res4, AgentResult::Failed { .. }));
			store
				.pod_idle(outside, auth3, chrono::Duration::minutes(5))
				.await
				.unwrap();
			scratch::save(
				&store,
				outside,
				auth3,
				".archiveignore",
				b"!env/\n".to_vec(),
			)
			.await
			.unwrap();
			let err_rules = store
				.checkpoint(outside, auth3, 5, CheckpointPurpose::Step)
				.await
				.unwrap_err();
			assert!(
				matches!(
					err_rules,
					aidash_harness::recovery::SaveError::Refused(
						aidash_domain::SaveFailureKind::UnsupportedFile { .. }
					)
				),
				"R6-M2: permanent refusal during .archiveignore unfiltered read must stay SaveError::Refused, got {err_rules:?}"
			);
		})
		.await;
		server_task.abort();
	}
}
