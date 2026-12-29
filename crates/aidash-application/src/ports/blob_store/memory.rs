//! In-memory implementation for consumers' tests.
use std::{
	collections::{HashMap, hash_map::Entry},
	ops::Range,
	sync::{Mutex, MutexGuard},
};

use aidash_domain::{WorkspaceId, capabilities::Digest};
use async_trait::async_trait;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncReadExt;

use super::{BlobReader, BlobStore, OutsideIo, PutResult, StagedBlob, StorageGeneration};
use crate::{Error, Result};

type Key = (WorkspaceId, Digest, StorageGeneration);
type Staging = HashMap<(WorkspaceId, String), Vec<u8>>;

#[derive(Default)]
pub struct MemoryBlobStore {
	objects: Mutex<HashMap<Key, Vec<u8>>>,
	staged: Mutex<Staging>,
}

fn poisoned<T>(_: T) -> Error {
	Error::Internal("blob lock poisoned".into())
}

fn slice(bytes: &[u8], range: Option<Range<u64>>) -> Result<Vec<u8>> {
	let Some(range) = range else {
		return Ok(bytes.to_vec());
	};
	let start =
		usize::try_from(range.start).map_err(|_| Error::Invalid("invalid blob range".into()))?;
	let end =
		usize::try_from(range.end).map_err(|_| Error::Invalid("invalid blob range".into()))?;
	bytes
		.get(start..end)
		.map(<[u8]>::to_vec)
		.ok_or_else(|| Error::Invalid("invalid blob range".into()))
}

impl MemoryBlobStore {
	fn objects(&self) -> Result<MutexGuard<'_, HashMap<Key, Vec<u8>>>> {
		self.objects.lock().map_err(poisoned)
	}

	/// Any stored copy of the digest: the highest generation.
	fn any_copy(&self, workspace_id: WorkspaceId, digest: Digest) -> Result<Option<Vec<u8>>> {
		Ok(self
			.objects()?
			.iter()
			.filter(|((owner, stored, _), _)| *owner == workspace_id && *stored == digest)
			.max_by_key(|((_, _, generation), _)| *generation)
			.map(|(_, bytes)| bytes.clone()))
	}

	async fn insert(
		&self,
		key: Key,
		size: u64,
		existing: Option<usize>,
		mut input: BlobReader,
	) -> Result<PutResult> {
		if let Some(existing) = existing {
			return if existing as u64 == size {
				Ok(PutResult::AlreadyPresent)
			} else {
				Err(Error::Conflict("OBJECT_INTEGRITY".into()))
			};
		}
		let mut bytes = Vec::new();
		input
			.read_to_end(&mut bytes)
			.await
			.map_err(|e| Error::Internal(e.to_string()))?;
		if bytes.len() as u64 != size || Sha256::digest(&bytes).as_slice() != key.1.as_bytes() {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		match self.objects()?.entry(key) {
			Entry::Occupied(_) => Ok(PutResult::AlreadyPresent),
			Entry::Vacant(entry) => {
				entry.insert(bytes);
				Ok(PutResult::Inserted)
			}
		}
	}

	/// The number of staged temporary objects not yet published or aborted.
	pub fn staged_count(&self) -> usize {
		self.staged.lock().map(|staged| staged.len()).unwrap_or(0)
	}

	/// Store arbitrary bytes under a key without verification, to simulate a
	/// damaged or unregistered copy.
	pub fn corrupt_for_test(
		&self,
		workspace_id: WorkspaceId,
		digest: Digest,
		generation: StorageGeneration,
		bytes: Vec<u8>,
	) {
		if let Ok(mut objects) = self.objects() {
			objects.insert((workspace_id, digest, generation), bytes);
		}
	}

	/// Every generation stored for the digest.
	pub fn generations(&self, workspace_id: WorkspaceId, digest: Digest) -> Vec<StorageGeneration> {
		let mut found: Vec<_> = self
			.objects()
			.map(|objects| {
				objects
					.keys()
					.filter(|(owner, stored, _)| *owner == workspace_id && *stored == digest)
					.map(|(_, _, generation)| *generation)
					.collect()
			})
			.unwrap_or_default();
		found.sort();
		found
	}
}

