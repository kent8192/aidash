//! Retire Folded bytes after the final writer and its pending checkpoints stop.
use super::{unsaved, *};
use crate::apps::execution::models::task_pods::LayerCheckpoint;
use crate::database::native::{Transaction, query};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use reinhardt::query::{
	Expr, ExprTrait as _, JoinType, Order, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};

/// Delete the volume of one ended Task Layer whose newest checkpoint is saved in
/// the BlobStore (#1384 decision 6, #1402 decision 1). Nothing is lost: the
/// checkpoint and the Layer's stored versions stay until a participant clears
/// them or the Thread is deleted, and its tree is read from them. A Layer whose
/// newest checkpoint is not in the BlobStore (a network disk) keeps its volume.
pub(crate) async fn release(store: &Store) -> Result<()> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
	let mut tx = store.control_pool.begin(&scope).await?;
	// The newest checkpoint is the prune checkpoint, a full copy of what the
	// volume still holds, so older lost or network ones no longer matter (#1402).
	let saved = unsaved::newest()
		.and_where(Expr::col(("newest", "state")).eq("saved"))
		.to_owned();
	// A Layer no Stint ran on never wrote anything private: nothing to save.
	let untouched = Expr::col("last_stint_id").is_null().and(Expr::not_exists(
		Query::select()
			.expr(Expr::value(1))
			.from("execution_layer_checkpoints")
			.and_where(Expr::col("layer_id").equals(("execution_task_layers", "id")))
			.to_owned(),
	));
	let candidate = query(
		&Query::select()
			.column(("execution_task_layers", "id"))
			.column(("execution_task_layers", "tenant"))
			.column(("execution_task_layers", "scratch_space_id"))
			.column(("execution_task_layers", "task_id"))
			.from("execution_task_layers")
			.join(
				JoinType::InnerJoin,
				"execution_task_pods",
				Expr::col(("execution_task_pods", "layer_id"))
					.equals(("execution_task_layers", "id")),
			)
			.join(
				JoinType::InnerJoin,
				"tasks",
				Expr::col(("tasks", "id")).equals(("execution_task_layers", "task_id")),
			)
			.and_where(Expr::col(("tasks", "status")).is_in([
				"COMPLETED",
				"CANCELLED",
				"ABANDONED",
				"FAILED",
			]))
			.and_where(Expr::col(("execution_task_pods", "state")).is_in(["stopped", "lost"]))
			.and_where(Expr::col("pruned_generation").equals("task_generation"))
			.and_where(Expr::col("released_at").is_null())
			.and_where(Expr::col("discarded_at").is_null())
			.and_where(
				Expr::col("prune_retry_at")
					.is_null()
					.or(Expr::col("prune_retry_at").lte(Expr::value(Utc::now()))),
			)
			.and_where(untouched.or(Expr::exists(saved)))
			.order_by(("execution_task_layers", "last_active_at"), Order::Asc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?;
	let Some(row) = candidate else {
		return Ok(());
	};
	let id: Uuid = row.try_get("id")?;
	let task: Uuid = row.try_get("task_id")?;
	let tenant: String = row.try_get("tenant")?;
	let space: Uuid = row.try_get("scratch_space_id")?;
	drop(tx);
	release_layer(store, &tenant, space, id, task).await?;
	Ok(())
}

/// Release a specific ended Task Layer if it is pruned and saved (or untouched).
/// Returns `true` if the Pod/PVC was deleted.
pub(super) async fn release_layer(
	store: &Store,
	tenant: &str,
	space: Uuid,
	id: Uuid,
	task: Uuid,
) -> Result<bool> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
	let mut tx = store.control_pool.begin(&scope).await?;
	if !inspection::task_info(&mut *tx, task, true)
		.await?
		.is_some_and(|(_, s)| s.is_terminal())
	{
		return Ok(false);
	}
	lock_space(&mut *tx, tenant, space).await?;
	let Some(pod) = TaskPod::objects()
		.filter(TaskPod::field_layer_id().eq(Some(id)))
		.filter(TaskPod::field_task_id().eq(Some(task)))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.filter(|pod| matches!(pod.state.as_str(), "stopped" | "lost"))
	else {
		return Ok(false);
	};
	let Some(mut layer) = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(id))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.filter(|layer| {
			layer.released_at.is_none()
				&& layer.discarded_at.is_none()
				&& layer.unsaved_at.is_none()
				&& layer.pruned_generation == Some(layer.task_generation)
				&& layer.task_id == task
		})
	else {
		return Ok(false);
	};
	let checkpoints = LayerCheckpoint::objects()
		.filter(LayerCheckpoint::field_layer_id().eq(id))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?;
	let untouched = layer.last_stint_id.is_none() && checkpoints.is_empty();
	let newest = checkpoints.iter().max_by_key(|c| (c.ended_at, c.id));
	if !untouched
		&& !newest.is_some_and(|c| {
			c.state == "saved"
				&& c.pod_id == pod.id
				&& c.pod_generation == pod.generation
				&& c.task_generation == layer.task_generation
		}) {
		return Ok(false);
	}
	// A saved row proves a previous upload. Recheck the bytes at deletion,
	// including a prior restore whose recorded footprint can now be stale.
	match fold::verify_pruned_layer(store, &mut tx, tenant, &layer, newest).await {
		Ok(bytes) => layer.restore_bytes = Some(bytes),
		Err(error) => {
			tracing::warn!(%error, layer_id = %id, "Retaining unverifiable Task Layer");
			layer.prune_retry_at = Some(Utc::now() + chrono::Duration::seconds(15));
			TaskLayer::objects()
				.save_with_executor(&mut *tx, &layer)
				.await
				.map_err(DbError::from)?;
			tx.commit().await?;
			return Ok(false);
		}
	}
	layer.prune_retry_at = None;
	let binding = pinned_placement(&mut *tx, &pod).await?;
	use aidash_application::ports::capabilities::execution_pod::ExecutionPodRuntime as _;
	bound_runner(store, tenant, binding)
		.await?
		.delete(&space.to_string())
		.await
		.map_err(Error::from)?;
	TaskPod::objects()
		.delete_with_executor(&mut *tx, pod.id)
		.await
		.map_err(DbError::from)?;
	layer.released_at = Some(Utc::now());
	TaskLayer::objects()
		.save_with_executor(&mut *tx, &layer)
		.await
		.map_err(DbError::from)?;
	let freed_bytes = pod.storage_bytes.max(0) as u64;
	let restore_bytes = layer.restore_bytes;
	tx.commit().await?;
	metrics::counter!(
		"aidash_task_layer_offloads_total",
		"tier" => "terminal_saved",
		"outcome" => "released"
	)
	.increment(1);
	metrics::counter!(
		"aidash_task_layer_offload_freed_bytes_total",
		"tier" => "terminal_saved"
	)
	.increment(freed_bytes);
	if let Some(bytes) = restore_bytes {
		metrics::histogram!("aidash_task_layer_offload_restore_bytes").record(bytes as f64);
	}
	tracing::info!(
		task_id = %task,
		layer_id = %id,
		pod_id = %pod.id,
		scratch_space_id = %space,
		freed_bytes,
		?restore_bytes,
		"Released ended Task Layer volume"
	);
	Ok(true)
}

