//! Immutable Tenant-owned blobs backed by an object store.
//!
//! Key layout (ADR 0255 §1a):
//! - generation `g`: `tenants/{tenant_hash}/sha256-g/{ab}/{cd}/{hex}/g{g}`;
//! - staged and in-flight writes: `temporary/{tenant_hash}/{uuid}`.
use crate::{Error, Result};
use aidash_application::ports::blob_store::{
	BlobReader, BlobStore, OutsideIo, PutResult, StagedBlob, StorageGeneration, StreamedBlob,
};
use aidash_application::upstream::Service;
use aidash_domain::capabilities::Digest;
use async_trait::async_trait;
use futures_util::TryStreamExt;
use object_store::{
	GetOptions, GetRange, ObjectStore, ObjectStoreExt, PutMode, PutOptions, WriteMultipart,
	path::Path as ObjectPath,
};
use sha2::{Digest as _, Sha256};
use std::{ops::Range, path::Path, sync::Arc};
use tokio::io::AsyncReadExt;

fn external(e: impl std::fmt::Display) -> Error {
	Error::upstream(Service::BlobStore, "call blob store", e.to_string())
}

fn integrity() -> Error {
	Error::Conflict("OBJECT_INTEGRITY".into())
}

fn tenant_hash(tenant: &str) -> String {
	format!("{:x}", Sha256::digest(tenant.as_bytes()))
}

/// What a temporary write must turn out to be, when known in advance.
#[derive(Clone, Copy)]
struct Expected {
	digest: Digest,
	size: u64,
}

/// Backends must provide atomic conditional copy (S3 requires its multipart
/// copy-if-not-exists configuration). Temporary objects need lifecycle cleanup
/// for interrupted processes.
pub struct ObjectBlobStore {
	store: Arc<dyn ObjectStore>,
	/// True only when the underlying object store guarantees immutable object
	/// version, Tenant isolation, exact length, and verified SHA-256 on read.
	immutable_verified: bool,
}
impl ObjectBlobStore {
	pub fn new(store: Arc<dyn ObjectStore>) -> Self {
		Self {
			store,
			immutable_verified: false,
		}
	}

	/// Opt in to direct one-pass streaming only when the backend guarantees
	/// immutable version integrity on read (ADR 0246).
	pub fn with_immutable_verified(mut self, verified: bool) -> Self {
		self.immutable_verified = verified;
		self
	}

	async fn verify_existing(&self, path: &ObjectPath, digest: Digest, size: u64) -> Result<()> {
		let value = self.store.get(path).await.map_err(|error| match error {
			object_store::Error::NotFound { .. } => integrity(),
			other => external(other),
		})?;
		let mut stream = value.into_stream();
		let mut hash = Sha256::new();
		let mut count = 0u64;
		while let Some(chunk) = stream.try_next().await.map_err(external)? {
			count = count
				.checked_add(chunk.len() as u64)
				.filter(|&n| n <= size)
				.ok_or_else(integrity)?;
			hash.update(&chunk);
		}
		if count != size || hash.finalize().as_slice() != digest.as_bytes() {
			return Err(integrity());
		}
		Ok(())
	}

	/// Uses standard AWS credential and endpoint environment configuration.
	pub fn s3(bucket: &str) -> Result<Self> {
		let store = object_store::aws::AmazonS3Builder::from_env()
			.with_bucket_name(bucket)
			.with_copy_if_not_exists(object_store::aws::S3CopyIfNotExists::Multipart)
			.build()
			.map_err(external)?;
		Ok(Self::new(Arc::new(store)))
	}

	/// Uses Google application-default credentials and standard configuration.
	pub fn gcs(bucket: &str) -> Result<Self> {
		let store = object_store::gcp::GoogleCloudStorageBuilder::from_env()
			.with_bucket_name(bucket)
			.build()
			.map_err(external)?;
		Ok(Self::new(Arc::new(store)))
	}

