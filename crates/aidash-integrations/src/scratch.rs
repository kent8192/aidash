//! Durable Run-private Scratch Spaces (ADR 0288, ADR 0295). Only the directory
//! returned by volume() may be mounted in a guest. Its parent is host-only and
//! must reside on a filesystem supporting advisory locks.
//!
//! The [`BlobStore`] holds every checkpoint, because that filesystem dies with a
//! stateless Worker Pod. Locally there is only the working copy of the current
//! lease, and the archives of the last checkpoints as a cache.
mod blobs;

use aidash_application::{
	Error, OutsideTx, Result,
	ports::{WorkspaceRepository, blob_store::BlobStore},
};
use aidash_domain::{
	CheckpointLedger, CheckpointPurpose, CheckpointRecord, ExecutionGeneration, RunAuthority,
	SaveFailureKind, ScratchSpace, StoredArchive,
	agent_plugin::stdio_session::{DATA_DIR, PLUGINS_DIR},
};
use aidash_harness::recovery::{SaveError, ScratchStorage};
use aidash_scratch_archive::{self as archive, ArchiveError, Options, remove_tree};
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::{
	fs::{self, File},
	io::{self, BufWriter, Write},
	path::{Path, PathBuf},
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
};
use uuid::Uuid;

/// RAII guard owning a temporary spool file until published or dropped.
/// Guarantees cancellation or dropped Futures never leave orphan spool files on disk (M7).
#[derive(Debug)]
pub struct SpoolPath {
	path: Option<PathBuf>,
}

impl SpoolPath {
	pub fn new(path: PathBuf) -> Self {
		Self { path: Some(path) }
	}

	pub fn path(&self) -> &Path {
		self.path.as_deref().expect("SpoolPath still armed")
	}

	pub fn disarm(&mut self) -> PathBuf {
		self.path.take().expect("SpoolPath already disarmed")
	}
}

impl Drop for SpoolPath {
	fn drop(&mut self) {
		if let Some(path) = self.path.take() {
			let _ = fs::remove_file(path);
		}
	}
}

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
	fn drop(&mut self) {
		self.0.store(true, Ordering::Relaxed);
	}
}

pub struct RunScratch<R> {
	repository: Arc<R>,
	root: PathBuf,
	blobs: Arc<dyn BlobStore>,
	quota_bytes: u64,
}

struct Access {
	space: ScratchSpace,
	ledger: CheckpointLedger,
	now: DateTime<Utc>,
}

/// What the files looked like when they were saved last, so that a save of unchanged files reads
/// none of them.
#[derive(Serialize, Deserialize)]
struct Saved {
	fingerprint: String,
	sha256: String,
}

/// The files as they were taken. They go into the record of a checkpoint.
struct Captured {
	sha256: String,
	bytes: u64,
	excluded: Vec<String>,
	excluded_more: u32,
	archive: StoredArchive,
	/// Whether storage has the archive already, for the newest checkpoint.
	is_stored: bool,
}

fn denied() -> Error {
	Error::ScratchAccessDenied("Scratch Space or checkpoint does not belong to this Run")
}

async fn disk<T: Send + 'static>(
	outside: &mut OutsideTx,
	op: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T> {
	outside
		.exclusive(async || {
			tokio::task::spawn_blocking(op)
				.await
				.map_err(|error| Error::Port(Box::new(error)))?
				.map_err(|error| Error::Port(Box::new(error)))
		})
		.await
}

impl<R: WorkspaceRepository> RunScratch<R> {
	pub fn new(
		repository: Arc<R>,
		root: impl Into<PathBuf>,
		blobs: Arc<dyn BlobStore>,
		quota_bytes: u64,
	) -> Self {
		Self {
			repository,
			root: root.into(),
			blobs,
			quota_bytes,
		}
	}

	fn directory(&self, space: ScratchSpace) -> PathBuf {
		self.root
			.join(space.workspace_id.to_string())
			.join(space.task_id.to_string())
			.join(space.run_id.to_string())
	}

	async fn access(&self, outside: &mut OutsideTx, auth: RunAuthority) -> Result<Access> {
		self.repository
			.read_workspace(outside, auth.workspace_id, move |state, now| {
				Ok(Access {
					space: state
						.admit_settling(auth, now)?
						.scratch_space_for_settling(&auth)?,
					ledger: state.task(auth.task_id)?.scratch_ledger(auth.run_id)?,
					now,
				})
			})
			.await
	}

	async fn lock(&self, outside: &mut OutsideTx, space: ScratchSpace) -> Result<File> {
		let path = self.directory(space).with_extension("lock");
		disk(outside, move || open_lock(&path)).await
	}

