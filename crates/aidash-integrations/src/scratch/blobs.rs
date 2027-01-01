//! Checkpoints in the [`BlobStore`], so that a Run's next lease can start on a
//! Worker Pod that never held its files. The Run's private state names every
//! object before its upload starts: from there a fresh Pod finds the committed
//! checkpoint, and a purge finds all of them, even one whose upload died.
use super::{Manifest, RunScratch, archive, denied, disk, manifest_path, tree};
use aidash_application::{
	Error, OutsideTx, Result,
	coordination::WorkspaceState,
	ports::{
		WorkspaceRepository,
		blob_store::{BlobReader, BlobStore, FencedBlobs, StorageGeneration},
	},
};
use aidash_domain::{RunAuthority, ScratchCheckpoint, ScratchSpace, capabilities::Digest};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest as _, Sha256};
use std::{
	collections::{BTreeMap, HashSet, VecDeque},
	fs::{self, File},
	io::{self, BufReader, BufWriter, Cursor, Read, Seek},
	path::Path,
};
use tokio::io::AsyncWrite;
use uuid::Uuid;

const CHECKPOINTS: &str = "scratch_checkpoints";

/// One immutable blob. Its generation is random and used by no other writer,
/// so deleting it cannot remove the same bytes stored by somebody else.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Object {
	sha256: String,
	size: u64,
	generation: i64,
}

impl Object {
	fn of(mut content: impl Read, generation: i64) -> io::Result<Self> {
		let mut hash = Sha256::new();
		let size = io::copy(&mut content, &mut hash)?;
		Ok(Self {
			sha256: format!("{:x}", hash.finalize()),
			size,
			generation,
		})
	}

	fn describes(&self, content: impl Read) -> io::Result<bool> {
		Ok(Self::of(content, self.generation)? == *self)
	}

	fn key(&self) -> Result<(Digest, StorageGeneration)> {
		let digest = self
			.sha256
			.parse()
			.map_err(|error: &str| Error::Invalid(error.into()))?;
		Ok((digest, StorageGeneration::from_column(self.generation)?))
	}
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Stored {
	/// The digest of the file tree, which the manifest records too.
	tree: String,
	manifest: Object,
	archive: Object,
	/// What the manifest names too, for when that is missing or damaged.
	#[serde(default)]
	previous: Option<Uuid>,
}

impl Stored {
	pub(super) fn archive_size(&self) -> u64 {
		self.archive.size
	}