	/// The directory that holds every generation of a digest.
	fn generations_prefix(tenant: &str, digest: Digest) -> ObjectPath {
		let hex = digest.to_string();
		ObjectPath::from(format!(
			"tenants/{}/sha256-g/{}/{}/{hex}",
			tenant_hash(tenant),
			&hex[..2],
			&hex[2..4]
		))
	}

	fn key(tenant: &str, digest: Digest, generation: StorageGeneration) -> ObjectPath {
		ObjectPath::from(format!(
			"{}/g{}",
			Self::generations_prefix(tenant, digest),
			generation.get()
		))
	}

	fn temporary_prefix(tenant: &str) -> String {
		format!("temporary/{}/", tenant_hash(tenant))
	}

	/// Every stored generation of a digest with its size, highest first.
	async fn generations(
		&self,
		tenant: &str,
		digest: Digest,
	) -> Result<Vec<(StorageGeneration, ObjectPath, u64)>> {
		let prefix = Self::generations_prefix(tenant, digest);
		let mut objects = self.store.list(Some(&prefix));
		let mut found = Vec::new();
		while let Some(object) = objects.try_next().await.map_err(external)? {
			let generation = object
				.location
				.filename()
				.and_then(|name| name.strip_prefix('g'))
				.and_then(|number| number.parse::<i64>().ok())
				.and_then(StorageGeneration::new);
			if let Some(generation) = generation {
				found.push((generation, object.location, object.size));
			}
		}
		found.sort_by_key(|(generation, _, _)| std::cmp::Reverse(*generation));
		Ok(found)
	}

	/// Any stored copy of a digest with its size: the highest generation.
	async fn any_copy(&self, tenant: &str, digest: Digest) -> Result<Option<(ObjectPath, u64)>> {
		Ok(self
			.generations(tenant, digest)
			.await?
			.into_iter()
			.next()
			.map(|(_, location, size)| (location, size)))
	}

	/// Write `input` to a fresh temporary object while hashing it. With
	/// `expected`, refuse (and remove) a write of another size or digest.
	async fn write_temporary(
		&self,
		tenant: &str,
		mut input: BlobReader,
		expected: Option<Expected>,
	) -> Result<(ObjectPath, Digest, u64)> {
		let temp = ObjectPath::from(format!(
			"{}{}",
			Self::temporary_prefix(tenant),
			uuid::Uuid::new_v4()
		));
		let upload = self.store.put_multipart(&temp).await.map_err(external)?;
		let mut upload = WriteMultipart::new(upload);
		let mut hash = Sha256::new();
		let mut count = 0u64;
		let mut buffer = vec![0; 64 * 1024];
		loop {
			let n = match input.read(&mut buffer).await {
				Ok(n) => n,
				Err(e) => {
					let _ = upload.abort().await;
					return Err(external(e));
				}
			};
			if n == 0 {
				break;
			}
			count = match count.checked_add(n as u64) {
				Some(count) if expected.is_none_or(|expected| count <= expected.size) => count,
				_ => {
					let _ = upload.abort().await;
					return Err(integrity());
				}
			};
			hash.update(&buffer[..n]);
			if let Err(e) = upload.wait_for_capacity(2).await {
				let _ = upload.abort().await;
				return Err(external(e));
			}
			upload.write(&buffer[..n]);
		}
		let digest = Digest::from_bytes(hash.finalize().into());
		if expected.is_some_and(|expected| count != expected.size || digest != expected.digest) {
			let _ = upload.abort().await;
			return Err(integrity());
		}
		upload.finish().await.map_err(external)?;
		Ok((temp, digest, count))
	}

	/// Copy a verified temporary object to `destination` unless it exists,
	/// then remove the temporary object.
	async fn publish(&self, temp: &ObjectPath, destination: &ObjectPath) -> Result<PutResult> {
		let copy = self.store.copy_if_not_exists(temp, destination).await;
		let cleanup = match self.store.delete(temp).await {
			Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
			Err(error) => Err(external(error)),
		};
		let result = match copy {
			Ok(()) => PutResult::Inserted,
			Err(object_store::Error::AlreadyExists { .. }) => PutResult::AlreadyPresent,
			Err(e) => return Err(external(e)),
		};
		cleanup?;
		Ok(result)
	}

