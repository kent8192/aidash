//! In-memory implementation for consumers' tests.
use std::{
	collections::{HashMap, hash_map::Entry},
	ops::Range,
	sync::{Mutex, MutexGuard},
};

use aidash_domain::capabilities::Digest;
use async_trait::async_trait;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncReadExt;

use super::{BlobReader, BlobStore, OutsideIo, PutResult, StagedBlob, StorageGeneration};
use crate::{Error, Result};

type Key = (String, Digest, Option<StorageGeneration>);

#[derive(Default)]
pub struct MemoryBlobStore {
	objects: Mutex<HashMap<Key, Vec<u8>>>,
	staged: Mutex<HashMap<String, (String, Vec<u8>)>>,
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

	/// Any stored copy of the digest, preferring the legacy key, then the
	/// highest generation.
	fn any_copy(&self, tenant: &str, digest: Digest) -> Result<Option<Vec<u8>>> {
		let objects = self.objects()?;
		if let Some(bytes) = objects.get(&(tenant.to_owned(), digest, None)) {
			return Ok(Some(bytes.clone()));
		}
		Ok(objects
			.iter()
			.filter(|((owner, stored, generation), _)| {
				owner == tenant && *stored == digest && generation.is_some()
			})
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
		tenant: &str,
		digest: Digest,
		generation: Option<StorageGeneration>,
		bytes: Vec<u8>,
	) {
		if let Ok(mut objects) = self.objects() {
			objects.insert((tenant.to_owned(), digest, generation), bytes);
		}
	}

	/// Every generation stored for the digest; `None` is the legacy key.
	pub fn generations(&self, tenant: &str, digest: Digest) -> Vec<Option<StorageGeneration>> {
		let mut found: Vec<_> = self
			.objects()
			.map(|objects| {
				objects
					.keys()
					.filter(|(owner, stored, _)| owner == tenant && *stored == digest)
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
		tenant: &str,
		digest: Digest,
		size: u64,
		input: BlobReader,
	) -> Result<PutResult> {
		let key = (tenant.to_owned(), digest, None);
		let existing = self.objects()?.get(&key).map(Vec::len);
		self.insert(key, size, existing, input).await
	}

	async fn get(
		&self,
		tenant: &str,
		digest: Digest,
		range: Option<Range<u64>>,
	) -> Result<Option<BlobReader>> {
		let Some(bytes) = self.any_copy(tenant, digest)? else {
			return Ok(None);
		};
		Ok(Some(Box::pin(std::io::Cursor::new(slice(&bytes, range)?))))
	}
	async fn exists(&self, tenant: &str, digest: Digest) -> Result<bool> {
		Ok(self.any_copy(tenant, digest)?.is_some())
	}
	async fn delete(&self, tenant: &str, digest: Digest) -> Result<()> {
		self.objects()?
			.retain(|(owner, stored, _), _| !(owner == tenant && *stored == digest));
		Ok(())
	}
	async fn delete_tenant(&self, tenant: &str) -> Result<()> {
		self.objects()?.retain(|(owner, _, _), _| owner != tenant);
		self.staged
			.lock()
			.map_err(poisoned)?
			.retain(|_, (owner, _)| owner != tenant);
		Ok(())
	}

	async fn put_if_absent_at(
		&self,
		_io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		size: u64,
		generation: Option<StorageGeneration>,
		input: BlobReader,
	) -> Result<PutResult> {
		let key = (tenant.to_owned(), digest, generation);
		let existing = self.objects()?.get(&key).map(Vec::len);
		self.insert(key, size, existing, input).await
	}

	async fn get_at(
		&self,
		_io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: Option<StorageGeneration>,
		range: Option<Range<u64>>,
	) -> Result<Option<BlobReader>> {
		let bytes = self
			.objects()?
			.get(&(tenant.to_owned(), digest, generation))
			.cloned();
		let Some(bytes) = bytes else {
			return Ok(None);
		};
		Ok(Some(Box::pin(std::io::Cursor::new(slice(&bytes, range)?))))
	}

	async fn exists_at(
		&self,
		_io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: Option<StorageGeneration>,
	) -> Result<bool> {
		Ok(self
			.objects()?
			.contains_key(&(tenant.to_owned(), digest, generation)))
	}

	async fn delete_at(
		&self,
		_io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: Option<StorageGeneration>,
	) -> Result<()> {
		self.objects()?
			.remove(&(tenant.to_owned(), digest, generation));
		Ok(())
	}

	async fn stage_stream_at(
		&self,
		io: OutsideIo<'_>,
		tenant: &str,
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
			.insert(handle.clone(), (tenant.to_owned(), bytes));
		Ok(StagedBlob::new(io, tenant, handle, digest, size))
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
			.get(staged.handle())
			.filter(|(owner, _)| owner == staged.tenant())
			.map(|(_, bytes)| bytes.clone())
			.ok_or_else(|| Error::Conflict("the staged blob disappeared".into()))?;
		let size = bytes.len() as u64;
		let result = self
			.put_if_absent_at(
				io,
				staged.tenant(),
				staged.digest(),
				size,
				Some(generation),
				Box::pin(std::io::Cursor::new(bytes)),
			)
			.await;
		self.staged
			.lock()
			.map_err(poisoned)?
			.remove(staged.handle());
		result
	}

	async fn abort_staged_at(&self, _io: OutsideIo<'_>, staged: StagedBlob) -> Result<()> {
		self.staged
			.lock()
			.map_err(poisoned)?
			.remove(staged.handle());
		Ok(())
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[tokio::test]
	async fn existing_blob_is_reused_without_consuming_the_input() {
		let store = MemoryBlobStore::default();
		let digest: Digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
			.parse()
			.unwrap();
		store
			.put_if_absent("one", digest, 3, Box::pin(std::io::Cursor::new(b"abc")))
			.await
			.unwrap();
		let result = store
			.put_if_absent("one", digest, 3, Box::pin(std::io::Cursor::new(b"bad")))
			.await
			.unwrap();
		assert_eq!(result, PutResult::AlreadyPresent);
		assert!(
			store
				.put_if_absent("one", digest, 4, Box::pin(std::io::Cursor::new(b"")))
				.await
				.is_err()
		);
	}

	#[tokio::test]
	async fn isolates_tenants_and_rejects_incorrect_content() {
		let store = MemoryBlobStore::default();
		let digest: Digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
			.parse()
			.unwrap();
		assert!(
			store
				.put_if_absent("one", digest, 3, Box::pin(std::io::Cursor::new(b"bad")))
				.await
				.is_err()
		);
		assert!(!store.exists("one", digest).await.unwrap());
		assert_eq!(
			store
				.put_if_absent("one", digest, 3, Box::pin(std::io::Cursor::new(b"abc")))
				.await
				.unwrap(),
			PutResult::Inserted
		);
		assert!(!store.exists("two", digest).await.unwrap());
		let mut reader = store.get("one", digest, Some(1..3)).await.unwrap().unwrap();
		let mut data = Vec::new();
		reader.read_to_end(&mut data).await.unwrap();
		assert_eq!(data, b"bc");
		store.delete("one", digest).await.unwrap();
		assert!(!store.exists("one", digest).await.unwrap());
	}

	#[tokio::test]
	async fn tenant_purge_removes_generation_keys_and_staged_streams() {
		use crate::{OutsideTx, ports::blob_store::FencedBlobs as _};
		let store = MemoryBlobStore::default();
		let digest: Digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
			.parse()
			.unwrap();
		let input = || -> BlobReader { Box::pin(std::io::Cursor::new(b"abc")) };
		OutsideTx::with_owner(OutsideTx::with_root(
			|_| {},
			async |outside: &mut OutsideTx| {
				for tenant in ["one", "two"] {
					store
						.put_generation(
							outside,
							tenant,
							digest,
							3,
							StorageGeneration::new(7),
							input(),
						)
						.await
						.unwrap();
					store.stage_stream(outside, tenant, input()).await.unwrap();
				}
			},
		))
		.await;
		assert_eq!(store.staged_count(), 2);

		store.delete_tenant("one").await.unwrap();
		assert!(store.generations("one", digest).is_empty());
		assert_eq!(
			store.generations("two", digest),
			vec![StorageGeneration::new(7)]
		);
		assert_eq!(store.staged_count(), 1);
	}
}
