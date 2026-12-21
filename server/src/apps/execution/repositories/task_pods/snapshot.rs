//! A read-only view of a Task's upper: the archive the Runner streams in its
//! checkpoint answer while the Layer holds its volume, else the saved copy of
//! that archive in the blob store (#1731, ADR 0180).
//!
//! The archive is spooled once into one verified file. Parsing, hashing and
//! range reads run on the blocking pool through `offload`, the only door into
//! the synchronous `archive` and `spool` modules (ADR 0239 section 4).
use super::*;
use crate::apps::execution::models::task_pods::LayerCheckpoint;
use aidash_application::ports::blob_store::BlobStore;
use aidash_domain::capabilities::Digest;
use aidash_domain::scratch::lifecycle::CheckpointState;
use aidash_integrations::runner::RunnerHttp;
use budget::ArchiveBudget;
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::io::AsyncReadExt as _;

mod archive;
mod budget;
mod offload;
mod spool;
#[cfg(test)]
pub(super) mod tests;

pub(super) use offload::{RangeReader, SpoolPermit, VerifiedSpool};

#[derive(Clone, Copy, Deserialize, Debug, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Entry {
	File { offset: u64, size: u64 },
	Deleted,
	Opaque,
	Directory,
	Unsupported,
}

pub(super) struct Snapshot {
	source: Source,
	pub binding: TaskPlacement,
	pub id: Uuid,
	budget: Arc<dyn ArchiveBudget>,
	/// The archive, spooled once.
	archive: tokio::sync::OnceCell<VerifiedSpool>,
}

/// Only the blob-backed constructors below can produce a saved copy.
/// Locked Fold and Stint callers cannot pass a live volume reader.
pub(super) struct SavedSnapshot(Snapshot);

impl std::ops::Deref for SavedSnapshot {
	type Target = Snapshot;

	fn deref(&self) -> &Snapshot {
		&self.0
	}
}

/// Where a Snapshot reads the Layer's upper.
enum Source {
	/// The Runner streams it from the Layer's volume. Boxed: the client is
	/// several times the size of the stored variant.
	Runner(Box<RunnerHttp>),
	/// The immutable archive streamed when the copy was taken.
	Stored {
		blobs: std::sync::Arc<dyn BlobStore>,
		tenant: String,
		digest: Digest,
	},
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

impl Snapshot {
	fn with(source: Source, binding: TaskPlacement) -> Self {
		Self {
			source,
			binding,
			id: Uuid::new_v4(),
			budget: budget::shared(),
			archive: tokio::sync::OnceCell::new(),
		}
	}

	/// The upper on a volume the caller has placed, through the Runner.
	pub fn from_volume(runner: RunnerHttp, binding: TaskPlacement) -> Self {
		Self::with(Source::Runner(Box::new(runner)), binding)
	}

	/// The saved copy of a Layer without a volume; `None` while it holds
	/// one, has no copy, or was discarded.
	pub async fn of_copy(
		store: &Store,
		tx: &mut dyn TransactionExecutor,
		pod: &TaskPod,
	) -> Result<Option<Self>> {
		let (layer, binding) = super::pinned_layer(tx, pod).await?;
		if layer.has_volume {
			return Ok(None);
		}
		Self::copy_of(store, tx, &layer, binding).await
	}

	/// The saved copy of a Layer with a known digest, read from the blob store
	/// without contacting the Runner (#1735).
	pub(super) async fn saved_of_digest(
		blobs: std::sync::Arc<dyn BlobStore>,
		tx: &mut dyn TransactionExecutor,
		layer: &TaskLayer,
		digest: Digest,
	) -> Result<SavedSnapshot> {
		Ok(SavedSnapshot(Self::with(
			Source::Stored {
				blobs,
				tenant: layer.tenant.clone(),
				digest,
			},
			stored_placement(tx, layer).await?,
		)))
	}

	/// The Layer's newest saved copy, if any, read from the blob store without
	/// contacting the Runner (#1735). `None` when the Layer has no saved copy
	/// or was discarded.
	pub(super) async fn saved_of(
		blobs: std::sync::Arc<dyn BlobStore>,
		tx: &mut dyn TransactionExecutor,
		layer: &TaskLayer,
	) -> Result<Option<SavedSnapshot>> {
		if layer.discarded {
			return Ok(None);
		}
		let Some(digest) = saved_copy(tx, layer).await? else {
			return Ok(None);
		};
		Ok(Some(Self::saved_of_digest(blobs, tx, layer, digest).await?))
	}

	async fn copy_of(
		store: &Store,
		tx: &mut dyn TransactionExecutor,
		layer: &TaskLayer,
		binding: TaskPlacement,
	) -> Result<Option<Self>> {
		if layer.discarded {
			return Ok(None);
		}
		let Some(digest) = saved_copy(tx, layer).await? else {
			return Ok(None);
		};
		Ok(Some(Self::with(
			Source::Stored {
				blobs: store.capabilities.blob_store().await?,
				tenant: layer.tenant.clone(),
				digest,
			},
			binding,
		)))
	}