	/// Store at exactly `generation`'s key: another generation of the digest is
	/// no proof for this one.
	async fn put_at(
		&self,
		tenant: &str,
		digest: Digest,
		size: u64,
		generation: StorageGeneration,
		input: BlobReader,
	) -> Result<PutResult> {
		let destination = Self::key(tenant, digest, generation);
		match self.store.head(&destination).await {
			Ok(meta) if meta.size == size => {
				// Never short-circuit AlreadyPresent on size match alone: verify
				// the stored object's SHA-256 so corruption/tampering cannot pass (ADR 0246).
				self.verify_existing(&destination, digest, size).await?;
				return Ok(PutResult::AlreadyPresent);
			}
			Ok(_) => return Err(integrity()),
			Err(object_store::Error::NotFound { .. }) => {}
			Err(error) => return Err(external(error)),
		}
		self.store_at(tenant, &destination, digest, size, input)
			.await
	}

	/// Store verified bytes at `destination`, which the caller checked absent.
	async fn store_at(
		&self,
		tenant: &str,
		destination: &ObjectPath,
		digest: Digest,
		size: u64,
		mut input: BlobReader,
	) -> Result<PutResult> {
		if size == 0 {
			let mut byte = [0; 1];
			if input.read(&mut byte).await.map_err(external)? != 0
				|| Sha256::digest([]).as_slice() != digest.as_bytes()
			{
				return Err(integrity());
			}
			return match self
				.store
				.put_opts(
					destination,
					Vec::<u8>::new().into(),
					PutOptions {
						mode: PutMode::Create,
						..Default::default()
					},
				)
				.await
			{
				Ok(_) => Ok(PutResult::Inserted),
				Err(object_store::Error::AlreadyExists { .. }) => Ok(PutResult::AlreadyPresent),
				Err(e) => Err(external(e)),
			};
		}
		let (temp, _, _) = self
			.write_temporary(tenant, input, Some(Expected { digest, size }))
			.await?;
		self.publish(&temp, destination).await
	}

	async fn read(
		&self,
		location: &ObjectPath,
		range: Option<Range<u64>>,
	) -> Result<Option<BlobReader>> {
		if range.as_ref().is_some_and(|r| r.start >= r.end) {
			return Err(Error::Invalid("invalid blob range".into()));
		}
		let options = GetOptions {
			range: range.map(GetRange::Bounded),
			..Default::default()
		};
		match self.store.get_opts(location, options).await {
			Ok(value) => {
				let stream = value.into_stream().map_err(std::io::Error::other);
				Ok(Some(Box::pin(tokio_util::io::StreamReader::new(stream))))
			}
			Err(object_store::Error::NotFound { .. }) => Ok(None),
			Err(e) => Err(external(e)),
		}
	}

	async fn remove(&self, location: &ObjectPath) -> Result<()> {
		match self.store.delete(location).await {
			Ok(()) | Err(object_store::Error::NotFound { .. }) => Ok(()),
			Err(e) => Err(external(e)),
		}
	}

	/// The temporary object a staged blob names, refusing one outside the
	/// Tenant's temporary namespace.
	fn staged_path(staged: &StagedBlob) -> Result<ObjectPath> {
		let prefix = Self::temporary_prefix(staged.tenant());
		match staged.handle().strip_prefix(&prefix) {
			Some(name) if !name.is_empty() && !name.contains('/') => {
				Ok(ObjectPath::from(staged.handle()))
			}
			_ => Err(Error::Invalid("staged blob outside its Tenant".into())),
		}
	}
}