	async fn fenced<T: Send + 'static>(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		work: impl FnOnce(&Path, Access) -> io::Result<T> + Send + 'static,
	) -> Result<T> {
		let space = self.access(outside, auth).await?.space;
		let lock = self.lock(outside, space).await?;
		// Waiting for another Worker must not carry authority across takeover.
		let access = self.access(outside, auth).await?;
		let root = self.directory(space);
		let value = disk(outside, move || {
			// Keep the lock until blocking I/O ends even on task cancellation.
			let _guard = lock;
			work(&root, access)
		})
		.await?;
		self.access(outside, auth).await?;
		Ok(value)
	}

	/// Bind this directory alone to the Run's Pod. A lease takeover gets a
	/// fresh directory, so writes via a stale mount cannot reach the new one.
	pub async fn volume(&self, outside: &mut OutsideTx, auth: RunAuthority) -> Result<PathBuf> {
		self.fenced(outside, auth, move |root, _| mounted(root, auth))
			.await
	}

	/// Return the path of the locally cached gzip archive for `record` (fetching it from
	/// [`BlobStore`] first if needed), so callers can stream it directly into a fresh Execution Pod.
	pub async fn ensure_cached_archive(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		record: &CheckpointRecord,
	) -> Result<Option<PathBuf>> {
		let copy = record.clone();
		let path = self
			.fenced(outside, auth, move |root, _| {
				let path = cached(root, &copy.archive);
				Ok(path.try_exists()?.then_some(path))
			})
			.await?;
		if let Some(path) = path {
			return Ok(Some(path));
		}
		if !self.fetch(outside, auth, record).await? {
			return Ok(None);
		}
		let copy = record.clone();
		self.fenced(outside, auth, move |root, _| {
			let path = cached(root, &copy.archive);
			Ok(path.try_exists()?.then_some(path))
		})
		.await
	}

	/// Prepare a bounded RAII spool path inside the Run's archive cache directory for downloading a
	/// checkpoint archive from an Execution Pod, pruning unreferenced local caches and verifying
	/// free space (`>= quota_bytes`) first. Dropping the returned [`SpoolPath`] removes any partial
	/// file on error or Future cancellation (ADR 0295 M7).
	pub async fn prepare_pod_archive_spool(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
	) -> std::result::Result<SpoolPath, SaveError> {
		let quota_bytes = self.quota_bytes;
		self.fenced(outside, auth, move |root, access| {
			prepare_pod_spool_sync(root, &access, quota_bytes).map(SpoolPath::new)
		})
		.await
		.map_err(SaveError::from)
	}

	/// Prepare an RAII spool path for streaming an unfiltered live sync archive from the Pod.
	pub async fn prepare_pod_sync_spool(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
	) -> Result<SpoolPath> {
		self.fenced(outside, auth, move |root, _| {
			prepare_pod_sync_spool_sync(root)
		})
		.await
	}

	/// Pack the active Worker volume (`live/<gen>`) into an unfiltered RAII gzip tar spool
	/// (preserving `.git`, symlinks, POSIX modes, `node_modules/`, and >64 MiB files while
	/// excluding Worker-private `.aidash/`) for streaming to a fresh Execution Pod (H4, H5).
	/// Returns `Ok(None)` when there are no syncable entries, and preserves typed permanent
	/// archive refusals in [`SaveError::Refused`] (R3-M2).
	pub async fn pack_live_for_pod(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		max_bytes: u64,
	) -> std::result::Result<Option<SpoolPath>, SaveError> {
		let cancel = Arc::new(AtomicBool::new(false));
		let _cancel_on_drop = CancelOnDrop(cancel.clone());
		let packed = self
			.fenced(outside, auth, move |root, _| {
				Ok(pack_live_for_pod_sync(root, auth, max_bytes, cancel))
			})
			.await
			.map_err(SaveError::from)?;
		packed.map_err(refused)
	}

	/// Atomically replace the active Worker mirror (`live/<gen>`) from a verified checkpoint
	/// `record` (or an empty tree when `record` is `None`), preserving `.aidash/` and clearing
	/// the `saved` marker. Used after mid-lease Pod death when a committed `Periodic` checkpoint
	/// is newer than the Worker's local mirror (ADR 0295 R3-H1).
	pub async fn remount_from_checkpoint(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		record: Option<&CheckpointRecord>,
	) -> Result<()> {
		if let Some(copy) = record
			&& !self.verify(outside, auth, copy).await?
		{
			return Err(Error::Conflict("Scratch checkpoint is damaged".into()));
		}
		let copy = record.cloned();
		self.fenced(outside, auth, move |root, _| {
			remount_from_checkpoint_sync(root, auth, copy.as_ref())
		})
		.await
	}

	/// Atomically replace the active Worker mirror (`live/<gen>`) from a verified unfiltered
	/// archive captured from the Execution Pod, preserving `.aidash/` and removing stale files
	/// and symlinks deleted inside the Pod (ADR 0295 H4, H5).
	pub async fn replace_live_from_archive(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		archive: SpoolPath,
		expected_sha256: String,
		max_bytes: u64,
	) -> Result<()> {
		self.fenced(outside, auth, move |root, _| {
			replace_live_from_archive_sync(root, auth, archive, &expected_sha256, max_bytes)
		})
		.await
	}

	/// Verify and publish a gzip tar archive downloaded from an Execution Pod (`POST scratch/archive`),
	/// reusing the exact same ledger staging, eviction, and [`BlobStore`] fencing as local checkpoints.
	/// Ownership of `pending` guarantees cleanup on every error or Future cancellation (M7).
	#[allow(clippy::too_many_arguments)]
	pub async fn publish_pod_archive(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		through_step: u64,
		purpose: CheckpointPurpose,
		pending: SpoolPath,
		downloaded: crate::runner::DownloadedArchive,
	) -> std::result::Result<CheckpointRecord, SaveError> {
		let quota_bytes = self.quota_bytes;
		let cancel = Arc::new(AtomicBool::new(false));
		let _cancel_on_drop = CancelOnDrop(cancel.clone());
		let facts = downloaded.facts;
		if facts.bytes > quota_bytes {
			drop(pending);
			return Err(SaveError::Refused(SaveFailureKind::QuotaExceeded {
				bytes: facts.bytes,
				limit: quota_bytes,
				largest: Vec::new(),
			}));
		}
		let compressed_sha256 = downloaded.compressed_sha256;
		let compressed_bytes = downloaded.compressed_bytes;
		let (captured, access) = self
			.fenced(outside, auth, move |root, access| {
				Ok((
					verify_and_cache_pod_archive(
						root,
						&access,
						pending,
						facts,
						compressed_sha256,
						compressed_bytes,
						quota_bytes,
						cancel,
					),
					access,
				))
			})
			.await?;
		let captured = captured.map_err(refused)?;
		if !captured.is_stored {
			self.publish(outside, auth, &captured.archive, access.ledger.loose())
				.await?;
		}
		Ok(CheckpointRecord {
			id: Uuid::new_v4(),
			purpose,
			through_step,
			generation: auth.generation,
			sha256: captured.sha256,
			bytes: captured.bytes,
			archive: captured.archive,
			saved_at: access.now,
			excluded: captured.excluded,
			excluded_more: captured.excluded_more,
			image_digest: None,
		})
	}

	/// Verify a gzip tar archive downloaded from a suspended Execution Pod, merge any pending
	/// local Agent file edits (`dirty_paths`) from `live/<gen>` on top of it, re-pack under the
	/// standard checkpoint rules (`Options::work(quota_bytes)`), and publish the resulting
	/// canonical archive to [`BlobStore`] (ADR 0295 R4-H2, R5-H3).
	///
	/// When `source_unfiltered` is `true` (e.g. `.archiveignore` itself was modified locally),
	/// `pending` is unpacked with `Options::raw` so re-included files are present before applying
	/// the updated rules; otherwise `facts.excluded` and `facts.excluded_more` from the Pod's
	/// filtered scan are merged into the re-packed checkpoint facts so `rebuild_needed` is intact.
	#[allow(clippy::too_many_arguments)]
	pub async fn publish_pod_archive_merging_dirty(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		through_step: u64,
		purpose: CheckpointPurpose,
		pending: SpoolPath,
		downloaded: crate::runner::DownloadedArchive,
		dirty_paths: std::collections::BTreeSet<String>,
		source_unfiltered: bool,
	) -> std::result::Result<CheckpointRecord, SaveError> {
		let quota_bytes = self.quota_bytes;
		let cancel = Arc::new(AtomicBool::new(false));
		let _cancel_on_drop = CancelOnDrop(cancel.clone());
		let facts = downloaded.facts;
		let (captured, access) = self
			.fenced(outside, auth, move |root, access| {
				Ok((
					merge_dirty_and_cache_pod_archive(
						root,
						auth,
						&access,
						pending,
						facts,
						&dirty_paths,
						source_unfiltered,
						quota_bytes,
						cancel,
					),
					access,
				))
			})
			.await?;
		let captured = captured.map_err(refused)?;
		if !captured.is_stored {
			self.publish(outside, auth, &captured.archive, access.ledger.loose())
				.await?;
		}
		Ok(CheckpointRecord {
			id: Uuid::new_v4(),
			purpose,
			through_step,
			generation: auth.generation,
			sha256: captured.sha256,
			bytes: captured.bytes,
			archive: captured.archive,
			saved_at: access.now,
			excluded: captured.excluded,
			excluded_more: captured.excluded_more,
			image_digest: None,
		})
	}

	/// Overlay a verified cached Pod checkpoint archive into the active Worker mirror (`live/<gen>`),
	/// preserving `.git`, symlinks, and exact POSIX modes without removing excluded directories
	/// (such as `node_modules/`) synced for `file_read`/`file_search` (ADR 0295 CK4, CK5).
	/// Any relative path listed in `skip_paths` is left untouched so pending local Agent edits are
	/// never overwritten by older Pod bytes (R4-H2).
	pub async fn overlay_archive_into_live(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		record: &CheckpointRecord,
		skip_paths: std::collections::BTreeSet<String>,
	) -> Result<()> {
		let copy = record.clone();
		self.fenced(outside, auth, move |root, _| {
			overlay_archive_sync(root, auth, &copy, &skip_paths)
		})
		.await
	}
}