pub(crate) async fn deliver(store: &Store) -> Result<()> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
	let mut tx = store.control_pool.begin(&scope).await?;
	let busy = Query::select()
		.expr(Expr::value(1))
		.from("execution_layer_checkpoints")
		.and_where(Expr::col("layer_id").equals(("execution_task_layers", "id")))
		.and_where(Expr::col("state").is_in(["pending", "uploaded"]))
		.to_owned();
	let candidate = query(
		&Query::select()
			.column(("execution_task_layers", "id"))
			.column(("execution_task_layers", "tenant"))
			.column(("execution_task_layers", "scratch_space_id"))
			.column(("execution_task_layers", "task_id"))
			.from("execution_task_layers")
			.join(
				JoinType::InnerJoin,
				"execution_task_pods",
				Expr::col(("execution_task_pods", "layer_id"))
					.equals(("execution_task_layers", "id")),
			)
			.join(
				JoinType::InnerJoin,
				"tasks",
				Expr::col(("tasks", "id")).equals(("execution_task_layers", "task_id")),
			)
			.and_where(Expr::col(("tasks", "status")).is_in([
				"COMPLETED",
				"CANCELLED",
				"ABANDONED",
				"FAILED",
			]))
			.and_where(Expr::col(("execution_task_pods", "state")).is_in(["stopped", "lost"]))
			.and_where(
				Expr::col("pruned_generation")
					.is_null()
					.or(Expr::col("pruned_generation").ne(Expr::col("task_generation"))),
			)
			.and_where(
				Expr::col("prune_retry_at")
					.is_null()
					.or(Expr::col("prune_retry_at").lte(Expr::value(Utc::now()))),
			)
			.and_where(Expr::not_exists(busy))
			.order_by(("execution_task_layers", "last_active_at"), Order::Asc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?;
	let Some(row) = candidate else {
		return Ok(());
	};
	let id: Uuid = row.try_get("id")?;
	let task: Uuid = row.try_get("task_id")?;
	let tenant: String = row.try_get("tenant")?;
	let space: Uuid = row.try_get("scratch_space_id")?;
	drop(tx);
	deliver_layer(store, id, task, &tenant, space).await
}

pub(super) async fn deliver_layer(
	store: &Store,
	id: Uuid,
	task: Uuid,
	tenant: &str,
	space: Uuid,
) -> Result<()> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
	let mut tx = store.control_pool.begin(&scope).await?;
	if !inspection::task_info(&mut *tx, task, true)
		.await?
		.is_some_and(|(_, s)| s.is_terminal())
	{
		return Ok(());
	}
	lock_space(&mut *tx, tenant, space).await?;
	if let Err(error) = prune(store, &mut tx, id).await {
		tx.rollback().await?;
		let mut retry = store.control_pool.begin(&scope).await?;
		query(
			&Query::update()
				.table("execution_task_layers")
				.value("prune_retry_at", Utc::now() + chrono::Duration::seconds(15))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *retry)
		.await?;
		retry.commit().await?;
		return Err(error);
	}
	tx.commit().await?;
	Ok(())
}

