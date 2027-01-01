//! Durable Run-private Scratch Spaces (ADR 0288). Only the directory returned
//! by volume() may be mounted in a guest. Its parent and the immutable archive
//! tree are host-only and must reside on a filesystem supporting advisory locks.
//!
//! On a stateless Worker Pod that filesystem dies with the Pod. Attach a
//! [`BlobStore`] there: it then holds every checkpoint, and the local root is
//! only the working copy of the current lease.
mod blobs;
mod tree;

use aidash_application::{
	Error, OutsideTx, Result,
	coordination::{CommittedCopy, scratch_fallback},
	ports::{WorkspaceRepository, blob_store::BlobStore},
};
use aidash_domain::{ExecutionGeneration, RunAuthority, ScratchCheckpoint, ScratchSpace};
use aidash_harness::recovery::{Archive, ScratchStorage, Volume};
use async_trait::async_trait;
use blobs::Package;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{
	collections::{HashSet, VecDeque},
	fs::{self, File},
	io,
	path::{Path, PathBuf},
	sync::Arc,
};
use uuid::Uuid;

/// Only report the committed archive, never a pending or failed upload.
pub fn checkpoint_bytes(
	state: &aidash_application::coordination::WorkspaceState,
	space: ScratchSpace,
) -> Result<Option<u64>> {
	let Some(id) = state
		.task(space.task_id)?
		.run(space.run_id)?
		.scratch_checkpoint_id
	else {
		return Ok(None);
	};
	Ok(blobs::catalogue(state, space)?
		.get(&id)
		.map(blobs::Stored::archive_size))
}

pub struct RunScratch<R> {
	repository: Arc<R>,
	root: PathBuf,
	blobs: Option<Arc<dyn BlobStore>>,
}

#[derive(Serialize, Deserialize)]
struct Manifest {
	checkpoint: ScratchCheckpoint,
	// Only link to a checkpoint committed by a fenced Workspace transaction.
	previous: Option<Uuid>,
}

struct Access {
	space: ScratchSpace,
	/// The copies that a fenced Workspace transaction committed, the newest first.
	committed: Vec<CommittedCopy>,
	now: DateTime<Utc>,
}

impl Access {
	fn newest(&self) -> Option<Uuid> {
		self.committed.first().map(|copy| copy.id)
	}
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
	pub fn new(repository: Arc<R>, root: impl Into<PathBuf>) -> Self {
		Self {
			repository,
			root: root.into(),
			blobs: None,
		}
	}