fn prepare_pod_sync_spool_sync(root: &Path) -> io::Result<SpoolPath> {
	let archives = root.join("archives");
	fs::create_dir_all(&archives)?;
	Ok(SpoolPath::new(
		archives.join(format!("pod-sync-{}", Uuid::new_v4())),
	))
}

fn prepare_pod_spool_sync(root: &Path, access: &Access, quota_bytes: u64) -> io::Result<PathBuf> {
	let archives = root.join("archives");
	fs::create_dir_all(&archives)?;
	keep_only(
		&archives,
		access.ledger.records().iter().map(|record| &record.archive),
	)?;
	let space = rustix::fs::statvfs(root).map_err(io::Error::from)?;
	let free = space.f_bavail.saturating_mul(space.f_frsize);
	if free < quota_bytes {
		return Err(io::Error::from(io::ErrorKind::StorageFull));
	}
	Ok(archives.join(format!("pod-pending-{}", Uuid::new_v4())))
}

#[allow(clippy::too_many_arguments)]
fn verify_and_cache_pod_archive(
	root: &Path,
	access: &Access,
	mut pending: SpoolPath,
	facts: aidash_runner_protocol::task::ScratchArchiveFacts,
	compressed_sha256: String,
	compressed_bytes: u64,
	quota_bytes: u64,
	cancel: Arc<AtomicBool>,
) -> std::result::Result<Captured, ArchiveError> {
	let file = File::open(pending.path())?;
	let options = Options::work(quota_bytes).cancel_on(cancel);
	let verified_sha256 = archive::verify(file, &options)?;
	if verified_sha256 != facts.sha256 {
		return Err(
			io::Error::other("Pod archive digest does not match X-Aidash-Archive-Facts").into(),
		);
	}
	let newest = access.ledger.newest();
	let same = newest.filter(|newest| newest.sha256 == facts.sha256);
	let archive = StoredArchive {
		sha256: compressed_sha256,
		size: compressed_bytes,
		generation: ((Uuid::new_v4().as_u128() >> 65) as i64).max(2),
	};
	let archives = root.join("archives");
	fs::create_dir_all(&archives)?;
	if same.is_none() {
		fs::rename(pending.path(), cached(root, &archive))?;
		let _ = pending.disarm();
	}
	Ok(Captured {
		sha256: facts.sha256,
		bytes: facts.bytes,
		excluded: facts.excluded,
		excluded_more: facts.excluded_more,
		is_stored: same.is_some(),
		archive: same.map_or(archive, |newest| newest.archive.clone()),
	})
}

fn has_syncable_entries(volume: &Path) -> io::Result<bool> {
	for entry in fs::read_dir(volume)? {
		let entry = entry?;
		if !entry
			.file_name()
			.to_str()
			.is_some_and(|name| name.eq_ignore_ascii_case(".aidash"))
		{
			return Ok(true);
		}
	}
	Ok(false)
}

fn pack_live_for_pod_sync(
	root: &Path,
	auth: RunAuthority,
	max_bytes: u64,
	cancel: Arc<AtomicBool>,
) -> std::result::Result<Option<SpoolPath>, ArchiveError> {
	let volume = mounted(root, auth)?;
	if !has_syncable_entries(&volume)? {
		return Ok(None);
	}
	let archives = root.join("archives");
	fs::create_dir_all(&archives)?;
	let spool = SpoolPath::new(archives.join(format!("pod-upload-{}", Uuid::new_v4())));
	let options = Options::raw(max_bytes)
		.without([PathBuf::from(".aidash")])
		.cancel_on(cancel);
	let mut file = BufWriter::new(File::create_new(spool.path())?);
	archive::write(&volume, &options, &mut file)?;
	file.flush()?;
	Ok(Some(spool))
}

