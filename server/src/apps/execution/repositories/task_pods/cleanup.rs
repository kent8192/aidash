//! Retire Folded bytes after the final writer and its pending checkpoints stop.
use super::{unsaved, *};
use crate::apps::execution::models::task_pods::LayerCheckpoint;
use crate::database::native::{Transaction, query};
use crate::database::sweep;
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use reinhardt::query::{
	Expr, ExprTrait as _, JoinType, Order, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};

#[derive(Clone, Copy)]
pub(super) enum Turn {
	Release,
	Prune,
	Retake,
}

/// Discovery owns no locks. After a busy candidate, keep walking by stable
/// key, even past a full page. Each attempt rechecks the complete required
/// set in its own transaction, with at most one maintenance action per turn.
pub(super) async fn visit(
	store: &Store,
	turn: Turn,
	mut candidates: reinhardt::query::SelectStatement,
) -> Result<()> {
	const PAGE: u64 = 32;
	let stage = match turn {
		Turn::Release => "layer_release",
		Turn::Prune => "layer_prune",
		Turn::Retake => "layer_retake",
	};
	let _pass = sweep::Pass::start(stage);
	let scope = TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
	let active = ("execution_task_layers", "last_active_at");
	let key = ("execution_task_layers", "id");
	candidates
		.column(active)
		.order_by(active, Order::Asc)
		.order_by(key, Order::Asc)
		.limit(PAGE);
	let mut after = None;
	loop {
		let mut page = candidates.clone();
		if let Some((at, id)) = after {
			page.and_where(
				Expr::col(active).gt(Expr::value(at)).or(Expr::col(active)
					.eq(Expr::value(at))
					.and(Expr::col(key).gt(Expr::value(id)))),
			);
		}
		let rows = query(&page.to_string(PostgresQueryBuilder))
			.fetch_all(store.control_pool.in_scope(&scope))
			.await?;
		let more = rows.len() as u64 == PAGE;
		for row in rows {
			let id: Uuid = row.try_get("id")?;
			let task: Uuid = row.try_get("task_id")?;
			let tenant: String = row.try_get("tenant")?;
			let space: Uuid = row.try_get("scratch_space_id")?;
			let at: DateTime<Utc> = row.try_get("last_active_at")?;
			after = Some((at, id));
			let result = sweep::attempt(stage, id, async {
				match turn {
					Turn::Release => release_layer(store, &tenant, space, id, task).await,
					Turn::Prune => deliver_layer(store, id, task, &tenant, space)
						.await
						.map(|()| true),
					Turn::Retake => unsaved::retake_layer(store, id, task, &tenant, space)
						.await
						.map(|()| true),
				}
			})
			.await;
			match result {
				Ok(true) => return Ok(()),
				Ok(false) => continue,
				Err(error) if sweep::busy(&error) => continue,
				Err(error) => return Err(error),
			}
		}
		if !more {
			return Ok(());
		}
	}
}

/// Delete the volume of one ended Task Layer whose newest checkpoint is saved in
/// the BlobStore (#1384 decision 6, #1402 decision 1). Nothing is lost: the
/// checkpoint and the Layer's stored versions stay until a participant clears
/// them or the Thread is deleted, and its tree is read from them. A Layer whose
/// newest checkpoint is not in the BlobStore (a network disk) keeps its volume.
pub(crate) async fn release(store: &Store) -> Result<()> {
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
	visit(
		store,
		Turn::Release,
		Query::select()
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
			.and_where(Expr::col("volume_status").is_null())
			.and_where(Expr::col("unsaved_at").is_null())
			.and_where(untouched.or(Expr::exists(saved)))
			.to_owned(),
	)
	.await
}

#[derive(PartialEq)]
struct Release {
	pod: TaskPod,
	layer: TaskLayer,
	checkpoints: Vec<LayerCheckpoint>,
	versions: Vec<SpaceBaseVersion>,
}

