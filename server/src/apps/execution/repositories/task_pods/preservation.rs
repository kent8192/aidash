//! Capture provenance of a Task Layer's copies (#1577). The Space Base
//! versions a copy was taken against stay pinned while a capture names them,
//! and a verified capture keeps its blob.
use super::*;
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
/// final checkpoint) taken against its current Space Base versions.
fn record(
	layer: &TaskLayer,
	stint: Uuid,
	fence: ExecutionFence,
	kind: &str,
	digest: Option<String>,
) -> Result<LayerCapture> {
	Ok(LayerCapture::build()
		.id(Uuid::new_v4())
		.tenant(layer.tenant.clone())
		.scratch_space_id(layer.scratch_space_id)
		.layer_id(layer.id)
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
		.base_version_id(Some(layer.base_version_id))
		.inherited_version_id(layer.inherited_version_id)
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

/// Pin the exact lowers before the Runner starts writing a snapshot. A failed
/// upload or a process restart must not let a later rebase collect them.
pub(super) async fn pin_inputs(
	store: &Store,
	layer: &TaskLayer,
	fence: ExecutionFence,
) -> Result<()> {
	let mut tx = store
		.control_pool
		.begin(&aidash_application::tenancy::TenancyScope::tenant(
			&layer.tenant,
		)?)
		.await?;
	let mut rows = history(&mut tx, layer).await?;
	let capture = record(layer, layer.id, fence, "inputs", None)?;
	remember(&mut tx, &mut rows, capture).await?;
	tx.commit().await?;
	Ok(())
}

/// Record the verified capture of a snapshot that reached the blob store.
pub(super) async fn captured(
	tx: &mut Transaction,
	rows: &lifecycle::Rows,
	checkpoint: CheckpointKey,
	digest: &str,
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
		task_generation: generation(layer.task_generation)?,
	};
	let mut captures = history(tx, layer).await?;
	let capture = record(
		layer,
		capture_id(layer, checkpoint),
		fence,
		"verified",
		Some(digest.to_owned()),
	)?;
	remember(tx, &mut captures, capture).await
}