fn merge_excluded_lists(
	pod_excluded: Vec<String>,
	pod_more: u32,
	repacked_excluded: Vec<String>,
	repacked_more: u32,
) -> (Vec<String>, u32) {
	let mut unique = std::collections::BTreeSet::new();
	unique.extend(pod_excluded);
	unique.extend(repacked_excluded);
	let mut out = Vec::new();
	let mut used_bytes = 0usize;
	let mut overflow = 0u32;
	for name in unique {
		let cost = serde_json::to_string(&name)
			.map_or_else(|_| name.len().saturating_add(2), |s| s.len())
			.saturating_add(1);
		if overflow == 0
			&& out.len() < archive::MAX_EXCLUDED
			&& used_bytes.saturating_add(cost) <= archive::MAX_EXCLUDED_BYTES
		{
			used_bytes += cost;
			out.push(name);
		} else {
			overflow = overflow.saturating_add(1);
		}
	}
	(
		out,
		overflow
			.saturating_add(pod_more)
			.saturating_add(repacked_more),
	)
}

fn optional_symlink_metadata(path: &Path) -> io::Result<Option<fs::Metadata>> {
	match fs::symlink_metadata(path) {
		Ok(meta) => Ok(Some(meta)),
		Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
		Err(err) => Err(err),
	}
}

/// Preserve existing checkpoint-excluded entries (such as `/env/` or `node_modules/`) from
/// `volume` into `temp` without overwriting newer files already placed in `temp` (e.g. from
/// `dirty_paths`) and without resurrecting non-excluded files deleted on the Pod (ADR 0295 CK5, R6-H1).
fn copy_tree_missing(src: &Path, dst: &Path) -> io::Result<()> {
	let meta = fs::symlink_metadata(src)?;
	if meta.file_type().is_symlink() {
		if optional_symlink_metadata(dst)?.is_none() {
			if let Some(parent) = dst.parent() {
				fs::create_dir_all(parent)?;
			}
			#[cfg(unix)]
			{
				let target = fs::read_link(src)?;
				std::os::unix::fs::symlink(target, dst)?;
			}
		}
		return Ok(());
	}
	if meta.is_dir() {
		match optional_symlink_metadata(dst)? {
			None => {
				fs::create_dir_all(dst)?;
				#[cfg(unix)]
				{
					use std::os::unix::fs::PermissionsExt;
					let mode = meta.permissions().mode() & 0o777;
					fs::set_permissions(dst, fs::Permissions::from_mode(mode | 0o700))?;
				}
			}
			Some(existing) if !existing.is_dir() => return Ok(()),
			Some(_) => {}
		}
		for entry in fs::read_dir(src)? {
			let entry = entry?;
			let name = entry.file_name();
			if name
				.to_str()
				.is_some_and(|s| s.eq_ignore_ascii_case(".aidash") || s.starts_with(".writing-"))
			{
				continue;
			}
			copy_tree_missing(&entry.path(), &dst.join(name))?;
		}
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt;
			let mode = meta.permissions().mode() & 0o777;
			fs::set_permissions(dst, fs::Permissions::from_mode(mode))?;
		}
		return Ok(());
	}
	if meta.is_file() && optional_symlink_metadata(dst)?.is_none() {
		if let Some(parent) = dst.parent() {
			fs::create_dir_all(parent)?;
		}
		fs::copy(src, dst)?;
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt;
			let mode = meta.permissions().mode() & 0o777;
			fs::set_permissions(dst, fs::Permissions::from_mode(mode))?;
		}
	}
	Ok(())
}

fn preserve_excluded_from_volume(
	volume: &Path,
	temp: &Path,
	rel: &Path,
	rules: &archive::Rules,
) -> io::Result<()> {
	let dir = if rel.as_os_str().is_empty() {
		volume.to_path_buf()
	} else {
		volume.join(rel)
	};
	for entry in fs::read_dir(&dir)? {
		let entry = entry?;
		let name = entry.file_name();
		if name
			.to_str()
			.is_some_and(|s| s.eq_ignore_ascii_case(".aidash") || s.starts_with(".writing-"))
		{
			continue;
		}
		let child_rel = if rel.as_os_str().is_empty() {
			PathBuf::from(&name)
		} else {
			rel.join(&name)
		};
		let src = entry.path();
		let meta = fs::symlink_metadata(&src)?;
		let is_dir = meta.is_dir() && !meta.file_type().is_symlink();
		let dst = temp.join(&child_rel);
		if rules.excludes(&child_rel, is_dir) {
			copy_tree_missing(&src, &dst)?;
		} else if is_dir
			&& optional_symlink_metadata(&dst)?
				.is_some_and(|m| m.is_dir() && !m.file_type().is_symlink())
		{
			preserve_excluded_from_volume(volume, temp, &child_rel, rules)?;
		}
	}
	Ok(())
}