#[async_trait]
impl BlobStore for MemoryBlobStore {
	async fn put_if_absent(
		&self,
		workspace_id: WorkspaceId,
		digest: Digest,
		size: u64,
		input: BlobReader,
	) -> Result<PutResult> {
		let key = (workspace_id, digest, StorageGeneration::UNFENCED);
		let existing = self.objects()?.get(&key).map(Vec::len);
		self.insert(key, size, existing, input).await
	}

	async fn get(
		&self,
		workspace_id: WorkspaceId,
		digest: Digest,
		range: Option<Range<u64>>,
	) -> Result<Option<BlobReader>> {
		let Some(bytes) = self.any_copy(workspace_id, digest)? else {
			return Ok(None);
		};
		Ok(Some(Box::pin(std::io::Cursor::new(slice(&bytes, range)?))))
	}
	async fn exists(&self, workspace_id: WorkspaceId, digest: Digest) -> Result<bool> {
		Ok(self.any_copy(workspace_id, digest)?.is_some())
	}
	async fn delete(&self, workspace_id: WorkspaceId, digest: Digest) -> Result<()> {
		self.objects()?
			.retain(|(owner, stored, _), _| !(*owner == workspace_id && *stored == digest));
		Ok(())
	}
	async fn delete_workspace(&self, workspace_id: WorkspaceId) -> Result<()> {
		self.objects()?
			.retain(|(owner, _, _), _| *owner != workspace_id);
		self.staged
			.lock()
			.map_err(poisoned)?
			.retain(|(owner, _), _| *owner != workspace_id);
		Ok(())
	}

	async fn put_if_absent_at(
		&self,
		_io: OutsideIo<'_>,
		workspace_id: WorkspaceId,
		digest: Digest,
		size: u64,
		generation: StorageGeneration,
		input: BlobReader,
	) -> Result<PutResult> {
		let key = (workspace_id, digest, generation);
		let existing = self.objects()?.get(&key).map(Vec::len);
		self.insert(key, size, existing, input).await
	}

	async fn get_at(
		&self,
		_io: OutsideIo<'_>,
		workspace_id: WorkspaceId,
		digest: Digest,
		generation: StorageGeneration,
		range: Option<Range<u64>>,
	) -> Result<Option<BlobReader>> {
		let bytes = self
			.objects()?
			.get(&(workspace_id, digest, generation))
			.cloned();
		let Some(bytes) = bytes else {
			return Ok(None);
		};
		Ok(Some(Box::pin(std::io::Cursor::new(slice(&bytes, range)?))))
	}

	async fn exists_at(
		&self,
		_io: OutsideIo<'_>,
		workspace_id: WorkspaceId,
		digest: Digest,
		generation: StorageGeneration,
	) -> Result<bool> {
		Ok(self
			.objects()?
			.contains_key(&(workspace_id, digest, generation)))
	}

	async fn delete_at(
		&self,
		_io: OutsideIo<'_>,
		workspace_id: WorkspaceId,
		digest: Digest,
		generation: StorageGeneration,
	) -> Result<()> {
		self.objects()?.remove(&(workspace_id, digest, generation));
		Ok(())
	}

	async fn stage_stream_at(
		&self,
		io: OutsideIo<'_>,
		workspace_id: WorkspaceId,
		mut input: BlobReader,
	) -> Result<StagedBlob> {
		let mut bytes = Vec::new();
		input.read_to_end(&mut bytes).await.map_err(|error| {
			crate::Error::upstream(
				crate::upstream::Service::BlobStore,
				"read blob stream",
				error.to_string(),
			)
		})?;
		let digest = Digest::from_bytes(Sha256::digest(&bytes).into());
		let size = bytes.len() as u64;
		let handle = uuid::Uuid::new_v4().to_string();
		self.staged
			.lock()
			.map_err(poisoned)?
			.insert((workspace_id, handle.clone()), bytes);
		Ok(StagedBlob::new(io, workspace_id, handle, digest, size))
	}

