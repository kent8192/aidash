//! Reclaim Task Pods held by waiting team participants under capacity pressure
//! without interrupting live processes (ADR 0209 Q38).
use super::super::operations::pods::has_prepared_command;
use super::*;
use crate::apps::execution::models::RunInput;
use crate::apps::execution::models::task_pods::{LayerCheckpoint, TaskLayer, TaskPod};
use crate::apps::execution::repositories::task_pods::snapshot::Snapshot;
use crate::apps::execution::services::execution_pod_command::pod_settings;
use crate::apps::execution::services::input_ledger::closing;
use crate::apps::workspaces::models::Message;
use crate::apps::workspaces::repositories::scratch;
use crate::database::native::{Transaction, query, query_scalar};
use crate::database::sweep;
use aidash_application::ports::capabilities::execution_pod::{
	ExecutionPodErrorCode, ExecutionPodRuntime as _, ExecutionPodSettings,
};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::capabilities::Digest;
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

mod placement;

static RELEASE_NOTIFY: LazyLock<Notify> = LazyLock::new(Notify::new);

/// Wake the maintenance loop after recording pressure or stalled K8s admission.
pub(crate) fn notify() {
	RELEASE_NOTIFY.notify_one();
}

pub(crate) fn notified() -> tokio::sync::futures::Notified<'static> {
	RELEASE_NOTIFY.notified()
}

#[derive(Default)]
pub(crate) struct ReleaseOutcome {
	pub released_any: bool,
	pub contended: bool,
	pub live_blocked: HashSet<Uuid>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CandidateTier {
	TerminalSaved,
	Waiting,
	Paused,
	TerminalLive,
}

impl CandidateTier {
	fn label(self) -> &'static str {
		match self {
			Self::TerminalSaved => "terminal_saved",
			Self::Waiting => "waiting",
			Self::Paused => "paused",
			Self::TerminalLive => "terminal_live",
		}
	}
}