	pub(super) fn keys(&self) -> Result<[(Digest, StorageGeneration); 2]> {
		Ok([self.manifest.key()?, self.archive.key()?])
	}
}

/// The objects of a Run by checkpoint.
pub(super) type Catalogue = BTreeMap<Uuid, Stored>;

pub(super) fn catalogue(state: &WorkspaceState, space: ScratchSpace) -> Result<Catalogue> {
	state
		.task(space.task_id)?
		.contexts
		.get(&space.run_id)
		.and_then(|context| context.get(CHECKPOINTS))
		.map(|stored| serde_json::from_value(stored.clone()))
		.transpose()
		.map(Option::unwrap_or_default)
		.map_err(Into::into)
}

fn save(state: &mut WorkspaceState, space: ScratchSpace, catalogue: &Catalogue) -> Result<()> {
	state
		.task_mut(space.task_id)?
		.contexts
		.entry(space.run_id)
		.or_insert_with(|| json!({}))
		.as_object_mut()
		.ok_or_else(|| Error::Invalid("invalid Run context".into()))?
		.insert(CHECKPOINTS.into(), serde_json::to_value(catalogue)?);
	Ok(())
}

/// A local checkpoint ready for upload.
pub(super) struct Package {
	checkpoint: ScratchCheckpoint,
	stored: Stored,
	manifest: Vec<u8>,
	archive: File,
	kept: Vec<Uuid>,
}

impl Package {
	pub(super) fn of(root: &Path, manifest: &Manifest, kept: Vec<Uuid>) -> io::Result<Self> {
		let checkpoint = manifest.checkpoint.clone();
		let generation = ((Uuid::new_v4().as_u128() >> 65) as i64).max(2);
		let mut packed = BufWriter::new(spool(root)?);
		tree::pack(&archive(root, checkpoint.id), Path::new(""), &mut packed)?;
		let mut packed = packed.into_inner()?;
		packed.rewind()?;
		let bytes = serde_json::to_vec(manifest)?;
		let stored = Stored {
			tree: checkpoint.sha256.clone(),
			manifest: Object::of(&bytes[..], generation)?,
			archive: Object::of(&mut packed, generation)?,
			previous: manifest.previous,
		};
		packed.rewind()?;
		Ok(Self {
			checkpoint,
			stored,
			manifest: bytes,
			archive: packed,
			kept,
		})
	}
}

/// A scratch file whose disk space returns as soon as it is closed.
fn spool(root: &Path) -> io::Result<File> {
	fs::create_dir_all(root)?;
	let path = root.join(format!("spool-{}", Uuid::new_v4()));
	let file = File::options()
		.create_new(true)
		.read(true)
		.write(true)
		.open(&path)?;
	fs::remove_file(path)?;
	Ok(file)
}

/// Add a downloaded checkpoint to the local ones. `false` if it is damaged;
/// its manifest then still leads to the checkpoint before it.
fn adopt(
	root: &Path,
	record: &Manifest,
	manifest: &[u8],
	object: &Object,
	mut packed: File,
) -> io::Result<bool> {
	let checkpoint = &record.checkpoint;
	let path = manifest_path(root, checkpoint.id);
	fs::create_dir_all(path.parent().expect("a manifest has a directory"))?;
	fs::write(path, manifest)?;
	packed.rewind()?;
	if !object.describes(&packed)? {
		return Ok(false);
	}
	packed.rewind()?;
	let incoming = root.join(format!("incoming-{}", Uuid::new_v4()));
	fs::create_dir(&incoming)?;
	let measured = tree::unpack(&mut BufReader::new(packed), &incoming)
		.and_then(|()| tree::measure(&incoming, None));
	if !matches!(&measured, Ok(digest) if *digest == checkpoint.sha256) {
		fs::remove_dir_all(incoming)?;
		return measured.map(|_| false);
	}
	let destination = archive(root, checkpoint.id);
	fs::create_dir_all(destination.parent().expect("an archive has a directory"))?;
	if destination.try_exists()? {
		fs::remove_dir_all(&destination)?;
	}
	fs::rename(incoming, destination)?;
	Ok(true)
}

async fn upload(
	outside: &mut OutsideTx,
	blobs: &dyn BlobStore,
	space: ScratchSpace,
	object: &Object,
	input: BlobReader,
) -> Result<()> {
	let (digest, generation) = object.key()?;
	blobs
		.put_generation(
			outside,
			space.workspace_id,
			digest,
			object.size,
			generation,
			input,
		)
		.await?;
	Ok(())
}

/// An object that is gone leaves `sink` empty, which its digest then refuses.
async fn download(
	outside: &mut OutsideTx,
	blobs: &dyn BlobStore,
	space: ScratchSpace,
	object: &Object,
	sink: &mut (dyn AsyncWrite + Send + Unpin),
) -> Result<()> {
	let (digest, generation) = object.key()?;
	blobs
		.read_generation(outside, space.workspace_id, digest, generation, None, sink)
		.await?;
	Ok(())
}

async fn delete(
	outside: &mut OutsideTx,
	blobs: &dyn BlobStore,
	space: ScratchSpace,
	stored: &Stored,
) -> Result<()> {
	for (digest, generation) in stored.keys()? {
		blobs
			.delete_generation(outside, space.workspace_id, digest, generation)
			.await?;
	}
	Ok(())
}

impl<R: WorkspaceRepository> RunScratch<R> {
	pub(super) async fn publish(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		blobs: &dyn BlobStore,
		package: Package,
	) -> Result<()> {
		let Package {
			checkpoint: ScratchCheckpoint { id, space, .. },
			stored,
			manifest,
			archive,
			kept,
		} = package;
		let gone = self
			.delete_older(outside, auth, space, blobs, &kept)
			.await?;
		let mut entry = stored.clone();
		let unchanged = self
			.repository
			.transact(outside, space.workspace_id, move |state, now| {
				let committed = state.admit(auth, now)?.scratch_checkpoint_id;
				let mut catalogue = catalogue(state, space)?;
				// Only a committed checkpoint is known to be stored in full.
				let last = committed
					.and_then(|id| catalogue.get(&id))
					.filter(|last| last.tree == entry.tree);
				let unchanged = last.is_some();
				if let Some(last) = last {
					entry.archive = last.archive.clone();
				}
				for id in &gone {
					catalogue.remove(id);
				}
				catalogue.insert(id, entry);
				save(state, space, &catalogue)?;
				Ok(unchanged)
			})
			.await?;
		if !unchanged {
			let input = Box::pin(tokio::fs::File::from_std(archive));
			upload(outside, blobs, space, &stored.archive, input).await?;
		}
		let input = Box::pin(Cursor::new(manifest));
		upload(outside, blobs, space, &stored.manifest, input).await?;
		// A purge during the upload has deleted what was there and moved on.
		let expected = self
			.repository
			.read_workspace(outside, space.workspace_id, move |state, _| {
				Ok(catalogue(state, space)?.contains_key(&id))
			})
			.await?;
		if !expected {
			delete(outside, blobs, space, &stored).await?;
			return Err(denied());
		}
		Ok(())
	}