#[allow(clippy::too_many_arguments)]
fn merge_dirty_and_cache_pod_archive(
	root: &Path,
	auth: RunAuthority,
	access: &Access,
	pending: SpoolPath,
	facts: aidash_runner_protocol::task::ScratchArchiveFacts,
	dirty_paths: &std::collections::BTreeSet<String>,
	source_unfiltered: bool,
	quota_bytes: u64,
	cancel: Arc<AtomicBool>,
) -> std::result::Result<Captured, ArchiveError> {
	let volume = mounted(root, auth)?;
	let temp = root.join(format!("merge-{}", Uuid::new_v4()));
	fs::create_dir(&temp)?;
	let mut preserve_temp = false;
	let result = (|| -> std::result::Result<Captured, ArchiveError> {
		let file = File::open(pending.path())?;
		let unpack_limit = facts.bytes.max(quota_bytes);
		let unpack_opts = if source_unfiltered {
			Options::raw(unpack_limit).cancel_on(cancel.clone())
		} else {
			Options::work(unpack_limit).cancel_on(cancel.clone())
		};
		let verified = archive::read(file, &temp, &unpack_opts)?;
		if verified != facts.sha256 {
			return Err(io::Error::other(
				"Pod archive digest does not match X-Aidash-Archive-Facts",
			)
			.into());
		}
		// Copy pending Agent edits from `live/<gen>` over the unpacked Pod checkpoint tree.
		// R6-H3: Never silently skip I/O errors when reading dirty edits; only `NotFound` may skip.
		for rel in dirty_paths {
			if rel.is_empty()
				|| rel.starts_with('/')
				|| rel
					.split('/')
					.any(|seg| seg.is_empty() || seg == "." || seg == "..")
				|| rel
					.split('/')
					.next()
					.is_some_and(|first| first.eq_ignore_ascii_case(".aidash"))
			{
				continue;
			}
			let src = volume.join(rel);
			let meta = match fs::symlink_metadata(&src) {
				Ok(meta) => meta,
				Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
				Err(err) => return Err(err.into()),
			};
			if !meta.is_file() {
				return Err(ArchiveError::UnsupportedFile { path: rel.clone() });
			}
			let dst = temp.join(rel);
			if let Some(parent) = dst.parent() {
				fs::create_dir_all(parent)?;
			}
			if let Some(existing) = optional_symlink_metadata(&dst)? {
				if existing.is_dir() && !existing.file_type().is_symlink() {
					remove(&dst)?;
				} else {
					fs::remove_file(&dst)?;
				}
			}
			fs::copy(&src, &dst)?;
			#[cfg(unix)]
			{
				use std::os::unix::fs::PermissionsExt;
				let mode = meta.permissions().mode() & 0o777;
				fs::set_permissions(&dst, fs::Permissions::from_mode(mode))?;
			}
		}
		let archives = root.join("archives");
		fs::create_dir_all(&archives)?;
		let merged_spool = SpoolPath::new(archives.join(format!("pod-merged-{}", Uuid::new_v4())));
		let mut output = Measured {
			output: BufWriter::new(File::create_new(merged_spool.path())?),
			hash: Sha256::new(),
			size: 0,
		};
		let options = Options::work(quota_bytes)
			.without([DATA_DIR, PLUGINS_DIR].map(PathBuf::from))
			.cancel_on(cancel);
		let written = archive::write(&temp, &options, &mut output)?;
		let archive = StoredArchive {
			sha256: format!("{:x}", output.hash.finalize()),
			size: output.size,
			generation: ((Uuid::new_v4().as_u128() >> 65) as i64).max(2),
		};
		drop(output.output);
		let newest = access.ledger.newest();
		let same = newest.filter(|newest| newest.sha256 == written.sha256);
		let mut merged_spool = merged_spool;
		if same.is_none() {
			fs::rename(merged_spool.path(), cached(root, &archive))?;
			let _ = merged_spool.disarm();
		}
		// R6-H1 & R6-H2: Atomically publish `temp` (which still holds ALL unfiltered `dirty_paths`
		// such as `env/input.txt`, plus any existing checkpoint-excluded entries from `volume`
		// when `!source_unfiltered`, without resurrecting Pod-deleted non-excluded files) into
		// `live/<gen>`. Propagate any mirror-sync failure so the save never succeeds or releases
		// the Pod with a stale local mirror!
		if !source_unfiltered {
			let rules = archive::Rules::load(|name| File::open(temp.join(name)))?;
			preserve_excluded_from_volume(&volume, &temp, Path::new(""), &rules)?;
		}
		swap_live_dir(root, &volume, &temp).map_err(|failure| {
			preserve_temp = failure.preserve_temp;
			ArchiveError::Io(failure.error)
		})?;
		let (excluded, excluded_more) = if source_unfiltered {
			(written.excluded, written.excluded_more)
		} else {
			merge_excluded_lists(
				facts.excluded,
				facts.excluded_more,
				written.excluded,
				written.excluded_more,
			)
		};
		Ok(Captured {
			sha256: written.sha256,
			bytes: written.bytes,
			excluded,
			excluded_more,
			is_stored: same.is_some(),
			archive: same.map_or(archive, |newest| newest.archive.clone()),
		})
	})();
	if !preserve_temp && temp.exists() {
		let _ = remove(&temp);
	}
	drop(pending);
	result
}

#[derive(Debug)]
struct SwapFailure {
	error: io::Error,
	/// `true` when `.aidash/` was moved into `temp` and could not be moved back during rollback,
	/// so the caller MUST preserve `temp` on disk instead of deleting it (ADR 0295 R5-M3).
	preserve_temp: bool,
}

/// Atomically publish `temp` in place of `dest` while preserving Worker-private `.aidash/`
/// and never deleting `dest` until `temp` is live (ADR 0295 R4-M3, R5-M3).
///
/// Moves `dest` aside to a sibling backup first (keeping `.aidash/` inside `backup`), moves
/// `backup/.aidash` into `temp/.aidash`, publishes `temp -> dest`, and only deletes `backup`
/// on success. On publish failure, moves `temp/.aidash` back to `backup/.aidash` before
/// restoring `backup -> dest`; if restoring `.aidash/` itself fails, sets `preserve_temp: true`
/// so cleanup never removes the directory still holding `.aidash/`.
fn swap_live_dir(root: &Path, dest: &Path, temp: &Path) -> std::result::Result<(), SwapFailure> {
	swap_live_dir_with(
		root,
		dest,
		temp,
		|path| optional_symlink_metadata(path).map(|m| m.is_some()),
		|from, to| fs::rename(from, to),
		|from, to| fs::rename(from, to),
	)
}

fn swap_live_dir_with<C, F, R>(
	root: &Path,
	dest: &Path,
	temp: &Path,
	backup_aidash_exists: C,
	publish: F,
	restore_aidash: R,
) -> std::result::Result<(), SwapFailure>
where
	C: FnOnce(&Path) -> io::Result<bool>,
	F: FnOnce(&Path, &Path) -> io::Result<()>,
	R: FnOnce(&Path, &Path) -> io::Result<()>,
{
	let pod_aidash = temp.join(".aidash");
	match optional_symlink_metadata(&pod_aidash) {
		Ok(Some(meta)) => {
			let res = if meta.is_dir() && !meta.file_type().is_symlink() {
				remove(&pod_aidash)
			} else {
				fs::remove_file(&pod_aidash)
			};
			if let Err(error) = res {
				return Err(SwapFailure {
					error,
					preserve_temp: false,
				});
			}
		}
		Ok(None) => {}
		Err(error) => {
			return Err(SwapFailure {
				error,
				preserve_temp: false,
			});
		}
	}
	let backup = root.join(format!("backup-{}", Uuid::new_v4()));
	if let Err(error) = fs::rename(dest, &backup) {
		return Err(SwapFailure {
			error,
			preserve_temp: false,
		});
	}
	let backup_aidash = backup.join(".aidash");
	// R7-M1: Only `NotFound` means `.aidash/` is absent; any I/O error inspecting `backup/.aidash`
	// MUST roll back `backup -> dest` and abort so `.aidash/` is never destroyed with `backup`.
	let has_aidash = match backup_aidash_exists(&backup_aidash) {
		Ok(exists) => exists,
		Err(error) => {
			let _ = fs::rename(&backup, dest);
			return Err(SwapFailure {
				error,
				preserve_temp: false,
			});
		}
	};
	let moved_aidash = if has_aidash {
		if let Err(error) = fs::rename(&backup_aidash, &pod_aidash) {
			// `.aidash/` never left `backup`; restore `backup -> dest` cleanly.
			let _ = fs::rename(&backup, dest);
			return Err(SwapFailure {
				error,
				preserve_temp: false,
			});
		}
		true
	} else {
		false
	};
	if let Err(error) = publish(temp, dest) {
		if moved_aidash && restore_aidash(&pod_aidash, &backup_aidash).is_err() {
			// `.aidash/` is still inside `temp/.aidash` while `backup` holds the rest of `dest`:
			// preserve BOTH `temp` and `backup` so cleanup cannot destroy Worker metadata.
			return Err(SwapFailure {
				error,
				preserve_temp: true,
			});
		}
		let _ = fs::rename(&backup, dest);
		return Err(SwapFailure {
			error,
			preserve_temp: false,
		});
	}
	let _ = remove(&backup);
	let _ = fs::remove_file(root.join("saved"));
	Ok(())
}

