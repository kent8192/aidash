//! Reclaim Task Pods held by waiting team participants under capacity pressure
//! without interrupting live processes (ADR 0209 Q38).
use super::super::operations::pods::has_prepared_command;
use super::*;
use crate::apps::execution::models::RunInput;
use crate::apps::execution::models::task_pods::{TaskLayer, TaskPod};
use crate::apps::execution::repositories::task_pods::snapshot::Snapshot;
use crate::apps::execution::services::execution_pod_command::pod_settings;
use crate::apps::execution::services::input_ledger::closing;
use crate::apps::workspaces::models::Message;
use crate::apps::workspaces::repositories::scratch;
use crate::database::native::{Transaction, query, query_scalar};
use aidash_application::ports::capabilities::execution_pod::{
	ExecutionPodErrorCode, ExecutionPodRuntime as _, ExecutionPodSettings,
};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::run_input::TEAM_NOTICE_PREFIX;
use aidash_domain::scratch::fold::children::diff;
use chrono::{DateTime, Utc};
use reinhardt::core::exception::Error as DbError;
use reinhardt::db::orm::Model;
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait as _, JoinType, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _,
};
use std::collections::HashSet;
use std::sync::LazyLock;
use tokio::sync::Notify;
use uuid::Uuid;

static RELEASE_NOTIFY: LazyLock<Notify> = LazyLock::new(Notify::new);

/// Wake the maintenance loop when K8s Pod admission stalls.
pub(crate) fn notify() {
	RELEASE_NOTIFY.notify_one();
}

pub(crate) fn notified() -> tokio::sync::futures::Notified<'static> {
	RELEASE_NOTIFY.notified()
}

#[derive(Default)]
pub(crate) struct ReleaseOutcome {
	pub released_any: bool,
	pub live_blocked: HashSet<Uuid>,
}

struct HolderCandidate {
	pod_id: Uuid,
	layer_id: Uuid,
	task_id: Uuid,
	tenant: String,
	space: Uuid,
	is_terminal: bool,
}

enum ReleaseStep {
	Released,
	LiveBlocked,
	Skipped,
}

fn is_layer_gone(error: &Error) -> bool {
	matches!(
		error,
		Error::Runner(refusal)
			if matches!(
				refusal.code,
				ExecutionPodErrorCode::LayerGone
			)
	)
}

async fn is_terminal_task(tx: &mut Transaction, task: Uuid) -> Result<bool> {
	Ok(inspection::task_info(&mut **tx, task, true)
		.await?
		.is_some_and(|(_, status)| status.is_terminal()))
}