#[async_trait]
impl BlobStore for ObjectBlobStore {
	async fn put_if_absent(
		&self,
		tenant: &str,
		digest: Digest,
		size: u64,
		input: BlobReader,
	) -> Result<PutResult> {
		self.put_at(tenant, digest, size, StorageGeneration::UNFENCED, input)
			.await
	}
	async fn put_stream(&self, tenant: &str, input: BlobReader) -> Result<StreamedBlob> {
		// Hash while uploading to a temporary object, then publish it under the
		// digest it turned out to have (#1731: no staging on local disk).
		let (temp, digest, size) = self.write_temporary(tenant, input, None).await?;
		let destination = Self::key(tenant, digest, StorageGeneration::UNFENCED);
		let put = self.publish(&temp, &destination).await?;
		Ok(StreamedBlob { digest, size, put })
	}
	async fn get(
		&self,
		tenant: &str,
		digest: Digest,
		range: Option<Range<u64>>,
	) -> Result<Option<BlobReader>> {
		if range.as_ref().is_some_and(|r| r.start >= r.end) {
			return Err(Error::Invalid("invalid blob range".into()));
		}
		// A generation may be collected between choosing and opening it; look
		// once more before reporting the digest missing.
		for _ in 0..2 {
			let Some((location, _)) = self.any_copy(tenant, digest).await? else {
				return Ok(None);
			};
			if let Some(reader) = self.read(&location, range.clone()).await? {
				return Ok(Some(reader));
			}
		}
		Ok(None)
	}
	async fn exists(&self, tenant: &str, digest: Digest) -> Result<bool> {
		Ok(self.any_copy(tenant, digest).await?.is_some())
	}
	async fn delete(&self, tenant: &str, digest: Digest) -> Result<()> {
		for (_, location, _) in self.generations(tenant, digest).await? {
			self.remove(&location).await?;
		}
		Ok(())
	}
	async fn delete_tenant(&self, tenant: &str) -> Result<()> {
		let tenant_hash = tenant_hash(tenant);
		for prefix in [
			format!("tenants/{tenant_hash}/"),
			format!("temporary/{tenant_hash}/"),
		] {
			let prefix = ObjectPath::from(prefix);
			let mut objects = self.store.list(Some(&prefix));
			while let Some(object) = objects.try_next().await.map_err(external)? {
				self.remove(&object.location).await?;
			}
		}
		Ok(())
	}
	fn guarantees_immutable_read_integrity(&self) -> bool {
		self.immutable_verified
	}

	async fn put_if_absent_at(
		&self,
		_io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		size: u64,
		generation: StorageGeneration,
		input: BlobReader,
	) -> Result<PutResult> {
		self.put_at(tenant, digest, size, generation, input).await
	}
	async fn get_at(
		&self,
		_io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: StorageGeneration,
		range: Option<Range<u64>>,
	) -> Result<Option<BlobReader>> {
		self.read(&Self::key(tenant, digest, generation), range)
			.await
	}
	async fn exists_at(
		&self,
		_io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: StorageGeneration,
	) -> Result<bool> {
		match self
			.store
			.head(&Self::key(tenant, digest, generation))
			.await
		{
			Ok(_) => Ok(true),
			Err(object_store::Error::NotFound { .. }) => Ok(false),
			Err(e) => Err(external(e)),
		}
	}
	async fn delete_at(
		&self,
		_io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: StorageGeneration,
	) -> Result<()> {
		self.remove(&Self::key(tenant, digest, generation)).await
	}
	async fn stage_stream_at(
		&self,
		io: OutsideIo<'_>,
		tenant: &str,
		input: BlobReader,
	) -> Result<StagedBlob> {
		let (temp, digest, size) = self.write_temporary(tenant, input, None).await?;
		Ok(StagedBlob::new(io, tenant, temp.to_string(), digest, size))
	}
	async fn publish_staged_at(
		&self,
		_io: OutsideIo<'_>,
		staged: StagedBlob,
		generation: StorageGeneration,
	) -> Result<PutResult> {
		let temp = Self::staged_path(&staged)?;
		let destination = Self::key(staged.tenant(), staged.digest(), generation);
		self.publish(&temp, &destination).await
	}
	async fn abort_staged_at(&self, _io: OutsideIo<'_>, staged: StagedBlob) -> Result<()> {
		self.remove(&Self::staged_path(&staged)?).await
	}
}

