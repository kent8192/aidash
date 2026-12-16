//! A Task Layer whose checkpoint was not taken (#1402): its volume still holds
//! the data, so the checkpoint is taken again from the volume a bounded number
//! of times. A Layer that still cannot be saved keeps its volume until a person
//! discards it; nothing deletes it on a timer.
use super::*;
use crate::apps::execution::models::task_pods::LayerCheckpoint;
use crate::authorization::access::Access;
use crate::database::native::query;
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use reinhardt::query::{
	Expr, ExprTrait as _, JoinType, Order, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	SelectStatement,
};

/// Failed retakes after which the Layer "could not be saved".
pub(crate) const ATTEMPTS: i64 = 5;

/// How long to wait once `failures` retakes have failed: 1, 2, 4, 8 and 16
/// minutes, about 31 in all before the last attempt is made.
pub(crate) fn backoff(failures: i64) -> chrono::Duration {
	chrono::Duration::minutes(1 << failures.clamp(0, ATTEMPTS - 1))
}

/// Whether a failed attempt counts against the Layer. One that could not reach
/// the Runner says nothing about the Layer, so it only waits.
pub(crate) fn counts(error: &Error) -> bool {
	use aidash_application::ports::capabilities::execution_pod::ExecutionPodErrorCode;
	let unreachable = match error {
		Error::Runner(refusal) => refusal.code == ExecutionPodErrorCode::RunnerUnavailable,
		Error::RunnerTimeout(_) => true,
		Error::Upstream(failure) => {
			failure.service == aidash_application::upstream::Service::Runner
		}
		_ => false,
	};
	!unreachable
}

/// What a Task Layer read answers once a person discarded the Layer.
pub(crate) fn discarded_notice(task: Uuid, by: &str, at: DateTime<Utc>) -> String {
	format!(
		"The Task Layer of Task {task} was discarded by {by} at {}; no copy exists.",
		at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
	)
}

/// The Layer's newest checkpoint (by end time, then id), as a subquery over the
/// Layer being selected. Callers add the condition on `newest.state`.
pub(super) fn newest() -> SelectStatement {
	let later = Query::select()
		.expr(Expr::value(1))
		.from_as("execution_layer_checkpoints", "later")
		.and_where(Expr::col(("later", "layer_id")).equals(("newest", "layer_id")))
		.and_where(
			Expr::col(("later", "ended_at"))
				.gt(Expr::col(("newest", "ended_at")))
				.or(Expr::col(("later", "ended_at"))
					.equals(("newest", "ended_at"))
					.and(Expr::col(("later", "id")).gt(Expr::col(("newest", "id"))))),
		)
		.to_owned();
	Query::select()
		.expr(Expr::value(1))
		.from_as("execution_layer_checkpoints", "newest")
		.and_where(Expr::col(("newest", "layer_id")).equals(("execution_task_layers", "id")))
		.and_where(Expr::not_exists(later))
		.to_owned()
}

/// Take the checkpoint of one ended, pruned Layer again from its volume once
/// its newest checkpoint was lost. The first pass only notes the Layer and
/// waits a minute; each failure (see `record_failure`) waits twice as long.
pub(crate) async fn retake(store: &Store) -> Result<()> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
	let mut tx = store.control_pool.begin(&scope).await?;
	let not_lost = newest()
		.and_where(Expr::col(("newest", "state")).ne("lost"))
		.to_owned();
	let has_any = Query::select()
		.expr(Expr::value(1))
		.from("execution_layer_checkpoints")
		.and_where(Expr::col("layer_id").equals(("execution_task_layers", "id")))
		.to_owned();
	let candidate = query(
		&Query::select()
			.column(("execution_task_layers", "id"))
			.column(("execution_task_layers", "task_id"))
			.column(("execution_task_layers", "tenant"))
			.column(("execution_task_layers", "scratch_space_id"))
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
			.and_where(Expr::col("volume_status").is_null())
			.and_where(Expr::col("unsaved_at").is_null())
			.and_where(Expr::col("discarded_at").is_null())
			.and_where(
				Expr::col("last_stint_id")
					.is_not_null()
					.or(Expr::exists(has_any)),
			)
			.and_where(
				Expr::col("retake_at")
					.is_null()
					.or(Expr::col("retake_at").lte(Expr::value(Utc::now()))),
			)
			.and_where(Expr::not_exists(not_lost))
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
	if !inspection::task_info(&mut *tx, task, true)
		.await?
		.is_some_and(|(_, s)| s.is_terminal())
	{
		return Ok(());
	}
	locks::space(&mut *tx, &tenant, space).await?;
	locks::before_delete(&mut *tx, space, task).await?;
	let Some(mut layer) = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(id))
		.filter(TaskLayer::field_task_id().eq(task))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(());
	};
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
		return Ok(());
	};
	let mut events = LayerCheckpoint::objects()
		.filter(LayerCheckpoint::field_layer_id().eq(id))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?;
	events.sort_by_key(|e| (e.ended_at, e.id));
	let now = Utc::now();
	if layer.released_at.is_some()
		|| layer.volume_status.is_some()
		|| layer.unsaved_at.is_some()
		|| layer.discarded_at.is_some()
		|| layer.pruned_generation != Some(layer.task_generation)
		|| layer.retake_at.is_some_and(|at| at > now)
		|| events.last().is_some_and(|e| e.state != "lost")
	{
		return Ok(());
	}
	if layer.retake_at.is_none() {
		let failures = *layer.retake_attempts.get_or_insert(0);
		layer.retake_at = Some(now + backoff(failures));
	} else {
		match events.pop() {
			Some(mut last) => {
				last.digest = None;
				last.state = "pending".into();
				last.task_generation = layer.task_generation;
				last.pod_generation = pod.generation;
				last.retry_at = now;
				LayerCheckpoint::objects()
					.save_with_executor(&mut *tx, &last)
					.await
					.map_err(DbError::from)?;
			}
			None => {
				// A checkpoint is the record of one Stint (its id is the
				// Stint's). A Layer no Stint ran on holds nothing private;
				// `release` takes that one without a checkpoint.
				let Some(stint) = layer.last_stint_id else {
					return Ok(());
				};
				let fresh = LayerCheckpoint::build()
					.id(stint)
					.tenant(layer.tenant.clone())
					.scratch_space_id(layer.scratch_space_id)
					.layer(id)
					.pod_id(pod.id)
					.pod_generation(pod.generation)
					.task_generation(layer.task_generation)
					.ended_at(now)
					.retry_at(now)
					.state("pending".to_owned())
					.digest(None)
					.finish();
				LayerCheckpoint::objects()
					.insert_with_executor(&mut *tx, &fresh)
					.await
					.map_err(DbError::from)?;
			}
		}
		// The attempt is under way; its outcome sets the next time.
		layer.retake_at = None;
	}
	TaskLayer::objects()
		.save_with_executor(&mut *tx, &layer)
		.await
		.map_err(DbError::from)?;
	tx.commit().await?;
	Ok(())
}