	pub async fn entries(&self) -> Result<BTreeMap<String, Entry>> {
		Ok(self
			.members()
			.await?
			.into_iter()
			.map(|(p, m)| (p, m.entry))
			.collect())
	}

	pub async fn members(&self) -> Result<BTreeMap<String, Member>> {
		self.archive().await?.members().await
	}

	/// The members a volume reclamation reads. The Runner streams the
	/// archive from the volume itself, so it is always local.
	pub async fn members_for_release(&self) -> Result<BTreeMap<String, Member>> {
		self.members().await
	}

	/// The Layer's upper as the Runner streams it in the checkpoint answer
	/// (#1731), or its saved copy: the Runner stages no copy, so the server
	/// spools the archive once and reads members from the spool.
	async fn archive(&self) -> Result<&VerifiedSpool> {
		self.archive
			.get_or_try_init(|| async {
				match &self.source {
					Source::Stored {
						blobs,
						tenant,
						digest,
					} => spool_blob(self.budget.clone(), blobs.as_ref(), tenant, *digest).await,
					Source::Runner(runner) => {
						let reader = runner
							.snapshot_stream(
								&serde_json::json!({"stint_id": self.id}),
								&self.binding,
							)
							.await
							.map_err(external)?;
						VerifiedSpool::fill(self.budget.clone(), reader, None).await
					}
				}
			})
			.await
	}

	/// The spooled archive, shared with whoever keeps it past this Snapshot.
	pub async fn spool(&self) -> Result<VerifiedSpool> {
		Ok(self.archive().await?.clone())
	}

	/// The digest of one file member's range.
	pub async fn digest(&self, offset: u64, size: u64) -> Result<Digest> {
		self.archive().await?.digest(offset, size).await
	}

	/// The digest of every range; a hardlinked range is hashed once.
	pub async fn digests(
		&self,
		ranges: impl IntoIterator<Item = (u64, u64)>,
	) -> Result<std::collections::HashMap<(u64, u64), Digest>> {
		self.archive().await?.digests(ranges).await
	}

	/// One file member's bytes in memory.
	pub async fn read(&self, offset: u64, size: u64) -> Result<Vec<u8>> {
		self.archive().await?.read(offset, size).await
	}

	/// A streaming reader of one file member.
	pub async fn reader(&self, offset: u64, size: u64) -> Result<RangeReader> {
		self.archive().await?.reader(offset, size)
	}
}

async fn stored_placement(
	tx: &mut dyn TransactionExecutor,
	layer: &TaskLayer,
) -> Result<TaskPlacement> {
	let version = SpaceBaseVersion::objects()
		.filter(SpaceBaseVersion::field_id().eq(layer.base_version_id))
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or(Error::Forbidden)?;
	let pod = TaskPod::objects()
		.filter(TaskPod::field_layer_id().eq(Some(layer.id)))
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or(Error::Forbidden)?;
	to_binding(&pod, layer, version)
}

/// A Stowed Layer restores its selected copy. A live Layer uses the newest
/// saved checkpoint even if its Pod originally restored an older one.
pub(super) async fn saved_copy(
	tx: &mut dyn TransactionExecutor,
	layer: &TaskLayer,
) -> Result<Option<Digest>> {
	let digest = match layer.restore.as_ref().filter(|_| !layer.has_volume) {
		Some(digest) => Some(digest.clone()),
		None => LayerCheckpoint::objects()
			.filter(LayerCheckpoint::field_layer_id().eq(layer.id))
			.filter(LayerCheckpoint::field_state().eq(CheckpointState::Saved.as_str().to_owned()))
			.all_with_executor(tx)
			.await
			.map_err(DbError::from)?
			.into_iter()
			.filter(|c| c.digest.is_some())
			.max_by_key(|c| c.position)
			.and_then(|c| c.digest),
	};
	digest
		.map(|d| {
			d.parse()
				.map_err(|_| Error::Invalid("invalid Task Layer copy digest".into()))
		})
		.transpose()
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
pub(super) async fn spool_verified_blob(
	blobs: &dyn BlobStore,
	tenant: &str,
	digest: Digest,
) -> Result<VerifiedSpool> {
	spool_blob(budget::shared(), blobs, tenant, digest).await
}

/// Reserve spool bytes from the process archive budget before claiming the
/// work that needs them (ADR 0239 §3b).
pub(super) async fn spool_permit(bytes: u64) -> Result<SpoolPermit> {
	SpoolPermit::reserve(budget::shared(), bytes).await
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

async fn spool_blob(
	budget: Arc<dyn ArchiveBudget>,
	blobs: &dyn BlobStore,
	tenant: &str,
	digest: Digest,
) -> Result<VerifiedSpool> {
	let reader = blobs
		.get(tenant, digest, None)
		.await?
		.ok_or_else(|| Error::NotFound(format!("missing Task Layer archive {digest}")))?;
	VerifiedSpool::fill(budget, reader, Some(digest)).await
}
