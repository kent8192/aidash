//! One generation-scoped observation advances both timestamps atomically.
//! Never acquire a slot from a transaction that locked a heartbeat.
use super::*;
use crate::apps::execution::models::task_pods::PodHeartbeat;
use crate::database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking};
use aidash_domain::scratch::lifecycle::ObservationKind;
use reinhardt::query::{ColumnRef, Expr, ExprTrait as _, Query};
use std::collections::HashMap;

pub(super) fn deadline() -> Expr {
	Expr::cust(
		"GREATEST(execution_task_pods.lease_expires_at, (SELECT h.lease_expires_at FROM execution_pod_heartbeats h WHERE h.pod_id = execution_task_pods.id AND h.tenant = execution_task_pods.tenant AND h.generation = execution_task_pods.generation))",
	)
}

pub(super) fn feed_activity() -> Expr {
	Expr::cust(
		"GREATEST(c.last_active_at, (SELECT h.observed_at FROM execution_pod_heartbeats h JOIN execution_task_pods p ON p.id = h.pod_id AND p.generation = h.generation AND p.tenant = h.tenant WHERE p.layer_id = c.id AND p.tenant = c.tenant))",
	)
}

pub(super) fn activity() -> Expr {
	Expr::cust(
		"GREATEST(execution_task_layers.last_active_at, (SELECT h.observed_at FROM execution_pod_heartbeats h JOIN execution_task_pods p ON p.id = h.pod_id AND p.generation = h.generation AND p.tenant = h.tenant WHERE p.layer_id = execution_task_layers.id AND p.tenant = execution_task_layers.tenant))",
	)
}

fn merge(p: &mut TaskPod, h: &PodHeartbeat, layer: Option<&mut TaskLayer>) {
	if h.generation != p.generation
		|| h.pod_id != p.id
		|| h.tenant != p.tenant
		|| h.scratch_space_id != p.scratch_space_id
	{
		return;
	}
	p.lease_expires_at = p.lease_expires_at.max(h.lease_expires_at);
	if let Some(at) = h.observed_at {
		p.last_active_at = p.last_active_at.max(at);
		if let Some(layer) = layer
			&& Some(layer.id) == p.layer_id
			&& Some(layer.task_id) == p.task_id
		{
			layer.last_active_at = layer.last_active_at.max(at);
		}
	}
}

pub(super) async fn overlay(
	tx: &mut dyn TransactionExecutor,
	pods: &mut [TaskPod],
	layers: &mut [TaskLayer],
) -> Result<()> {
	let mut layers: HashMap<_, _> = layers.iter_mut().map(|l| (l.id, l)).collect();
	for batch in pods.chunks_mut(1024) {
		let ids = batch.iter().map(|p| p.id).collect::<Vec<_>>();
		let records = PodHeartbeat::objects()
			.filter(PodHeartbeat::field_pod_id().is_in(ids))
			.all_with_executor(&mut *tx)
			.await
			.map_err(DbError::from)?;
		let by_id: HashMap<_, _> = records.iter().map(|h| (h.pod_id, h)).collect();
		for pod in batch {
			if let Some(h) = by_id.get(&pod.id) {
				let layer = pod.layer_id.and_then(|id| layers.remove(&id));
				merge(pod, h, layer);
			}
		}
	}
	Ok(())
}

async fn lock(tx: &mut dyn TransactionExecutor, pod: &TaskPod) -> Result<Option<PodHeartbeat>> {
	// orm-query-exception: row lock (FOR NO KEY UPDATE NOWAIT) via lock_order::queries.
	lock_order::queries::query_optional_model(
		tx,
		LockResource::ExecutionPodHeartbeats,
		vec![LockKey::Uuid(pod.id)],
		LockMode::NoKeyUpdate,
		Some(NonBlocking::Nowait),
		Query::select()
			.column(ColumnRef::Asterisk)
			.from(reinhardt::query::Alias::new(PodHeartbeat::table_name()))
			.and_where(Expr::col("pod_id").eq(Expr::value(pod.id)))
			.and_where(Expr::col("generation").eq(pod.generation))
			.and_where(Expr::col("tenant").eq(pod.tenant.clone()))
			.to_owned(),
	)
	.await
}

/// An expiring slot must serialize its final decision against a concurrent renewal.
pub(super) async fn recheck(
	tx: &mut dyn TransactionExecutor,
	pod: &mut TaskPod,
	layer: Option<&mut TaskLayer>,
	now: DateTime<Utc>,
) -> Result<()> {
	if pod.lease_expires_at.is_some_and(|end| end <= now)
		&& let Some(h) = lock(tx, pod).await?
	{
		merge(pod, &h, layer);
	}
	Ok(())
}