/// Note that delivering checkpoint `id` failed, in a fresh transaction after the
/// failed one rolled back. Returns whether the checkpoint belongs to a retake,
/// which then handles the failure itself; any other is retried by the caller.
pub(super) async fn record_failure(
	tx: &mut crate::database::native::Transaction,
	id: Uuid,
	error: &Error,
) -> Result<bool> {
	let Some(mut event) = LayerCheckpoint::objects()
		.filter(LayerCheckpoint::field_id().eq(id))
		.select_for_update()
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(false);
	};
	let Some(mut layer) = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(event.layer_id))
		.select_for_update()
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(false);
	};
	let Some(failures) = layer.retake_attempts else {
		return Ok(false);
	};
	if layer.volume_status.is_some() || event.state != "pending" || layer.retake_at.is_some() {
		return Ok(false);
	}
	let now = Utc::now();
	if !counts(error) {
		event.retry_at = now + chrono::Duration::seconds(10);
	} else {
		let failures = failures + 1;
		event.state = "lost".into();
		layer.retake_attempts = Some(failures);
		if failures >= ATTEMPTS {
			layer.unsaved_at = Some(now);
		} else {
			layer.retake_at = Some(now + backoff(failures));
		}
		TaskLayer::objects()
			.save_with_executor(&mut **tx, &layer)
			.await
			.map_err(DbError::from)?;
	}
	LayerCheckpoint::objects()
		.save_with_executor(&mut **tx, &event)
		.await
		.map_err(DbError::from)?;
	Ok(true)
}

/// A missing volume whose preservation keeps failing. A person may discard it
/// while retries continue (#1710 decision 4).
pub(crate) fn stuck(layer: &TaskLayer) -> bool {
	layer.volume_status.as_deref() == Some("preserving")
		&& layer.preservation_blocked.is_some()
		&& layer.released_at.is_none()
		&& layer.discarded_at.is_none()
}