pub struct LocalBlobStore(ObjectBlobStore);
impl LocalBlobStore {
	pub fn new(root: &Path) -> Result<Self> {
		let store =
			object_store::local::LocalFileSystem::new_with_prefix(root).map_err(external)?;
		Ok(Self(ObjectBlobStore::new(Arc::new(store))))
	}
}
#[async_trait]
impl BlobStore for LocalBlobStore {
	async fn put_if_absent(
		&self,
		tenant: &str,
		digest: Digest,
		size: u64,
		input: BlobReader,
	) -> Result<PutResult> {
		self.0.put_if_absent(tenant, digest, size, input).await
	}
	async fn put_stream(&self, tenant: &str, input: BlobReader) -> Result<StreamedBlob> {
		self.0.put_stream(tenant, input).await
	}
	async fn get(
		&self,
		tenant: &str,
		digest: Digest,
		range: Option<Range<u64>>,
	) -> Result<Option<BlobReader>> {
		self.0.get(tenant, digest, range).await
	}
	async fn exists(&self, tenant: &str, digest: Digest) -> Result<bool> {
		self.0.exists(tenant, digest).await
	}
	async fn delete(&self, tenant: &str, digest: Digest) -> Result<()> {
		self.0.delete(tenant, digest).await
	}
	async fn delete_tenant(&self, tenant: &str) -> Result<()> {
		self.0.delete_tenant(tenant).await
	}
	fn guarantees_immutable_read_integrity(&self) -> bool {
		// Local POSIX filesystems lack immutable read-time integrity guarantees,
		// so reads spool and verify SHA-256 + exact length before egress (ADR 0246).
		false
	}
	async fn put_if_absent_at(
		&self,
		io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		size: u64,
		generation: StorageGeneration,
		input: BlobReader,
	) -> Result<PutResult> {
		self.0
			.put_if_absent_at(io, tenant, digest, size, generation, input)
			.await
	}
	async fn get_at(
		&self,
		io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: StorageGeneration,
		range: Option<Range<u64>>,
	) -> Result<Option<BlobReader>> {
		self.0.get_at(io, tenant, digest, generation, range).await
	}
	async fn exists_at(
		&self,
		io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: StorageGeneration,
	) -> Result<bool> {
		self.0.exists_at(io, tenant, digest, generation).await
	}
	async fn delete_at(
		&self,
		io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: StorageGeneration,
	) -> Result<()> {
		self.0.delete_at(io, tenant, digest, generation).await
	}
	async fn stage_stream_at(
		&self,
		io: OutsideIo<'_>,
		tenant: &str,
		input: BlobReader,
	) -> Result<StagedBlob> {
		self.0.stage_stream_at(io, tenant, input).await
	}
	async fn publish_staged_at(
		&self,
		io: OutsideIo<'_>,
		staged: StagedBlob,
		generation: StorageGeneration,
	) -> Result<PutResult> {
		self.0.publish_staged_at(io, staged, generation).await
	}
	async fn abort_staged_at(&self, io: OutsideIo<'_>, staged: StagedBlob) -> Result<()> {
		self.0.abort_staged_at(io, staged).await
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_application::ports::blob_store::{BlobStore, PutResult};
	use aidash_domain::capabilities::Digest;
	use std::sync::Arc;
	use tokio::io::AsyncReadExt;

	async fn contract(store: Arc<dyn BlobStore>) {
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
		let empty: Digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
			.parse()
			.unwrap();
		assert_eq!(
			store
				.put_if_absent("one", empty, 0, Box::pin(std::io::Cursor::new(b"")))
				.await
				.unwrap(),
			PutResult::Inserted
		);
		assert!(store.exists("one", empty).await.unwrap());
		store.delete("one", empty).await.unwrap();
		let input = || Box::pin(std::io::Cursor::new(b"abc"));
		let (a, b) = tokio::join!(
			store.put_if_absent("one", digest, 3, input()),
			store.put_if_absent("one", digest, 3, input())
		);
		assert!(matches!(
			(a.unwrap(), b.unwrap()),
			(PutResult::Inserted, PutResult::AlreadyPresent)
				| (PutResult::AlreadyPresent, PutResult::Inserted)
		));
		assert!(
			store
				.put_if_absent("one", digest, 4, Box::pin(std::io::Cursor::new(b"")))
				.await
				.is_err()
		);
		assert!(!store.exists("two", digest).await.unwrap());
		let mut reader = store.get("one", digest, Some(1..3)).await.unwrap().unwrap();
		let mut output = vec![];
		reader.read_to_end(&mut output).await.unwrap();
		assert_eq!(output, b"bc");
		store.delete("one", digest).await.unwrap();
		assert!(!store.exists("one", digest).await.unwrap());
		// A stream is published under the digest it turned out to have.
		let streamed = store
			.put_stream("one", Box::pin(std::io::Cursor::new(b"abc")))
			.await
			.unwrap();
		assert_eq!((streamed.digest, streamed.size), (digest, 3));
		assert_eq!(streamed.put, PutResult::Inserted);
		assert!(store.exists("one", digest).await.unwrap());
		let again = store
			.put_stream("one", Box::pin(std::io::Cursor::new(b"abc")))
			.await
			.unwrap();
		assert_eq!(again.put, PutResult::AlreadyPresent);
		store.delete("one", digest).await.unwrap();
	}
	#[tokio::test]
	async fn disk_contract() {
		let dir = tempfile::tempdir().unwrap();
		contract(Arc::new(LocalBlobStore::new(dir.path()).unwrap())).await;
	}
	#[tokio::test]
	async fn cloud_contract() {
		contract(Arc::new(ObjectBlobStore::new(Arc::new(
			object_store::memory::InMemory::new(),
		))))
		.await;
	}

	async fn tenant_purge_contract(backend: Arc<dyn ObjectStore>) {
		let store = ObjectBlobStore::new(backend.clone());
		let digest: Digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
			.parse()
			.unwrap();
		for tenant in ["one", "two"] {
			store
				.put_if_absent(tenant, digest, 3, Box::pin(std::io::Cursor::new(b"abc")))
				.await
				.unwrap();
			let hash = format!("{:x}", Sha256::digest(tenant.as_bytes()));
			backend
				.put(
					&ObjectPath::from(format!("temporary/{hash}/abandoned")),
					b"partial".to_vec().into(),
				)
				.await
				.unwrap();
		}
		store.delete_tenant("one").await.unwrap();
		store.delete_tenant("one").await.unwrap();
		assert!(!store.exists("one", digest).await.unwrap());
		assert!(store.exists("two", digest).await.unwrap());
		let one = format!("{:x}", Sha256::digest(b"one"));
		let two = format!("{:x}", Sha256::digest(b"two"));
		assert!(
			backend
				.head(&ObjectPath::from(format!("temporary/{one}/abandoned")))
				.await
				.is_err()
		);
		assert!(
			backend
				.head(&ObjectPath::from(format!("temporary/{two}/abandoned")))
				.await
				.is_ok()
		);
	}

	fn generation(value: i64) -> StorageGeneration {
		StorageGeneration::new(value).unwrap()
	}

	async fn read_all(reader: BlobReader) -> Vec<u8> {
		let mut reader = reader;
		let mut output = vec![];
		reader.read_to_end(&mut output).await.unwrap();
		output
	}

	async fn temporaries(backend: &Arc<dyn ObjectStore>, tenant: &str) -> usize {
		let prefix = ObjectPath::from(format!("temporary/{}/", tenant_hash(tenant)));
		backend
			.list(Some(&prefix))
			.try_collect::<Vec<_>>()
			.await
			.unwrap()
			.len()
	}

	/// ADR 0255 §1a/§1b: generations of one digest are stored side by side,
	/// each delete removes exactly one of them, and staged streams leave no
	/// temporary object behind.
	async fn generation_contract(backend: Arc<dyn ObjectStore>) {
		use aidash_application::OutsideTx;
		use aidash_application::ports::blob_store::FencedBlobs;
		let store = ObjectBlobStore::new(backend.clone());
		let digest: Digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
			.parse()
			.unwrap();
		let input = || -> BlobReader { Box::pin(std::io::Cursor::new(b"abc")) };
		OutsideTx::with_owner(OutsideTx::with_root(
			|_| {},
			async |outside: &mut OutsideTx| {
				for value in [2, 4] {
					assert_eq!(
						store
							.put_generation(outside, "one", digest, 3, generation(value), input())
							.await
							.unwrap(),
						PutResult::Inserted
					);
				}
				assert_eq!(
					store
						.put_generation(outside, "one", digest, 3, generation(2), input())
						.await
						.unwrap(),
					PutResult::AlreadyPresent
				);
				assert!(
					store
						.put_generation(
							outside,
							"one",
							digest,
							3,
							generation(3),
							Box::pin(std::io::Cursor::new(b"abd")),
						)
						.await
						.is_err()
				);
				assert!(
					!store
						.exists_generation(outside, "one", digest, generation(3))
						.await
						.unwrap()
				);
				// A digest-only reader answers from any generation; a digest-only
				// writer is key-exact all the same.
				assert!(store.exists("one", digest).await.unwrap());
				let bytes =
					read_all(store.get("one", digest, Some(1..3)).await.unwrap().unwrap()).await;
				assert_eq!(bytes, b"bc");
				assert_eq!(
					store
						.put_if_absent("one", digest, 3, input())
						.await
						.unwrap(),
					PutResult::Inserted
				);
				let streamed = store.put_stream("one", input()).await.unwrap();
				assert_eq!(streamed.put, PutResult::AlreadyPresent);
				assert!(
					store
						.exists_generation(outside, "one", digest, StorageGeneration::UNFENCED)
						.await
						.unwrap()
				);
				// A delayed delete of g4 leaves the other generations in place.
				store
					.delete_generation(outside, "one", digest, generation(4))
					.await
					.unwrap();
				store
					.delete_generation(outside, "one", digest, generation(4))
					.await
					.unwrap();
				assert!(
					!store
						.exists_generation(outside, "one", digest, generation(4))
						.await
						.unwrap()
				);
				assert!(
					store
						.verify_generation(outside, "one", digest, generation(2), 3)
						.await
						.unwrap()
				);
				store
					.delete_generation(outside, "one", digest, StorageGeneration::UNFENCED)
					.await
					.unwrap();
				assert!(store.exists("one", digest).await.unwrap());
				assert_eq!(
					read_all(store.get("one", digest, None).await.unwrap().unwrap()).await,
					b"abc"
				);
				assert!(!store.exists("two", digest).await.unwrap());

				// Two-phase stream publication.
				let staged = store.stage_stream(outside, "two", input()).await.unwrap();
				assert_eq!((staged.digest(), staged.size()), (digest, 3));
				assert_eq!(temporaries(&backend, "two").await, 1);
				assert!(!store.exists("two", digest).await.unwrap());
				assert_eq!(
					store
						.publish_staged(outside, staged, generation(7))
						.await
						.unwrap(),
					PutResult::Inserted
				);
				assert_eq!(temporaries(&backend, "two").await, 0);
				assert!(
					store
						.exists_generation(outside, "two", digest, generation(7))
						.await
						.unwrap()
				);
				let again = store.stage_stream(outside, "two", input()).await.unwrap();
				assert_eq!(
					store
						.publish_staged(outside, again, generation(7))
						.await
						.unwrap(),
					PutResult::AlreadyPresent
				);
				let aborted = store.stage_stream(outside, "two", input()).await.unwrap();
				store.abort_staged(outside, aborted).await.unwrap();
				assert_eq!(temporaries(&backend, "two").await, 0);
				assert!(
					!store
						.exists_generation(outside, "two", digest, generation(8))
						.await
						.unwrap()
				);
				// A stream left staged by a crashed writer waits for purge.
				let _left = store.stage_stream(outside, "two", input()).await.unwrap();
				assert_eq!(temporaries(&backend, "two").await, 1);
			},
		))
		.await;
		// The digest-only delete (Tenant purge) removes every generation.
		store.delete("one", digest).await.unwrap();
		assert!(!store.exists("one", digest).await.unwrap());
		assert!(store.generations("one", digest).await.unwrap().is_empty());
		// Tenant purge removes generation keys and staged streams too.
		store.delete_tenant("two").await.unwrap();
		assert!(!store.exists("two", digest).await.unwrap());
		assert!(store.generations("two", digest).await.unwrap().is_empty());
		assert_eq!(temporaries(&backend, "two").await, 0);
	}

	#[tokio::test]
	async fn generations_are_stored_side_by_side_in_memory_and_local_stores() {
		generation_contract(Arc::new(object_store::memory::InMemory::new())).await;
		let dir = tempfile::tempdir().unwrap();
		generation_contract(Arc::new(
			object_store::local::LocalFileSystem::new_with_prefix(dir.path()).unwrap(),
		))
		.await;
	}

	#[tokio::test]
	async fn a_staged_blob_cannot_name_another_tenants_temporary_object() {
		use aidash_application::OutsideTx;
		use aidash_application::ports::blob_store::FencedBlobs;
		let backend: Arc<dyn ObjectStore> = Arc::new(object_store::memory::InMemory::new());
		let store = ObjectBlobStore::new(backend.clone());
		OutsideTx::with_owner(OutsideTx::with_root(
			|_| {},
			async |outside: &mut OutsideTx| {
				let staged = store
					.stage_stream(outside, "one", Box::pin(std::io::Cursor::new(b"abc")))
					.await
					.unwrap();
				let forged = StagedBlob::new_for_test(
					"two",
					staged.handle().to_owned(),
					staged.digest(),
					staged.size(),
				);
				assert!(matches!(
					store.publish_staged(outside, forged, generation(1)).await,
					Err(Error::Invalid(_))
				));
				assert_eq!(temporaries(&backend, "one").await, 1);
				store.abort_staged(outside, staged).await.unwrap();
				assert_eq!(temporaries(&backend, "one").await, 0);
			},
		))
		.await;
	}

	#[tokio::test]
	async fn tenant_purge_removes_orphans_in_memory_and_local_stores() {
		tenant_purge_contract(Arc::new(object_store::memory::InMemory::new())).await;
		let dir = tempfile::tempdir().unwrap();
		tenant_purge_contract(Arc::new(
			object_store::local::LocalFileSystem::new_with_prefix(dir.path()).unwrap(),
		))
		.await;
	}

	#[tokio::test]
	async fn put_if_absent_rejects_corrupted_same_size_existing_object() {
		let backend = Arc::new(object_store::memory::InMemory::new());
		let store = ObjectBlobStore::new(backend.clone());
		assert!(!store.guarantees_immutable_read_integrity());
		let digest: Digest = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
			.parse()
			.unwrap();
		let path = ObjectBlobStore::key("one", digest, StorageGeneration::UNFENCED);
		backend.put(&path, b"xyz".to_vec().into()).await.unwrap();
		let err = store
			.put_if_absent("one", digest, 3, Box::pin(std::io::Cursor::new(b"abc")))
			.await
			.unwrap_err();
		assert!(matches!(err, Error::Conflict(ref c) if c == "OBJECT_INTEGRITY"));
	}
}