	/// Keep the checkpoints in `blobs` too, for a lease on another Worker Pod.
	pub fn with_blob_store(mut self, blobs: Arc<dyn BlobStore>) -> Self {
		self.blobs = Some(blobs);
		self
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
					committed: state.task(auth.task_id)?.committed_scratch(auth.run_id)?,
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

	/// What this Worker's disk holds, and the checkpoint the Run committed.
	async fn local(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
	) -> Result<(Volume, Option<Uuid>)> {
		self.fenced(outside, auth, move |root, access| {
			let committed = access.newest();
			Ok((inspect_space(root, auth, access)?, committed))
		})
		.await
	}

	/// Bind this directory alone to the Run's Pod. A lease takeover gets a
	/// fresh directory, so writes via a stale mount cannot reach the new one.
	pub async fn volume(&self, outside: &mut OutsideTx, auth: RunAuthority) -> Result<PathBuf> {
		self.fenced(outside, auth, move |root, _| {
			current(root, auth)?
				.filter(|generation| *generation == auth.generation)
				.map(|generation| live(root, generation))
				.ok_or_else(|| io::Error::other("Scratch volume unavailable"))
		})
		.await
	}
}

fn live(root: &Path, generation: ExecutionGeneration) -> PathBuf {
	root.join("live").join(generation.get().to_string())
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

fn install(
	root: &Path,
	auth: RunAuthority,
	source: Option<&Path>,
	expected: Option<&str>,
) -> io::Result<()> {
	let destination = live(root, auth.generation);
	fs::create_dir_all(root.join("live"))?;
	let pending = root.join(format!("mount-{}", Uuid::new_v4()));
	fs::create_dir(&pending)?;
	if let Some(source) = source {
		let digest = tree::measure(source, Some(&pending))?;
		if expected.is_some_and(|expected| expected != digest) {
			fs::remove_dir_all(pending)?;
			return Err(io::Error::other("Scratch archive changed before restore"));
		}
	}
	// An interrupted install can leave an unpublished directory for this generation.
	if destination.try_exists()? {
		fs::remove_dir_all(&destination)?;
	}
	fs::rename(pending, destination)?;
	let marker = root.join("next");
	fs::write(&marker, serde_json::to_vec(&auth.generation)?)?;
	fs::rename(marker, root.join("current"))
}

fn manifest_path(root: &Path, id: Uuid) -> PathBuf {
	root.join("manifests").join(id.to_string())
}

fn manifest(root: &Path, id: Uuid) -> io::Result<Manifest> {
	let bytes = fs::read(manifest_path(root, id))?;
	serde_json::from_slice(&bytes).map_err(Into::into)
}

/// `None` if it is missing or damaged. Another failure of the disk says nothing about the file.
fn readable<T>(found: io::Result<T>) -> io::Result<Option<T>> {
	match found {
		Ok(found) => Ok(Some(found)),
		Err(e)
			if matches!(
				e.kind(),
				io::ErrorKind::NotFound | io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
			) =>
		{
			Ok(None)
		}
		Err(e) => Err(e),
	}
}

/// The checkpoint with the digest that its archive has now. `None` if that cannot be read.
fn measured(
	root: &Path,
	copy: ScratchCheckpoint,
) -> io::Result<Option<(ScratchCheckpoint, String)>> {
	let digest = readable(tree::measure(&archive(root, copy.id), None))?;
	Ok(digest.map(|digest| (copy, digest)))
}

fn archive(root: &Path, id: Uuid) -> PathBuf {
	root.join("archives").join(id.to_string())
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

fn inspect_space(root: &Path, auth: RunAuthority, access: Access) -> io::Result<Volume> {
	if let Some(generation) = current(root, auth)? {
		if generation == auth.generation {
			return Ok(Volume::Present);
		}
		// An earlier lease saved its files with each step. What else is here can come from a step
		// without a receipt, which is taken again and must not find its own traces. A step whose
		// files could not be saved shows as a gap.
		fs::remove_file(root.join("current"))?;
		fs::remove_dir_all(live(root, generation))?;
	}
	// A manifest that no transaction committed can be here too, for the same step as a committed one,
	// and does not tell. So nothing is looked up but what the Run names and what that leads to.
	let mut copies = Vec::new();
	let mut pending: VecDeque<_> = access.committed.iter().map(|copy| copy.id).collect();
	let mut seen = HashSet::new();
	while let Some(id) = pending.pop_front() {
		if !seen.insert(id) {
			continue;
		}
		let record = readable(manifest(root, id))?
			.filter(|record| record.checkpoint.space == access.space && record.checkpoint.id == id);
		if let Some(record) = record {
			pending.extend(record.previous);
			copies.extend(measured(root, record.checkpoint)?);
		}
	}
	Ok(Volume::Lost(copies))
}

/// Remove the local archives and manifests of all other checkpoints.
fn forget_older(root: &Path, kept: &[Uuid]) -> io::Result<()> {
	for directory in ["archives", "manifests"] {
		for entry in fs::read_dir(root.join(directory))? {
			let entry = entry?;
			let name = entry.file_name();
			if kept.iter().any(|id| *name == *id.to_string()) {
				continue;
			}
			if entry.file_type()?.is_dir() {
				fs::remove_dir_all(entry.path())?;
			} else {
				fs::remove_file(entry.path())?;
			}
		}
	}
	Ok(())
}

fn checkpoint_space(
	root: &Path,
	auth: RunAuthority,
	access: Access,
	through_step: u64,
) -> io::Result<(Manifest, Vec<Uuid>)> {
	if current(root, auth)? != Some(auth.generation) {
		return Err(io::Error::other("Scratch volume unavailable"));
	}
	let volume = live(root, auth.generation);
	let id = Uuid::new_v4();
	let destination = archive(root, id);
	fs::create_dir_all(root.join("archives"))?;
	fs::create_dir(&destination)?;
	let sha256 = tree::checkpoint(&volume, &destination).inspect_err(|_| {
		// A rejected save has no manifest and must not consume the next retry's quota.
		let _ = fs::remove_dir_all(&destination);
	})?;
	let previous = scratch_fallback(&access.committed, &sha256).map(|copy| copy.id);
	// After a way back, only the manifest of the committed one names what comes before it.
	let before = match access.newest() {
		Some(id) => readable(manifest(root, id))?.and_then(|record| record.previous),
		None => None,
	};
	// The checkpoints that recovery can still use: the new one, which may never be committed, the
	// committed ones and what those fall back to. A Run saves with each step, so the rest has to go.
	let kept: Vec<_> = std::iter::once(id)
		.chain(access.committed.iter().map(|copy| copy.id))
		.chain(before)
		.collect();
	let manifest = Manifest {
		checkpoint: ScratchCheckpoint {
			id,
			space: access.space,
			execution_generation: auth.generation,
			through_step,
			sha256,
			saved_at: access.now,
		},
		previous,
	};
	fs::create_dir_all(root.join("manifests"))?;
	fs::write(manifest_path(root, id), serde_json::to_vec(&manifest)?)?;
	forget_older(root, &kept)?;
	Ok((manifest, kept))
}

fn purge_space(root: &Path, lock: File) -> io::Result<()> {
	let _guard = lock;
	match fs::remove_dir_all(root) {
		Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
		result => result,
	}
}

#[async_trait]
impl<R: WorkspaceRepository> ScratchStorage for RunScratch<R> {
	async fn inspect(&self, outside: &mut OutsideTx, auth: RunAuthority) -> Result<Volume> {
		let (volume, committed) = self.local(outside, auth).await?;
		let (Some(blobs), Volume::Lost(copies)) = (&self.blobs, &volume) else {
			return Ok(volume);
		};
		let intact = copies
			.iter()
			.find(|(copy, measured)| copy.sha256 == *measured)
			.map(|(copy, _)| copy.id);
		if intact == committed {
			return Ok(volume);
		}
		self.fetch(outside, auth, &**blobs, intact).await?;
		Ok(self.local(outside, auth).await?.0)
	}

	async fn mount(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		copy: Option<&ScratchCheckpoint>,
	) -> Result<()> {
		if let (Some(blobs), Some(copy)) = (&self.blobs, copy) {
			let (root, id) = (self.directory(copy.space), copy.id);
			let saved = disk(outside, move || {
				Ok(manifest_path(&root, id).try_exists()? && archive(&root, id).try_exists()?)
			})
			.await?;
			if !saved {
				self.fetch(outside, auth, &**blobs, None).await?;
			}
		}
		let copy = copy.cloned();
		self.fenced(outside, auth, move |root, access| {
			if copy.as_ref().map(|c| c.id) != access.newest() || current(root, auth)?.is_some() {
				return Err(io::Error::other("Scratch volume or selection changed"));
			}
			match copy {
				None => install(root, auth, None, None),
				Some(copy) => {
					if copy.space != access.space
						|| copy.execution_generation <= ExecutionGeneration::FIRST
						|| copy.execution_generation > auth.generation
						|| manifest(root, copy.id)?.checkpoint != copy
					{
						return Err(io::Error::other("invalid Scratch checkpoint"));
					}
					install(
						root,
						auth,
						Some(&archive(root, copy.id)),
						Some(&copy.sha256),
					)
				}
			}
		})
		.await
	}

	async fn checkpoint(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		through_step: u64,
	) -> Result<Archive> {
		let upload = self.blobs.is_some();
		let (saved, package) = self
			.fenced(outside, auth, move |root, access| {
				let (manifest, kept) = checkpoint_space(root, auth, access, through_step)?;
				let package = upload
					.then(|| Package::of(root, &manifest, kept))
					.transpose()?;
				let ScratchCheckpoint { id, sha256, .. } = manifest.checkpoint;
				Ok((Archive { id, sha256 }, package))
			})
			.await?;
		if let (Some(blobs), Some(package)) = (&self.blobs, package) {
			self.publish(outside, auth, &**blobs, package).await?;
		}
		Ok(saved)
	}

	async fn purge(&self, outside: &mut OutsideTx, space: ScratchSpace) -> Result<()> {
		let lock = self.lock(outside, space).await?;
		let (stored, is_named) = self
			.repository
			.read_workspace(outside, space.workspace_id, move |state, _| {
				let task = state.task(space.task_id)?;
				if task.run(space.run_id)?.scratch_to_delete() != Some(space) {
					return Err(denied());
				}
				let is_named = task.keeps_scratch(space.run_id);
				Ok((blobs::catalogue(state, space)?, is_named))
			})
			.await?;
		let root = self.directory(space);
		disk(outside, move || purge_space(&root, lock)).await?;
		if let Some(blobs) = &self.blobs {
			self.forget(outside, space, &**blobs, stored).await?;
		}
		if is_named {
			self.repository
				.transact(outside, space.workspace_id, move |state, _| {
					state.task_mut(space.task_id)?.forget_scratch(space.run_id);
					Ok(())
				})
				.await?;
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests;
