//! Durable Run-private Scratch Spaces (ADR 0285). Only the directory returned
//! by volume() may be mounted in a guest. Its parent and the immutable archive
//! tree are host-only and must reside on a filesystem supporting advisory locks.
mod tree;

use aidash_application::{Error, OutsideTx, Result, ports::WorkspaceRepository};
use aidash_domain::{ExecutionGeneration, RunAuthority, ScratchCheckpoint, ScratchSpace};
use aidash_harness::recovery::{Archive, ScratchStorage, Volume};
use async_trait::async_trait;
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
			.transact(outside, auth.workspace_id, move |state, now| {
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

	/// Bind this directory alone to the Run's Pod. A lease takeover gets a
	/// fresh directory, so writes via a stale mount cannot reach the new one.
	pub async fn volume(&self, outside: &mut OutsideTx, auth: RunAuthority) -> Result<PathBuf> {
		self.fenced(outside, auth, move |root, _| {
			current(root, auth)?
				.filter(|p| *p == live(root, auth))
				.ok_or_else(|| io::Error::other("Scratch volume unavailable"))
		})
		.await
	}
}

fn live(root: &Path, auth: RunAuthority) -> PathBuf {
	root.join("live").join(auth.generation.get().to_string())
}

// Never discover an older lease's leftover volume by scanning the filesystem.
fn current(root: &Path, auth: RunAuthority) -> io::Result<Option<PathBuf>> {
	let generation: ExecutionGeneration = match fs::read(root.join("current")) {
		Ok(bytes) => serde_json::from_slice(&bytes)?,
		Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
		Err(e) => return Err(e),
	};
	if generation > auth.generation || generation == ExecutionGeneration::FIRST {
		return Err(io::Error::other("invalid Scratch generation"));
	}
	let path = root.join("live").join(generation.get().to_string());
	Ok(path.try_exists()?.then_some(path))
}

fn install(
	root: &Path,
	auth: RunAuthority,
	source: Option<&Path>,
	expected: Option<&str>,
) -> io::Result<()> {
	let destination = live(root, auth);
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

fn manifest(root: &Path, id: Uuid) -> io::Result<Manifest> {
	let bytes = fs::read(root.join("manifests").join(id.to_string()))?;
	serde_json::from_slice(&bytes).map_err(Into::into)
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
	if let Some(volume) = current(root, auth)? {
		if volume != live(root, auth) {
			install(root, auth, Some(&volume), None)?;
			fs::remove_dir_all(volume)?;
		}
		return Ok(Volume::Present);
	}
	let mut copies = Vec::new();
	let mut next = access.committed;
	let mut seen = HashSet::new();
	while let Some(id) = next {
		if !seen.insert(id) {
			break;
		}
		let record = match manifest(root, id) {
			Ok(record) => record,
			Err(e)
				if matches!(
					e.kind(),
					io::ErrorKind::NotFound
						| io::ErrorKind::InvalidData
						| io::ErrorKind::UnexpectedEof
				) =>
			{
				break;
			}
			Err(e) => return Err(e),
		};
		let copy = record.checkpoint;
		if copy.space != access.space || copy.id != id {
			break;
		}
		next = record.previous;
		match tree::measure(&archive(root, id), None) {
			Ok(digest) => copies.push((copy, digest)),
			Err(e)
				if matches!(
					e.kind(),
					io::ErrorKind::NotFound | io::ErrorKind::InvalidData
				) =>
			{
				continue;
			}
			Err(e) => return Err(e),
		}
	}
	Ok(Volume::Lost(copies))
}

fn checkpoint_space(
	root: &Path,
	auth: RunAuthority,
	access: Access,
	through_step: u64,
) -> io::Result<Archive> {
	let volume = live(root, auth);
	if current(root, auth)?.as_ref() != Some(&volume) {
		return Err(io::Error::other("Scratch volume unavailable"));
	}
	let id = Uuid::new_v4();
	let destination = archive(root, id);
	fs::create_dir_all(root.join("archives"))?;
	fs::create_dir(&destination)?;
	let sha256 = tree::measure(&volume, Some(&destination))?;
	let manifest = Manifest {
		checkpoint: ScratchCheckpoint {
			id,
			space: access.space,
			execution_generation: auth.generation,
			through_step,
			sha256: sha256.clone(),
			saved_at: access.now,
		},
		previous: access.committed,
	};
	fs::create_dir_all(root.join("manifests"))?;
	fs::write(
		root.join("manifests").join(id.to_string()),
		serde_json::to_vec(&manifest)?,
	)?;
	Ok(Archive { id, sha256 })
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
		self.fenced(outside, auth, move |root, access| {
			inspect_space(root, auth, access)
		})
		.await
	}

	async fn mount(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		copy: Option<&ScratchCheckpoint>,
	) -> Result<()> {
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
		self.fenced(outside, auth, move |root, access| {
			checkpoint_space(root, auth, access, through_step)
		})
		.await
	}

	async fn purge(&self, outside: &mut OutsideTx, space: ScratchSpace) -> Result<()> {
		let lock = self.lock(outside, space).await?;
		self.repository
			.transact(outside, space.workspace_id, move |state, _| {
				let run = state.task(space.task_id)?.run(space.run_id)?;
				if run.scratch_to_delete() != Some(space) {
					return Err(denied());
				}
				Ok(())
			})
			.await?;
		let root = self.directory(space);
		disk(outside, move || purge_space(&root, lock)).await
	}
}

#[cfg(test)]
mod tests;
