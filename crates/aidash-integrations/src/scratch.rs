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
					space: state.admit(auth, now)?.scratch_space(&auth, now)?,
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
		})
	}

	async fn purge(&self, outside: &mut OutsideTx, space: ScratchSpace) -> Result<()> {
		let lock = self.lock(outside, space).await?;
		let ledger = self
			.repository
			.read_workspace(outside, space.workspace_id, move |state, _| {
				let task = state.task(space.task_id)?;
				if task.run(space.run_id)?.scratch_to_delete() != Some(space) {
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
