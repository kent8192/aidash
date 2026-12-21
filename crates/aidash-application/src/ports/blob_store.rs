//! Tenant-isolated, immutable content-addressed blob storage.
use std::{ops::Range, pin::Pin};

use aidash_domain::capabilities::Digest;
use async_trait::async_trait;
use tokio::io::AsyncRead;

use crate::Result;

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

/// Callers authorize access and coordinate publication and deletion with references.
/// Implementations verify size and SHA-256 before atomically exposing a new blob;
/// a concurrent writer must never overwrite an existing blob. Range ends are exclusive.
#[async_trait]
pub trait BlobStore: Send + Sync {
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
	async fn get(
		&self,
		tenant: &str,
		digest: Digest,
		range: Option<Range<u64>>,
	) -> Result<Option<BlobReader>>;
	async fn exists(&self, tenant: &str, digest: Digest) -> Result<bool>;
	async fn delete(&self, tenant: &str, digest: Digest) -> Result<()>;
	/// Remove all committed and temporary objects belonging to a Tenant.
	async fn delete_tenant(&self, tenant: &str) -> Result<()>;
	/// Whether `get()` guarantees immutable object version, Tenant scope,
	/// exact byte length, and verified SHA-256 without pre-egress spooling
	/// (ADR 0246). Defaults to `false` (fail-closed: spool and verify first).
	fn guarantees_immutable_read_integrity(&self) -> bool {
		false
	}
}

#[cfg(any(test, feature = "test-support"))]
pub mod memory;
