//! Reclaim storage held by waiting team participants under capacity pressure
//! without interrupting live processes (ADR 0209 Q38).
//!
//! The Layer of an ended Task is released by the Layer machine itself
//! (`TaskEnded`): its Pod drains at the Task's stop time and its volume goes
//! once its newest copy is saved. What is left here is the Stow of an idle
//! holder's Layer (`Wait`, #1731 R2-Q8): the Layer machine drains its Pod,
//! saves the volume and frees it from the outbox, and the next placement
//! restores the copy. A holder is checked without the Space lock first and
//! again under it before the transition (#1716b).
use super::super::operations::pods::has_prepared_command;
use super::*;
use crate::apps::execution::models::RunInput;
use crate::apps::execution::models::task_pods::{TaskLayer, TaskPod};
use crate::apps::execution::services::execution_pod_command::pod_settings;
use crate::apps::execution::services::input_ledger::closing;
use crate::apps::workspaces::models::Publisher;
use crate::apps::workspaces::repositories::scratch;
use crate::database::native::{Transaction, query, query_scalar};
use crate::database::sweep;
use aidash_application::ports::capabilities::execution_pod::ExecutionPodSettings;
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::agent_result::{Notify as _, TeamNotice};
use aidash_domain::capabilities::operations::OperationState;
use aidash_domain::run_input::TEAM_NOTICE_PREFIX;
use chrono::{DateTime, Utc};
use reinhardt::core::exception::Error as DbError;
use reinhardt::db::orm::Model;
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait as _, JoinType, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, TableRef,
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
	/// A Stow or Warm Pod retirement is in progress. Capacity is still charged.
	pub released_any: bool,
	pub contended: bool,
	/// Tasks whose live process keeps their Pod: an idle holder with a Live
	/// preview or Background process, or an ended Task whose Pod waits for
	/// its stop time (ADR 0181).
	pub live_blocked: HashSet<Uuid>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CandidateTier {
	Waiting,
	Paused,
}

impl CandidateTier {
	fn label(self) -> &'static str {
		match self {
			Self::Waiting => "waiting",
			Self::Paused => "paused",
		}
	}
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct IdleHolder {
	tier: IdleHolderTier,
	task_revision: i64,
	run: Uuid,
	run_revision: i64,
}

