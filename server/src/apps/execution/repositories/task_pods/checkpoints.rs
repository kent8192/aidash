//! Deliver durable Stint-end events, including pauses initiated outside the harness.
use super::preservation::{self, Claim};
use super::*;
use crate::apps::execution::models::task_pods::LayerCheckpoint;
use aidash_application::ports::capabilities::execution_pod::{
	ExecutionPodError, ExecutionPodErrorCode,
};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use reinhardt::query::{
	Expr, ExprTrait as _, LockBehavior, LockType, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _,
};

pub(super) fn next_event() -> reinhardt::query::SelectStatement {
	// A released, discarded, or missing Layer keeps its checkpoint history but
	// no longer takes delivery turns; preservation owns a missing volume.
	// Leave an unexpected missing Pod on a live Layer visible.
	let active = Query::select()
		.expr(Expr::value(1))
		.from("execution_task_layers")
		.and_where(Expr::col("id").equals(("event", "layer_id")))
		.and_where(Expr::col("volume_status").is_null())
		.and_where(Expr::col("released_at").is_null())
		.and_where(Expr::col("discarded_at").is_null())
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
	Query::select()
		.column("id")
		.from_as("execution_layer_checkpoints", "event")
		.and_where(Expr::col("state").is_in(["pending", "uploaded"]))
		.and_where(Expr::col("retry_at").lte(Expr::value(Utc::now())))
		.and_where(Expr::exists(active))
		.and_where(Expr::not_exists(earlier))
		.order_by("retry_at", Order::Asc)
		.limit(1)
		.lock(LockType::Update)
		.lock_behavior(LockBehavior::SkipLocked)
		.to_owned()
}

pub(crate) async fn deliver(store: &Store) -> Result<()> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
	let mut tx = store.control_pool.begin(&scope).await?;
	let queued = crate::database::native::query_scalar::<Uuid>(
		&next_event().to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	let Some(id) = queued else { return Ok(()) };
	if let Err(error) = deliver_event(store, &mut tx, id).await {
		tx.rollback().await?;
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
	tx.commit().await?;
	Ok(())
}

async fn deliver_event(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	id: Uuid,
) -> Result<()> {
	let mut event = LayerCheckpoint::objects()
		.filter(LayerCheckpoint::field_id().eq(id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or(Error::Forbidden)?;
	let pod = TaskPod::objects()
		.filter(TaskPod::field_id().eq(event.pod_id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or(Error::Forbidden)?;
	let mut layer = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(event.layer_id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or(Error::Forbidden)?;
	if layer.volume_status.is_some() || layer.released_at.is_some() || layer.discarded_at.is_some()
	{
		return Ok(());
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
	let binding = pinned_placement(&mut **tx, &pod).await?;
	let runner = crate::bootstrap::operation_runner(store)?;
	let ended = matches!(pod.state.as_str(), "stopped" | "lost")
		&& inspection::task_info(&mut **tx, layer.task_id, false)
			.await?
			.is_some_and(|(_, status)| status.is_terminal());
	if ended {
		// A cached archive can mask the missing claim, even during an upload
		// acknowledgement. Inspect before releasing any Runner copy.
		match preservation::inspect(&runner, &binding, id).await?.claim {
			Claim::Missing => return defer(tx, &layer, &binding, "preserving").await,
			Claim::Unbound => return Err(Error::Conflict("Task Layer claim is unbound".into())),
			Claim::Unidentified => return defer(tx, &layer, &binding, "unidentified").await,
			Claim::Legacy | Claim::Original => {}
		}
	}
	let same_generation =
		layer.task_generation == event.task_generation && pod.generation == event.pod_generation;
	if event.state == "uploaded" {
		runner
			.release_checkpoint(&binding, id)
			.await
			.map_err(Error::from)?;
		event.state = "saved".into();
	} else if !same_generation && pod.state != "stopped" {
		event.state = "lost".into();
	} else {
		preservation::pin_inputs(store, &layer, &binding, &event).await?;
		match runner
			.checkpoint(
				&binding,
				id,
				layer.base_version_id,
				layer.inherited_version_id,
			)
			.await
		{
			Err(ExecutionPodError::Remote {
				code: ExecutionPodErrorCode::LayerGone,
				..
			}) if ended => {
				return defer(tx, &layer, &binding, "preserving").await;
			}
			Err(error) => return Err(Error::from(error)),
			Ok(meta) if meta["local"] == false => event.state = "network".into(),
			Ok(meta) => {
				let part = serde_json::from_value(meta.clone())?;
				let versions = serde_json::from_value(meta["versions"].clone())?;
				let digest =
					preservation::copy_part(store, tx, &layer, &binding, id, part, false).await?;
				let mut captures = preservation::history(tx, &layer).await?;
				preservation::remember(
					tx,
					&mut captures,
					preservation::record(&event, "verified", Some(digest.clone()), versions),
				)
				.await?;
				// Reload under lock so a concurrent lease loss cannot restore an old generation.
				layer = TaskLayer::objects()
					.filter(TaskLayer::field_id().eq(event.layer_id))
					.select_for_update()
					.all_with_executor(&mut **tx)
					.await
					.map_err(DbError::from)?
					.pop()
					.ok_or(Error::Forbidden)?;
				if generation(layer.task_generation)? == binding.fence.task_generation
					&& layer.task_id == binding.fence.task_id
				{
					layer.stint_delta = Some(digest.clone());
					TaskLayer::objects()
						.save_with_executor(&mut **tx, &layer)
						.await
						.map_err(DbError::from)?;
				}
				event.state = "uploaded".into();
				event.digest = Some(digest);
			}
		}
	}
	LayerCheckpoint::objects()
		.save_with_executor(&mut **tx, &event)
		.await
		.map_err(DbError::from)?;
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
