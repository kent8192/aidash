//! Reserve capacity before asking the Runner to prepare a warm Pod. Reconciliation
//! retries the same Pod identity if a reply is lost or two servers observe a claim.
use super::*;
use aidash_application::{
	ports::capabilities::runner::RunnerTransport,
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::scratch::execution_pod::ACTIVE_SPACE_WINDOW;
use std::collections::BTreeSet;

pub(crate) async fn reconcile(store: &Store) -> Result<()> {
	let runner = crate::bootstrap::operation_runner(store)?;
	let report: RenewalBatch =
		serde_json::from_value(runner.request("GET", "/v3/task-pods/leases", None).await?)?;
	if report.observed_at + LEASE_DURATION.num_seconds() <= Utc::now().timestamp() {
		return Ok(());
	}
	if report.warm_pool_size > 0 {
		cluster::largest_free_bytes(store).await;
	}
	let cutoff = Utc::now() - ACTIVE_SPACE_WINDOW;
	let mut tx = store
		.pool
		.begin(&TenancyScope::Deployment(
			DeploymentScopeReason::CapabilityMaintenance,
		))
		.await?;
	let mut spaces = BTreeSet::new();
	for row in TaskPod::objects()
		.filter(TaskPod::field_last_active_at().gt(cutoff))
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.into_iter()
		.chain(
			TaskPod::objects()
				.filter(TaskPod::field_task_id().is_null())
				.all_with_executor(&mut *tx)
				.await
				.map_err(DbError::from)?,
		) {
		spaces.insert((row.tenant, row.scratch_space_id));
	}
	tx.commit().await?;
	for (tenant, space) in spaces {
		if let Err(error) = reconcile_space(
			store,
			&runner,
			&tenant,
			space,
			report.warm_pool_size.min(16),
		)
		.await
		{
			tracing::warn!(%space,%error,"warm Task Pod reconciliation failed");
		}
	}
	Ok(())
}

async fn reconcile_space(
	store: &Store,
	runner: &aidash_integrations::runner::RunnerHttp,
	tenant: &str,
	space: Uuid,
	target: u8,
) -> Result<()> {
	let scope = TenancyScope::tenant(tenant)?;
	let mut tx = store.control_pool.begin(&scope).await?;
	let Some(object) =
		crate::apps::workspaces::repositories::scratch::hold_for_use(&mut *tx, tenant, space)
			.await?
	else {
		return Ok(());
	};
	lock_space(&mut *tx, tenant, space).await?;
	let policy = &store
		.in_process
		.get()
		.ok_or_else(|| Error::Conflict("no execution policy".into()))?
		.config
		.scratch_policy;
	let image = &store
		.capabilities
		.0
		.runner
		.as_ref()
		.ok_or_else(|| Error::Conflict("Runner unavailable".into()))?
		.image;
	let mut settings = crate::apps::execution::services::execution_pod_command::pod_settings(
		&object, tenant, policy, image,
	)
	.ok();
	if let Some(settings) = &mut settings {
		let effective = crate::apps::identity::repositories::execution_settings::task_pod_capacity(
			&mut *tx,
			tenant,
			&policy.task_pods,
		)
		.await?;
		let mut warm = effective.capacity;
		if let Some(sizing) =
			cluster::profile(store).and_then(|p| p.policy(&effective, warm.storage_bytes))
		{
			warm.storage_bytes = sizing.floor;
		}
		settings.task_capacity = Some(warm);
		settings.task_reservation = effective.reservation;
	}
	let mut pods = TaskPod::objects()
		.filter(TaskPod::field_scratch_space_id().eq(space))
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?;
	let now = Utc::now();
	let active = pods.iter().any(|p| {
		p.task_id.is_some()
			&& !matches!(p.state.as_str(), "lost" | "stopped")
			&& p.last_active_at > now - ACTIVE_SPACE_WINDOW
	});
	let mut remaining = if active
		&& target > 0
		&& !storage::under_pressure(&mut *tx, space).await?
		&& !has_waiter(&mut *tx, space).await?
	{
		target
	} else {
		0
	};
	let mut work = Vec::new();
	for pod in pods.iter_mut().filter(|p| p.task_id.is_none()) {
		if remaining > 0
			&& settings.as_ref().is_some_and(|s| {
				s.image == pod.image
					&& recorded_capacity(pod) == s.task_capacity.unwrap_or_default()
					&& recorded_reservation(pod) == Some(s.task_reservation)
			}) && matches!(pod.state.as_str(), "pooled" | "provisioning")
		{
			remaining -= 1;
			if pod.state == "provisioning" {
				work.push((pod.clone(), "warm"));
			}
		} else {
			pod.state = "draining".into();
			pod.lease_expires_at = None;
			TaskPod::objects()
				.save_with_executor(&mut *tx, pod)
				.await
				.map_err(DbError::from)?;
			work.push((pod.clone(), "retire"));
		}
	}
	let mut request = serde_json::Value::Null;
	if let Some(mut settings) = settings {
		let size = settings.task_capacity.unwrap_or_default();
		let budget = settings.capacity();
		settings.use_task_capacity(size);
		request = serde_json::to_value(&settings)?;
		for _ in 0..remaining {
			if !budget.can_place(
				occupied(&pods, now),
				required(&settings, size.storage_bytes),
			) {
				break;
			}
			let pod = TaskPod::build()
				.id(Uuid::new_v4())
				.tenant(tenant.to_owned())
				.scratch_space_id(space)
				.layer_id(None)
				.task_id(None)
				.generation(1)
				.state("provisioning".to_owned())
				.image(settings.image.clone())
				.cpu_millis(size.cpu_millis as i32)
				.memory_bytes(size.memory_bytes as i64)
				.storage_bytes(size.storage_bytes as i64)
				.start_cpu_millis(Some(settings.task_reservation.start_cpu_millis as i32))
				.floor_cpu_millis(Some(settings.task_reservation.floor_cpu_millis as i32))
				.start_memory_bytes(Some(settings.task_reservation.start_memory_bytes as i64))
				.floor_memory_bytes(Some(settings.task_reservation.floor_memory_bytes as i64))
				.reservation_cpu_millis(Some(settings.task_reservation.start_cpu_millis as i32))
				.reservation_memory_bytes(Some(settings.task_reservation.start_memory_bytes as i64))
				.ready_since(None)
				.placement_backoff_ms(0)
				.next_placement_at(None)
				.gone_at(None)
				.lease_expires_at(Some(now + LEASE_DURATION))
				.last_active_at(now)
				.finish();
			TaskPod::objects()
				.insert_with_executor(&mut *tx, &pod)
				.await
				.map_err(DbError::from)?;
			pods.push(pod.clone());
			work.push((pod, "warm"));
		}
	}
	tx.commit().await?;
	for (pod, action) in work {
		let body = serde_json::json!({"action":action,"pod_id":pod.id,"generation":pod.generation,"scratch_space_id":space,"settings":request});
		let result = runner
			.request("POST", "/v3/task-pool/reconcile", Some(&body))
			.await?;
		if action == "retire" && result["retired"] == true {
			let mut tx = store.control_pool.begin(&scope).await?;
			lock_space(&mut *tx, tenant, space).await?;
			let row = TaskPod::objects()
				.filter(TaskPod::field_id().eq(pod.id))
				.select_for_update()
				.all_with_executor(&mut *tx)
				.await
				.map_err(DbError::from)?
				.pop();
			if row.is_some_and(|p| {
				p.state == "draining" && p.generation == pod.generation && p.task_id.is_none()
			}) {
				TaskPod::objects()
					.delete_with_executor(&mut *tx, pod.id)
					.await
					.map_err(DbError::from)?;
			}
			tx.commit().await?;
		}
	}
	Ok(())
}

/// Drain unassigned Pods before choosing a Task for offload. The pool
/// controller retires them and returns their charges only after confirmation.
pub(super) async fn drain_unused(store: &Store, tenant: &str, space: Uuid) -> Result<bool> {
	let mut tx = store
		.control_pool
		.begin(&TenancyScope::tenant(tenant)?)
		.await?;
	lock_space(&mut *tx, tenant, space).await?;
	let spares = TaskPod::objects()
		.filter(TaskPod::field_scratch_space_id().eq(space))
		.filter(TaskPod::field_task_id().is_null())
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?;
	let draining = !spares.is_empty();
	for mut pod in spares {
		if pod.state != "draining" {
			pod.state = "draining".into();
			pod.lease_expires_at = None;
			TaskPod::objects()
				.save_with_executor(&mut *tx, &pod)
				.await
				.map_err(DbError::from)?;
		}
	}
	tx.commit().await?;
	Ok(draining)
}

async fn has_waiter(tx: &mut dyn TransactionExecutor, space: Uuid) -> Result<bool> {
	use reinhardt::query::{
		Expr, ExprTrait as _, JoinType, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	Ok(crate::database::native::query(
		&Query::select()
			.column(("tasks", "id"))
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
			.and_where(Expr::col(("threads", "scratch_space_id")).eq(Expr::value(space)))
			.and_where(
				Expr::col(("execution_task_capacity_waits", "kind")).is_in(["cluster", "budget"]),
			)
			.and_where(Expr::col(("tasks", "status")).is_not_in([
				"COMPLETED",
				"FAILED",
				"CANCELLED",
				"ABANDONED",
			]))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(tx)
	.await?
	.is_some())
}
