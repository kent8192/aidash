//! Readers of a published Checkpoint Tree (ADR 0255 §2c) for its
//! consumers: child and retry inheritance, Stowed reads, Fold, Stint Rebase,
//! inspection and restore sizing. Each consumer applies its own patch
//! semantics on top.
use super::super::{
	SpaceAncestor,
	boot_patch::BootPatch,
	fold::{self, Files, UNSUPPORTED_KIND, cannot_represent},
};
use super::derive::{LAYOUT_JSON, UPPER_JSON};
use crate::{
	Error, Result,
	apps::execution::models::task_pods::{LayerCheckpoint, SpaceBaseVersion},
};
use aidash_application::ports::blob_store::BlobStore;
use aidash_domain::scratch::fold::MAX_BYTES;
use aidash_domain::scratch::lifecycle::{
	MaterializationError, MaterializationErrorKind, MaterializationState,
};
use reinhardt::{
	core::exception::Error as DbError,
	db::{backends::TransactionExecutor, orm::Model},
};
use std::collections::BTreeMap;
use uuid::Uuid;

/// A published tree with its three versions.
#[derive(Clone, Debug)]
pub(in super::super) struct ReadyTree {
	pub checkpoint: Uuid,
	/// The Space Base the captured files were built over. The Layer may have
	/// been rebased since; `None` for a copy saved without its provenance.
	pub space_ancestor: Option<SpaceAncestor>,
	/// The Layer's own base when the copy was captured, under the same rule.
	pub captured_base: Option<Uuid>,
	/// The boot patch the Layer had then, and whether its volume held it.
	pub patch: Option<BootPatch>,
	pub upper_manifest: SpaceBaseVersion,
	pub effective_work: SpaceBaseVersion,
	pub inherited_layout: SpaceBaseVersion,
}

/// Where a checkpoint's tree is, for a consumer deciding what to do.
#[derive(Clone, Debug)]
#[allow(clippy::large_enum_variant)]
pub(in super::super) enum TreeStatus {
	/// Nobody asked for it, or the request was invalidated.
	NotRequested,
	/// Being built; the consumer waits.
	Pending,
	/// The Tenant's storage cannot hold it now; the consumer waits.
	QuotaBlocked,
	/// It will never be built: a terminal failure distinct from pending.
	Failed(MaterializationError),
	Ready(ReadyTree),
}

/// The tree of the checkpoint stored as `checkpoint`; `None` when the
/// checkpoint is gone.
pub(in super::super) async fn tree_of(
	tx: &mut dyn TransactionExecutor,
	checkpoint: Uuid,
) -> Result<Option<TreeStatus>> {
	let Some(row) = LayerCheckpoint::objects()
		.filter(LayerCheckpoint::field_id().eq(checkpoint))
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(None);
	};
	let error = match (
		row.materialization_error_kind.as_deref(),
		&row.materialization_error_detail,
	) {
		(Some(kind), Some(detail)) => Some(MaterializationError {
			kind: MaterializationErrorKind::parse(kind)
				.ok_or_else(|| Error::Invalid("invalid materialization error kind".into()))?,
			detail: detail.clone(),
		}),
		_ => None,
	};
	let state = MaterializationState::parse(&row.materialization_state)
		.ok_or_else(|| Error::Invalid("invalid materialization state".into()))?;
	Ok(Some(match state {
		MaterializationState::NotRequested => TreeStatus::NotRequested,
		MaterializationState::Pending => TreeStatus::Pending,
		MaterializationState::QuotaBlocked => TreeStatus::QuotaBlocked,
		MaterializationState::Failed => {
			TreeStatus::Failed(error.ok_or_else(|| {
				Error::Invalid("a failed materialization records no error".into())
			})?)
		}
		MaterializationState::Ready => {
			// A ready tree records its verified restore footprint too; restore
			// sizing reads it from the row.
			let (Some(upper), Some(work), Some(layout), Some(_), Some(_)) = (
				row.output_upper_manifest_version_id,
				row.output_effective_work_version_id,
				row.output_inherited_layout_version_id,
				row.retained_bytes,
				row.restore_uncompressed_bytes,
			) else {
				return Err(Error::Invalid(
					"a ready Checkpoint Tree names no outputs".into(),
				));
			};
			TreeStatus::Ready(ReadyTree {
				checkpoint,
				space_ancestor: row
					.space_ancestor_id
					.or(row.input_base_version_id)
					.map(|id| SpaceAncestor {
						id,
						seq: row.space_ancestor_seq,
					}),
				captured_base: row.input_base_version_id,
				patch: BootPatch::captured(&row)?,
				upper_manifest: version(&mut *tx, upper).await?,
				effective_work: version(&mut *tx, work).await?,
				inherited_layout: version(&mut *tx, layout).await?,
			})
		}
	}))
}

async fn version(tx: &mut dyn TransactionExecutor, id: Uuid) -> Result<SpaceBaseVersion> {
	SpaceBaseVersion::objects()
		.filter(SpaceBaseVersion::field_id().eq(id))
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or_else(|| Error::NotFound(format!("Checkpoint Tree version {id}")))
}

fn manifest(version: &SpaceBaseVersion) -> (&str, u64) {
	(
		&version.digest,
		u64::try_from(version.manifest_bytes).unwrap_or_default(),
	)
}

/// The merged work tree a child inherits, before any consumer patch.
pub(in super::super) async fn effective_work(
	blobs: &dyn BlobStore,
	tenant: &str,
	tree: &ReadyTree,
) -> Result<Files> {
	let (digest, bytes) = manifest(&tree.effective_work);
	fold::load_base_with(blobs, tenant, digest, bytes).await
}

async fn json_member(
	blobs: &dyn BlobStore,
	tenant: &str,
	version: &SpaceBaseVersion,
	name: &str,
) -> Result<BTreeMap<String, serde_json::Value>> {
	let (digest, bytes) = manifest(version);
	let members = fold::load_base_with(blobs, tenant, digest, bytes).await?;
	let id = members
		.get(name)
		.ok_or_else(|| Error::Invalid(format!("Checkpoint Tree version lacks {name}")))?;
	Ok(serde_json::from_slice(
		&fold::blob_with(blobs, tenant, *id, MAX_BYTES).await?,
	)?)
}

/// The complete layout a Runner restores. A member the tree recorded but no
/// restore can recreate refuses the read, as a live hand-off would.
pub(in super::super) async fn inherited_layout(
	blobs: &dyn BlobStore,
	tenant: &str,
	tree: &ReadyTree,
) -> Result<BTreeMap<String, serde_json::Value>> {
	let layout = json_member(blobs, tenant, &tree.inherited_layout, LAYOUT_JSON).await?;
	if let Some((path, _)) = layout
		.iter()
		.find(|(_, entry)| entry["kind"] == UNSUPPORTED_KIND)
	{
		return Err(cannot_represent(path));
	}
	Ok(layout)
}

/// Every entry physically present in the archive: its layout entry (kind,
/// metadata, `ctime_ns`, symlink, hardlink, FIFO; whiteouts are `deleted`,
/// opaque directories `opaque`) plus a file's `digest` and `size`.
pub(in super::super) async fn upper_manifest(
	blobs: &dyn BlobStore,
	tenant: &str,
	tree: &ReadyTree,
) -> Result<BTreeMap<String, serde_json::Value>> {
	json_member(blobs, tenant, &tree.upper_manifest, UPPER_JSON).await
}
