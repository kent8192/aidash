//! Checkpoints in the [`BlobStore`], so that a Run's next lease can start on a
//! Worker Pod that never held its files. The Run's ledger names every object
//! before its upload starts: from there a fresh Pod finds the committed
//! checkpoints, and a purge finds all of them, even one whose upload died.
use super::{RunScratch, cached, denied, disk, reading};
use aidash_application::{
	Error, OutsideTx, Result,
	ports::{
		WorkspaceRepository,
		blob_store::{FencedBlobs as _, StorageGeneration},
	},
};
use aidash_domain::{
	CheckpointLedger, CheckpointRecord, RunAuthority, ScratchSpace, StoredArchive,
	capabilities::Digest,
};
use aidash_scratch_archive as archive;
use sha2::{Digest as _, Sha256};
use std::{
	fs::{self, File},
	io::{self, Seek as _},
	path::Path,
};
use uuid::Uuid;

fn open_cached(path: &Path) -> io::Result<File> {
	File::open(path)
}

fn open_spool(root: &Path) -> io::Result<File> {
	fs::create_dir_all(root)?;
	let path = root.join(format!("spool-{}", Uuid::new_v4()));
	let file = File::options()
		.create_new(true)
		.read(true)
		.write(true)
		.open(&path)?;
	// Its space returns as soon as it is closed, whatever happens.
	fs::remove_file(path)?;
	Ok(file)
}

fn cache_verified(root: &Path, record: &CheckpointRecord, spool: &mut File) -> io::Result<bool> {
	spool.rewind()?;
	let mut hash = Sha256::new();
	let size = io::copy(spool, &mut hash)?;
	if size != record.archive.size || format!("{:x}", hash.finalize()) != record.archive.sha256 {
		return Ok(false);
	}
	spool.rewind()?;
	let is_whole =
		archive::verify(&*spool, &reading(record)).is_ok_and(|digest| digest == record.sha256);
	if !is_whole {
		return Ok(false);
	}
	let path = cached(root, &record.archive);
	fs::create_dir_all(path.parent().expect("an archive has a directory"))?;
	let incoming = path.with_extension("incoming");
	spool.rewind()?;
	io::copy(spool, &mut File::create(&incoming)?)?;
	fs::rename(incoming, path)?;
	Ok(true)
}

fn key(archive: &StoredArchive) -> Result<(Digest, StorageGeneration)> {
	let digest = archive
		.sha256
		.parse()
		.map_err(|error: &str| Error::Invalid(error.into()))?;
	Ok((digest, StorageGeneration::from_column(archive.generation)?))
}

impl<R: WorkspaceRepository> RunScratch<R> {
	async fn delete(
		&self,
		outside: &mut OutsideTx,
		space: ScratchSpace,
		archive: &StoredArchive,
	) -> Result<()> {
		let (digest, generation) = key(archive)?;
		self.blobs
			.delete_generation(outside, space.workspace_id, digest, generation)
			.await
	}

	/// Upload a cached archive. The space of what no checkpoint uses any more is freed first.
	pub(super) async fn publish(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		archive: &StoredArchive,
		loose: &[StoredArchive],
	) -> Result<()> {
		let space = self.access(outside, auth).await?.space;
		let mut deleted = Vec::with_capacity(loose.len());
		for old in loose {
			// Refuse to upload another object if old loose storage could not be freed, so
			// persistent storage stays bounded to two kept checkpoints plus one pending save.
			self.delete(outside, space, old).await?;
			deleted.push(old.clone());
		}
		let named = archive.clone();
		self.repository
			.transact_task(
				outside,
				auth.workspace_id,
				auth.task_id,
				move |state, now| state.stage_checkpoint(auth, named.clone(), &deleted, now),
			)
			.await?;
		let path = cached(&self.directory(space), archive);
		let file = disk(outside, move || open_cached(&path)).await?;
		let (digest, generation) = key(archive)?;
		self.blobs
			.put_generation(
				outside,
				space.workspace_id,
				digest,
				archive.size,
				generation,
				Box::pin(tokio::fs::File::from_std(file)),
			)
			.await?;
		// A Run end or takeover during the upload invalidates this lease before purge can run, so
		// checking admission closes the race between purge's DELETE and forget_scratch.
		let named = archive.clone();
		let is_expected = self
			.repository
			.read_workspace(outside, space.workspace_id, move |state, now| {
				if state.admit_settling(auth, now).is_err() {
					return Ok(false);
				}
				let ledger = state.task(space.task_id)?.scratch_ledger(space.run_id)?;
				Ok(ledger.objects().any(|object| *object == named))
			})
			.await?;
		if !is_expected {
			self.delete(outside, space, archive).await?;
			return Err(denied());
		}
		Ok(())
	}

	/// Bring a checkpoint into the local cache. `false` if storage has it no more or has other
	/// bytes. An error says nothing about it.
	pub(super) async fn fetch(
		&self,
		outside: &mut OutsideTx,
		auth: RunAuthority,
		record: &CheckpointRecord,
	) -> Result<bool> {
		let space = self.access(outside, auth).await?.space;
		let root = self.directory(space);
		let spool = disk(outside, move || open_spool(&root)).await?;
		let (digest, generation) = key(&record.archive)?;
		let mut sink = tokio::fs::File::from_std(spool);
		let found = self
			.blobs
			.read_generation(
				outside,
				space.workspace_id,
				digest,
				generation,
				None,
				&mut sink,
			)
			.await;
		match found {
			Ok(Some(_)) => {}
			Ok(None) => return Ok(false),
			Err(Error::Conflict(reason)) if reason == "OBJECT_INTEGRITY" => return Ok(false),
			Err(error) => return Err(error),
		}
		let mut spool = sink.into_std().await;
		let record = record.clone();
		self.fenced(outside, auth, move |root, _| {
			cache_verified(root, &record, &mut spool)
		})
		.await
	}

	/// Remove every object of an ended Run, and then its ledger.
	pub(super) async fn forget(
		&self,
		outside: &mut OutsideTx,
		space: ScratchSpace,
		ledger: &CheckpointLedger,
	) -> Result<()> {
		if ledger.is_empty() {
			return Ok(());
		}
		for archive in ledger.objects() {
			self.delete(outside, space, archive).await?;
		}
		self.repository
			.transact(outside, space.workspace_id, move |state, _| {
				state.task_mut(space.task_id)?.forget_scratch(space.run_id);
				Ok(())
			})
			.await
	}
}
