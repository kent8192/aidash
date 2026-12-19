//! Deliver durable Stint-end events, including pauses initiated outside the harness.
use super::preservation::{self, Claim};
use super::*;
use crate::apps::execution::models::task_pods::LayerCheckpoint;
use aidash_application::ports::capabilities::execution_pod::{
	ExecutionPodError, ExecutionPodErrorCode,
};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait as _, JoinType, LockBehavior, LockType, Order,
	PostgresQueryBuilder, Query, QueryStatementBuilder as _, TableRef,
};

#[derive(Clone, Copy)]
enum DeliveryTarget {
	Global,
	CheckpointWaiter,
}

pub(crate) async fn deliver(store: &Store) -> Result<()> {
	// Preserve the global turn, including its error. A failed save has already
	// recorded its retry and cannot consume the extra opportunity for a waiter.
	let global = deliver_one(store, DeliveryTarget::Global, None).await;
	let waiting = deliver_one(store, DeliveryTarget::CheckpointWaiter, None).await;
	global.and(waiting).map(|_| ())
}

/// Drive due checkpoints for `layer_id` so a freshly quiesced terminal Layer
/// can finish saving and releasing under storage pressure.
pub(super) async fn deliver_layer(store: &Store, layer_id: Uuid) -> Result<()> {
	for _ in 0..2 {
		if !deliver_one(store, DeliveryTarget::Global, Some(layer_id)).await? {
			break;
		}
	}
	Ok(())
}