fn remount_from_checkpoint_sync(
	root: &Path,
	auth: RunAuthority,
	record: Option<&CheckpointRecord>,
) -> io::Result<()> {
	let Some(generation) = current(root, auth)? else {
		return Err(io::Error::other("Scratch volume unavailable"));
	};
	if generation != auth.generation {
		return Err(io::Error::other("Scratch volume generation changed"));
	}
	let dest = live(root, auth.generation);
	let temp = root.join(format!("remount-{}", Uuid::new_v4()));
	fs::create_dir(&temp)?;
	let mut preserve_temp = false;
	let result = (|| -> io::Result<()> {
		if let Some(record) = record {
			let file = File::open(cached(root, &record.archive))?;
			let digest = archive::read(file, &temp, &reading(record))?;
			if digest != record.sha256 {
				return Err(io::Error::other(
					"Scratch checkpoint changed before remount",
				));
			}
		}
		swap_live_dir(root, &dest, &temp).map_err(|failure| {
			preserve_temp = failure.preserve_temp;
			failure.error
		})
	})();
	if !preserve_temp && temp.exists() {
		let _ = remove(&temp);
	}
	result
}

fn replace_live_from_archive_sync(
	root: &Path,
	auth: RunAuthority,
	archive: SpoolPath,
	expected_sha256: &str,
	max_bytes: u64,
) -> io::Result<()> {
	let Some(generation) = current(root, auth)? else {
		return Err(io::Error::other("Scratch volume unavailable"));
	};
	if generation != auth.generation {
		return Err(io::Error::other("Scratch volume generation changed"));
	}
	let dest = live(root, auth.generation);
	let temp = root.join(format!("sync-{}", Uuid::new_v4()));
	fs::create_dir(&temp)?;
	let mut preserve_temp = false;
	let result = (|| -> io::Result<()> {
		let file = File::open(archive.path())?;
		let digest = archive::read(file, &temp, &Options::raw(max_bytes))?;
		if digest != expected_sha256 {
			return Err(io::Error::other(
				"Pod sync archive digest does not match X-Aidash-Archive-Facts",
			));
		}
		swap_live_dir(root, &dest, &temp).map_err(|failure| {
			preserve_temp = failure.preserve_temp;
			failure.error
		})
	})();
	if !preserve_temp && temp.exists() {
		let _ = remove(&temp);
	}
	drop(archive);
	result
}

fn overlay_archive_sync(
	root: &Path,
	auth: RunAuthority,
	copy: &CheckpointRecord,
	skip_paths: &std::collections::BTreeSet<String>,
) -> io::Result<()> {
	let Some(generation) = current(root, auth)? else {
		return Ok(());
	};
	if generation != auth.generation {
		return Ok(());
	}
	let archive_path = cached(root, &copy.archive);
	if !archive_path.try_exists()? {
		return Ok(());
	}
	let temp = root.join(format!("overlay-{}", Uuid::new_v4()));
	fs::create_dir(&temp)?;
	let result = (|| -> io::Result<()> {
		let file = File::open(&archive_path)?;
		let digest = archive::read(file, &temp, &reading(copy))?;
		if digest != copy.sha256 {
			return Err(io::Error::other(
				"cached Pod archive digest changed during overlay",
			));
		}
		let dest = live(root, auth.generation);
		let mut dir_modes = Vec::new();
		merge_tree(&temp, &dest, "", skip_paths, &mut dir_modes)?;
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt;
			for (dir, mode) in dir_modes.into_iter().rev() {
				let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(mode));
			}
		}
		Ok(())
	})();
	let _ = remove(&temp);
	result
}

fn merge_tree(
	src: &Path,
	dst: &Path,
	prefix: &str,
	skip_paths: &std::collections::BTreeSet<String>,
	dir_modes: &mut Vec<(PathBuf, u32)>,
) -> io::Result<()> {
	#[cfg(unix)]
	use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
	fs::create_dir_all(dst)?;
	for entry in fs::read_dir(src)? {
		let entry = entry?;
		let name = entry.file_name();
		let rel = match name.to_str() {
			Some(part) if prefix.is_empty() => part.to_owned(),
			Some(part) => format!("{prefix}/{part}"),
			None => String::new(),
		};
		if !rel.is_empty() && skip_paths.contains(&rel) {
			continue;
		}
		let from = entry.path();
		let to = dst.join(&name);
		let meta = fs::symlink_metadata(&from)?;
		if meta.file_type().is_symlink() {
			#[cfg(unix)]
			{
				let target = fs::read_link(&from)?;
				if let Some(existing) = optional_symlink_metadata(&to)? {
					if existing.is_dir() && !existing.file_type().is_symlink() {
						remove(&to)?;
					} else {
						fs::remove_file(&to)?;
					}
				}
				symlink(&target, &to)?;
			}
		} else if meta.is_dir() {
			if let Some(existing) = optional_symlink_metadata(&to)?
				&& !existing.is_dir()
			{
				fs::remove_file(&to)?;
			}
			fs::create_dir_all(&to)?;
			#[cfg(unix)]
			{
				let mode = meta.mode() & 0o777;
				// Ensure writable while descending into children.
				let _ = fs::set_permissions(&to, fs::Permissions::from_mode(mode | 0o700));
				dir_modes.push((to.clone(), mode));
			}
			merge_tree(&from, &to, &rel, skip_paths, dir_modes)?;
		} else if meta.is_file() {
			if let Some(existing) = optional_symlink_metadata(&to)? {
				if existing.is_dir() && !existing.file_type().is_symlink() {
					remove(&to)?;
				} else if existing.file_type().is_symlink() {
					fs::remove_file(&to)?;
				}
			}
			fs::rename(&from, &to).or_else(|_| {
				fs::copy(&from, &to)?;
				Ok::<_, io::Error>(())
			})?;
			#[cfg(unix)]
			{
				let mode = meta.mode() & 0o777;
				let _ = fs::set_permissions(&to, fs::Permissions::from_mode(mode));
			}
		}
	}
	Ok(())
}

