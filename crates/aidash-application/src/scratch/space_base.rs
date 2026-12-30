//! Store a Space Base as tenant-scoped, immutable blobs.
use crate::{Error, Result, ports::blob_store::BlobStore};
use aidash_domain::{capabilities::Digest, scratch::space_base::SpaceBaseManifest};
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncReadExt as _;

pub async fn put_manifest(
	store: &dyn BlobStore,
	tenant: &str,
	manifest: &SpaceBaseManifest,
) -> Result<(Digest, u64)> {
	let bytes = manifest.canonical_bytes();
	let size = bytes.len() as u64;
	let digest = Digest::from_bytes(Sha256::digest(&bytes).into());
	store
		.put_if_absent(tenant, digest, size, Box::pin(std::io::Cursor::new(bytes)))
		.await?;
	Ok((digest, size))
}

pub async fn read_manifest(
	store: &dyn BlobStore,
	tenant: &str,
	digest: Digest,
	size: u64,
) -> Result<SpaceBaseManifest> {
	let reader = store
		.get(tenant, digest, None)
		.await?
		.ok_or_else(|| Error::NotFound("Space Base manifest".into()))?;
	let mut bytes = Vec::new();
	reader
		.take(size.saturating_add(1))
		.read_to_end(&mut bytes)
		.await
		.map_err(|e| {
			Error::upstream(
				crate::upstream::Service::BlobStore,
				"read manifest",
				e.to_string(),
			)
		})?;
	if bytes.len() as u64 != size {
		return Err(Error::Invalid("Space Base manifest size mismatch".into()));
	}
	Ok(SpaceBaseManifest::read(&bytes, digest)?)
}

/// A committed change to apply to a retained upper before starting commands.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct LayerPatch {
	pub id: uuid::Uuid,
	pub digest: String,
	pub manifest_bytes: u64,
}

/// Immutable inputs for one Task Layer at its current execution generation.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TaskPlacement {
	#[serde(flatten)]
	pub fence: aidash_domain::scratch::execution_pod::ExecutionFence,
	pub scratch_space_id: uuid::Uuid,
	pub layer_id: uuid::Uuid,
	pub capacity: aidash_domain::scratch::execution_pod::PodCapacity,
	/// Sent as settings.task_reservation. The Runner validates placement keys separately.
	#[serde(skip)]
	pub reservation: Option<aidash_domain::scratch::execution_pod::TaskPodReservation>,
	pub base_manifest: String,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub patch: Option<LayerPatch>,
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub inherited: Option<LayerPatch>,
	pub manifest_bytes: u64,
}

/// The Runner caches blobs across Space Base versions. Each sender has
/// a distinct owner token, including a restarted worker on the same server.
#[derive(Clone)]
pub struct StagingClaim {
	pub tenant: String,
	pub space: uuid::Uuid,
	pub endpoint: String,
	pub digest: Digest,
	pub owner: uuid::Uuid,
}

#[derive(Clone, Copy)]
pub enum StagingAction {
	Take,
	Renew,
	Release,
}

/// Resolve existing placements for monitoring and cleanup without creating a new Pod.
#[async_trait::async_trait]
pub trait TaskPodDirectory: Send + Sync {
	/// A claim lasts 60 seconds. Only its current owner can renew or release it.
	/// On `Take` or `Renew`, returns a conservative lower bound on the remaining
	/// lease duration after row-lock and commit delays, or `None` when another
	/// sender owns the claim or lock contention prevented acquiring it.
	/// On `Release`, returns `Some(Duration::ZERO)` when this owner removed its
	/// own claim, or `None` when the claim had already lapsed or moved.
	async fn staging_claim(
		&self,
		claim: &StagingClaim,
		action: StagingAction,
	) -> Result<Option<std::time::Duration>>;

	/// Check both generations and ownership of this exact Layer in its Scratch
	/// Space before issuing a lease, including for stopped-Pod cleanup.
	/// Return the deadline and the claim UID observed for this Layer at that check.
	async fn lease(
		&self,
		outside: &mut crate::OutsideTx,
		placement: &TaskPlacement,
		cleanup: bool,
	) -> Result<(i64, Option<String>)>;

	/// The Runner refusal that keeps the first Pod of `placement` from starting
	/// and that only a person can end, while its volume has no claim (#2824).
	async fn first_start_refusal(
		&self,
		outside: &mut crate::OutsideTx,
		placement: &TaskPlacement,
	) -> Result<Option<crate::ports::capabilities::execution_pod::RunnerRefusal>>;

	async fn placements(
		&self,
		outside: &mut crate::OutsideTx,
		space: Option<uuid::Uuid>,
		run: Option<uuid::Uuid>,
		operation: Option<uuid::Uuid>,
	) -> Result<Vec<TaskPlacement>>;

	/// A Space Base segment the Runner accepted counts as a Runner observation
	/// (ADR 0195): extend the live lease of every Task Pod still `provisioning`
	/// for `space`. A lease that already lapsed is never revived.
	async fn extend_staging_leases(&self, space: uuid::Uuid) -> Result<()>;

	/// Whether the server saw this placement's Pod run (#1731: a command runs
	/// only on a Pod the server saw Running). Never waits.
	async fn pod_start(
		&self,
		_outside: &mut crate::OutsideTx,
		_placement: &TaskPlacement,
	) -> Result<PodStart> {
		Ok(PodStart::Running)
	}
}

/// What the server saw of a placed Task Pod (#1731).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PodStart {
	/// The server saw it Running.
	Running,
	/// Still Provisioning: ask again later.
	Starting,
	/// This generation will not run: another replaced it, or it stopped.
	Replaced,
}

/// Publish a manifest only against the current version observed by its author.
/// Task Layers continue to reference the exact version chosen at placement.
#[async_trait::async_trait]
pub trait SpaceBaseRepository: Send + Sync {
	async fn publish(
		&self,
		outside: &mut crate::OutsideTx,
		tenant: &str,
		space: uuid::Uuid,
		expected: Option<Digest>,
		manifest: &SpaceBaseManifest,
	) -> Result<Digest>;
}