async fn release_candidate(
	tx: &mut Transaction,
	tenant: &str,
	space: Uuid,
	id: Uuid,
	task: Uuid,
) -> Result<Option<Release>> {
	if !inspection::task_info(&mut **tx, task, true)
		.await?
		.is_some_and(|(_, s)| s.is_terminal())
	{
		return Ok(None);
	}
	require_space_nowait(&mut **tx, tenant, space).await?;
	locks::before_delete(&mut **tx, space, task).await?;
	let Some(pod) = TaskPod::objects()
		.filter(TaskPod::field_layer_id().eq(Some(id)))
		.filter(TaskPod::field_task_id().eq(Some(task)))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.filter(|pod| {
			pod.tenant == tenant
				&& pod.scratch_space_id == space
				&& matches!(pod.state.as_str(), "stopped" | "lost")
		})
	else {
		return Ok(None);
	};
	let Some(layer) = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(id))
		.filter(TaskLayer::field_task_id().eq(task))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.filter(|layer| {
			layer.released_at.is_none()
				&& layer.discarded_at.is_none()
				&& layer.prune_retry_at.is_none_or(|at| at <= Utc::now())
				&& layer.unsaved_at.is_none()
				&& layer.volume_status.is_none()
				&& layer.task_id == task
				&& layer.tenant == tenant
				&& layer.scratch_space_id == space
				&& layer.pruned_generation == Some(layer.task_generation)
		})
	else {
		return Ok(None);
	};
	let mut checkpoints = LayerCheckpoint::objects()
		.filter(LayerCheckpoint::field_layer_id().eq(id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?;
	checkpoints.sort_by_key(|e| (e.ended_at, e.id));
	if checkpoints
		.iter()
		.any(|e| matches!(e.state.as_str(), "pending" | "uploaded"))
	{
		return Ok(None);
	}
	let untouched = layer.last_stint_id.is_none() && checkpoints.is_empty();
	let newest = checkpoints.last();
	if !untouched
		&& !newest.is_some_and(|c| {
			c.state == "saved"
				&& c.pod_id == pod.id
				&& c.pod_generation == pod.generation
				&& c.task_generation == layer.task_generation
		}) {
		return Ok(None);
	}

	let versions = fold::pruned_versions(tx, &layer).await?;
	Ok(Some(Release {
		pod,
		layer,
		checkpoints,
		versions,
	}))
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
	let Some(candidate) = release_candidate(&mut tx, tenant, space, id, task).await? else {
		return Ok(false);
	};
	let binding = pinned_placement(&mut *tx, &candidate.pod).await?;
	tx.commit().await?;

	// The Layer pins immutable manifests. Do not retain a connection or
	// ownership while verifying bytes or asking the Runner about its claim.
	let newest = candidate.checkpoints.last();
	let verified = async {
		let bytes = fold::verify_pruned_layer(store, tenant, &candidate.versions, newest).await?;
		let runner = crate::bootstrap::operation_runner(store)?;
		let claim = preservation::inspect(&runner, &binding, newest.map_or(id, |e| e.id))
			.await?
			.claim;
		Ok::<_, Error>((bytes, claim))
	}
	.await;

	let mut tx = store.control_pool.begin(&scope).await?;
	let Some(current) = release_candidate(&mut tx, tenant, space, id, task).await? else {
		return Ok(false);
	};
	if current != candidate {
		return Ok(false);
	}
	let Release { mut layer, pod, .. } = current;
	let claim = match verified {
		Ok((bytes, claim)) => {
			layer.restore_bytes = Some(bytes);
			claim
		}
		Err(error)
			if error.is_transient_database() || matches!(error, Error::TransactionPending) =>
		{
			return Err(error);
		}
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
	};
	layer.prune_retry_at = None;
	match claim {
		preservation::Claim::Missing => {
			schedule_preservation(&mut tx, &mut layer).await?;
			tx.commit().await?;
			return Ok(false);
		}
		preservation::Claim::Unidentified | preservation::Claim::Unbound => {
			layer.volume_status = Some("unidentified".into());
			layer.prune_retry_at = Some(Utc::now() + chrono::Duration::seconds(15));
			TaskLayer::objects()
				.save_with_executor(&mut *tx, &layer)
				.await
				.map_err(DbError::from)?;
			tx.commit().await?;
			return Ok(false);
		}
		preservation::Claim::Legacy | preservation::Claim::Original => {}
	}
	use aidash_application::ports::capabilities::execution_pod::ExecutionPodRuntime as _;
	// Exercise the write set before deleting the volume. The Runner
	// validates the old fence on a separate connection until commit.
	TaskPod::objects()
		.delete_with_executor(&mut *tx, pod.id)
		.await
		.map_err(DbError::from)?;
	layer.released_at = Some(Utc::now());
	TaskLayer::objects()
		.save_with_executor(&mut *tx, &layer)
		.await
		.map_err(DbError::from)?;
	bound_runner(store, tenant, binding)
		.await?
		.delete(&space.to_string())
		.await
		.map_err(Error::from)?;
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

/// The reason a person reads on the Scratch Space page. Only server-written
/// refusals and the Runner's fence refusals are shown as they are; any other
/// failure, whose text can name internal endpoints, is shown by kind. The
/// caller still returns the full error to the worker's log.
fn blocked_reason(error: &Error) -> String {
	use aidash_application::ports::capabilities::execution_pod::ExecutionPodErrorCode;
	let text = match error {
		Error::Conflict(text) | Error::Invalid(text) => text.clone(),
		Error::Runner(refusal) if refusal.code == ExecutionPodErrorCode::StaleGeneration => {
			format!("The Runner refused the request: {}", refusal.message)
		}
		Error::Runner(refusal) => format!("The Runner refused the request ({}).", refusal.code),
		_ => "The Runner or the Tenant's storage could not be reached.".into(),
	};
	match text.char_indices().nth(500) {
		Some((end, _)) => format!("{}…", &text[..end]),
		None => text,
	}
}

async fn schedule_preservation(tx: &mut Transaction, layer: &mut TaskLayer) -> Result<()> {
	layer.volume_status = Some("preserving".into());
	layer.prune_retry_at = None;
	TaskLayer::objects()
		.save_with_executor(&mut **tx, layer)
		.await
		.map_err(DbError::from)?;
	Ok(())
}

pub(crate) async fn deliver(store: &Store) -> Result<()> {
	let network = unsaved::newest()
		.and_where(Expr::col(("newest", "state")).eq("network"))
		.to_owned();
	let busy = Query::select()
		.expr(Expr::value(1))
		.from("execution_layer_checkpoints")
		.and_where(Expr::col("layer_id").equals(("execution_task_layers", "id")))
		.and_where(Expr::col("state").is_in(["pending", "uploaded"]))
		.to_owned();
	visit(
		store,
		Turn::Prune,
		Query::select()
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
			.and_where(Expr::col("released_at").is_null())
			.and_where(Expr::col("discarded_at").is_null())
			.and_where(
				Expr::col("volume_status")
					.is_not_null()
					.or(Expr::col("pruned_generation")
						.is_null()
						.or(Expr::col("pruned_generation").ne(Expr::col("task_generation")))
						.or(Expr::col("unsaved_at").is_not_null())
						.or(Expr::exists(network))
						.and(Expr::not_exists(busy))),
			)
			.and_where(
				Expr::col("prune_retry_at")
					.is_null()
					.or(Expr::col("prune_retry_at").lte(Expr::value(Utc::now()))),
			)
			.to_owned(),
	)
	.await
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
	require_space_nowait(&mut *tx, tenant, space).await?;
	locks::before_delete(&mut *tx, space, task).await?;
	let Some(generation) = crate::database::native::query_scalar::<i64>(
		&Query::select()
			.column("task_generation")
			.from("execution_task_layers")
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?
	else {
		return Ok(());
	};
	if let Err(error) = prune(store, &mut tx, id, task, tenant, space).await {
		tx.rollback().await?;
		if error.is_transient_database() || matches!(error, Error::TransactionPending) {
			return Err(error);
		}
		let mut retry = store.control_pool.begin(&scope).await?;
		if !inspection::task_info(&mut *retry, task, true)
			.await?
			.is_some_and(|(_, status)| status.is_terminal())
		{
			return Err(error);
		}
		require_space_nowait(&mut *retry, tenant, space).await?;
		locks::layers(&mut *retry, space, task, false).await?;
		query(
			&Query::update()
				.table("execution_task_layers")
				.value("prune_retry_at", Utc::now() + chrono::Duration::seconds(15))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.and_where(Expr::col("task_id").eq(Expr::value(task)))
				.and_where(Expr::col("task_generation").eq(Expr::value(generation)))
				.and_where(Expr::col("released_at").is_null())
				.and_where(Expr::col("discarded_at").is_null())
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *retry)
		.await?;
		// A missing volume's preservation shows why it is blocked; a person may
		// then discard the Layer (#1710 decision 4).
		query(
			&Query::update()
				.table("execution_task_layers")
				.value("preservation_blocked", blocked_reason(&error))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.and_where(Expr::col("task_id").eq(Expr::value(task)))
				.and_where(Expr::col("task_generation").eq(Expr::value(generation)))
				.and_where(Expr::col("released_at").is_null())
				.and_where(Expr::col("discarded_at").is_null())
				.and_where(Expr::col("volume_status").eq(Expr::value("preserving")))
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

async fn prune(
	store: &Store,
	tx: &mut Transaction,
	id: Uuid,
	task: Uuid,
	tenant: &str,
	space: Uuid,
) -> Result<()> {
	let Some(pod) = TaskPod::objects()
		.filter(TaskPod::field_layer_id().eq(Some(id)))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(());
	};
	let Some(mut layer) = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(());
	};
	if !matches!(pod.state.as_str(), "stopped" | "lost")
		|| pod.task_id != Some(task)
		|| layer.task_id != task
		|| layer.tenant != tenant
		|| pod.tenant != tenant
		|| layer.scratch_space_id != space
		|| pod.scratch_space_id != space
		|| layer.released_at.is_some()
		|| layer.discarded_at.is_some()
		|| layer.prune_retry_at.is_some_and(|at| at > Utc::now())
	{
		return Ok(());
	}
	let mut events = LayerCheckpoint::objects()
		.filter(LayerCheckpoint::field_layer_id().eq(id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?;
	if events
		.iter()
		.any(|e| e.tenant != tenant || e.scratch_space_id != space)
	{
		return Err(Error::Forbidden);
	}
	let binding = pinned_placement(&mut **tx, &pod).await?;
	if layer.volume_status.is_some() {
		return preservation::reconcile(store, tx, &mut layer, &binding, &mut events).await;
	}
	if events
		.iter()
		.any(|e| matches!(e.state.as_str(), "pending" | "uploaded"))
	{
		return Ok(());
	}
	if layer.pruned_generation == Some(layer.task_generation) {
		// Network volumes and exhausted retakes have no queued delivery left
		// to notice a missing PVC. Recheck a retained claim at a bounded rate.
		let newest = events.iter().max_by_key(|e| (e.ended_at, e.id));
		if layer.unsaved_at.is_some() || newest.is_some_and(|event| event.state == "network") {
			let runner = crate::bootstrap::operation_runner(store)?;
			if preservation::inspect(
				&runner,
				&binding,
				newest.map_or(layer.last_stint_id.unwrap_or(id), |event| event.id),
			)
			.await?
			.claim == preservation::Claim::Missing
			{
				return schedule_preservation(tx, &mut layer).await;
			}
			layer.prune_retry_at = Some(Utc::now() + chrono::Duration::minutes(5));
			TaskLayer::objects()
				.save_with_executor(&mut **tx, &layer)
				.await
				.map_err(DbError::from)?;
		}
		return Ok(());
	}
	// The parent's next Stint can still refuse a child's paths. Remove only
	// regenerable trees until it has classified each path.
	let receipt = if layer.result_version_id.is_some() {
		serde_json::json!({})
	} else {
		layer
			.cleanup_receipt
			.clone()
			.map(|r| r.0)
			.unwrap_or_else(|| serde_json::json!({}))
	};
	let pruned = crate::bootstrap::operation_runner(store)?
		.prune_layer(&binding, &receipt)
		.await
		.map_err(Error::from)?;
	if !pruned {
		// Keep the receipt in case the original claim returns.
		return schedule_preservation(tx, &mut layer).await;
	}
	if layer.result_version_id.is_none() {
		layer.cleanup_receipt = None;
	}
	// Replace the old archive with a checkpoint of the remaining private data.
	events.sort_by_key(|e| (e.ended_at, e.id));
	if let Some(mut last) = events.pop() {
		// Keep the previous copy rooted until the replacement is durable.
		if let Some(digest) = last.digest.take() {
			let mut captures = preservation::history(tx, &layer).await?;
			preservation::remember(
				tx,
				&mut captures,
				preservation::record(&last, "verified", Some(digest), None),
			)
			.await?;
		}
		last.state = "pending".into();
		last.task_generation = layer.task_generation;
		last.pod_generation = pod.generation;
		last.retry_at = Utc::now();
		LayerCheckpoint::objects()
			.save_with_executor(&mut **tx, &last)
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
