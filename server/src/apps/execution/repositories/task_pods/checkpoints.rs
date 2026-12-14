//! Deliver durable Stint-end events, including pauses initiated outside the harness.
use super::*;
use crate::apps::execution::models::task_pods::LayerCheckpoint;
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::capabilities::Digest;
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait as _, JoinType, LockBehavior, LockType, Order,
	PostgresQueryBuilder, Query, QueryStatementBuilder as _, TableRef,
};
use sha2::{Digest as _, Sha256};
use tokio::io::{AsyncSeekExt as _, AsyncWriteExt as _};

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
	Uploaded {
		digest: Digest,
		bytes: u64,
		file: tokio::fs::File,
	},
}

struct ClaimedCheckpoint {
	id: Uuid,
	tenant: String,
	space: Uuid,
	layer_id: Uuid,
	current_state: String,
	captured_generation: i64,
	binding: TaskPlacement,
}

async fn deliver_one(
	store: &Store,
	target: DeliveryTarget,
	layer_filter: Option<Uuid>,
) -> Result<bool> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
	let claimed = {
		let mut tx = store.control_pool.begin(&scope).await?;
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
				.and_where(
					Expr::col(("wait", "kind")).eq(super::waits::WaitKind::Checkpoint.as_str()),
				)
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
		let queued =
			crate::database::native::query_scalar::<Uuid>(&stmt.to_string(PostgresQueryBuilder))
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
			.filter(TaskPod::field_id().eq(event.pod_id))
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
		let version = SpaceBaseVersion::objects()
			.filter(SpaceBaseVersion::field_id().eq(layer.base_version_id))
			.all_with_executor(&mut *tx)
			.await
			.map_err(DbError::from)?
			.pop()
			.ok_or(Error::Forbidden)?;
		let same_generation = layer.task_generation == event.task_generation
			&& pod.generation == event.pod_generation;
		if event.state != "uploaded" && !same_generation && pod.state != "stopped" {
			event.state = "lost".into();
			LayerCheckpoint::objects()
				.save_with_executor(&mut *tx, &event)
				.await
				.map_err(DbError::from)?;
			tx.commit().await?;
			return Ok(true);
		}
		let captured_generation = layer.task_generation;
		let binding = to_binding(&pod, &layer, version)?;
		let current_state = event.state.clone();
		event.retry_at = Utc::now() + chrono::Duration::seconds(30);
		LayerCheckpoint::objects()
			.save_with_executor(&mut *tx, &event)
			.await
			.map_err(DbError::from)?;
		tx.commit().await?;
		ClaimedCheckpoint {
			id,
			tenant: event.tenant,
			space: event.scratch_space_id,
			layer_id: event.layer_id,
			current_state,
			captured_generation,
			binding,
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

async fn deliver_claimed(
	store: &Store,
	scope: &TenancyScope,
	claimed: ClaimedCheckpoint,
) -> Result<()> {
	let runner = crate::bootstrap::operation_runner(store)?;
	let external =
		|e: aidash_application::ports::capabilities::execution_pod::ExecutionPodError| {
			Error::from(e)
		};

	// Phase 2: Acquire archive or release Runner checkpoint with zero DB locks held.
	let acquired = if claimed.current_state == "uploaded" {
		runner
			.release_checkpoint(&claimed.binding, claimed.id)
			.await
			.map_err(external)?;
		AcquiredCheckpoint::Saved
	} else {
		let meta = runner
			.checkpoint(&claimed.binding, claimed.id)
			.await
			.map_err(external)?;
		if meta["local"] == false {
			AcquiredCheckpoint::Network
		} else {
			let bytes = meta["bytes"]
				.as_u64()
				.ok_or_else(|| Error::Invalid("missing archive size".into()))?;
			let digest: Digest = meta["digest"]
				.as_str()
				.and_then(|s| s.parse().ok())
				.ok_or_else(|| Error::Invalid("invalid archive digest".into()))?;
			let mut file = tokio::fs::File::from_std(tempfile::tempfile()?);
			let mut sha = Sha256::new();
			let mut offset = 0;
			while offset < bytes {
				let chunk = runner
					.checkpoint_chunk(&claimed.binding, claimed.id, offset)
					.await
					.map_err(external)?;
				if chunk.is_empty() || chunk.len() as u64 > bytes - offset {
					return Err(Error::Invalid("truncated Task Layer archive".into()));
				}
				offset += chunk.len() as u64;
				sha.update(&chunk);
				file.write_all(&chunk).await?;
			}
			if Digest::from_bytes(sha.finalize().into()) != digest {
				return Err(Error::Invalid("Task Layer checksum mismatch".into()));
			}
			file.rewind().await?;
			AcquiredCheckpoint::Uploaded {
				digest,
				bytes,
				file,
			}
		}
	};

	// Phase 3: Persist in canonical lock order (Space -> TaskLayer -> LayerCheckpoint).
	let mut tx = store.control_pool.begin(scope).await?;
	lock_space(&mut *tx, &claimed.tenant, claimed.space).await?;
	let Some(mut layer) = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(claimed.layer_id))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(());
	};
	let Some(mut event) = LayerCheckpoint::objects()
		.filter(LayerCheckpoint::field_id().eq(claimed.id))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(());
	};
	if event.state != claimed.current_state {
		return Ok(());
	}
	match acquired {
		AcquiredCheckpoint::Saved => {
			event.state = "saved".into();
		}
		AcquiredCheckpoint::Network => {
			event.state = "network".into();
		}
		AcquiredCheckpoint::Uploaded {
			digest,
			bytes,
			file,
		} => {
			bases::store_content(
				store,
				&mut tx,
				&claimed.tenant,
				digest,
				bytes,
				Box::pin(file),
			)
			.await?;
			if layer.task_generation == claimed.captured_generation {
				layer.stint_delta = Some(digest.to_string());
				TaskLayer::objects()
					.save_with_executor(&mut *tx, &layer)
					.await
					.map_err(DbError::from)?;
			}
			event.state = "uploaded".into();
			event.digest = Some(digest.to_string());
		}
	}
	LayerCheckpoint::objects()
		.save_with_executor(&mut *tx, &event)
		.await
		.map_err(DbError::from)?;
	tx.commit().await?;
	Ok(())
}
