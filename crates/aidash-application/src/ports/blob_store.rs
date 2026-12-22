//! Tenant-isolated, immutable content-addressed blob storage.
//!
//! Two families of operations share one trait (ADR 0255 §1a, §1d):
//!
//! - The digest-only methods (`put_if_absent`, `get`, `exists`, `delete`,
//!   `put_stream`, `delete_tenant`) keep their callers compiling until the
//!   final `OutsideTx` enforcement (#2015 PR 8). Reads answer from any stored
//!   generation, because the bytes of a digest are the same in each. Writes go
//!   to the one fixed [`StorageGeneration::UNFENCED`]; only fixtures use them.
//! - The generation-scoped primitives (`*_at`) take an [`OutsideIo`] proof
//!   that only [`FencedBlobs`] can mint from a lent `&mut OutsideTx`, so new
//!   code cannot reach them while it holds a database transaction.
use std::{marker::PhantomData, ops::Range, pin::Pin};

use aidash_domain::capabilities::Digest;
use async_trait::async_trait;
use tokio::io::AsyncRead;

use crate::{OutsideTx, Result};

mod fenced;
pub use fenced::{BlobSource, FencedBlobs, PlannedUpload, UploadOutcome, upload_missing};

pub type BlobReader = Pin<Box<dyn AsyncRead + Send + Unpin>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutResult {
	Inserted,
	AlreadyPresent,
}

/// What [`BlobStore::put_stream`] stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamedBlob {
	pub digest: Digest,
	pub size: u64,
	pub put: PutResult,
}

/// The physical generation of a blob object (ADR 0255 §1a).
///
/// Each publication of a digest that has no catalogue row draws a new random
/// generation, so a generation is never reused once its deleting marker
/// clears, not even by another Cell with its own database that shares the
/// object storage. A delayed `DELETE` of one generation therefore can never
/// remove a later `PUT`. Generations have no order. Every catalogue row names
/// one: there is no key without a generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StorageGeneration(i64);

impl StorageGeneration {
	/// Where the digest-only writers store. It is one fixed generation, so
	/// nothing fences it against a delayed delete: production writers draw a
	/// generation of their own and use [`FencedBlobs`].
	pub const UNFENCED: Self = Self(1);

	/// Generations are positive.
	pub fn new(value: i64) -> Option<Self> {
		(value > 0).then_some(Self(value))
	}

	pub const fn get(self) -> i64 {
		self.0
	}

	/// Decode a `storage_generation` column.
	pub fn from_column(value: i64) -> Result<Self> {
		Self::new(value)
			.ok_or_else(|| crate::Error::Invalid("invalid blob storage generation".into()))
	}
}

impl std::fmt::Display for StorageGeneration {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		write!(formatter, "g{}", self.0)
	}
}

/// Proof that the caller lent its [`OutsideTx`] for one blob operation.
///
/// Only [`FencedBlobs`] mints it, after `OutsideTx::assert_current_task`
/// verified the task root and the backend's open-transaction check. The
/// borrow of the token lasts as long as the proof, so the caller can neither
/// open a transaction nor dispatch other external I/O meanwhile. A store
/// forwards the proof to a wrapped store by value.
pub struct OutsideIo<'a> {
	// `fn() -> &mut` keeps the borrow of the token (covariant in `'a`) without
	// inheriting `OutsideTx`'s `!Sync`, so the store's `Send` futures may hold
	// the loan across awaits.
	_loan: PhantomData<fn() -> &'a mut OutsideTx>,
}

impl<'a> OutsideIo<'a> {
	fn lend(outside: &'a mut OutsideTx, operation: &'static str) -> Result<Self> {
		outside.require_disposed(operation)?;
		outside.assert_current_task(operation);
		Ok(Self { _loan: PhantomData })
	}
}

/// A stream written to a temporary object while it was hashed (ADR 0255 §1b).
///
/// The final key is not exposed until [`FencedBlobs::publish_staged`] copies
/// it to a generation-scoped key; [`FencedBlobs::abort_staged`] removes it
/// otherwise. A store keeps temporary objects under the Tenant's temporary
/// namespace, which `delete_tenant` and lifecycle cleanup sweep.
#[derive(Debug)]
#[must_use = "publish or abort a staged blob so its temporary object is removed"]
pub struct StagedBlob {
	tenant: String,
	handle: String,
	digest: Digest,
	size: u64,
}

impl StagedBlob {
	/// A store records what it staged inside a lent operation.
	pub fn new(
		_io: OutsideIo<'_>,
		tenant: &str,
		handle: String,
		digest: Digest,
		size: u64,
	) -> Self {
		Self {
			tenant: tenant.to_owned(),
			handle,
			digest,
			size,
		}
	}