fn live(root: &Path, generation: ExecutionGeneration) -> PathBuf {
	root.join("live").join(generation.get().to_string())
}

/// Where the archive of a checkpoint is cached. Its content names it.
fn cached(root: &Path, archive: &StoredArchive) -> PathBuf {
	root.join("archives").join(&archive.sha256)
}

// Never discover an older lease's leftover volume by scanning the filesystem.
fn current(root: &Path, auth: RunAuthority) -> io::Result<Option<ExecutionGeneration>> {
	let generation: ExecutionGeneration = match fs::read(root.join("current")) {
		Ok(bytes) => serde_json::from_slice(&bytes)?,
		Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
		Err(e) => return Err(e),
	};
	if generation > auth.generation || generation == ExecutionGeneration::FIRST {
		return Err(io::Error::other("invalid Scratch generation"));
	}
	Ok(live(root, generation).try_exists()?.then_some(generation))
}

fn mounted(root: &Path, auth: RunAuthority) -> io::Result<PathBuf> {
	current(root, auth)?
		.filter(|generation| *generation == auth.generation)
		.map(|generation| live(root, generation))
		.ok_or_else(|| io::Error::other("Scratch volume unavailable"))
}

fn remove(path: &Path) -> io::Result<()> {
	match remove_tree(path) {
		Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
		removed => removed,
	}
}

fn replace(path: &Path, content: &[u8]) -> io::Result<()> {
	let next = path.with_extension("next");
	fs::write(&next, content)?;
	fs::rename(next, path)
}

fn open_lock(path: &Path) -> io::Result<File> {
	fs::create_dir_all(path.parent().expect("Run directory has a parent"))?;
	let lock = File::options()
		.create(true)
		.truncate(false)
		.read(true)
		.write(true)
		.open(path)?;
	lock.lock()?;
	Ok(lock)
}

/// An earlier lease saved its files with each step. What else is here can come from a step without
/// a receipt, which is taken again and must not find its own traces. A step whose files could not
/// be saved shows as a gap.
fn discard_earlier(root: &Path, auth: RunAuthority) -> io::Result<bool> {
	match current(root, auth)? {
		Some(generation) if generation == auth.generation => Ok(true),
		Some(generation) => {
			fs::remove_file(root.join("current"))?;
			remove(&live(root, generation))?;
			Ok(false)
		}
		None => Ok(false),
	}
}

fn install(root: &Path, auth: RunAuthority, record: Option<&CheckpointRecord>) -> io::Result<()> {
	let destination = live(root, auth.generation);
	fs::create_dir_all(root.join("live"))?;
	let pending = root.join(format!("mount-{}", Uuid::new_v4()));
	fs::create_dir(&pending)?;
	if let Some(record) = record {
		let unpacked = File::open(cached(root, &record.archive))
			.and_then(|file| archive::read(file, &pending, &reading(record)));
		if !matches!(&unpacked, Ok(digest) if *digest == record.sha256) {
			remove(&pending)?;
			return Err(unpacked.err().unwrap_or_else(|| {
				io::Error::other("Scratch checkpoint changed before the restore")
			}));
		}
	}
	// An interrupted install can leave an unpublished directory for this generation.
	remove(&destination)?;
	fs::rename(pending, destination)?;
	replace(
		&root.join("current"),
		&serde_json::to_vec(&auth.generation)?,
	)
}

/// A checkpoint stays readable if the Deployment lowers its quota later.
fn reading(record: &CheckpointRecord) -> Options {
	Options::work(record.bytes)
}

/// Passes an archive on and measures the stored object.
struct Measured<W> {
	output: W,
	hash: Sha256,
	size: u64,
}

impl<W: Write> Write for Measured<W> {
	fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
		let count = self.output.write(bytes)?;
		self.hash.update(&bytes[..count]);
		self.size += count as u64;
		Ok(count)
	}

	fn flush(&mut self) -> io::Result<()> {
		self.output.flush()
	}
}

fn capture(
	root: &Path,
	auth: RunAuthority,
	access: &Access,
	quota_bytes: u64,
	cancel: Arc<AtomicBool>,
) -> std::result::Result<Captured, ArchiveError> {
	let volume = mounted(root, auth)?;
	let options = Options::work(quota_bytes)
		.without([DATA_DIR, PLUGINS_DIR].map(PathBuf::from))
		.cancel_on(cancel);
	let newest = access.ledger.newest();
	let note = root.join("saved");
	let seen = archive::fingerprint(&volume, &options)?;
	let saved: Option<Saved> = fs::read(&note)
		.ok()
		.and_then(|bytes| serde_json::from_slice(&bytes).ok());
	if let (Some(saved), Some(newest)) = (saved, newest)
		&& seen.bytes <= quota_bytes
		&& saved.fingerprint == seen.digest
		&& saved.sha256 == newest.sha256
	{
		return Ok(Captured {
			sha256: saved.sha256,
			bytes: seen.bytes,
			excluded: seen.excluded,
			excluded_more: seen.excluded_more,
			archive: newest.archive.clone(),
			is_stored: true,
		});
	}
	let archives = root.join("archives");
	fs::create_dir_all(&archives)?;
	// What no recovery can ask for makes room. A save that died can have left some of it.
	keep_only(
		&archives,
		access.ledger.records().iter().map(|record| &record.archive),
	)?;
	if seen.bytes <= quota_bytes {
		let space = rustix::fs::statvfs(root).map_err(io::Error::from)?;
		let free = space.f_bavail.saturating_mul(space.f_frsize);
		if free < quota_bytes {
			return Err(io::Error::from(io::ErrorKind::StorageFull).into());
		}
	}
	let pending = archives.join(format!("pending-{}", Uuid::new_v4()));
	let mut output = Measured {
		output: BufWriter::new(File::create_new(&pending)?),
		hash: Sha256::new(),
		size: 0,
	};
	let written = archive::write(&volume, &options, &mut output).inspect_err(|_| {
		// A rejected save must not take the space of the next one.
		let _ = fs::remove_file(&pending);
	})?;
	let archive = StoredArchive {
		sha256: format!("{:x}", output.hash.finalize()),
		size: output.size,
		generation: ((Uuid::new_v4().as_u128() >> 65) as i64).max(2),
	};
	drop(output.output);
	let state = Saved {
		fingerprint: written.fingerprint,
		sha256: written.sha256.clone(),
	};
	replace(&note, &serde_json::to_vec(&state).map_err(io::Error::from)?)?;
	let same = newest.filter(|newest| newest.sha256 == written.sha256);
	if same.is_some() {
		fs::remove_file(pending)?;
	} else {
		fs::rename(pending, cached(root, &archive))?;
	}
	Ok(Captured {
		sha256: written.sha256,
		bytes: written.bytes,
		excluded: written.excluded,
		excluded_more: written.excluded_more,
		is_stored: same.is_some(),
		archive: same.map_or(archive, |newest| newest.archive.clone()),
	})
}