	/// Delete the objects of the checkpoints that recovery cannot use any more, and return which. The
	/// catalogue names them until the caller has saved it without them, so none is lost track of. A
	/// failure to delete does not stop the new checkpoint.
	async fn delete_older(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		space: ScratchSpace,
		blobs: &dyn BlobStore,
		kept: &[Uuid],
	) -> Result<Vec<Uuid>> {
		// Read under this lease: a later one can only add checkpoints after that.
		let catalogue = self
			.repository
			.read_workspace(outside, space.workspace_id, move |state, now| {
				state.admit(auth, now)?;
				catalogue(state, space)
			})
			.await?;
		let (kept, older): (Vec<_>, Vec<_>) =
			catalogue.into_iter().partition(|(id, _)| kept.contains(id));
		let mut gone = Vec::with_capacity(older.len());
		for (id, stored) in older {
			// Checkpoints of the same files share one archive.
			let is_shared = kept
				.iter()
				.any(|(_, other)| other.archive == stored.archive);
			let objects = [
				Some(&stored.manifest),
				(!is_shared).then_some(&stored.archive),
			];
			let mut deleted = Ok(());
			for object in objects.into_iter().flatten() {
				let (digest, generation) = object.key()?;
				deleted = blobs
					.delete_generation(outside, space.workspace_id, digest, generation)
					.await;
				if deleted.is_err() {
					break;
				}
			}
			match deleted {
				Ok(()) => gone.push(id),
				// It stays in the catalogue, so the next checkpoint or the purge tries again.
				Err(error) => {
					tracing::warn!(checkpoint = %id, %error, "an old Scratch checkpoint is still stored");
				}
			}
		}
		Ok(gone)
	}

	/// Copy the committed checkpoint to the local disk, or the newest one
	/// before it that is undamaged. Stop at `intact`, which is already there.
	pub(super) async fn fetch(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		blobs: &dyn BlobStore,
		intact: Option<Uuid>,
	) -> Result<()> {
		let (space, committed, mut catalogue) = self
			.repository
			.read_workspace(outside, auth.workspace_id, move |state, now| {
				let space = state.admit(auth, now)?.scratch_space(&auth, now)?;
				let committed = state.task(auth.task_id)?.committed_scratch(auth.run_id)?;
				Ok((space, committed, catalogue(state, space)?))
			})
			.await?;
		let mut pending: VecDeque<_> = committed.into_iter().map(|copy| copy.id).collect();
		let mut seen = HashSet::new();
		while let Some(id) = pending.pop_front()
			&& Some(id) != intact
		{
			if !seen.insert(id) {
				continue;
			}
			let Some(stored) = catalogue.remove(&id) else {
				continue;
			};
			pending.extend(stored.previous);
			let mut manifest = Vec::new();
			download(outside, blobs, space, &stored.manifest, &mut manifest).await?;
			let whole = stored.manifest.describes(&manifest[..]);
			if !whole.map_err(|error| Error::Port(Box::new(error)))? {
				continue;
			}
			let Ok(record) = serde_json::from_slice::<Manifest>(&manifest) else {
				continue;
			};
			// The catalogue of an older build does not name it.
			if stored.previous.is_none() {
				pending.extend(record.previous);
			}
			let root = self.directory(space);
			let packed = disk(outside, move || spool(&root)).await?;
			let mut packed = tokio::fs::File::from_std(packed);
			download(outside, blobs, space, &stored.archive, &mut packed).await?;
			let packed = packed.into_std().await;
			let restored = self
				.fenced(outside, auth, move |root, _| {
					adopt(root, &record, &manifest, &stored.archive, packed)
				})
				.await?;
			if restored {
				break;
			}
		}
		Ok(())
	}

	/// Remove every object of an ended Run.
	pub(super) async fn forget(
		&self,
		outside: &mut OutsideTx,
		space: ScratchSpace,
		blobs: &dyn BlobStore,
		catalogue: Catalogue,
	) -> Result<()> {
		if catalogue.is_empty() {
			return Ok(());
		}
		for stored in catalogue.values() {
			delete(outside, blobs, space, stored).await?;
		}
		self.repository
			.transact(outside, space.workspace_id, move |state, _| {
				save(state, space, &Catalogue::new())
			})
			.await
	}
}