enum AcquiredCheckpoint {
	Saved,
	Network,
	Lost,
	/// The ended Task's volume is missing or unverifiable; preservation owns it.
	Defer(&'static str),
	Uploaded {
		part: preservation::Downloaded,
		versions: Option<preservation::Versions>,
	},
}

struct ClaimedCheckpoint {
	id: Uuid,
	event: LayerCheckpoint,
	layer: TaskLayer,
	binding: TaskPlacement,
	/// The Task ended and its Pod stopped: inspect the claim before any Runner copy is touched.
	ended: bool,
	/// The Pod advanced past this Stint while still running.
	lost: bool,
}

/// The next checkpoint the global delivery turn takes.
#[cfg(test)]
pub(super) fn next_event() -> reinhardt::query::SelectStatement {
	next_event_for(DeliveryTarget::Global, None)
}

/// The checkpoint selection shared by every delivery turn.
fn next_event_for(
	target: DeliveryTarget,
	layer_filter: Option<Uuid>,
) -> reinhardt::query::SelectStatement {
	// A released, discarded, or missing Layer keeps its checkpoint history but
	// no longer takes delivery turns; preservation owns a missing volume.
	// Leave an unexpected missing Pod on a live Layer visible.
	let active = Query::select()
		.expr(Expr::value(1))
		.from_as("execution_task_layers", "active")
		.and_where(Expr::col(("active", "id")).equals(("event", "layer_id")))
		.and_where(Expr::col(("active", "volume_status")).is_null())
		.and_where(Expr::col(("active", "released_at")).is_null())
		.and_where(Expr::col(("active", "discarded_at")).is_null())
		.to_owned();
	let earlier = Query::select()
		.expr(Expr::value(1))
		.from_as("execution_layer_checkpoints", "earlier")
		.and_where(Expr::col(("earlier", "layer_id")).equals(("event", "layer_id")))
		.and_where(Expr::col(("earlier", "state")).is_in(["pending", "uploaded"]))
		.and_where(
			Expr::col(("earlier", "ended_at"))
				.lt(Expr::col(("event", "ended_at")))
				.or(Expr::col(("earlier", "ended_at"))
					.equals(("event", "ended_at"))
					.and(Expr::col(("earlier", "id")).lt(Expr::col(("event", "id"))))),
		)
		.to_owned();
	let mut stmt = Query::select();
	stmt.column(("event", "id"))
		.from_as("execution_layer_checkpoints", "event")
		.and_where(Expr::col(("event", "state")).is_in(["pending", "uploaded"]))
		.and_where(Expr::col(("event", "retry_at")).lte(Expr::value(Utc::now())))
		.and_where(Expr::exists(active))
		.and_where(Expr::not_exists(earlier));
	if let Some(layer_id) = layer_filter {
		stmt.and_where(Expr::col(("event", "layer_id")).eq(Expr::value(layer_id)));
	}
	if matches!(target, DeliveryTarget::CheckpointWaiter) {
		let waiter = Query::select()
			.expr(Expr::value(1))
			.from_as("execution_task_layers", "layer")
			.join(
				JoinType::InnerJoin,
				TableRef::table_alias(
					Alias::new("execution_task_capacity_waits"),
					Alias::new("wait"),
				),
				Condition::all()
					.add(Expr::col(("wait", "task_id")).equals(("layer", "task_id")))
					.add(Expr::col(("wait", "tenant")).equals(("layer", "tenant"))),
			)
			.join(
				JoinType::InnerJoin,
				TableRef::table_alias(Alias::new("tasks"), Alias::new("task")),
				Condition::all()
					.add(Expr::col(("task", "id")).equals(("layer", "task_id")))
					.add(Expr::col(("task", "tenant")).equals(("layer", "tenant"))),
			)
			.and_where(Expr::col(("layer", "id")).equals(("event", "layer_id")))
			.and_where(Expr::col(("layer", "tenant")).equals(("event", "tenant")))
			.and_where(Expr::col(("layer", "released_at")).is_null())
			.and_where(Expr::col(("layer", "discarded_at")).is_null())
			.and_where(Expr::col(("wait", "kind")).eq(super::waits::WaitKind::Checkpoint.as_str()))
			.and_where(Expr::col(("task", "status")).is_not_in([
				"COMPLETED",
				"CANCELLED",
				"ABANDONED",
				"FAILED",
			]))
			.to_owned();
		stmt.and_where(Expr::exists(waiter));
	}
	stmt.order_by(("event", "retry_at"), Order::Asc)
		.limit(1)
		.lock(LockType::Update)
		.lock_behavior(LockBehavior::SkipLocked);
	stmt
}

async fn deliver_one(
	store: &Store,
	target: DeliveryTarget,
	layer_filter: Option<Uuid>,
) -> Result<bool> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
	// Phase 1: claim one due checkpoint and lease it for 30 seconds.
	let claimed = {
		let mut tx = store.control_pool.begin(&scope).await?;
		let queued = crate::database::native::query_scalar::<Uuid>(
			&next_event_for(target, layer_filter).to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?;
		let Some(id) = queued else { return Ok(false) };

		let mut event = LayerCheckpoint::objects()
			.filter(LayerCheckpoint::field_id().eq(id))
			.all_with_executor(&mut *tx)
			.await
			.map_err(DbError::from)?
			.pop()
			.ok_or(Error::Forbidden)?;
		let pod = TaskPod::objects()
			.filter(TaskPod::field_layer_id().eq(Some(event.layer_id)))
			.all_with_executor(&mut *tx)
			.await
			.map_err(DbError::from)?
			.pop()
			.ok_or(Error::Forbidden)?;
		let layer = TaskLayer::objects()
			.filter(TaskLayer::field_id().eq(event.layer_id))
			.all_with_executor(&mut *tx)
			.await
			.map_err(DbError::from)?
			.pop()
			.ok_or(Error::Forbidden)?;
		if layer.volume_status.is_some()
			|| layer.released_at.is_some()
			|| layer.discarded_at.is_some()
		{
			return Ok(true);
		}
		if event.tenant != layer.tenant
			|| event.scratch_space_id != layer.scratch_space_id
			|| pod.tenant != layer.tenant
			|| pod.scratch_space_id != layer.scratch_space_id
			|| pod.task_id != Some(layer.task_id)
			|| pod.layer_id != Some(layer.id)
		{
			return Err(Error::Forbidden);
		}
		let ended = matches!(pod.state.as_str(), "stopped" | "lost")
			&& inspection::task_info(&mut *tx, layer.task_id, false)
				.await?
				.is_some_and(|(_, status)| status.is_terminal());
		let same_generation = layer.task_generation == event.task_generation
			&& pod.generation == event.pod_generation;
		if event.pod_id != pod.id {
			// Earlier prune/retake deliveries replaced the generation alone.
			// Require the original location and the exact ended replacement
			// before correcting a pending event under its delivery lock.
			if !ended
				|| !same_generation
				|| event.state != "pending"
				|| event.digest.is_some()
				|| layer.pruned_generation != Some(layer.task_generation)
				|| !preservation::history(&mut tx, &layer)
					.await?
					.iter()
					.any(|c| {
						c.stint_id == event.id
							&& c.pod_id == event.pod_id
							&& c.scratch_space_id == layer.scratch_space_id
							&& c.pod_generation < event.pod_generation
					}) {
				return Err(Error::Forbidden);
			}
			event.pod_id = pod.id;
		}
		let lost = event.state != "uploaded" && !same_generation && pod.state != "stopped";
		// An ended Task inspects its claim first; a missing volume is preserved, not lost.
		if lost && !ended {
			event.state = "lost".into();
			LayerCheckpoint::objects()
				.save_with_executor(&mut *tx, &event)
				.await
				.map_err(DbError::from)?;
			tx.commit().await?;
			return Ok(true);
		}
		let binding = pinned_placement(&mut *tx, &pod).await?;
		event.retry_at = Utc::now() + chrono::Duration::seconds(30);
		LayerCheckpoint::objects()
			.save_with_executor(&mut *tx, &event)
			.await
			.map_err(DbError::from)?;
		tx.commit().await?;
		ClaimedCheckpoint {
			id,
			event,
			layer,
			binding,
			ended,
			lost,
		}
	};

	let id = claimed.id;
	if let Err(error) = deliver_claimed(store, &scope, claimed).await {
		let mut retry = store.control_pool.begin(&scope).await?;
		// A retake of a lost checkpoint counts its own failures (#1402).
		if !super::unsaved::record_failure(&mut retry, id, &error).await? {
			crate::database::native::query(
				&Query::update()
					.table("execution_layer_checkpoints")
					.value("retry_at", Utc::now() + chrono::Duration::seconds(10))
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.and_where(Expr::col("state").is_in(["pending", "uploaded"]))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *retry)
			.await?;
		}
		retry.commit().await?;
		return Err(error);
	}
	Ok(true)
}

/// Phase 2 talks to the Runner with no database locks held.
async fn acquire(store: &Store, claimed: &ClaimedCheckpoint) -> Result<AcquiredCheckpoint> {
	let runner = crate::bootstrap::operation_runner(store)?;
	let (id, binding, layer) = (claimed.id, &claimed.binding, &claimed.layer);
	if claimed.ended {
		// A cached archive can mask the missing claim, even during an upload
		// acknowledgement. Inspect before releasing any Runner copy.
		match preservation::inspect(&runner, binding, id).await?.claim {
			Claim::Missing => return Ok(AcquiredCheckpoint::Defer("preserving")),
			Claim::Unbound => return Err(Error::Conflict("Task Layer claim is unbound".into())),
			Claim::Unidentified => return Ok(AcquiredCheckpoint::Defer("unidentified")),
			Claim::Legacy | Claim::Original => {}
		}
	}
	if claimed.event.state == "uploaded" {
		runner
			.release_checkpoint(binding, id)
			.await
			.map_err(Error::from)?;
		return Ok(AcquiredCheckpoint::Saved);
	}
	if claimed.lost {
		return Ok(AcquiredCheckpoint::Lost);
	}
	preservation::pin_inputs(store, layer, binding, &claimed.event).await?;
	match runner
		.checkpoint(
			binding,
			id,
			layer.base_version_id,
			layer.inherited_version_id,
		)
		.await
	{
		Err(ExecutionPodError::Remote {
			code: ExecutionPodErrorCode::LayerGone,
			..
		}) if claimed.ended => Ok(AcquiredCheckpoint::Defer("preserving")),
		Err(error) => Err(Error::from(error)),
		Ok(meta) if meta["local"] == false => Ok(AcquiredCheckpoint::Network),
		Ok(meta) => {
			let part: preservation::Part = serde_json::from_value(meta.clone())?;
			let versions = serde_json::from_value(meta["versions"].clone())?;
			let part = preservation::download_part(&runner, binding, None, id, part, false).await?;
			Ok(AcquiredCheckpoint::Uploaded { part, versions })
		}
	}
}

async fn deliver_claimed(
	store: &Store,
	scope: &TenancyScope,
	claimed: ClaimedCheckpoint,
) -> Result<()> {
	let acquired = acquire(store, &claimed).await?;
	let ClaimedCheckpoint {
		id,
		layer: claimed_layer,
		binding,
		event: claimed_event,
		..
	} = claimed;

	// Phase 3: Persist in canonical lock order (Space -> TaskLayer -> LayerCheckpoint).
	let mut tx = store.control_pool.begin(scope).await?;
	lock_space(
		&mut *tx,
		&claimed_layer.tenant,
		claimed_layer.scratch_space_id,
	)
	.await?;
	if let AcquiredCheckpoint::Defer(status) = acquired {
		defer(&mut tx, &claimed_layer, &binding, status).await?;
		tx.commit().await?;
		return Ok(());
	}
	let Some(mut layer) = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(claimed_layer.id))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(());
	};
	let Some(mut event) = LayerCheckpoint::objects()
		.filter(LayerCheckpoint::field_id().eq(id))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(());
	};
	if event.state != claimed_event.state {
		return Ok(());
	}
	match acquired {
		AcquiredCheckpoint::Defer(_) => unreachable!("deferred above"),
		AcquiredCheckpoint::Saved => event.state = "saved".into(),
		AcquiredCheckpoint::Network => event.state = "network".into(),
		AcquiredCheckpoint::Lost => event.state = "lost".into(),
		AcquiredCheckpoint::Uploaded { part, versions } => {
			let digest = preservation::store_part(store, &mut tx, &layer.tenant, part).await?;
			let mut captures = preservation::history(&mut tx, &layer).await?;
			preservation::remember(
				&mut tx,
				&mut captures,
				preservation::record(&event, "verified", Some(digest.clone()), versions),
			)
			.await?;
			// A concurrent lease loss must not restore an old generation.
			if generation(layer.task_generation)? == binding.fence.task_generation
				&& layer.task_id == binding.fence.task_id
			{
				layer.stint_delta = Some(digest.clone());
				TaskLayer::objects()
					.save_with_executor(&mut *tx, &layer)
					.await
					.map_err(DbError::from)?;
			}
			event.state = "uploaded".into();
			event.digest = Some(digest);
		}
	}
	LayerCheckpoint::objects()
		.save_with_executor(&mut *tx, &event)
		.await
		.map_err(DbError::from)?;
	tx.commit().await?;
	Ok(())
}

async fn defer(
	tx: &mut crate::database::native::Transaction,
	layer: &TaskLayer,
	binding: &TaskPlacement,
	status: &str,
) -> Result<()> {
	lock_generation(&mut **tx, &layer.tenant, binding.fence).await?;
	crate::database::native::query(
		&Query::update()
			.table("execution_task_layers")
			.value("volume_status", status.to_owned())
			.value("prune_retry_at", Option::<DateTime<Utc>>::None)
			.and_where(Expr::col("id").eq(Expr::value(layer.id)))
			.and_where(Expr::col("task_id").eq(Expr::value(layer.task_id)))
			.and_where(Expr::col("released_at").is_null())
			.and_where(Expr::col("discarded_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	Ok(())
}