/// Remove the cached archives that no recovery can ask for.
fn keep_only<'a>(archives: &Path, kept: impl Iterator<Item = &'a StoredArchive>) -> io::Result<()> {
	let kept: Vec<_> = kept.map(|archive| archive.sha256.as_str()).collect();
	for entry in fs::read_dir(archives)? {
		let entry = entry?;
		if !kept.iter().any(|name| *entry.file_name() == **name) {
			fs::remove_file(entry.path())?;
		}
	}
	Ok(())
}

fn refused(error: ArchiveError) -> SaveError {
	SaveError::Refused(match error {
		ArchiveError::InvalidRules { line } => SaveFailureKind::InvalidRules { line },
		ArchiveError::QuotaExceeded {
			bytes,
			limit,
			largest,
		} => SaveFailureKind::QuotaExceeded {
			bytes,
			limit,
			largest,
		},
		ArchiveError::TooManyFiles { limit } => SaveFailureKind::TooManyFiles { limit },
		ArchiveError::UnsupportedFile { path } => SaveFailureKind::UnsupportedFile { path },
		ArchiveError::Unstable => SaveFailureKind::Unstable,
		ArchiveError::Cancelled => SaveFailureKind::Storage,
		ArchiveError::Io(error) => return Error::Port(Box::new(error)).into(),
	})
}

fn is_cached_intact(root: &Path, record: &CheckpointRecord) -> bool {
	// Whatever is wrong with the cache, storage has the original.
	let found = File::open(cached(root, &record.archive))
		.and_then(|file| archive::verify(file, &reading(record)));
	found.is_ok_and(|digest| digest == record.sha256)
}

#[async_trait]
impl<R: WorkspaceRepository> ScratchStorage for RunScratch<R> {
	async fn is_mounted(&self, outside: &mut OutsideTx, auth: RunAuthority) -> Result<bool> {
		self.fenced(outside, auth, move |root, _| discard_earlier(root, auth))
			.await
	}

	async fn verify(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		record: &CheckpointRecord,
	) -> Result<bool> {
		let copy = record.clone();
		let is_cached = self
			.fenced(outside, auth, move |root, _| {
				Ok(is_cached_intact(root, &copy))
			})
			.await?;
		if is_cached {
			return Ok(true);
		}
		self.fetch(outside, auth, record).await
	}

	async fn mount(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		record: Option<&CheckpointRecord>,
	) -> Result<()> {
		let record = record.cloned();
		if let Some(copy) = record.clone() {
			let is_cached = self
				.fenced(outside, auth, move |root, _| {
					cached(root, &copy.archive).try_exists()
				})
				.await?;
			// The bytes are measured as they are unpacked.
			if !is_cached
				&& !self
					.fetch(outside, auth, record.as_ref().expect("a copy of it"))
					.await?
			{
				return Err(Error::Conflict("Scratch checkpoint is damaged".into()));
			}
		}
		self.fenced(outside, auth, move |root, access| {
			let selected = access.ledger.newest().map(|newest| newest.id);
			if record.as_ref().map(|record| record.id) != selected || current(root, auth)?.is_some()
			{
				return Err(io::Error::other("Scratch volume or selection changed"));
			}
			install(root, auth, record.as_ref())
		})
		.await
	}

	async fn checkpoint(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		through_step: u64,
		purpose: CheckpointPurpose,
	) -> std::result::Result<CheckpointRecord, SaveError> {
		let quota_bytes = self.quota_bytes;
		let cancel = Arc::new(AtomicBool::new(false));
		let _cancel_on_drop = CancelOnDrop(cancel.clone());
		let (captured, access) = self
			.fenced(outside, auth, move |root, access| {
				Ok((capture(root, auth, &access, quota_bytes, cancel), access))
			})
			.await?;
		let captured = captured.map_err(refused)?;
		if !captured.is_stored {
			self.publish(outside, auth, &captured.archive, access.ledger.loose())
				.await?;
		}
		Ok(CheckpointRecord {
			id: Uuid::new_v4(),
			purpose,
			through_step,
			generation: auth.generation,
			sha256: captured.sha256,
			bytes: captured.bytes,
			archive: captured.archive,
			saved_at: access.now,
			excluded: captured.excluded,
			excluded_more: captured.excluded_more,
			image_digest: None,
		})
	}

	async fn purge(&self, outside: &mut OutsideTx, space: ScratchSpace) -> Result<()> {
		let lock = self.lock(outside, space).await?;
		let ledger = self
			.repository
			.read_workspace(outside, space.workspace_id, move |state, now| {
				let task = state.task(space.task_id)?;
				if task.scratch_to_delete(space.run_id, now) != Some(space) {
					return Err(denied());
				}
				task.scratch_ledger(space.run_id)
			})
			.await?;
		let root = self.directory(space);
		disk(outside, move || {
			let _guard = lock;
			remove(&root)
		})
		.await?;
		self.forget(outside, space, &ledger).await
	}
}

#[cfg(test)]
mod tests;