	/// A staged blob that no store produced, to test how a store refuses a
	/// forged or foreign handle.
	#[cfg(any(test, feature = "test-support"))]
	pub fn new_for_test(tenant: &str, handle: String, digest: Digest, size: u64) -> Self {
		Self {
			tenant: tenant.to_owned(),
			handle,
			digest,
			size,
		}
	}

	pub fn tenant(&self) -> &str {
		&self.tenant
	}

	/// The store-specific temporary object name.
	pub fn handle(&self) -> &str {
		&self.handle
	}

	/// The SHA-256 of the staged bytes, computed while they were written.
	pub fn digest(&self) -> Digest {
		self.digest
	}

	pub fn size(&self) -> u64 {
		self.size
	}
}

/// Callers authorize access and coordinate publication and deletion with references.
/// Implementations verify size and SHA-256 before atomically exposing a new blob;
/// a concurrent writer must never overwrite an existing blob. Range ends are exclusive.
#[async_trait]
pub trait BlobStore: Send + Sync {
	/// Store at [`StorageGeneration::UNFENCED`]. Key-exact: reports
	/// `AlreadyPresent` only when that generation exists, because another
	/// generation may be collected without regard to it (ADR 0255 §1a).
	async fn put_if_absent(
		&self,
		tenant: &str,
		digest: Digest,
		size: u64,
		input: BlobReader,
	) -> Result<PutResult>;
	/// Store a stream whose digest is not known in advance (#1731): hash it
	/// while it is written and publish it under the digest it turned out to
	/// have. Returns that digest and the size. An object store writes the
	/// stream to a temporary object, never to local disk; this default holds
	/// it in memory and suits only small test stores.
	async fn put_stream(&self, tenant: &str, mut input: BlobReader) -> Result<StreamedBlob> {
		use sha2::{Digest as _, Sha256};
		use tokio::io::AsyncReadExt as _;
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
		let put = self
			.put_if_absent(tenant, digest, size, Box::pin(std::io::Cursor::new(bytes)))
			.await?;
		Ok(StreamedBlob { digest, size, put })
	}
	/// Read any stored generation. A caller must not take it as proof that
	/// one particular generation is stored.
	async fn get(
		&self,
		tenant: &str,
		digest: Digest,
		range: Option<Range<u64>>,
	) -> Result<Option<BlobReader>>;
	/// Whether any generation of the digest exists, with the same caveat as
	/// [`BlobStore::get`].
	async fn exists(&self, tenant: &str, digest: Digest) -> Result<bool>;
	/// Remove every generation of the digest, including those of other Cells
	/// that share the object storage and of writers that have not published
	/// yet. Collection and Node purge therefore use
	/// [`FencedBlobs::delete_generation`], and Tenant purge uses
	/// [`BlobStore::delete_tenant`].
	async fn delete(&self, tenant: &str, digest: Digest) -> Result<()>;
	/// Remove all committed and temporary objects belonging to a Tenant.
	async fn delete_tenant(&self, tenant: &str) -> Result<()>;
	/// Whether `get()` guarantees immutable object version, Tenant scope,
	/// exact byte length, and verified SHA-256 without pre-egress spooling
	/// (ADR 0246). Defaults to `false` (fail-closed: spool and verify first).
	fn guarantees_immutable_read_integrity(&self) -> bool {
		false
	}

	/// Store under exactly `generation`'s key. Reached through [`FencedBlobs`].
	async fn put_if_absent_at(
		&self,
		io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		size: u64,
		generation: StorageGeneration,
		input: BlobReader,
	) -> Result<PutResult>;
	/// Read exactly `generation`'s key. Reached through [`FencedBlobs`], which
	/// consumes the reader before the loan ends.
	async fn get_at(
		&self,
		io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: StorageGeneration,
		range: Option<Range<u64>>,
	) -> Result<Option<BlobReader>>;
	/// Whether exactly `generation`'s key exists.
	async fn exists_at(
		&self,
		io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: StorageGeneration,
	) -> Result<bool>;
	/// Idempotently remove exactly `generation`'s key and nothing else.
	async fn delete_at(
		&self,
		io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: StorageGeneration,
	) -> Result<()>;
	/// Write `input` to a temporary object while hashing it.
	async fn stage_stream_at(
		&self,
		io: OutsideIo<'_>,
		tenant: &str,
		input: BlobReader,
	) -> Result<StagedBlob>;
	/// Conditionally copy a staged object to `generation`'s key, then remove
	/// the temporary object.
	async fn publish_staged_at(
		&self,
		io: OutsideIo<'_>,
		staged: StagedBlob,
		generation: StorageGeneration,
	) -> Result<PutResult>;
	/// Idempotently remove a staged temporary object.
	async fn abort_staged_at(&self, io: OutsideIo<'_>, staged: StagedBlob) -> Result<()>;
}

#[cfg(any(test, feature = "test-support"))]
pub mod memory;
