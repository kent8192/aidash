//! Capture provenance of a Task Layer's copies (#1577). The Space Base
//! versions a copy was taken against stay pinned while a capture names them,
//! and a verified capture keeps its blob.
use super::{lifecycle::Capture, *};
use crate::apps::execution::models::task_pods::LayerCapture;
use crate::database::native::Transaction;
use aidash_domain::scratch::lifecycle::CheckpointKey;

async fn history(tx: &mut Transaction, layer: &TaskLayer) -> Result<Vec<LayerCapture>> {
	Ok(LayerCapture::objects()
		.filter(LayerCapture::field_layer_id().eq(layer.id))
		.filter(LayerCapture::field_tenant().eq(layer.tenant.clone()))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?)
}

/// One capture of `layer`'s copy `stint` (a Stint id, or the row id of a
/// final checkpoint) taken against the Space Base versions `inputs` names.
fn record(
	layer: &TaskLayer,
	inputs: &Capture,
	stint: Uuid,
	fence: ExecutionFence,
	kind: &str,
	digest: Option<String>,
) -> Result<LayerCapture> {
	Ok(LayerCapture::build()
		.id(Uuid::new_v4())
		.tenant(layer.tenant.clone())
		.scratch_space_id(layer.scratch_space_id)
		.layer(layer.id)
		.stint_id(stint)
		.pod_id(fence.pod_id)
		.pod_generation(
			i64::try_from(fence.pod_generation.get())
				.map_err(|_| Error::Invalid("invalid Pod generation".into()))?,
		)
		.task_generation(
			i64::try_from(fence.task_generation.get())
				.map_err(|_| Error::Invalid("invalid Task generation".into()))?,
		)
		.kind(kind.to_owned())
		.digest(digest)
		.base_version_id(Some(inputs.base))
		.inherited_version_id(inputs.inherited)
		.space_ancestor_id(inputs.space_ancestor)
		.patch_version_id(inputs.patch_version)
		.captured_at(Utc::now())
		.finish())
}

async fn remember(
	tx: &mut Transaction,
	history: &mut Vec<LayerCapture>,
	capture: LayerCapture,
) -> Result<()> {
	if history.iter().any(|c| {
		c.stint_id == capture.stint_id
			&& c.digest == capture.digest
			&& c.kind == capture.kind
			&& c.base_version_id == capture.base_version_id
			&& c.inherited_version_id == capture.inherited_version_id
			&& c.space_ancestor_id == capture.space_ancestor_id
			&& c.patch_version_id == capture.patch_version_id
	}) {
		return Ok(());
	}
	LayerCapture::objects()
		.insert_with_executor(&mut **tx, &capture)
		.await
		.map_err(DbError::from)?;
	history.push(capture);
	Ok(())
}

/// The capture id of a checkpoint: its Stint, or the Layer for a final copy.
fn capture_id(layer: &TaskLayer, checkpoint: CheckpointKey) -> Uuid {
	match checkpoint {
		CheckpointKey::Stint(stint) => stint,
		CheckpointKey::Copy(id) => id,
		CheckpointKey::Final(_) => layer.id,
	}
}

/// Pin the exact lowers, Space ancestor and patch version before the Runner
/// starts writing a snapshot. A failed upload, a process restart or a rebase
/// while the snapshot streams must not collect what its capture provenance
/// names.
///
/// `layer` was read without a lock, so a rebase may already have moved it
/// and collected what it named. Every collector holds the Space lock; under
/// it the Layer must still name the same versions, or the snapshot is asked
/// again from a fresh read.
pub(super) async fn pin_inputs(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	layer: &TaskLayer,
	fence: ExecutionFence,
) -> Result<()> {
	let mut tx = store
		.control_pool
		.begin_with(
			outside,
			&aidash_application::tenancy::TenancyScope::tenant(&layer.tenant)?,
		)
		.await?;
	locks::space(&mut **tx, &layer.tenant, layer.scratch_space_id).await?;
	let unchanged = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(layer.id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.is_some_and(|now| {
			now.base_version_id == layer.base_version_id
				&& now.inherited_version_id == layer.inherited_version_id
				&& now.space_ancestor_id == layer.space_ancestor_id
				&& now.patch_version_id == layer.patch_version_id
		});
	if !unchanged {
		return Err(Error::Conflict(
			"the Task Layer moved before its snapshot inputs were pinned".into(),
		));
	}
	let mut rows = history(&mut tx, layer).await?;
	let inputs = Capture::of(layer, fence.task_generation);
	let capture = record(layer, &inputs, layer.id, fence, "inputs", None)?;
	remember(&mut tx, &mut rows, capture).await?;
	tx.commit().await?;
	Ok(())
}

/// Record the verified capture of a snapshot that reached the blob store. Its
/// inputs are the ones the snapshot was asked against, as on its checkpoint:
/// the Layer may have moved to another base or patch while the copy streamed.
pub(super) async fn captured(
	tx: &mut Transaction,
	rows: &lifecycle::Rows,
	checkpoint: CheckpointKey,
	digest: &str,
	inputs: &Capture,
) -> Result<()> {
	let layer = &rows.layer;
	let fence = ExecutionFence {
		pod_id: rows.pod.as_ref().map_or(layer.id, |p| p.id),
		pod_generation: rows
			.pod
			.as_ref()
			.and_then(|p| NonZeroU64::new(p.generation as u64))
			.unwrap_or(NonZeroU64::MIN),
		task_id: layer.task_id,
		task_generation: inputs.task_generation,
	};
	let mut captures = history(tx, layer).await?;
	let capture = record(
		layer,
		inputs,
		capture_id(layer, checkpoint),
		fence,
		"verified",
		Some(digest.to_owned()),
	)?;
	remember(tx, &mut captures, capture).await
}
