//! A read-only view of a Task's upper on the volume its Layer holds: the
//! archive the Runner streams in its checkpoint answer (#1731, ADR 0180).
//! Only the Materializer opens a saved copy of that archive; every other
//! consumer reads the Checkpoint Tree it publishes (ADR 0255).
//!
//! The archive is spooled once into one verified file. Parsing, hashing and
//! range reads run on the blocking pool through `offload`, the only door into
//! the synchronous `archive` and `spool` modules (ADR 0255 section 4).
use super::*;
use aidash_application::ports::blob_store::BlobStore;
use aidash_domain::capabilities::Digest;
use aidash_integrations::runner::RunnerHttp;
use budget::ArchiveBudget;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use tokio::io::AsyncReadExt as _;

mod archive;
mod budget;
mod offload;
mod spool;
#[cfg(test)]
pub(super) mod tests;

pub(super) use offload::{SpoolPermit, VerifiedSpool};

#[derive(Clone, Copy, Deserialize, Debug, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Entry {
	File { offset: u64, size: u64 },
	Deleted,
	Opaque,
	Directory,
	Unsupported,
}

/// The upper as it is on the volume now, so writes after the last checkpoint
/// are in it.
pub(super) struct Snapshot {
	/// Boxed: the client is several times the size of the rest.
	runner: Box<RunnerHttp>,
	binding: TaskPlacement,
	/// The volume the server observed for this Layer.
	claim_uid: Option<String>,
	id: Uuid,
	budget: Arc<dyn ArchiveBudget>,
	/// The archive, spooled once.
	archive: tokio::sync::OnceCell<VerifiedSpool>,
}

/// Keeps the Runner's error typed so a caller can tell a Runner-side failure from a database one.
fn external(
	error: aidash_application::ports::capabilities::execution_pod::ExecutionPodError,
) -> Error {
	Error::from(error)
}

#[derive(Deserialize)]
pub(super) struct Member {
	#[serde(flatten)]
	pub entry: Entry,
	pub metadata: serde_json::Value,
}

/// Uncompressed file bytes a restore writes for the archive, counting each
/// hardlinked byte range once.
pub(super) fn restore_bytes(members: &BTreeMap<String, Member>) -> Result<u64> {
	let mut seen_ranges = BTreeSet::new();
	let mut total = 0u64;
	for member in members.values() {
		if let Entry::File { offset, size } = member.entry
			&& seen_ranges.insert((offset, size))
		{
			total = total
				.checked_add(size)
				.ok_or_else(|| Error::Invalid("restore size overflow".into()))?;
		}
	}
	Ok(total)
}

impl Snapshot {
	/// The upper on a volume the caller has placed, through the Runner.
	/// `claim_uid` pins the volume the Layer mounted (ADR 0217).
	pub fn from_volume(
		runner: RunnerHttp,
		binding: TaskPlacement,
		claim_uid: Option<String>,
	) -> Self {
		Self {
			runner: Box::new(runner),
			binding,
			claim_uid,
			id: Uuid::new_v4(),
			budget: budget::shared(),
			archive: tokio::sync::OnceCell::new(),
		}
	}

	pub async fn entries(&self) -> Result<BTreeMap<String, Entry>> {
		Ok(self
			.archive()
			.await?
			.members()
			.await?
			.into_iter()
			.map(|(p, m)| (p, m.entry))
			.collect())
	}

	/// The Runner stages no copy, so the server spools the archive once and
	/// reads members from the spool.
	async fn archive(&self) -> Result<&VerifiedSpool> {
		self.archive
			.get_or_try_init(|| async {
				crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
					async |outside| {
						let reader = self
							.runner
							.snapshot_stream(
								outside,
								&aidash_application::ports::capabilities::runner::stint_snapshot(
									self.id,
									self.claim_uid.as_deref(),
								),
								&self.binding,
							)
							.await
							.map_err(external)?;
						VerifiedSpool::fill(self.budget.clone(), reader, None).await
					},
				))
				.await
			})
			.await
	}
}

/// Stream a blob from the durable store and verify its SHA-256 digest without
/// buffering the entire object in memory.
pub(super) async fn stream_verified_blob(
	blobs: &dyn BlobStore,
	tenant: &str,
	digest: Digest,
) -> Result<u64> {
	let mut reader = blobs
		.get(tenant, digest, None)
		.await?
		.ok_or_else(|| Error::NotFound(format!("missing Task Layer object {digest}")))?;
	let mut sha = Sha256::new();
	let mut buf = vec![0u8; 64 * 1024];
	let mut total = 0u64;
	loop {
		let n = reader.read(&mut buf).await?;
		if n == 0 {
			break;
		}
		sha.update(&buf[..n]);
		total = total
			.checked_add(n as u64)
			.ok_or_else(|| Error::Invalid("blob size overflow".into()))?;
	}
	if Digest::from_bytes(sha.finalize().into()) != digest {
		return Err(Error::Conflict(format!(
			"Task Layer object {digest} digest mismatch"
		)));
	}
	Ok(total)
}

/// Spool a durable archive blob while verifying its SHA-256 digest.
#[cfg(test)]
pub(super) async fn spool_verified_blob(
	blobs: &dyn BlobStore,
	tenant: &str,
	digest: Digest,
) -> Result<VerifiedSpool> {
	let reader = blobs
		.get(tenant, digest, None)
		.await?
		.ok_or_else(|| Error::NotFound(format!("missing Task Layer archive {digest}")))?;
	VerifiedSpool::fill(budget::shared(), reader, Some(digest)).await
}

/// Reserve spool bytes from the process archive budget before claiming the
/// work that needs them (ADR 0255 §3b).
pub(super) async fn spool_permit(bytes: u64) -> Result<SpoolPermit> {
	SpoolPermit::reserve(budget::shared(), bytes).await
}

/// Check at process start that archives can be spooled here.
pub(super) async fn check_spool() -> Result<()> {
	budget::check_settings()?;
	offload::probe(budget::shared()).await
}

/// The largest archive one spool may hold.
pub(super) fn spool_capacity() -> u64 {
	budget::shared().spool_capacity()
}

/// Spool a durable archive blob into `permit`, verifying its digest.
pub(super) async fn spool_reserved_blob(
	permit: SpoolPermit,
	blobs: &dyn BlobStore,
	tenant: &str,
	digest: Digest,
) -> Result<VerifiedSpool> {
	let reader = blobs
		.get(tenant, digest, None)
		.await?
		.ok_or_else(|| Error::NotFound(format!("missing Task Layer archive {digest}")))?;
	VerifiedSpool::fill_reserved(permit, reader, Some(digest)).await
}
