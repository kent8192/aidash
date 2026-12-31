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
	ports::{WorkspaceRepository, blob_store::BlobStore},
};
use aidash_domain::{ExecutionGeneration, RunAuthority, ScratchCheckpoint, ScratchSpace};
use aidash_harness::recovery::{Archive, ScratchStorage, Volume};
use async_trait::async_trait;
use blobs::Package;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{
	collections::HashSet,
	fs::{self, File},
	io,
	path::{Path, PathBuf},
	sync::Arc,
};
use uuid::Uuid;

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
	committed: Option<Uuid>,
	now: DateTime<Utc>,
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
				let run = state.admit(auth, now)?;
				Ok(Access {
					space: run.scratch_space(&auth, now)?,
					committed: run.scratch_checkpoint_id,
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
			let committed = access.committed;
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

/// The readable checkpoints of `space` on this disk that are not in `seen`, the newest first. One
/// that was never committed can be among them: it goes through a step that the Run has not finished,
/// so recovery passes over it.
fn unlinked(
	root: &Path,
	space: ScratchSpace,
	seen: &HashSet<Uuid>,
) -> io::Result<Vec<ScratchCheckpoint>> {
	let entries = match fs::read_dir(root.join("manifests")) {
		Ok(entries) => entries,
		Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
		Err(e) => return Err(e),
	};
	let mut found = Vec::new();
	for entry in entries {
		let name = entry?.file_name();
		let Some(id) = name.to_str().and_then(|name| name.parse().ok()) else {
			continue;
		};
		if seen.contains(&id) {
			continue;
		}
		found.extend(
			readable(manifest(root, id))?
				.map(|record| record.checkpoint)
				.filter(|copy| copy.space == space && copy.id == id),
		);
	}
	found.sort_by_key(|copy| {
		std::cmp::Reverse((copy.through_step, copy.execution_generation, copy.saved_at))
	});
	Ok(found)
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
	let mut copies = Vec::new();
	let mut next = access.committed;
	let mut seen = HashSet::new();
	while let Some(id) = next {
		if !seen.insert(id) {
			break;
		}
		let record = readable(manifest(root, id))?
			.filter(|record| record.checkpoint.space == access.space && record.checkpoint.id == id);
		let Some(record) = record else {
			// Nothing here tells any more what came before it.
			for copy in unlinked(root, access.space, &seen)? {
				copies.extend(measured(root, copy)?);
			}
			break;
		};
		next = record.previous;
		copies.extend(measured(root, record.checkpoint)?);
	}
	Ok(Volume::Lost(copies))
}

/// The checkpoints that recovery can still use: the new one, which may never be committed, the
/// committed one and what that falls back to. A Run saves with each step, so what came before has to
/// go. `None` if the committed manifest is not here to tell.
type Kept = Option<Vec<Uuid>>;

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
) -> io::Result<(Manifest, Kept)> {
	if current(root, auth)? != Some(auth.generation) {
		return Err(io::Error::other("Scratch volume unavailable"));
	}
	let volume = live(root, auth.generation);
	let id = Uuid::new_v4();
	let destination = archive(root, id);
	fs::create_dir_all(root.join("archives"))?;
	fs::create_dir(&destination)?;
	let sha256 = tree::measure(&volume, Some(&destination))?;
	let committed = match access.committed {
		Some(id) => readable(manifest(root, id))?,
		None => None,
	};
	let before = committed.as_ref().and_then(|record| record.previous);
	// Most steps change no file. A copy of the same files is no way back from a damaged one, so
	// fall back to the last one that differs.
	let is_unchanged = committed
		.as_ref()
		.is_some_and(|record| record.checkpoint.sha256 == sha256);
	let previous = before.filter(|_| is_unchanged).or(access.committed);
	let kept: Kept = (committed.is_some() || access.committed.is_none()).then(|| {
		[Some(id), access.committed, before]
			.into_iter()
			.flatten()
			.collect()
	});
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
	if let Some(kept) = &kept {
		forget_older(root, kept)?;
	}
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
			if copy.as_ref().map(|c| c.id) != access.committed || current(root, auth)?.is_some() {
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
		let stored = self
			.repository
			.read_workspace(outside, space.workspace_id, move |state, _| {
				let run = state.task(space.task_id)?.run(space.run_id)?;
				if run.scratch_to_delete() != Some(space) {
					return Err(denied());
				}
				blobs::catalogue(state, space)
			})
			.await?;
		let root = self.directory(space);
		disk(outside, move || purge_space(&root, lock)).await?;
		if let Some(blobs) = &self.blobs {
			self.forget(outside, space, &**blobs, stored).await?;
		}
		Ok(())
	}
}

#[cfg(test)]
mod tests;