/// True when `task` is non-terminal and its latest Run is idle in `WAITING` with
/// no worker lease holding it. Acquires `FOR UPDATE` on the Run row to serialize
/// with worker resume/activation.
async fn is_waiting_idle(tx: &mut Transaction, task: Uuid) -> Result<bool> {
	let Some(status) = query_scalar::<String>(
		&Query::select()
			.column("status")
			.from("tasks")
			.and_where(Expr::col("id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?
	else {
		return Ok(false);
	};
	if matches!(
		status.as_str(),
		"COMPLETED" | "FAILED" | "CANCELLED" | "ABANDONED"
	) {
		return Ok(false);
	}
	// Pick the latest Run before attempting the lock. SKIP LOCKED on the
	// ordered history itself would fall through to an older waiting Run.
	let row = query(
		&Query::select()
			.columns(["phase", "control", "lease_owner"])
			.from("task_executions")
			.and_where(
				Expr::col("id").in_subquery(
					Query::select()
						.column("id")
						.from("task_executions")
						.and_where(Expr::col("task_id").eq(Expr::value(task)))
						.order_by("created_at", Order::Desc)
						.order_by("id", Order::Desc)
						.limit(1)
						.to_owned(),
				),
			)
			.lock(reinhardt::query::LockType::Update)
			.lock_behavior(reinhardt::query::LockBehavior::SkipLocked)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **tx)
	.await?;
	let Some(row) = row else {
		return Ok(false);
	};
	let phase: String = row.try_get("phase")?;
	let control: String = row.try_get("control")?;
	let lease_owner: Option<Uuid> = row.try_get("lease_owner")?;
	if phase != "WAITING" || control != "ACTIVE" || lease_owner.is_some() {
		return Ok(false);
	}
	let other_active = query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("task_executions")
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.cond_where(
				Condition::any()
					.add(Expr::col("lease_owner").is_not_null())
					.add(Expr::col("phase").is_in(["READY", "THINKING", "TOOL_CALL"])),
			)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	Ok(other_active.is_none())
}

async fn find_candidates(
	store: &Store,
	tenant: &str,
	space: Uuid,
	waiting_task: Uuid,
	cluster_wide: bool,
) -> Result<Vec<HolderCandidate>> {
	let scope = if cluster_wide {
		TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance)
	} else {
		TenancyScope::tenant(tenant)?
	};
	let mut tx = store.control_pool.begin(&scope).await?;
	let mut stmt = Query::select();
	stmt.columns([
		("execution_task_pods", "id"),
		("execution_task_pods", "layer_id"),
		("execution_task_pods", "task_id"),
		("execution_task_pods", "tenant"),
		("execution_task_pods", "scratch_space_id"),
		("execution_task_pods", "state"),
		("execution_task_pods", "storage_bytes"),
	])
	.column(("tasks", "status"))
	.column(("execution_task_layers", "last_active_at"))
	.from("execution_task_pods")
	.join(
		JoinType::InnerJoin,
		"execution_task_layers",
		Expr::col(("execution_task_pods", "layer_id")).equals(("execution_task_layers", "id")),
	)
	.join(
		JoinType::InnerJoin,
		"tasks",
		Expr::col(("tasks", "id")).equals(("execution_task_pods", "task_id")),
	)
	.and_where(Expr::col(("execution_task_pods", "task_id")).is_not_null())
	.and_where(Expr::col(("execution_task_pods", "task_id")).ne(Expr::value(waiting_task)))
	.and_where(Expr::col(("execution_task_layers", "released_at")).is_null())
	.and_where(Expr::col(("execution_task_layers", "discarded_at")).is_null());
	if !cluster_wide {
		stmt.and_where(
			Expr::col(("execution_task_pods", "scratch_space_id")).eq(Expr::value(space)),
		);
	}
	stmt.order_by(("execution_task_pods", "storage_bytes"), Order::Desc)
		.order_by(("execution_task_layers", "last_active_at"), Order::Asc);
	let rows = query(&stmt.to_string(PostgresQueryBuilder))
		.fetch_all(&mut *tx)
		.await?;
	let mut terminal = Vec::new();
	let mut waiting = Vec::new();
	for row in rows {
		let pod_id: Uuid = row.try_get("id")?;
		let Some(layer_id): Option<Uuid> = row.try_get("layer_id")? else {
			continue;
		};
		let Some(task_id): Option<Uuid> = row.try_get("task_id")? else {
			continue;
		};
		let holder_tenant: String = row.try_get("tenant")?;
		let holder_space: Uuid = row.try_get("scratch_space_id")?;
		let state: String = row.try_get("state")?;
		let status: String = row.try_get("status")?;
		let is_term = matches!(
			status.as_str(),
			"COMPLETED" | "FAILED" | "CANCELLED" | "ABANDONED"
		);
		if is_term {
			if !matches!(state.as_str(), "stopped" | "lost") {
				terminal.push(HolderCandidate {
					pod_id,
					layer_id,
					task_id,
					tenant: holder_tenant,
					space: holder_space,
					is_terminal: true,
				});
			}
			continue;
		}
		if is_waiting_idle(&mut tx, task_id).await? {
			waiting.push(HolderCandidate {
				pod_id,
				layer_id,
				task_id,
				tenant: holder_tenant,
				space: holder_space,
				is_terminal: false,
			});
		}
	}
	tx.commit().await?;
	terminal.extend(waiting);
	Ok(terminal)
}

async fn can_fit_in_space(
	store: &Store,
	tenant: &str,
	space: Uuid,
	waiting_task: Uuid,
	settings: &ExecutionPodSettings,
) -> Result<bool> {
	let mut tx = store
		.control_pool
		.begin(&TenancyScope::tenant(tenant)?)
		.await?;
	lock_space(&mut *tx, tenant, space).await?;
	let now = Utc::now();
	let pods = TaskPod::objects()
		.filter(TaskPod::field_scratch_space_id().eq(space))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?;
	let existing = pods.iter().find(|p| p.task_id == Some(waiting_task));
	let size = settings.task_capacity.unwrap_or_default();
	let has_existing_layer = existing.is_some()
		|| TaskLayer::objects()
			.filter(TaskLayer::field_tenant().eq(tenant.to_owned()))
			.filter(TaskLayer::field_task_id().eq(waiting_task))
			.limit(1)
			.all_with_executor(&mut *tx)
			.await
			.map_err(DbError::from)?
			.into_iter()
			.any(|l| l.discarded_at.is_none() && l.scratch_space_id == space);
	let pooled = if existing.is_none() && !has_existing_layer {
		pods.iter().find(|p| {
			p.state == "pooled"
				&& p.task_id.is_none()
				&& p.image == settings.image
				&& recorded_capacity(p) == size
				&& recorded_reservation(p) == Some(settings.task_reservation)
				&& p.lease_expires_at.is_some_and(|d| d > now)
		})
	} else {
		None
	};
	let start = settings
		.task_reservation
		.within(existing.map_or(size, recorded_capacity));
	let first = PodCapacity {
		cpu_millis: start.start_cpu_millis,
		memory_bytes: start.start_memory_bytes,
		storage_bytes: existing.map_or(size.storage_bytes, |p| p.storage_bytes as u64),
	};
	let used = occupied(&pods, now);
	let budget = settings.capacity();
	let fits = if let Some(p) = existing {
		if p.state == "lost" && occupies(p, now) {
			false
		} else if matches!(p.state.as_str(), "lost" | "stopped") {
			budget.can_place(
				used,
				PodCapacity {
					storage_bytes: 0,
					..first
				},
			)
		} else {
			true
		}
	} else {
		pooled.is_some() || budget.can_place(used, first)
	};
	tx.commit().await?;
	Ok(fits)
}

async fn quiesce_terminal_holder(store: &Store, holder: &HolderCandidate) -> Result<ReleaseStep> {
	let mut tx = store
		.control_pool
		.begin(&TenancyScope::tenant(&holder.tenant)?)
		.await?;
	lock_space(&mut *tx, &holder.tenant, holder.space).await?;
	let Some(mut pod) = TaskPod::objects()
		.filter(TaskPod::field_id().eq(holder.pod_id))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(ReleaseStep::Skipped);
	};
	if pod.task_id != Some(holder.task_id)
		|| matches!(pod.state.as_str(), "stopped" | "lost")
		|| !is_terminal_task(&mut tx, holder.task_id).await?
	{
		return Ok(ReleaseStep::Skipped);
	}
	let now = Utc::now();
	if pod.lease_expires_at.is_some_and(|d| d > now) {
		let binding = pinned_placement(&mut *tx, &pod).await?;
		let runner = crate::bootstrap::operation_runner(store)?;
		match runner.quiesce_layer(&binding).await {
			Ok(true) => {
				end_incarnation(&mut *tx, &mut pod, "stopped").await?;
			}
			Ok(false) => return Ok(ReleaseStep::LiveBlocked),
			Err(error) => {
				let error = Error::from(error);
				if is_layer_gone(&error) {
					end_incarnation(&mut *tx, &mut pod, "lost").await?;
				} else {
					return Ok(ReleaseStep::Skipped);
				}
			}
		}
	} else {
		end_incarnation(&mut *tx, &mut pod, "lost").await?;
	}
	tx.commit().await?;
	if let Err(error) = cleanup::deliver(store).await {
		tracing::warn!(error = %error, "Cleanup checkpoint delivery after terminal quiesce failed");
	}
	if let Err(error) = cleanup::release(store).await {
		tracing::warn!(error = %error, "Cleanup release after terminal quiesce failed");
	}
	Ok(ReleaseStep::Released)
}

// Kubernetes can accept PVC deletion before the original PV disappears.
// Retry the same immutable Runner archive, even if the claim is already gone.
// A later Pod or Task generation must capture its own tree.
fn release_snapshot_id(layer: Uuid, pod: Uuid, pod_generation: i64, task_generation: i64) -> Uuid {
	Uuid::new_v5(
		&layer,
		format!("waiting-release:{pod}:{pod_generation}:{task_generation}").as_bytes(),
	)
}

async fn release_waiting_holder(store: &Store, holder: &HolderCandidate) -> Result<ReleaseStep> {
	// Phase 1: Under lock_space, verify waiting state and quiesce any live Pod.
	let (binding, expected_pod_gen, expected_task_gen, started_provisioning) = {
		let mut tx = store
			.control_pool
			.begin(&TenancyScope::tenant(&holder.tenant)?)
			.await?;
		lock_space(&mut *tx, &holder.tenant, holder.space).await?;
		let Some(mut pod) = TaskPod::objects()
			.filter(TaskPod::field_id().eq(holder.pod_id))
			.select_for_update()
			.all_with_executor(&mut *tx)
			.await
			.map_err(DbError::from)?
			.pop()
		else {
			return Ok(ReleaseStep::Skipped);
		};
		let Some(layer) = TaskLayer::objects()
			.filter(TaskLayer::field_id().eq(holder.layer_id))
			.select_for_update()
			.all_with_executor(&mut *tx)
			.await
			.map_err(DbError::from)?
			.pop()
		else {
			return Ok(ReleaseStep::Skipped);
		};
		if pod.task_id != Some(holder.task_id)
			|| pod.layer_id != Some(holder.layer_id)
			|| layer.released_at.is_some()
			|| layer.discarded_at.is_some()
			|| !is_waiting_idle(&mut tx, holder.task_id).await?
		{
			return Ok(ReleaseStep::Skipped);
		}
		// WAITING may mean that the first command is queued. Quiescing before
		// ensure can create a Runner placement marker without its Layer volume.
		if pod.state == "provisioning" && has_prepared_command(&mut *tx, holder.task_id).await? {
			return Ok(ReleaseStep::Skipped);
		}
		let initial_state = pod.state.clone();
		let now = Utc::now();
		if !matches!(pod.state.as_str(), "stopped" | "lost") {
			if pod.lease_expires_at.is_some_and(|d| d > now) {
				let binding = pinned_placement(&mut *tx, &pod).await?;
				let runner = crate::bootstrap::operation_runner(store)?;
				match runner.quiesce_layer(&binding).await {
					Ok(true) => {
						end_incarnation(&mut *tx, &mut pod, "stopped").await?;
					}
					Ok(false) => return Ok(ReleaseStep::LiveBlocked),
					Err(error) => {
						let error = Error::from(error);
						if is_layer_gone(&error) {
							end_incarnation(&mut *tx, &mut pod, "lost").await?;
						} else {
							tracing::warn!(task_id = %holder.task_id, error = %error, "Failed to quiesce waiting Task Pod");
							return Ok(ReleaseStep::Skipped);
						}
					}
				}
			} else {
				end_incarnation(&mut *tx, &mut pod, "lost").await?;
			}
		}
		let layer = TaskLayer::objects()
			.filter(TaskLayer::field_id().eq(holder.layer_id))
			.select_for_update()
			.all_with_executor(&mut *tx)
			.await
			.map_err(DbError::from)?
			.pop()
			.ok_or(Error::Forbidden)?;
		let binding = pinned_placement(&mut *tx, &pod).await?;
		let gens = (
			binding.clone(),
			pod.generation,
			layer.task_generation,
			initial_state == "provisioning",
		);
		tx.commit().await?;
		gens
	};

	// Phase 2-4: Snapshot and persist Task Layer blobs outside lock_space.
	let runner = crate::bootstrap::operation_runner(store)?;
	let snapshot = Snapshot {
		runner,
		binding: binding.clone(),
		id: release_snapshot_id(
			holder.layer_id,
			holder.pod_id,
			expected_pod_gen,
			expected_task_gen,
		),
	};
	let mut snap_tx = store
		.control_pool
		.begin(&TenancyScope::tenant(&holder.tenant)?)
		.await?;
	let captured =
		fold::capture_layer_for_release(store, &mut snap_tx, &holder.tenant, &snapshot).await;
	let captured = match captured {
		Ok(data) => {
			snap_tx.commit().await?;
			Some(data)
		}
		Err(error) if is_layer_gone(&error) && started_provisioning => None,
		Err(error) => {
			tracing::warn!(task_id = %holder.task_id, error = %error, "Snapshot capture failed while releasing waiting Task Pod");
			return Ok(ReleaseStep::Skipped);
		}
	};

	let captured_inherited_id = captured.as_ref().map(|(_, inherited)| inherited.id);

	// Phase 5: Re-acquire lock_space, re-verify idle waiting state, persist Layer state, and delete Pod/PVC.
	let mut tx = store
		.control_pool
		.begin(&TenancyScope::tenant(&holder.tenant)?)
		.await?;
	lock_space(&mut *tx, &holder.tenant, holder.space).await?;
	let verified = if let Some(pod) = TaskPod::objects()
		.filter(TaskPod::field_id().eq(holder.pod_id))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop() && let Some(layer) = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(holder.layer_id))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop() && pod.task_id == Some(holder.task_id)
		&& pod.layer_id == Some(holder.layer_id)
		&& matches!(pod.state.as_str(), "stopped" | "lost")
		&& pod.generation == expected_pod_gen
		&& layer.task_generation == expected_task_gen
		&& layer.released_at.is_none()
		&& layer.discarded_at.is_none()
	{
		Some((pod, layer))
	} else {
		None
	};
	// A worker can wake up or hold the Run lock between capture and
	// revalidation. An earlier purge may already have removed the PVC.
	let retain_snapshot = verified.is_some() && !is_waiting_idle(&mut tx, holder.task_id).await?;
	let Some((pod, mut layer)) = verified.filter(|_| !retain_snapshot) else {
		if let Some(id) = captured_inherited_id {
			bases::collect_version(&mut *tx, holder.space, id).await?;
			tx.commit().await?;
		}
		if !retain_snapshot {
			let _ = snapshot.release().await;
		}
		return Ok(ReleaseStep::Skipped);
	};
	// Pin the incarnation we locked. Runner checks its fence on a separate
	// connection, which cannot see the next Layer generation before commit.
	let delete_binding = pinned_placement(&mut *tx, &pod).await?;
	if let Some((work, inherited)) = captured {
		let base_row = stint::version(&mut tx, layer.base_version_id).await?;
		let lower = fold::load_base(
			store,
			&holder.tenant,
			&base_row.digest,
			base_row.manifest_bytes as u64,
		)
		.await?;
		let work_diff = diff(&lower, &work);
		layer.inherited_version_id = Some(inherited.id);
		layer.inherited_snapshot = Some(reinhardt::db::orm::Json(serde_json::json!({
			"id": inherited.id,
			"digest": inherited.digest,
			"manifest_bytes": inherited.manifest_bytes,
		})));
		if work_diff.is_empty() {
			layer.patch_version_id = None;
			layer.boot_patch = None;
		} else {
			stint::patch(store, &mut tx, &mut layer, work_diff).await?;
		}
		layer.task_generation = layer
			.task_generation
			.checked_add(1)
			.ok_or_else(|| Error::Conflict("Task generation exhausted".into()))?;
	}
	layer.released_at = Some(Utc::now());
	layer.unsaved_at = None;
	layer.retake_attempts = None;
	layer.retake_at = None;
	TaskLayer::objects()
		.save_with_executor(&mut *tx, &layer)
		.await
		.map_err(DbError::from)?;
	// Clear pending/uploaded checkpoints superseded by this release snapshot so
	// checkpoint delivery does not loop on the deleted Task Pod.
	query(
		&Query::delete()
			.from_table(Alias::new("execution_layer_checkpoints"))
			.and_where(Expr::col("layer_id").eq(Expr::value(layer.id)))
			.and_where(Expr::col("state").is_in(["pending", "uploaded"]))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	match bound_runner(store, &holder.tenant, delete_binding)
		.await?
		.delete(&holder.space.to_string())
		.await
		.map_err(Error::from)
	{
		Ok(()) => {}
		Err(error) if is_layer_gone(&error) => {}
		Err(error) => return Err(error),
	}
	TaskPod::objects()
		.delete_with_executor(&mut *tx, pod.id)
		.await
		.map_err(DbError::from)?;
	bases::collect_versions(&mut *tx, holder.space).await?;
	// The cleanup fence still needs the old placement, visible until commit.
	// An unconfirmed delete returns above and retains the archive for retry.
	let _ = snapshot.release().await;
	tx.commit().await?;
	Ok(ReleaseStep::Released)
}

pub(crate) async fn release_for_capacity(
	store: &Store,
	tenant: &str,
	space: Uuid,
	waiting_task: Uuid,
	cluster_wide: bool,
	need: Option<&ExecutionPodSettings>,
) -> Result<ReleaseOutcome> {
	let candidates = find_candidates(store, tenant, space, waiting_task, cluster_wide).await?;
	let mut outcome = ReleaseOutcome::default();
	for holder in candidates {
		if !cluster_wide
			&& let Some(settings) = need
			&& can_fit_in_space(store, tenant, space, waiting_task, settings).await?
		{
			break;
		}
		if cluster_wide && need.is_none() && outcome.released_any {
			break;
		}
		let step = if holder.is_terminal {
			quiesce_terminal_holder(store, &holder).await?
		} else {
			release_waiting_holder(store, &holder).await?
		};
		match step {
			ReleaseStep::Released => {
				outcome.released_any = true;
			}
			ReleaseStep::LiveBlocked => {
				outcome.live_blocked.insert(holder.task_id);
			}
			ReleaseStep::Skipped => {}
		}
	}
	Ok(outcome)
}

async fn has_progressing_holder_in_tx(
	tx: &mut Transaction,
	space: Option<Uuid>,
	waiting_task: Uuid,
) -> Result<bool> {
	let mut stmt = Query::select();
	stmt.column(("task_executions", "id"))
		.from("execution_task_pods")
		.join(
			JoinType::InnerJoin,
			"task_executions",
			Expr::col(("task_executions", "task_id")).equals(("execution_task_pods", "task_id")),
		)
		.and_where(Expr::col(("execution_task_pods", "task_id")).ne(Expr::value(waiting_task)))
		.and_where(Expr::col(("execution_task_pods", "state")).ne("stopped"))
		.and_where(Expr::col(("execution_task_pods", "state")).ne("lost"))
		.and_where(Expr::col(("task_executions", "control")).eq("ACTIVE"))
		.and_where(Expr::col(("task_executions", "phase")).is_in([
			"READY",
			"THINKING",
			"TOOL_CALL",
		]))
		.limit(1);
	if let Some(space) = space {
		stmt.and_where(
			Expr::col(("execution_task_pods", "scratch_space_id")).eq(Expr::value(space)),
		);
	}
	let active = query_scalar::<Uuid>(&stmt.to_string(PostgresQueryBuilder))
		.scalar_optional(&mut **tx)
		.await?;
	Ok(active.is_some())
}

async fn find_conductor_run(
	tx: &mut Transaction,
	waiting_task: Uuid,
) -> Result<Option<(Uuid, Uuid)>> {
	let Some(start_thread) = query_scalar::<Uuid>(
		&Query::select()
			.column("thread_id")
			.from("tasks")
			.and_where(Expr::col("id").eq(Expr::value(waiting_task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?
	else {
		return Ok(None);
	};
	let mut current = Some(start_thread);
	let mut seen = HashSet::new();
	for _ in 0..16 {
		let Some(thread_id) = current else {
			break;
		};
		if !seen.insert(thread_id) {
			break;
		}
		if let Some(run_id) = query_scalar::<Uuid>(
			&Query::select()
				.column("id")
				.from("task_executions")
				.and_where(Expr::col("thread_id").eq(Expr::value(thread_id)))
				.and_where(Expr::col("agent_id").eq(aidash_domain::tool::conductor::ID))
				.and_where(Expr::col("control").ne("CANCELLED"))
				.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
				.order_by("created_at", Order::Desc)
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?
		{
			return Ok(Some((thread_id, run_id)));
		}
		current = query_scalar::<Option<Uuid>>(
			&Query::select()
				.column("card_thread_id")
				.from("threads")
				.and_where(Expr::col("id").eq(Expr::value(thread_id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?
		.flatten();
	}
	Ok(None)
}

/// Inspect why `waiting_task` cannot be placed right now, and wake the Card's
/// Conductor Run once per wait episode when the capacity wait cannot resolve on its own.
pub(crate) async fn notify_unresolvable(
	store: &Store,
	tenant: &str,
	space: Uuid,
	waiting_task: Uuid,
	live_blocked: &HashSet<Uuid>,
	cluster_wide: bool,
) -> Result<()> {
	let (since, reason) = {
		let mut tx = store
			.control_pool
			.begin(&TenancyScope::tenant(tenant)?)
			.await?;
		let Some(wait_row) = query(
			&Query::select()
				.columns(["since", "reason"])
				.from("execution_task_capacity_waits")
				.and_where(Expr::col("task_id").eq(Expr::value(waiting_task)))
				.and_where(Expr::col("kind").is_not_in(["returned", "backoff"]))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut *tx)
		.await?
		else {
			return Ok(());
		};
		let since: DateTime<Utc> = wait_row.try_get("since")?;
		let reason: String = wait_row.try_get("reason")?;
		if live_blocked.is_empty()
			&& !cluster_wide
			&& has_progressing_holder_in_tx(&mut tx, Some(space), waiting_task).await?
		{
			return Ok(());
		}
		tx.commit().await?;
		(since, reason)
	};
	if live_blocked.is_empty() && cluster_wide {
		let mut cluster_tx = store
			.control_pool
			.begin(&TenancyScope::Deployment(
				DeploymentScopeReason::CapabilityMaintenance,
			))
			.await?;
		let progressing = has_progressing_holder_in_tx(&mut cluster_tx, None, waiting_task).await?;
		cluster_tx.commit().await?;
		if progressing {
			return Ok(());
		}
	}
	let mut tx = store
		.control_pool
		.begin(&TenancyScope::tenant(tenant)?)
		.await?;
	let Some((conductor_thread_id, run_id)) = find_conductor_run(&mut tx, waiting_task).await?
	else {
		return Ok(());
	};
	let key = format!(
		"{TEAM_NOTICE_PREFIX}pod-capacity-wait:{waiting_task}:{}",
		since.timestamp_micros()
	);
	let existing = !RunInput::objects()
		.filter(RunInput::field_run_id().eq(run_id))
		.filter(RunInput::field_idempotency_key().eq(key.clone()))
		.limit(1)
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.is_empty();
	if existing {
		return Ok(());
	}
	let receiver = match RunInput::locked_run(&mut *tx, run_id).await {
		Ok(run) => run,
		Err(Error::NotFound(_)) => return Ok(()),
		Err(error) => return Err(error),
	};
	if closing(&receiver) {
		return Ok(());
	}
	let content = format!(
		"Task Pod capacity wait for Task {waiting_task} cannot resolve automatically: {reason}"
	);
	let limit = 1_048_576_usize.max(content.len().saturating_add(4096));
	let (message, _) = Message::append_keyed(
		&mut *tx,
		conductor_thread_id,
		"system",
		&content,
		&key,
		None,
	)
	.await?;
	match RunInput::team_message(
		&mut *tx,
		store.deployment.as_str(),
		run_id,
		&message,
		&key,
		limit,
	)
	.await
	{
		Ok(()) => {}
		Err(Error::Invalid(_) | Error::Conflict(_)) => return Ok(()),
		Err(error) => return Err(error),
	}
	crate::apps::identity::models::AuthorizationRunRead::record_sources(
		&mut *tx,
		run_id,
		message.thread_id,
		&[("message".into(), message.id)],
	)
	.await?;
	tx.commit().await?;
	Ok(())
}

/// Release waiting holders when `task` meets a Runner/K8s Pod outage (`PodUnavailable`,
/// `VolumeUnprovisionable`, or `StartupTimeout`) during stint mount.
pub(crate) async fn release_for_task_outage(
	store: &Store,
	tenant: &str,
	waiting_task: Uuid,
) -> Result<bool> {
	let scope = TenancyScope::tenant(tenant)?;
	let mut tx = store.control_pool.begin(&scope).await?;
	let Some(space) = query_scalar::<Uuid>(
		&Query::select()
			.column(("threads", "scratch_space_id"))
			.from("tasks")
			.join(
				JoinType::InnerJoin,
				"threads",
				Expr::col(("threads", "id")).equals(("tasks", "thread_id")),
			)
			.and_where(Expr::col(("tasks", "id")).eq(Expr::value(waiting_task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?
	else {
		return Ok(false);
	};
	tx.commit().await?;
	let outcome = release_for_capacity(store, tenant, space, waiting_task, true, None).await?;
	if !outcome.released_any {
		notify_unresolvable(
			store,
			tenant,
			space,
			waiting_task,
			&outcome.live_blocked,
			true,
		)
		.await?;
	}
	Ok(outcome.released_any)
}

/// A completed Task can retain a capacity wait or a submitted operation.
const ENDED_TASKS: [&str; 4] = ["COMPLETED", "FAILED", "CANCELLED", "ABANDONED"];

/// Periodic background pass checking K8s Pod admission stalls (`pod_admission_pending`)
/// and waiting capacity waits across Spaces.
pub(crate) async fn maintain(store: &Store) -> Result<()> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
	let mut tx = store.control_pool.begin(&scope).await?;
	let pending_ops = query(
		&Query::select()
			.column(("task_executions", "task_id"))
			.column(("task_executions", "tenant"))
			.column(("threads", "scratch_space_id"))
			.from("core_operations")
			.join(
				JoinType::InnerJoin,
				"task_executions",
				Expr::col(("task_executions", "id")).equals(("core_operations", "run_id")),
			)
			.join(
				JoinType::InnerJoin,
				"tasks",
				Expr::col(("tasks", "id")).equals(("task_executions", "task_id")),
			)
			.join(
				JoinType::InnerJoin,
				"threads",
				Expr::col(("threads", "id")).equals(("tasks", "thread_id")),
			)
			.and_where(Expr::col(("tasks", "status")).is_not_in(ENDED_TASKS))
			.and_where(Expr::col(("core_operations", "state")).eq("submitted"))
			.and_where(Expr::cust(
				"(core_operations.result->>'pod_admission_pending')::boolean IS TRUE",
			))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *tx)
	.await?;
	let waits = query(
		&Query::select()
			.column(("execution_task_capacity_waits", "task_id"))
			.column(("execution_task_capacity_waits", "tenant"))
			.column(("threads", "scratch_space_id"))
			.from("execution_task_capacity_waits")
			.join(
				JoinType::InnerJoin,
				"tasks",
				Expr::col(("tasks", "id")).equals(("execution_task_capacity_waits", "task_id")),
			)
			.join(
				JoinType::InnerJoin,
				"threads",
				Expr::col(("threads", "id")).equals(("tasks", "thread_id")),
			)
			.and_where(Expr::col(("tasks", "status")).is_not_in(ENDED_TASKS))
			.and_where(
				Expr::col(("execution_task_capacity_waits", "kind"))
					.is_not_in(["returned", "backoff"]),
			)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut *tx)
	.await?;
	tx.commit().await?;

	let mut seen = HashSet::new();
	for (row, cluster_wide) in pending_ops
		.into_iter()
		.map(|r| (r, true))
		.chain(waits.into_iter().map(|r| (r, false)))
	{
		let task_id: Uuid = row.try_get("task_id")?;
		if !seen.insert((task_id, cluster_wide)) {
			continue;
		}
		let tenant: String = row.try_get("tenant")?;
		let space: Uuid = row.try_get("scratch_space_id")?;
		let outcome =
			release_for_capacity(store, &tenant, space, task_id, cluster_wide, None).await?;
		if cluster_wide
			&& !outcome.released_any
			&& let (Some(bound), Some(runner)) =
				(store.in_process.get(), store.capabilities.0.runner.as_ref())
		{
			let policy = &bound.config.scratch_policy;
			let mut wtx = store
				.control_pool
				.begin(&TenancyScope::tenant(&tenant)?)
				.await?;
			if let Some(space_row) = scratch::hold_for_use(&mut *wtx, &tenant, space).await?
				&& let Ok(settings) = pod_settings(&space_row, &tenant, policy, &runner.image)
			{
				let _ = waits::record_with_live(
					&mut wtx,
					&tenant,
					space,
					task_id,
					&settings,
					Some(
						"Pod admission pending in cluster (waiting for node or volume capacity)."
							.into(),
					),
					waits::WaitKind::Cluster,
					&outcome.live_blocked,
				)
				.await;
				wtx.commit().await?;
			}
		}
		if !outcome.released_any {
			notify_unresolvable(
				store,
				&tenant,
				space,
				task_id,
				&outcome.live_blocked,
				cluster_wide,
			)
			.await?;
		}
	}
	Ok(())
}