	async fn publish_staged_at(
		&self,
		io: OutsideIo<'_>,
		staged: StagedBlob,
		generation: StorageGeneration,
	) -> Result<PutResult> {
		let bytes = self
			.staged
			.lock()
			.map_err(poisoned)?
			.get(&(staged.workspace_id(), staged.handle().to_owned()))
			.cloned()
			.ok_or_else(|| Error::Conflict("the staged blob disappeared".into()))?;
		let size = staged.size();
		let result = self
			.put_if_absent_at(
				io,
				staged.workspace_id(),
				staged.digest(),
				size,
				generation,
				Box::pin(std::io::Cursor::new(bytes)),
			)
			.await;
		self.staged
			.lock()
			.map_err(poisoned)?
			.remove(&(staged.workspace_id(), staged.handle().to_owned()));
		result
	}

	async fn abort_staged_at(&self, _io: OutsideIo<'_>, staged: StagedBlob) -> Result<()> {
		self.staged
			.lock()
			.map_err(poisoned)?
			.remove(&(staged.workspace_id(), staged.handle().to_owned()));
		Ok(())
	}
	fn guarantees_immutable_read_integrity(&self) -> bool {
		// In-memory entries are verified on insert and never externally mutated.
		true
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	const ONE: WorkspaceId = WorkspaceId::new(uuid::Uuid::from_u128(1));
	const TWO: WorkspaceId = WorkspaceId::new(uuid::Uuid::from_u128(2));

	#[tokio::test]
	async fn existing_blob_is_reused_without_consuming_the_input() {
		let store = MemoryBlobStore::default();
		let digest: Digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
			.parse()
			.unwrap();
		store
			.put_if_absent(ONE, digest, 3, Box::pin(std::io::Cursor::new(b"abc")))
			.await
			.unwrap();
		let result = store
			.put_if_absent(ONE, digest, 3, Box::pin(std::io::Cursor::new(b"bad")))
			.await
			.unwrap();
		assert_eq!(result, PutResult::AlreadyPresent);
		assert!(
			store
				.put_if_absent(ONE, digest, 4, Box::pin(std::io::Cursor::new(b"")))
				.await
				.is_err()
		);
	}

	#[tokio::test]
	async fn isolates_workspaces_and_rejects_incorrect_content() {
		let store = MemoryBlobStore::default();
		let digest: Digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
			.parse()
			.unwrap();
		assert!(
			store
				.put_if_absent(ONE, digest, 3, Box::pin(std::io::Cursor::new(b"bad")))
				.await
				.is_err()
		);
		assert!(!store.exists(ONE, digest).await.unwrap());
		assert_eq!(
			store
				.put_if_absent(ONE, digest, 3, Box::pin(std::io::Cursor::new(b"abc")))
				.await
				.unwrap(),
			PutResult::Inserted
		);
		assert!(!store.exists(TWO, digest).await.unwrap());
		let mut reader = store.get(ONE, digest, Some(1..3)).await.unwrap().unwrap();
		let mut data = Vec::new();
		reader.read_to_end(&mut data).await.unwrap();
		assert_eq!(data, b"bc");
		store.delete(ONE, digest).await.unwrap();
		assert!(!store.exists(ONE, digest).await.unwrap());
	}

	#[tokio::test]
	async fn workspace_purge_removes_generation_keys_and_staged_streams() {
		use crate::{OutsideTx, ports::blob_store::FencedBlobs as _};
		let store = MemoryBlobStore::default();
		let digest: Digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
			.parse()
			.unwrap();
		let input = || -> BlobReader { Box::pin(std::io::Cursor::new(b"abc")) };
		OutsideTx::with_owner(OutsideTx::with_root(
			|_| {},
			async |outside: &mut OutsideTx| {
				for workspace_id in [ONE, TWO] {
					store
						.put_generation(
							outside,
							workspace_id,
							digest,
							3,
							StorageGeneration::new(7).unwrap(),
							input(),
						)
						.await
						.unwrap();
					// Left staged on purpose: deleting the Workspace removes it.
					let _ = store
						.stage_stream(outside, workspace_id, input())
						.await
						.unwrap();
				}
			},
		))
		.await;
		assert_eq!(store.staged_count(), 2);

		store.delete_workspace(ONE).await.unwrap();
		assert!(store.generations(ONE, digest).is_empty());
		assert_eq!(
			store.generations(TWO, digest),
			vec![StorageGeneration::new(7).unwrap()]
		);
		assert_eq!(store.staged_count(), 1);
	}
}