/// Lock and re-read the current generation's heartbeat row before making a
/// negative inventory decision (such as `VolumeGone`), retaining the row lock
/// until transaction commit so a concurrent pure renewal cannot overtake the
/// decision even while the lease is still live.
pub(super) async fn lock_for_decision(
	tx: &mut dyn TransactionExecutor,
	pod: &mut TaskPod,
	layer: Option<&mut TaskLayer>,
) -> Result<()> {
	if let Some(h) = lock(tx, pod).await? {
		merge(pod, &h, layer);
	}
	Ok(())
}

pub(super) async fn renew(
	tx: &mut crate::database::native::Transaction,
	layer_id: Option<Uuid>,
	pod_id: Option<Uuid>,
	report: &observations::Report,
	now: DateTime<Utc>,
) -> Result<bool> {
	let observation = &report.observation;
	let (
		Some(id),
		Some(generation),
		ObservationKind::PodStarted {
			uid,
			node,
			ready,
			claim_uid,
		},
	) = (pod_id, observation.pod_generation, &observation.kind)
	else {
		return Ok(false);
	};
	if observation.pod_id != Some(id)
		|| observation
			.task_layer_id
			.is_some_and(|l| Some(l) != layer_id)
		|| report
			.base
			.as_ref()
			.is_some_and(|b| b.update_pending || !b.compatible)
		|| report.capacity.flatten().is_some()
		|| report.idle
	{
		return Ok(false);
	}
	let Some(mut pod) = TaskPod::objects()
		.filter(TaskPod::field_id().eq(id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(false);
	};
	if pod.layer_id != layer_id
		|| generation.get() != pod.generation as u64
		|| pod.uid.as_ref() != Some(uid)
		|| pod.node.as_ref() != Some(node)
		|| pod.ready != *ready
		|| pod.stop_at.is_some()
		|| retiring(&pod)
		|| report.reservation.is_some_and(|r| {
			pod.reservation_cpu_millis != i32::try_from(r.cpu_millis).ok()
				|| pod.reservation_memory_bytes != i64::try_from(r.memory_bytes).ok()
		}) {
		return Ok(false);
	}
	if let Some(layer_id) = layer_id {
		let Some(layer) = TaskLayer::objects()
			.filter(TaskLayer::field_id().eq(layer_id))
			.all_with_executor(&mut **tx)
			.await
			.map_err(DbError::from)?
			.pop()
		else {
			return Ok(false);
		};
		if pod.state != PodState::Running.as_str()
			|| pod.task_id != Some(layer.task_id)
			|| layer.tenant != pod.tenant
			|| layer.state != LayerState::Active.as_str()
			|| !layer.has_volume
			|| layer.task_ended
			|| layer.claim_uid.as_ref() != Some(claim_uid)
			|| observation
				.task_generation
				.is_some_and(|g| g.get() != layer.task_generation as u64)
			|| (report.capacity.is_some() && waits::has_reported(tx, layer.task_id).await?)
		{
			return Ok(false);
		}
	} else if pod.state != PodState::Pooled.as_str() || pod.task_id.is_some() {
		return Ok(false);
	}
	overlay(&mut **tx, std::slice::from_mut(&mut pod), &mut []).await?;
	let deadline = now + LEASE_DURATION;
	if pod
		.lease_expires_at
		.is_none_or(|end| end <= now || end > deadline)
	{
		return Ok(false);
	}
	let Some(mut h) = lock(&mut **tx, &pod).await? else {
		// Pre-migration Pods acquire their slot on their next full save.
		return Ok(false);
	};
	if h.lease_expires_at.is_none_or(|end| end < deadline) {
		h.observed_at = Some(now);
		h.lease_expires_at = Some(deadline);
		PodHeartbeat::objects()
			.save_with_executor(&mut **tx, &h)
			.await
			.map_err(DbError::from)?;
	}
	Ok(true)
}

/// Pre-existing live Pods predate the trigger. Seed their empty slots once
/// during startup before observations can race a long-running slot owner.
pub(super) async fn seed(tx: &mut dyn TransactionExecutor) -> Result<()> {
	use reinhardt::query::{Alias, OnConflict, PostgresQueryBuilder, QueryStatementBuilder as _};
	// orm-query-exception: insert-select with ON CONFLICT across server replicas.
	let source = Query::select()
		.columns(["id", "tenant", "scratch_space_id", "generation"].map(Alias::new))
		.from("execution_task_pods")
		.and_where(Expr::col("state").is_in(["running", "pooled"]))
		.and_where(Expr::not_exists(
			Query::select()
				.expr(Expr::val(1))
				.from("execution_pod_heartbeats")
				.and_where(Expr::col("pod_id").equals(("execution_task_pods", "id")))
				.to_owned(),
		))
		.to_owned();
	let sql = Query::insert()
		.into_table("execution_pod_heartbeats")
		.columns(["pod_id", "tenant", "scratch_space_id", "generation"].map(Alias::new))
		.from_subquery(source)
		.on_conflict(OnConflict::column("pod_id").do_nothing().to_owned())
		.to_string(PostgresQueryBuilder);
	tx.execute(&sql, Vec::new()).await?;
	Ok(())
}