async fn prune(store: &Store, tx: &mut Transaction, id: Uuid) -> Result<()> {
	let Some(pod) = TaskPod::objects()
		.filter(TaskPod::field_layer_id().eq(Some(id)))
		.select_for_update()
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(());
	};
	let Some(mut layer) = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(id))
		.select_for_update()
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(());
	};
	if !matches!(pod.state.as_str(), "stopped" | "lost")
		|| layer.pruned_generation == Some(layer.task_generation)
	{
		return Ok(());
	}
	let mut events = LayerCheckpoint::objects()
		.filter(LayerCheckpoint::field_layer_id().eq(id))
		.select_for_update()
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?;
	if events
		.iter()
		.any(|e| matches!(e.state.as_str(), "pending" | "uploaded"))
	{
		return Ok(());
	}
	let binding = pinned_placement(&mut **tx, &pod).await?;
	// The parent's next Stint can still refuse a child's paths. Remove only
	// regenerable trees until it has classified each path.
	let receipt = if layer.result_version_id.is_some() {
		serde_json::json!({})
	} else {
		layer
			.cleanup_receipt
			.take()
			.map(|r| r.0)
			.unwrap_or_else(|| serde_json::json!({}))
	};
	let pruned = crate::bootstrap::operation_runner(store)?
		.prune_layer(&binding, &receipt)
		.await
		.map_err(Error::from)?;
	// The Layer volume is gone, so there is no private data left to carry into a
	// replacement checkpoint. Retire the generation and drop the archive records:
	// retrying instead would fail on every pass and, because deliver() takes the
	// oldest Layer, block every other Layer's cleanup.
	if !pruned {
		for event in events {
			LayerCheckpoint::objects()
				.delete_with_executor(&mut **tx, event.id)
				.await
				.map_err(DbError::from)?;
		}
		// Nothing is left to save or to retake, and the Pod row only holds
		// capacity for a volume that no longer exists (#1402).
		TaskPod::objects()
			.delete_with_executor(&mut **tx, pod.id)
			.await
			.map_err(DbError::from)?;
		layer.released_at = Some(Utc::now());
		layer.stint_delta = None;
		layer.pruned_generation = Some(layer.task_generation);
		layer.prune_retry_at = None;
		TaskLayer::objects()
			.save_with_executor(&mut **tx, &layer)
			.await
			.map_err(DbError::from)?;
		return Ok(());
	}
	// Replace the old archive with a checkpoint of the remaining private data.
	events.sort_by_key(|e| (e.ended_at, e.id));
	if let Some(mut last) = events.pop() {
		last.digest = None;
		last.state = "pending".into();
		last.task_generation = layer.task_generation;
		last.pod_generation = pod.generation;
		last.retry_at = Utc::now();
		LayerCheckpoint::objects()
			.save_with_executor(&mut **tx, &last)
			.await
			.map_err(DbError::from)?;
	}
	for event in events {
		LayerCheckpoint::objects()
			.delete_with_executor(&mut **tx, event.id)
			.await
			.map_err(DbError::from)?;
	}
	layer.stint_delta = None;
	layer.pruned_generation = Some(layer.task_generation);
	layer.prune_retry_at = None;
	TaskLayer::objects()
		.save_with_executor(&mut **tx, &layer)
		.await
		.map_err(DbError::from)?;
	Ok(())
}