/// Delete the volume of an ended Task's Layer that could not be saved, on a
/// person's decision (#1402 decisions 8 to 10). The Layer row stays, marked
/// discarded, so a read of it can say so. `administrator` is whether the person
/// administers the Layer's Scratch Space; otherwise they must take part in its
/// Thread.
pub(crate) async fn discard(
	store: &Store,
	access: &mut Access,
	space: Uuid,
	layer_id: Uuid,
	administrator: bool,
) -> Result<()> {
	let layer = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(layer_id))
		.filter(TaskLayer::field_scratch_space_id().eq(space))
		.all_with_executor(&mut **access.tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or_else(|| Error::NotFound("Task Layer not found".into()))?;
	let (thread, status) = inspection::task_info(&mut **access.tx, layer.task_id, true)
		.await?
		.ok_or(Error::Forbidden)?;
	if !administrator {
		access.require_thread(thread, "thread.read").await?;
		access.require_thread(thread, "message.create").await?;
	}
	let tenant = access.identity.tenant.clone();
	locks::space(&mut **access.tx, &tenant, space).await?;
	locks::before_delete(&mut **access.tx, space, layer.task_id).await?;
	let expected = (layer.task_id, layer.task_generation);
	let mut layer = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(layer_id))
		.filter(TaskLayer::field_task_id().eq(expected.0))
		.all_with_executor(&mut **access.tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or_else(|| Error::NotFound("Task Layer not found".into()))?;
	let stuck = stuck(&layer);
	if (layer.task_id, layer.task_generation) != expected
		|| layer.tenant != tenant
		|| layer.scratch_space_id != space
		|| !status.is_terminal()
		|| !((layer.unsaved_at.is_some() && layer.volume_status.is_none()) || stuck)
		|| layer.released_at.is_some()
		|| layer.discarded_at.is_some()
	{
		return Err(Error::Conflict(
			"Only the Task Layer of an ended Task that could not be saved can be discarded".into(),
		));
	}
	if stuck {
		// The volume was found missing. Still ask the Runner to delete the
		// Pod's resources in case the claim returned, but a Runner that keeps
		// refusing must not block the person's decision. What preservation
		// already copied stays (#1710 decision 4).
		if let Some(pod) = TaskPod::objects()
			.filter(TaskPod::field_layer_id().eq(Some(layer_id)))
			.select_for_update()
			.all_with_executor(&mut **access.tx)
			.await
			.map_err(DbError::from)?
			.pop()
		{
			let binding = pinned_placement(&mut **access.tx, &pod).await?;
			use aidash_application::ports::capabilities::execution_pod::ExecutionPodRuntime as _;
			if let Err(error) = bound_runner(store, &tenant, binding)
				.await?
				.delete(&space.to_string())
				.await
			{
				tracing::warn!(
					layer = %layer_id,
					%error,
					"discarding a stuck Task Layer without a confirmed Runner delete"
				);
			}
			TaskPod::objects()
				.delete_with_executor(&mut **access.tx, pod.id)
				.await
				.map_err(DbError::from)?;
		}
		layer.volume_status = Some("missing".into());
		layer.released_at = Some(Utc::now());
		layer.prune_retry_at = None;
		layer.preservation_blocked = None;
	} else if let Some(pod) = TaskPod::objects()
		.filter(TaskPod::field_layer_id().eq(Some(layer_id)))
		.select_for_update()
		.all_with_executor(&mut **access.tx)
		.await
		.map_err(DbError::from)?
		.pop()
	{
		let binding = pinned_placement(&mut **access.tx, &pod).await?;
		use aidash_application::ports::capabilities::execution_pod::ExecutionPodRuntime as _;
		bound_runner(store, &tenant, binding)
			.await?
			.delete(&space.to_string())
			.await
			.map_err(Error::from)?;
		TaskPod::objects()
			.delete_with_executor(&mut **access.tx, pod.id)
			.await
			.map_err(DbError::from)?;
	}
	layer.discarded_at = Some(Utc::now());
	layer.discarded_by = Some(access.identity.subject.clone());
	TaskLayer::objects()
		.save_with_executor(&mut **access.tx, &layer)
		.await
		.map_err(DbError::from)?;
	Ok(())
}

#[cfg(test)]
mod tests {
	use super::*;
	use aidash_application::ports::capabilities::execution_pod::{
		ExecutionPodErrorCode, RunnerRefusal,
	};

	fn refusal(code: ExecutionPodErrorCode) -> Error {
		Error::Runner(Box::new(RunnerRefusal {
			code,
			message: "Task Layer retake".into(),
			call: None,
		}))
	}

	#[test]
	fn retakes_wait_one_two_four_eight_and_sixteen_minutes() {
		let minutes: Vec<_> = (0..ATTEMPTS).map(|n| backoff(n).num_minutes()).collect();
		assert_eq!(minutes, [1, 2, 4, 8, 16]);
		assert_eq!(minutes.iter().sum::<i64>(), 31);
		assert_eq!(backoff(ATTEMPTS + 3).num_minutes(), 16);
	}

	#[test]
	fn an_unreachable_runner_does_not_count_against_the_layer() {
		assert!(!counts(&refusal(ExecutionPodErrorCode::RunnerUnavailable)));
		assert!(!counts(&Error::from(aidash_application::Error::upstream(
			aidash_application::upstream::Service::Runner,
			"call Runner",
			"connection refused",
		))));
		assert!(counts(&refusal(ExecutionPodErrorCode::LayerGone)));
		assert!(counts(&Error::Invalid(
			"Task Layer checksum mismatch".into()
		)));
	}

	#[test]
	fn a_read_of_a_discarded_layer_names_who_and_when() {
		let task = Uuid::nil();
		let at = DateTime::<Utc>::from_timestamp(1_796_700_000, 0).unwrap();
		assert_eq!(
			discarded_notice(task, "alice", at),
			format!(
				"The Task Layer of Task {task} was discarded by alice at {}; no copy exists.",
				at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
			)
		);
	}
}