struct HolderCandidate {
	pod_id: Uuid,
	layer_id: Uuid,
	task_id: Uuid,
	tenant: String,
	space: Uuid,
	tier: CandidateTier,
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IdleHolderTier {
	Waiting,
	Paused,
}

fn is_dependency_or_reply_wait(pending: Option<&serde_json::Value>) -> bool {
	let Some(reason) = pending
		.and_then(|value| value.get("data"))
		.and_then(|data| data.get("reason"))
		.and_then(serde_json::Value::as_str)
	else {
		return false;
	};
	matches!(
		reason,
		"dependencies" | "task_wait" | "workspace" | "human" | "approval" | "reconciliation"
	)
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct IdleHolder {
	tier: IdleHolderTier,
	task_revision: i64,
	run: Uuid,
	run_revision: i64,
}

/// Discovery takes no locks. On both sides of the Runner call acquire
/// Task then the exact latest Run before acquiring the Space.
async fn idle_holder(tx: &mut Transaction, task: Uuid, lock: bool) -> Result<Option<IdleHolder>> {
	use reinhardt::query::{LockBehavior, LockType};
	let mut task_query = Query::select();
	task_query
		.columns(["status", "revision"])
		.from("tasks")
		.and_where(Expr::col("id").eq(Expr::value(task)));
	if lock {
		task_query
			.lock(LockType::Update)
			.lock_behavior(LockBehavior::Nowait);
	}
	let Some(task_row) = query(&task_query.to_string(PostgresQueryBuilder))
		.fetch_optional(&mut **tx)
		.await?
	else {
		return Ok(None);
	};
	let status: String = task_row.try_get("status")?;
	let task_revision = task_row.try_get("revision")?;
	if matches!(
		status.as_str(),
		"COMPLETED" | "FAILED" | "CANCELLED" | "ABANDONED"
	) {
		return Ok(None);
	}
	// Pick the latest Run before attempting the lock. SKIP LOCKED on the
	// ordered history itself would fall through to an older Run.
	let mut latest = Query::select();
	latest
		.columns([
			"id",
			"revision",
			"phase",
			"control",
			"lease_owner",
			"pending",
		])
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
		);
	if lock {
		latest
			.lock(LockType::Update)
			.lock_behavior(LockBehavior::Nowait);
	}
	let row = query(&latest.to_string(PostgresQueryBuilder))
		.fetch_optional(&mut **tx)
		.await?;
	let Some(row) = row else {
		return Ok(None);
	};
	let phase: String = row.try_get("phase")?;
	let control: String = row.try_get("control")?;
	let lease_owner: Option<Uuid> = row.try_get("lease_owner")?;
	let pending: Option<serde_json::Value> = row.try_get("pending")?;
	if lease_owner.is_some() {
		return Ok(None);
	}
	let tier = if control == "ACTIVE"
		&& phase == "WAITING"
		&& is_dependency_or_reply_wait(pending.as_ref())
	{
		IdleHolderTier::Waiting
	} else if control == "PAUSED" {
		IdleHolderTier::Paused
	} else {
		return Ok(None);
	};
	let other_active = query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("task_executions")
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.cond_where(
				Condition::any()
					.add(Expr::col("lease_owner").is_not_null())
					.add(
						Expr::col("control")
							.eq("ACTIVE")
							.and(Expr::col("phase").is_in(["READY", "THINKING", "TOOL_CALL"])),
					),
			)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	Ok(other_active.is_none().then_some(IdleHolder {
		tier,
		task_revision,
		run: row.try_get("id")?,
		run_revision: row.try_get("revision")?,
	}))
}

async fn is_terminal_saved_ready(
	tx: &mut Transaction,
	layer_id: Uuid,
	last_stint_id: Option<Uuid>,
) -> Result<bool> {
	let checkpoints = LayerCheckpoint::objects()
		.filter(LayerCheckpoint::field_layer_id().eq(layer_id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?;
	if checkpoints
		.iter()
		.any(|c| matches!(c.state.as_str(), "pending" | "uploaded"))
	{
		return Ok(false);
	}
	if last_stint_id.is_none() && checkpoints.is_empty() {
		return Ok(true);
	}
	Ok(checkpoints
		.iter()
		.max_by_key(|c| (c.ended_at, c.id))
		.is_some_and(|c| c.state == "saved"))
}

fn recoverable_checkpoint_digest(
	pod: &TaskPod,
	layer: &TaskLayer,
	checkpoints: &[LayerCheckpoint],
) -> Option<Digest> {
	if checkpoints
		.iter()
		.any(|c| matches!(c.state.as_str(), "pending" | "uploaded"))
	{
		return None;
	}
	let newest = checkpoints.iter().max_by_key(|c| (c.ended_at, c.id))?;
	if newest.state != "saved"
		|| newest.task_generation != layer.task_generation
		|| newest.pod_id != pod.id
		|| newest.pod_generation != pod.generation
		|| layer
			.last_stint_id
			.is_some_and(|stint_id| stint_id != newest.id)
	{
		return None;
	}
	newest.digest.as_deref()?.parse().ok()
}

async fn find_candidates(
	store: &Store,
	tenant: &str,
	space: Uuid,
	waiting_task: Uuid,
	cluster_wide: bool,
	include_terminal_live: bool,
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
	.column(("execution_task_layers", "last_stint_id"))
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
	.and_where(Expr::col(("execution_task_layers", "discarded_at")).is_null())
	.and_where(Expr::col(("execution_task_layers", "unsaved_at")).is_null());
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
	let mut terminal_saved = Vec::new();
	let mut terminal_live = Vec::new();
	let mut waiting = Vec::new();
	let mut paused = Vec::new();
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
		let last_stint_id: Option<Uuid> = row.try_get("last_stint_id")?;
		let is_term = matches!(
			status.as_str(),
			"COMPLETED" | "FAILED" | "CANCELLED" | "ABANDONED"
		);
		if is_term {
			if matches!(state.as_str(), "stopped" | "lost") {
				if is_terminal_saved_ready(&mut tx, layer_id, last_stint_id).await? {
					terminal_saved.push(HolderCandidate {
						pod_id,
						layer_id,
						task_id,
						tenant: holder_tenant,
						space: holder_space,
						tier: CandidateTier::TerminalSaved,
					});
				}
			} else if include_terminal_live {
				terminal_live.push(HolderCandidate {
					pod_id,
					layer_id,
					task_id,
					tenant: holder_tenant,
					space: holder_space,
					tier: CandidateTier::TerminalLive,
				});
			}
			continue;
		}
		match idle_holder(&mut tx, task_id, false)
			.await?
			.map(|idle| idle.tier)
		{
			Some(IdleHolderTier::Waiting) => waiting.push(HolderCandidate {
				pod_id,
				layer_id,
				task_id,
				tenant: holder_tenant,
				space: holder_space,
				tier: CandidateTier::Waiting,
			}),
			Some(IdleHolderTier::Paused) => paused.push(HolderCandidate {
				pod_id,
				layer_id,
				task_id,
				tenant: holder_tenant,
				space: holder_space,
				tier: CandidateTier::Paused,
			}),
			None => {}
		}
	}
	tx.commit().await?;
	terminal_saved.extend(terminal_live);
	terminal_saved.extend(waiting);
	terminal_saved.extend(paused);
	Ok(terminal_saved)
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
	require_space_nowait(&mut *tx, tenant, space).await?;
	locks::space_rows(&mut *tx, space, &["execution_task_pods"]).await?;
	let now = Utc::now();
	let pods = TaskPod::objects()
		.filter(TaskPod::field_scratch_space_id().eq(space))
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

async fn release_terminal_saved_holder(
	store: &Store,
	holder: &HolderCandidate,
) -> Result<ReleaseStep> {
	if cleanup::release_layer(
		store,
		&holder.tenant,
		holder.space,
		holder.layer_id,
		holder.task_id,
	)
	.await?
	{
		return Ok(ReleaseStep::Released);
	}
	if let Err(error) = cleanup::deliver_layer(
		store,
		holder.layer_id,
		holder.task_id,
		&holder.tenant,
		holder.space,
	)
	.await
	{
		if error.is_transient_database() {
			return Err(error);
		}
		tracing::warn!(error = %error, layer_id = %holder.layer_id, "Cleanup prune before saved terminal release failed");
		return Ok(ReleaseStep::Skipped);
	}
	if let Err(error) = checkpoints::deliver_layer(store, holder.layer_id).await {
		if error.is_transient_database() {
			return Err(error);
		}
		tracing::warn!(error = %error, layer_id = %holder.layer_id, "Checkpoint delivery before saved terminal release failed");
		return Ok(ReleaseStep::Skipped);
	}
	if cleanup::release_layer(
		store,
		&holder.tenant,
		holder.space,
		holder.layer_id,
		holder.task_id,
	)
	.await?
	{
		Ok(ReleaseStep::Released)
	} else {
		Ok(ReleaseStep::Skipped)
	}
}

async fn quiesce_terminal_holder(store: &Store, holder: &HolderCandidate) -> Result<ReleaseStep> {
	let mut tx = store
		.control_pool
		.begin(&TenancyScope::tenant(&holder.tenant)?)
		.await?;
	if !is_terminal_task(&mut tx, holder.task_id).await? {
		return Ok(ReleaseStep::Skipped);
	}
	require_space_nowait(&mut *tx, &holder.tenant, holder.space).await?;
	locks::before_delete(&mut *tx, holder.space, holder.task_id).await?;

	let Some(mut pod) = TaskPod::objects()
		.filter(TaskPod::field_id().eq(holder.pod_id))
		.filter(TaskPod::field_task_id().eq(Some(holder.task_id)))
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(ReleaseStep::Skipped);
	};
	if pod.task_id != Some(holder.task_id)
		|| matches!(pod.state.as_str(), "stopped" | "lost")
		|| pod.layer_id != Some(holder.layer_id)
		|| pod.scratch_space_id != holder.space
		|| pod.tenant != holder.tenant
	{
		return Ok(ReleaseStep::Skipped);
	}
	// end_incarnation must advance the Layer generation after quiescence.
	// Ensure this required write can proceed before contacting the Runner.
	if TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(holder.layer_id))
		.filter(TaskLayer::field_task_id().eq(holder.task_id))
		.filter(TaskLayer::field_scratch_space_id().eq(holder.space))
		.filter(TaskLayer::field_released_at().is_null())
		.filter(TaskLayer::field_discarded_at().is_null())
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.is_empty()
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
	release_terminal_saved_holder(store, holder).await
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

async fn release_waiting_or_paused_holder(
	store: &Store,
	holder: &HolderCandidate,
) -> Result<ReleaseStep> {
	let tier_label = holder.tier.label();
	// Phase 1: Under lock_space, verify idle waiting/paused state and quiesce any live Pod.
	let (
		binding,
		expected_pod_gen,
		expected_layer,
		uninstalled_patch,
		recoverable_checkpoint,
		idle,
	) = {
		let mut tx = store
			.control_pool
			.begin(&TenancyScope::tenant(&holder.tenant)?)
			.await?;
		let Some(idle) = idle_holder(&mut tx, holder.task_id, true).await? else {
			return Ok(ReleaseStep::Skipped);
		};
		require_space_nowait(&mut *tx, &holder.tenant, holder.space).await?;
		locks::before_delete(&mut *tx, holder.space, holder.task_id).await?;
		let Some(mut pod) = TaskPod::objects()
			.filter(TaskPod::field_id().eq(holder.pod_id))
			.filter(TaskPod::field_task_id().eq(Some(holder.task_id)))
			.all_with_executor(&mut *tx)
			.await
			.map_err(DbError::from)?
			.pop()
		else {
			return Ok(ReleaseStep::Skipped);
		};
		let Some(layer) = TaskLayer::objects()
			.filter(TaskLayer::field_id().eq(holder.layer_id))
			.filter(TaskLayer::field_task_id().eq(holder.task_id))
			.all_with_executor(&mut *tx)
			.await
			.map_err(DbError::from)?
			.pop()
		else {
			return Ok(ReleaseStep::Skipped);
		};
		let expected_tier = match holder.tier {
			CandidateTier::Waiting => IdleHolderTier::Waiting,
			CandidateTier::Paused => IdleHolderTier::Paused,
			_ => return Ok(ReleaseStep::Skipped),
		};
		if pod.tenant != holder.tenant
			|| pod.scratch_space_id != holder.space
			|| pod.layer_id != Some(holder.layer_id)
			|| layer.released_at.is_some()
			|| layer.discarded_at.is_some()
			|| layer.unsaved_at.is_some()
			|| idle.tier != expected_tier
			|| layer.task_id != holder.task_id
			|| layer.volume_status.is_some()
			|| layer.tenant != holder.tenant
			|| layer.scratch_space_id != holder.space
		{
			return Ok(ReleaseStep::Skipped);
		}
		// before_delete reserved every checkpoint before quiescence.
		let checkpoints = LayerCheckpoint::objects()
			.filter(LayerCheckpoint::field_layer_id().eq(layer.id))
			.all_with_executor(&mut *tx)
			.await
			.map_err(DbError::from)?;
		// A checkpoint names the writer being fenced. end_incarnation advances
		// both generations to fence that writer before the capture is read.
		let writer = pod.clone();
		let written_layer = layer.clone();
		// WAITING/PAUSED may mean that the first command is queued. Quiescing before
		// ensure can create a Runner placement marker without its Layer volume.
		if pod.state == "provisioning" && has_prepared_command(&mut *tx, holder.task_id).await? {
			return Ok(ReleaseStep::Skipped);
		}
		let now = Utc::now();
		if !matches!(pod.state.as_str(), "stopped" | "lost") {
			if pod.lease_expires_at.is_some_and(|d| d > now) {
				let binding = pinned_placement(&mut *tx, &pod).await?;
				let runner = crate::bootstrap::operation_runner(store)?;
				match runner.quiesce_layer(&binding).await {
					Ok(true) => {
						end_incarnation(&mut *tx, &mut pod, "stopped").await?;
					}
					Ok(false) => {
						metrics::counter!(
							"aidash_task_layer_offloads_total",
							"tier" => tier_label,
							"outcome" => "live_blocked"
						)
						.increment(1);
						return Ok(ReleaseStep::LiveBlocked);
					}
					Err(error) => {
						let error = Error::from(error);
						if is_layer_gone(&error) {
							end_incarnation(&mut *tx, &mut pod, "lost").await?;
						} else {
							tracing::warn!(
								task_id = %holder.task_id,
								tier = tier_label,
								error = %error,
								"Failed to quiesce idle Task Pod"
							);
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
			.filter(TaskLayer::field_task_id().eq(holder.task_id))
			.all_with_executor(&mut *tx)
			.await
			.map_err(DbError::from)?
			.pop()
			.ok_or(Error::Forbidden)?;
		let recoverable = recoverable_checkpoint_digest(&writer, &written_layer, &checkpoints);
		let uninstalled = fold::uninstalled_patch(&layer)?;
		let binding = pinned_placement(&mut *tx, &pod).await?;
		let result = (
			binding,
			pod.generation,
			layer,
			uninstalled,
			recoverable,
			idle,
		);
		tx.commit().await?;
		result
	};

	// Phase 2: Acquire release snapshot (or recover from verified checkpoint on LayerGone)
	// with zero DB transactions or advisory locks held.
	let runner = crate::bootstrap::operation_runner(store)?;
	let snapshot = Snapshot {
		runner,
		binding: binding.clone(),
		id: release_snapshot_id(
			holder.layer_id,
			holder.pod_id,
			expected_pod_gen,
			expected_layer.task_generation,
		),
	};
	let acquired = match fold::acquire_release_from_snapshot(
		store,
		&holder.tenant,
		&snapshot,
		uninstalled_patch.as_ref(),
	)
	.await
	{
		Ok(data) => data,
		Err(error) if is_layer_gone(&error) => {
			let Some(digest) = recoverable_checkpoint else {
				// Never fabricate an empty replacement snapshot for a missing volume.
				metrics::counter!(
					"aidash_task_layer_offloads_total",
					"tier" => tier_label,
					"outcome" => "volume_missing"
				)
				.increment(1);
				tracing::warn!(
					task_id = %holder.task_id,
					layer_id = %holder.layer_id,
					tier = tier_label,
					"Task Layer volume is missing without a matching saved checkpoint; keeping record protected"
				);
				return Ok(ReleaseStep::Skipped);
			};
			match fold::acquire_release_from_checkpoint(
				store,
				&holder.tenant,
				&binding,
				digest,
				uninstalled_patch.as_ref(),
			)
			.await
			{
				Ok(data) => data,
				Err(error) if error.is_transient_database() => return Err(error),
				Err(cp_error) => {
					metrics::counter!(
						"aidash_task_layer_offloads_total",
						"tier" => tier_label,
						"outcome" => "verification_failed"
					)
					.increment(1);
					tracing::warn!(
						task_id = %holder.task_id,
						layer_id = %holder.layer_id,
						tier = tier_label,
						error = %cp_error,
						"Checkpoint recovery failed for missing Task Layer volume"
					);
					return Ok(ReleaseStep::Skipped);
				}
			}
		}
		Err(error) if error.is_transient_database() => return Err(error),
		Err(error) => {
			tracing::warn!(
				task_id = %holder.task_id,
				layer_id = %holder.layer_id,
				tier = tier_label,
				error = %error,
				"Snapshot capture failed while releasing Task Pod"
			);
			return Ok(ReleaseStep::Skipped);
		}
	};
	let expected_layout = acquired.layout.clone();
	let from_checkpoint = acquired.from_checkpoint;

	// Phase 3: Persist snapshot blobs and inherited layout version in a short transaction
	// without holding lock_space.
	let (work, inherited) = {
		let mut snap_tx = store
			.control_pool
			.begin(&TenancyScope::tenant(&holder.tenant)?)
			.await?;
		// A prior purge may have removed the claim without confirming PV
		// deletion. Until commit this stable archive can be the only retry
		// source, including when storing or verifying the snapshot fails.
		let persisted = fold::persist_acquired_release(
			store,
			&mut snap_tx,
			&holder.tenant,
			holder.space,
			acquired,
		)
		.await?;
		snap_tx.commit().await?;
		persisted
	};
	let captured_inherited_id = inherited.id;

	// Phase 4-5: Re-acquire lock_space, re-verify idle state and generations, verify every
	// durable manifest/digest and file coverage, persist Layer state, and delete Pod/PVC.
	let mut tx = store
		.control_pool
		.begin(&TenancyScope::tenant(&holder.tenant)?)
		.await?;
	let still_idle = idle_holder(&mut tx, holder.task_id, true).await? == Some(idle);
	require_space_nowait(&mut *tx, &holder.tenant, holder.space).await?;
	locks::before_delete(&mut *tx, holder.space, holder.task_id).await?;
	let verified = if let Some(pod) = TaskPod::objects()
		.filter(TaskPod::field_id().eq(holder.pod_id))
		.filter(TaskPod::field_task_id().eq(Some(holder.task_id)))
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop() && let Some(layer) = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(holder.layer_id))
		.filter(TaskLayer::field_task_id().eq(holder.task_id))
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop() && pod.tenant == holder.tenant
		&& pod.scratch_space_id == holder.space
		&& pod.layer_id == Some(holder.layer_id)
		&& matches!(pod.state.as_str(), "stopped" | "lost")
		&& pod.generation == expected_pod_gen
		&& layer == expected_layer
	{
		Some((pod, layer))
	} else {
		None
	};
	// A worker can wake up or hold the Run lock between capture and revalidation.
	// The Runner drops a retained archive once a newer generation adopts
	// the Pod or a delete is confirmed (layer_checkpoint.reclaim_waiting_release).
	let retain_snapshot = verified.is_some() && !still_idle;
	let Some((pod, mut layer)) = verified.filter(|_| !retain_snapshot) else {
		bases::collect_version(&mut *tx, holder.space, captured_inherited_id).await?;
		tx.commit().await?;
		if !retain_snapshot && !from_checkpoint {
			let _ = snapshot.release().await;
		}
		return Ok(ReleaseStep::Skipped);
	};
	// Collection after deletion must not discover a busy FK cascade.
	locks::versions(&mut *tx, holder.space).await?;
	// Pin the incarnation we locked. Runner checks its fence on a separate
	// connection, which cannot see the next Layer generation before commit.
	let delete_binding = pinned_placement(&mut *tx, &pod).await?;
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
	let restore_bytes = match fold::verify_release_snapshot(
		store,
		&mut tx,
		&holder.tenant,
		&layer,
		&work,
		&expected_layout,
	)
	.await
	{
		Ok(bytes) => bytes,
		Err(error) if error.is_transient_database() => return Err(error),
		Err(error) => {
			tx.rollback().await?;
			let mut cleanup_tx = store
				.control_pool
				.begin(&TenancyScope::tenant(&holder.tenant)?)
				.await?;
			require_space_nowait(&mut *cleanup_tx, &holder.tenant, holder.space).await?;
			bases::collect_version(&mut *cleanup_tx, holder.space, captured_inherited_id).await?;
			cleanup_tx.commit().await?;
			metrics::counter!(
				"aidash_task_layer_offloads_total",
				"tier" => tier_label,
				"outcome" => "verification_failed"
			)
			.increment(1);
			tracing::warn!(
				task_id = %holder.task_id,
				layer_id = %holder.layer_id,
				tier = tier_label,
				error = %error,
				"Release snapshot verification failed; aborting deletion"
			);
			return Ok(ReleaseStep::Skipped);
		}
	};
	let freed_bytes = pod.storage_bytes.max(0) as u64;
	layer.restore_bytes = Some(restore_bytes);
	layer.task_generation = layer
		.task_generation
		.checked_add(1)
		.ok_or_else(|| Error::Conflict("Task generation exhausted".into()))?;
	layer.released_at = Some(Utc::now());
	layer.unsaved_at = None;
	layer.retake_attempts = None;
	layer.retake_at = None;
	TaskLayer::objects()
		.save_with_executor(&mut *tx, &layer)
		.await
		.map_err(DbError::from)?;
	// Clear pending/uploaded checkpoints superseded by this verified release snapshot
	// so checkpoint delivery does not loop on the deleted Task Pod.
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
	// The Runner directory reads the last committed placement on a separate
	// connection. Freeze the cleanup request under its fence before commit.
	// A rollback drops the unpolled request and keeps the archive for retry.
	let cleanup = if from_checkpoint {
		None
	} else {
		Some(
			snapshot
				.runner
				.prepare_checkpoint_release(&snapshot.binding, snapshot.id)
				.await
				.map_err(Error::from)?,
		)
	};
	tx.commit().await?;
	if let Some(request) = cleanup
		&& let Err(error) = request.await
	{
		tracing::warn!(layer_id = %holder.layer_id, %error, "Runner snapshot cleanup unconfirmed");
	}
	let outcome_label = if from_checkpoint {
		"recovered_checkpoint"
	} else {
		"released"
	};
	metrics::counter!(
		"aidash_task_layer_offloads_total",
		"tier" => tier_label,
		"outcome" => outcome_label
	)
	.increment(1);
	metrics::counter!(
		"aidash_task_layer_offload_freed_bytes_total",
		"tier" => tier_label
	)
	.increment(freed_bytes);
	metrics::histogram!("aidash_task_layer_offload_restore_bytes").record(restore_bytes as f64);
	tracing::info!(
		task_id = %holder.task_id,
		layer_id = %holder.layer_id,
		pod_id = %pod.id,
		scratch_space_id = %holder.space,
		tier = tier_label,
		from_checkpoint,
		freed_bytes,
		restore_bytes,
		"Released Task Layer volume after durable verification"
	);
	Ok(ReleaseStep::Released)
}

async fn step_holder(store: &Store, holder: &HolderCandidate) -> Result<ReleaseStep> {
	match holder.tier {
		CandidateTier::TerminalSaved => release_terminal_saved_holder(store, holder).await,
		CandidateTier::TerminalLive => quiesce_terminal_holder(store, holder).await,
		CandidateTier::Waiting | CandidateTier::Paused => {
			release_waiting_or_paused_holder(store, holder).await
		}
	}
}

/// Reclaim storage within `space` under pressure per ADR 0210:
/// ended saved layers, then dependency/reply `WAITING` tasks, then idle `PAUSED`
/// tasks with no live process, always excluding `waiting_task`.
pub(crate) async fn reclaim_storage(
	store: &Store,
	tenant: &str,
	space: Uuid,
	waiting_task: Uuid,
) -> Result<bool> {
	let candidates = find_candidates(store, tenant, space, waiting_task, false, false).await?;
	let mut blocked = None;
	for holder in candidates {
		match sweep::attempt(
			"storage_release",
			holder.layer_id,
			step_holder(store, &holder),
		)
		.await
		{
			Err(error) if sweep::busy(&error) => blocked = Some(error),
			Ok(ReleaseStep::Released) => return Ok(true),
			Ok(ReleaseStep::LiveBlocked | ReleaseStep::Skipped) => {}
			Err(error) => {
				tracing::warn!(
					task_id = %holder.task_id,
					layer_id = %holder.layer_id,
					tier = holder.tier.label(),
					error = %error,
					"Pressure storage reclamation step failed; trying next candidate"
				);
			}
		}
	}
	// Do not let the pressure reconciler diagnose an unresolvable wait
	// when a candidate could not be inspected.
	blocked.map_or(Ok(false), Err)
}

pub(crate) async fn release_for_capacity(
	store: &Store,
	tenant: &str,
	space: Uuid,
	waiting_task: Uuid,
	cluster_wide: bool,
	need: Option<&ExecutionPodSettings>,
) -> Result<ReleaseOutcome> {
	// Do not evict a saved Task while an idle Warm Pod can still free room.
	if sweep::attempt(
		"drain_warm",
		space,
		pool::drain_unused(store, tenant, space),
	)
	.await?
	{
		return Ok(ReleaseOutcome::default());
	}
	let candidates =
		find_candidates(store, tenant, space, waiting_task, cluster_wide, true).await?;
	let mut outcome = ReleaseOutcome::default();
	for holder in candidates {
		if !cluster_wide
			&& let Some(settings) = need
			&& sweep::attempt(
				"capacity_check",
				space,
				can_fit_in_space(store, tenant, space, waiting_task, settings),
			)
			.await?
		{
			break;
		}
		// The next attempt samples CSI again. A single failed placement
		// should not offload every eligible Task in the Deployment.
		if cluster_wide && outcome.released_any {
			break;
		}
		let step = sweep::attempt(
			"capacity_release",
			holder.layer_id,
			step_holder(store, &holder),
		)
		.await;
		if step.as_ref().is_err_and(sweep::busy) {
			outcome.contended = true;
			continue;
		}
		match step? {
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
	let (kind, since, reason) = {
		let mut tx = store
			.control_pool
			.begin(&TenancyScope::tenant(tenant)?)
			.await?;
		let Some(wait_row) = query(
			&Query::select()
				.columns(["kind", "since", "reason"])
				.from("execution_task_capacity_waits")
				.and_where(Expr::col("task_id").eq(Expr::value(waiting_task)))
				.and_where(Expr::col("kind").is_not_in(waits::NON_PRESSURE_WAITS))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut *tx)
		.await?
		else {
			return Ok(());
		};
		let kind: String = wait_row.try_get("kind")?;
		let since: DateTime<Utc> = wait_row.try_get("since")?;
		let reason: String = wait_row.try_get("reason")?;
		if kind != "storage"
			&& live_blocked.is_empty()
			&& !cluster_wide
			&& has_progressing_holder_in_tx(&mut tx, Some(space), waiting_task).await?
		{
			return Ok(());
		}
		tx.commit().await?;
		(kind, since, reason)
	};
	if kind != "storage" && live_blocked.is_empty() && cluster_wide {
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
	let receiver = match RunInput::queue_receiver(&mut *tx, run_id).await {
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
	if !outcome.released_any && !outcome.contended {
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
	let _pass = sweep::Pass::start("wait_release");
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
			.column(("execution_task_capacity_waits", "kind"))
			.column(("execution_task_capacity_waits", "since"))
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
				Expr::col(("execution_task_capacity_waits", "kind")).is_not_in([
					"returned",
					"backoff",
					"storage",
					"checkpoint",
				]),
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
		if !seen.insert(task_id) {
			continue;
		}
		let tenant: String = row.try_get("tenant")?;
		let space: Uuid = row.try_get("scratch_space_id")?;
		// A submitted operation owns scheduler admission. A pre-placement
		// wait has no command, and must recheck the requested size first.
		let placement_kind = if cluster_wide {
			None
		} else {
			match row.try_get::<String>("kind")?.as_str() {
				"cluster" => Some(waits::WaitKind::Cluster),
				"budget" if store.in_process.get().is_some() => Some(waits::WaitKind::Budget),
				_ => None,
			}
		};
		let result = sweep::attempt(
			if cluster_wide {
				"cluster_wait"
			} else {
				"space_wait"
			},
			task_id,
			async {
				if let Some(kind) = placement_kind {
					placement::Request {
						tenant: &tenant,
						space,
						task: task_id,
						since: row.try_get("since")?,
						kind,
					}
					.maintain(store)
					.await
				} else {
					maintain_wait(store, &tenant, space, task_id, cluster_wide).await
				}
			},
		)
		.await;
		if let Err(error) = result
			&& !sweep::busy(&error)
		{
			return Err(error);
		}
	}
	Ok(())
}

async fn maintain_wait(
	store: &Store,
	tenant: &str,
	space: Uuid,
	task_id: Uuid,
	cluster_wide: bool,
) -> Result<()> {
	let outcome = release_for_capacity(store, tenant, space, task_id, cluster_wide, None).await?;
	if !outcome.contended
		&& cluster_wide
		&& !outcome.released_any
		&& let (Some(bound), Some(runner)) =
			(store.in_process.get(), store.capabilities.0.runner.as_ref())
	{
		let policy = &bound.config.scratch_policy;
		let mut wtx = store
			.control_pool
			.begin(&TenancyScope::tenant(tenant)?)
			.await?;
		if let Some(space_row) = scratch::hold_for_use(&mut *wtx, tenant, space).await?
			&& let Ok(settings) = pod_settings(&space_row, tenant, policy, &runner.image)
		{
			waits::record_with_live(
				&mut wtx,
				tenant,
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
			.await?;
			wtx.commit().await?;
		}
	}
	if !outcome.released_any && !outcome.contended {
		notify_unresolvable(
			store,
			tenant,
			space,
			task_id,
			&outcome.live_blocked,
			cluster_wide,
		)
		.await?;
	}
	Ok(())
}