struct HolderCandidate {
	pod_state: PodState,
	idle: IdleHolder,
	task_generation: i64,
	pod_id: Uuid,
	pod_generation: i64,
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

/// Whether `task` runs a Live preview or a Background process in its Pod.
/// Stowing would stop it.
async fn live_process(tx: &mut Transaction, task: Uuid) -> Result<bool> {
	let preview = query_scalar::<Uuid>(
		&Query::select()
			.column(("p", "id"))
			.from_as("core_live_previews", "p")
			.join(
				JoinType::InnerJoin,
				TableRef::table_alias(Alias::new("task_executions"), Alias::new("r")),
				Expr::col(("r", "id")).equals(("p", "run_id")),
			)
			.and_where(Expr::col(("r", "task_id")).eq(Expr::value(task)))
			.and_where(Expr::col(("p", "state")).is_in(["starting", "running"]))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	if preview.is_some() {
		return Ok(true);
	}
	let background = query_scalar::<Uuid>(
		&Query::select()
			.column(("o", "id"))
			.from_as("core_operations", "o")
			.join(
				JoinType::InnerJoin,
				TableRef::table_alias(Alias::new("task_executions"), Alias::new("r")),
				Expr::col(("r", "id")).equals(("o", "run_id")),
			)
			.and_where(Expr::col(("r", "task_id")).eq(Expr::value(task)))
			.and_where(
				Expr::col(("o", "state")).is_in(OperationState::ACTIVE.map(OperationState::as_str)),
			)
			.and_where(Expr::cust("(o.input->>'background')::boolean IS TRUE"))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	Ok(background.is_some())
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

/// Discover without acquiring a page of locks. During an attempt, require
/// the exact latest Run, even if an earlier one is also idle. It must be
/// non-terminal and idle in dependency/reply `WAITING` or `PAUSED` with no worker
/// lease or other active Run.
async fn idle_holder_tier(
	tx: &mut Transaction,
	task: Uuid,
	claim: bool,
) -> Result<Option<IdleHolder>> {
	let mut task_row = Query::select();
	task_row
		.columns(["status", "revision"])
		.from("tasks")
		.and_where(Expr::col("id").eq(Expr::value(task)));
	let Some(task_row) = (if claim {
		crate::database::lock_order::query_optional(
			&mut **tx,
			crate::database::lock_order::LockResource::Tasks,
			vec![crate::database::lock_order::LockKey::Uuid(task)],
			crate::database::lock_order::LockMode::Update,
			Some(crate::database::lock_order::NonBlocking::Nowait),
			task_row,
			None,
		)
		.await?
	} else {
		query(&task_row.to_string(PostgresQueryBuilder))
			.fetch_optional(&mut **tx)
			.await?
	}) else {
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
	let row = if claim {
		crate::database::lock_order::query_optional(
			&mut **tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::All],
			crate::database::lock_order::LockMode::Update,
			Some(crate::database::lock_order::NonBlocking::Nowait),
			latest,
			None,
		)
		.await?
	} else {
		query(&latest.to_string(PostgresQueryBuilder))
			.fetch_optional(&mut **tx)
			.await?
	};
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

/// Idle holders in `space` (or in every Space), largest first: Active Layers
/// with a live Pod or retained volume, waiting on a dependency or reply, then paused
/// ones. Only confirmed live work on an ended Task counts as a blocker.
async fn find_candidates(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	space: Uuid,
	waiting_task: Uuid,
	cluster_wide: bool,
	live_blocked: &mut HashSet<Uuid>,
) -> Result<Vec<HolderCandidate>> {
	let scope = if cluster_wide {
		TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance)
	} else {
		TenancyScope::tenant(tenant)?
	};
	let mut tx = store.control_pool.begin_with(outside, &scope).await?;
	let mut stmt = Query::select();
	stmt.columns([
		("execution_task_pods", "id"),
		("execution_task_pods", "state"),
		("execution_task_pods", "generation"),
		("execution_task_pods", "layer_id"),
		("execution_task_pods", "task_id"),
		("execution_task_pods", "tenant"),
		("execution_task_pods", "scratch_space_id"),
	])
	.column(("tasks", "status"))
	.column(("execution_task_layers", "task_generation"))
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
	.and_where(Expr::col(("execution_task_pods", "task_id")).ne(Expr::value(waiting_task)))
	// ReturnReservation follows volume removal, not the end of a Pod (ADR 0217).
	.and_where(
		Condition::any()
			.add(Expr::col(("execution_task_pods", "state")).is_in(
				PodState::ALL.iter().filter(|state| state.live()).map(|state| state.as_str()),
			))
			.add(Expr::col(("execution_task_pods", "storage_bytes")).gt(0)),
	)
	.and_where(
		Expr::col(("execution_task_layers", "state")).eq(Expr::value(LayerState::Active.as_str())),
	)
	.and_where(Expr::col(("execution_task_layers", "discarded")).eq(Expr::value(false)));
	if !cluster_wide {
		stmt.and_where(
			Expr::col(("execution_task_pods", "scratch_space_id")).eq(Expr::value(space)),
		);
	}
	stmt.order_by(("execution_task_pods", "storage_bytes"), Order::Desc)
		.order_by_expr(heartbeat::activity(), Order::Asc);
	let rows = query(&stmt.to_string(PostgresQueryBuilder))
		.fetch_all(&mut **tx)
		.await?;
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
		let status: String = row.try_get("status")?;
		if matches!(
			status.as_str(),
			"COMPLETED" | "FAILED" | "CANCELLED" | "ABANDONED"
		) {
			// A pending TaskEnded event alone does not prove a live process.
			if live_process(&mut tx, task_id).await? {
				live_blocked.insert(task_id);
			}
			continue;
		}
		let Some(idle) = idle_holder_tier(&mut tx, task_id, false).await? else {
			continue;
		};
		let tier = match idle.tier {
			IdleHolderTier::Waiting => CandidateTier::Waiting,
			IdleHolderTier::Paused => CandidateTier::Paused,
		};
		let state: String = row.try_get("state")?;
		let holder = HolderCandidate {
			pod_state: PodState::parse(&state)
				.ok_or_else(|| Error::Invalid("invalid Task Layer Pod state".into()))?,
			idle,
			task_generation: row.try_get("task_generation")?,
			pod_id,
			pod_generation: row.try_get("generation")?,
			layer_id,
			task_id,
			tenant: row.try_get("tenant")?,
			space: row.try_get("scratch_space_id")?,
			tier,
		};
		match tier {
			CandidateTier::Waiting => waiting.push(holder),
			CandidateTier::Paused => paused.push(holder),
		}
	}
	tx.commit().await?;
	waiting.extend(paused);
	Ok(waiting)
}

enum SpaceFit {
	Fits,
	StorageShort,
	ComputeShort,
}

/// Whether `waiting_task` fits in `space` once the storage already being
/// freed is gone: Layers that are being saved or released give theirs back
/// when their volume goes, so a second holder is not stowed for the same
/// room.
async fn can_fit_in_space(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	space: Uuid,
	waiting_task: Uuid,
	settings: &ExecutionPodSettings,
) -> Result<SpaceFit> {
	let tx = store
		.control_pool
		.begin_with(outside, &TenancyScope::tenant(tenant)?)
		.await?;
	let mut locked = Locked::space(tx, tenant, space).await?;
	let pods: Vec<TaskPod> = crate::database::lock_order::queries::query_all_models(
		&mut **locked.tx(),
		crate::database::lock_order::LockResource::ExecutionTaskPods,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		reinhardt::query::Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(reinhardt::query::Alias::new(TaskPod::table_name()))
			.and_where(reinhardt::query::Expr::col("scratch_space_id").eq(Expr::value(space)))
			.order_by("id", reinhardt::query::Order::Asc)
			.to_owned(),
		Some("id"),
	)
	.await?;
	let leaving: HashSet<Uuid> =
		crate::database::lock_order::queries::query_all_models::<TaskLayer>(
			&mut **locked.tx(),
			crate::database::lock_order::LockResource::ExecutionTaskLayers,
			vec![crate::database::lock_order::LockKey::All],
			crate::database::lock_order::LockMode::Update,
			Some(crate::database::lock_order::NonBlocking::Nowait),
			reinhardt::query::Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(reinhardt::query::Alias::new(TaskLayer::table_name()))
				.and_where(reinhardt::query::Expr::col("scratch_space_id").eq(Expr::value(space)))
				.and_where(
					reinhardt::query::Expr::col("state")
						.is_in([LayerState::Saving.as_str(), LayerState::Releasing.as_str()]),
				)
				.order_by("id", reinhardt::query::Order::Asc)
				.to_owned(),
			Some("id"),
		)
		.await?
		.into_iter()
		.map(|layer| layer.id)
		.collect();
	locked.commit().await?;
	let existing = pods.iter().find(|p| p.task_id == Some(waiting_task));
	let size = settings.task_capacity.unwrap_or_default();
	let start = settings
		.task_reservation
		.within(existing.map_or(size, recorded_capacity));
	let first = PodCapacity {
		cpu_millis: start.start_cpu_millis,
		memory_bytes: start.start_memory_bytes,
		storage_bytes: existing.map_or(size.storage_bytes, |p| p.storage_bytes as u64),
	};
	let staying: Vec<TaskPod> = pods
		.iter()
		.filter(|p| !p.layer_id.is_some_and(|layer| leaving.contains(&layer)))
		.cloned()
		.collect();
	let used = occupied(&staying);
	let budget = settings.capacity();
	let next = match existing {
		Some(p) if live(p) => return Ok(SpaceFit::Fits),
		Some(_) => PodCapacity {
			storage_bytes: 0,
			..first
		},
		None => first,
	};
	Ok(if budget.can_place(used, next) {
		SpaceFit::Fits
	} else if used
		.storage_bytes
		.checked_add(next.storage_bytes)
		.is_none_or(|n| n > budget.storage_bytes)
	{
		SpaceFit::StorageShort
	} else {
		SpaceFit::ComputeShort
	})
}

/// Stow an idle holder's Layer (`Wait`). The Layer machine drains its Pod
/// and the outbox saves and frees the volume, outside this transaction.
async fn stow_holder(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	holder: &HolderCandidate,
	request: Option<&placement::Request<'_>>,
) -> Result<ReleaseStep> {
	let tier_label = holder.tier.label();
	// Cluster-wide maintenance can select a holder outside the requester's
	// Tenant. Only that case needs both Tenants in the same physical owner.
	let scope = if request.is_some_and(|req| req.tenant != holder.tenant) {
		TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance)
	} else {
		TenancyScope::tenant(&holder.tenant)?
	};
	let mut tx = store.control_pool.begin_with(outside, &scope).await?;
	if let Some(request) = request
		&& !request.current(&mut tx).await?
	{
		return Ok(ReleaseStep::Skipped);
	}
	// A wake and a second wait can have the same tier. Recheck both revisions
	// before taking the Space and committing the outbox command.
	if idle_holder_tier(&mut tx, holder.task_id, true).await? != Some(holder.idle) {
		return Ok(ReleaseStep::Skipped);
	}
	let mut locked = Locked::space(tx, &holder.tenant, holder.space).await?;
	if live_process(locked.tx(), holder.task_id).await? {
		metrics::counter!(
			"aidash_task_layer_offloads_total",
			"tier" => tier_label,
			"outcome" => "live_blocked"
		)
		.increment(1);
		return Ok(ReleaseStep::LiveBlocked);
	}
	let Some(rows) = lifecycle::load(locked.tx(), holder.layer_id).await? else {
		return Ok(ReleaseStep::Skipped);
	};
	let Some(pod) = rows.pod.as_ref() else {
		return Ok(ReleaseStep::Skipped);
	};
	if rows.layer.tenant != holder.tenant
		|| rows.layer.scratch_space_id != holder.space
		|| pod.tenant != holder.tenant
		|| pod.scratch_space_id != holder.space
		|| pod.id != holder.pod_id
		|| pod.generation != holder.pod_generation
		|| holder.pod_state.as_str() != pod.state
		|| (!holder.pod_state.live() && pod.storage_bytes <= 0)
		|| rows.layer.task_generation != holder.task_generation
		|| rows.layer.task_id != holder.task_id
		|| rows.layer.task_ended
		|| pod.task_id != Some(holder.task_id)
		|| rows.layer.state != LayerState::Active.as_str()
		|| rows.layer.discarded
	{
		return Ok(ReleaseStep::Skipped);
	}
	// WAITING/PAUSED may mean that the first command is queued: a Pod still
	// starting for it is about to be used.
	if pod.state == PodState::Provisioning.as_str()
		&& has_prepared_command(&mut **locked.tx(), holder.task_id).await?
	{
		return Ok(ReleaseStep::Skipped);
	}
	let freed_bytes = pod.storage_bytes.max(0) as u64;
	let applied = lifecycle::apply_rows(locked.tx(), rows, &Event::Wait, Utc::now()).await?;
	// A Pod that ended before it reported a volume leaves nothing to save, so
	// its Layer goes straight on to `Releasing`.
	if !matches!(
		applied.step.slot.layer.state,
		LayerState::Saving | LayerState::Releasing
	) {
		return Ok(ReleaseStep::Skipped);
	}
	locked.commit().await?;
	outbox::wake();
	metrics::counter!(
		"aidash_task_layer_offloads_total",
		"tier" => tier_label,
		"outcome" => "stowing"
	)
	.increment(1);
	metrics::counter!(
		"aidash_task_layer_offload_freed_bytes_total",
		"tier" => tier_label
	)
	.increment(freed_bytes);
	tracing::info!(
		task_id = %holder.task_id,
		layer_id = %holder.layer_id,
		pod_id = %holder.pod_id,
		scratch_space_id = %holder.space,
		tier = tier_label,
		freed_bytes,
		"Stowing an idle Task Layer to free room"
	);
	Ok(ReleaseStep::Released)
}

/// Reclaim storage within `space` under pressure per ADR 0210: stow
/// dependency/reply `WAITING` holders, then idle `PAUSED` ones with no live
/// process, always excluding `waiting_task`.
pub(crate) async fn reclaim_storage(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	space: Uuid,
	waiting_task: Uuid,
) -> Result<bool> {
	let _pass = sweep::Pass::start("storage_release");
	let mut live_blocked = HashSet::new();
	let candidates = find_candidates(
		outside,
		store,
		tenant,
		space,
		waiting_task,
		false,
		&mut live_blocked,
	)
	.await?;
	let mut blocked = None;
	for holder in candidates {
		match sweep::attempt(
			"storage_release",
			holder.layer_id,
			stow_holder(outside, store, &holder, None),
		)
		.await
		{
			Err(error) if sweep::busy(&error) => {
				blocked.get_or_insert(error);
			}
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
				blocked = Some(error);
			}
		}
	}
	// Do not let the pressure reconciler diagnose an unresolvable wait
	// when a candidate could not be inspected.
	blocked.map_or(Ok(false), Err)
}

pub(crate) async fn release_for_capacity(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	space: Uuid,
	waiting_task: Uuid,
	cluster_wide: bool,
	need: Option<&ExecutionPodSettings>,
) -> Result<ReleaseOutcome> {
	release_for_request(
		outside,
		store,
		tenant,
		space,
		waiting_task,
		cluster_wide,
		need,
		None,
	)
	.await
}

/// Discovery and CSI sampling are unlocked. If pressure came from an
/// unsent Tool, each independent writer must still own that wait episode.
#[allow(clippy::too_many_arguments)] // The outside-transaction capability joins existing parameters.
async fn release_for_request(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	space: Uuid,
	waiting_task: Uuid,
	cluster_wide: bool,
	need: Option<&ExecutionPodSettings>,
	request: Option<&placement::Request<'_>>,
) -> Result<ReleaseOutcome> {
	let _pass = sweep::Pass::start("capacity_release");
	let mut outcome = ReleaseOutcome::default();
	// Do not evict a saved Task while an idle Warm Pod can still free room.
	match sweep::attempt("drain_warm", space, async {
		let mut tx = store
			.control_pool
			.begin_with(outside, &TenancyScope::tenant(tenant)?)
			.await?;
		if let Some(request) = request
			&& !request.current(&mut tx).await?
		{
			return Ok(None);
		}
		pool::drain_unused(tx, tenant, space).await.map(Some)
	})
	.await
	{
		Ok(None) => return Ok(outcome),
		Ok(Some(true)) => {
			// The reservation remains charged until the termination report.
			// A retire command is already in progress, just like a stow.
			outcome.released_any = true;
			return Ok(outcome);
		}
		Ok(Some(false)) => {}
		Err(error) if sweep::busy(&error) => {
			outcome.contended = true;
			return Ok(outcome);
		}
		Err(error) => return Err(error),
	}
	let candidates = find_candidates(
		outside,
		store,
		tenant,
		space,
		waiting_task,
		cluster_wide,
		&mut outcome.live_blocked,
	)
	.await?;
	for holder in candidates {
		if !holder.pod_state.live() {
			// Scheduler admission and startup failures have no sized volume
			// request. Stowing a terminal Pod cannot release compute.
			let Some(settings) = need else {
				continue;
			};
			if cluster_wide
				&& cluster::refusal(
					cluster::observed_free_bytes(store),
					settings.task_capacity.unwrap_or_default().storage_bytes,
				)
				.is_none()
			{
				continue;
			}
		}
		if !cluster_wide && let Some(settings) = need {
			match sweep::attempt(
				"capacity_check",
				space,
				can_fit_in_space(outside, store, tenant, space, waiting_task, settings),
			)
			.await
			{
				Ok(SpaceFit::Fits) => break,
				Ok(SpaceFit::ComputeShort) if !holder.pod_state.live() => continue,
				Ok(SpaceFit::ComputeShort | SpaceFit::StorageShort) => {}
				Err(error) if sweep::busy(&error) => {
					outcome.contended = true;
					break;
				}
				Err(error) => return Err(error),
			}
		}
		// The next attempt samples CSI again. A single failed placement
		// should not offload every eligible Task in the Deployment.
		if cluster_wide && outcome.released_any {
			break;
		}
		let step = sweep::attempt(
			"capacity_release",
			holder.layer_id,
			stow_holder(outside, store, &holder, request),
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
	if active.is_some() {
		return Ok(true);
	}
	// A Layer being saved or released gives its storage back on its own.
	let mut leaving = Query::select();
	leaving
		.column("id")
		.from("execution_task_layers")
		.and_where(
			Expr::col("state").is_in([LayerState::Saving.as_str(), LayerState::Releasing.as_str()]),
		)
		.limit(1);
	if let Some(space) = space {
		leaving.and_where(Expr::col("scratch_space_id").eq(Expr::value(space)));
	}
	let leaving = query_scalar::<Uuid>(&leaving.to_string(PostgresQueryBuilder))
		.scalar_optional(&mut **tx)
		.await?;
	Ok(leaving.is_some())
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
	outside: &mut aidash_application::OutsideTx,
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
			.begin_with(outside, &TenancyScope::tenant(tenant)?)
			.await?;
		let Some(wait_row) = query(
			&Query::select()
				.columns(["kind", "since", "reason"])
				.from("execution_task_capacity_waits")
				.and_where(Expr::col("task_id").eq(Expr::value(waiting_task)))
				.and_where(Expr::col("kind").is_not_in(waits::NON_PRESSURE_WAITS))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **tx)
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
			.begin_with(
				outside,
				&TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance),
			)
			.await?;
		let progressing = has_progressing_holder_in_tx(&mut cluster_tx, None, waiting_task).await?;
		cluster_tx.commit().await?;
		if progressing {
			return Ok(());
		}
	}
	let mut tx = store
		.control_pool
		.begin_with(outside, &TenancyScope::tenant(tenant)?)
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
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.is_empty();
	if existing {
		return Ok(());
	}
	let receiver = match RunInput::read_run(&mut **tx, run_id).await {
		Ok(run) => run,
		Err(Error::NotFound(_)) => return Ok(()),
		Err(error) => return Err(error),
	};
	if closing(&receiver) {
		return Ok(());
	}
	let content = TeamNotice::PodCapacityStuck {
		task: waiting_task,
		reason: reason.to_string(),
	}
	.notice()
	.render();
	let limit = 1_048_576_usize.max(content.len().saturating_add(4096));
	let message = crate::apps::workspaces::models::Message::publish_message(
		&mut **tx,
		crate::apps::workspaces::models::NewMessage {
			thread: conductor_thread_id,
			sender: "system",
			content: &content,
			key: Some(&key),
			publisher: Publisher::System,
			cause: None,
		},
		aidash_domain::provenance::Audience::Run(run_id),
	)
	.await?;
	match RunInput::team_message(
		&mut **tx,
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
		&mut **tx,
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
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	waiting_task: Uuid,
) -> Result<bool> {
	let scope = TenancyScope::tenant(tenant)?;
	let mut tx = store.control_pool.begin_with(outside, &scope).await?;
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
	.scalar_optional(&mut **tx)
	.await?
	else {
		return Ok(false);
	};
	tx.commit().await?;
	let outcome =
		release_for_capacity(outside, store, tenant, space, waiting_task, true, None).await?;
	if !outcome.released_any && !outcome.contended {
		notify_unresolvable(
			outside,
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
pub(crate) async fn maintain(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> Result<()> {
	let _pass = sweep::Pass::start("wait_release");
	let scope = TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
	let mut tx = store.control_pool.begin_with(outside, &scope).await?;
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
			.and_where(
				Expr::col(("core_operations", "state")).eq(OperationState::Submitted.as_str()),
			)
			.and_where(Expr::cust(
				"(core_operations.result->>'pod_admission_pending')::boolean IS TRUE",
			))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(&mut **tx)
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
	.fetch_all(&mut **tx)
	.await?;
	tx.commit().await?;

	let mut seen = HashSet::new();
	let mut outcome = Ok(());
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
					.maintain(outside, store)
					.await
				} else {
					maintain_wait(outside, store, &tenant, space, task_id, cluster_wide).await
				}
			},
		)
		.await;
		if let Err(error) = result
			&& !sweep::busy(&error)
			&& outcome.is_ok()
		{
			outcome = Err(error);
		}
	}
	outcome
}

async fn maintain_wait(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	space: Uuid,
	task_id: Uuid,
	cluster_wide: bool,
) -> Result<()> {
	let outcome =
		release_for_capacity(outside, store, tenant, space, task_id, cluster_wide, None).await?;
	if !outcome.contended
		&& cluster_wide
		&& !outcome.released_any
		&& let (Some(bound), Some(runner)) =
			(store.in_process.get(), store.capabilities.0.runner.as_ref())
	{
		let policy = &bound.config.scratch_policy;
		let mut wtx = store
			.control_pool
			.begin_with(outside, &TenancyScope::tenant(tenant)?)
			.await?;
		if let Some(space_row) = scratch::hold_for_use(&mut **wtx, tenant, space).await?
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
			outside,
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
