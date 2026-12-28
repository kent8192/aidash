//! Keep a few Warm Pods ready in active Scratch Spaces. A Warm Pod is the Pod
//! machine alone (`Pod::next_warm`): the seam records it and the outbox asks
//! the Runner to prepare or retire it, repeating until the Runner answers.
use super::*;
use crate::database::sweep;
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::scratch::execution_pod::ACTIVE_SPACE_WINDOW;
use std::collections::BTreeSet;

pub(crate) async fn reconcile(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
) -> Result<()> {
	let _pass = sweep::Pass::start("warm_pool");
	let Some(size) = observations::warm_pool_size() else {
		return Ok(());
	};
	if size > 0 {
		cluster::largest_free_bytes(outside, store).await;
	}
	let cutoff = Utc::now() - ACTIVE_SPACE_WINDOW;
	let scope = TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
	let spaces = store
		.pool
		.scoped_with(outside, &scope, async |tx| {
			let mut spaces = BTreeSet::new();
			use crate::apps::execution::models::task_pods::PodHeartbeat;
			for h in PodHeartbeat::objects()
				.filter(PodHeartbeat::field_observed_at().gt(Some(cutoff)))
				.all_with_executor(&mut **tx)
				.await
				.map_err(DbError::from)?
			{
				spaces.insert((h.tenant, h.scratch_space_id));
			}
			for row in TaskPod::objects()
				.filter(TaskPod::field_last_active_at().gt(cutoff))
				.all_with_executor(&mut **tx)
				.await
				.map_err(DbError::from)?
				.into_iter()
				.chain(
					TaskPod::objects()
						.filter(TaskPod::field_task_id().is_null())
						.all_with_executor(&mut **tx)
						.await
						.map_err(DbError::from)?,
				) {
				spaces.insert((row.tenant, row.scratch_space_id));
			}
			Ok(spaces)
		})
		.await?;
	for (tenant, space) in spaces {
		if let Err(error) = sweep::attempt(
			"warm_pool",
			space,
			reconcile_space(outside, store, &tenant, space, size.min(16)),
		)
		.await && !sweep::busy(&error)
		{
			tracing::warn!(%space,%error,"warm Task Pod reconciliation failed");
		}
	}
	Ok(())
}

/// What a Warm Pod of `object` is prepared with: the Space's Pod settings at
/// the warm size. `None` when the Space has no usable Pod settings.
async fn warm_from(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	object: &aidash_domain::scratch::ScratchSpace,
) -> Result<Option<ExecutionPodSettings>> {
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
	let Ok(mut settings) = crate::apps::execution::services::execution_pod_command::pod_settings(
		object, tenant, policy, image,
	) else {
		return Ok(None);
	};
	let effective = crate::apps::identity::repositories::execution_settings::task_pod_capacity(
		&mut **tx,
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
	Ok(Some(settings))
}

/// The settings the outbox prepares a Warm Pod of `space` with.
pub(super) async fn warm_settings(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	space: Uuid,
) -> Result<Option<ExecutionPodSettings>> {
	let mut tx = store
		.control_pool
		.begin_with(outside, &TenancyScope::tenant(tenant)?)
		.await?;
	let Some(object) =
		crate::apps::workspaces::repositories::scratch::hold_for_use(&mut **tx, tenant, space)
			.await?
	else {
		tx.commit().await?;
		return Ok(None);
	};
	let settings = warm_from(store, &mut tx, tenant, &object).await?;
	tx.commit().await?;
	Ok(settings)
}

async fn reconcile_space(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	space: Uuid,
	target: u8,
) -> Result<()> {
	let scope = TenancyScope::tenant(tenant)?;
	let tx = store.control_pool.begin_with(outside, &scope).await?;
	let mut locked = Locked::space(tx, tenant, space).await?;
	let Some(object) = crate::apps::workspaces::repositories::scratch::hold_for_use(
		&mut **locked.tx(),
		tenant,
		space,
	)
	.await?
	else {
		return Ok(());
	};
	let settings = warm_from(store, locked.tx(), tenant, &object).await?;
	use reinhardt::query::{Expr, ExprTrait as _};
	let mut pods: Vec<TaskPod> = crate::database::lock_order::queries::query_all_models(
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
	let now = Utc::now();
	heartbeat::overlay(&mut **locked.tx(), &mut pods, &mut []).await?;
	let active = pods
		.iter()
		.any(|p| p.task_id.is_some() && live(p) && p.last_active_at > now - ACTIVE_SPACE_WINDOW);
	let mut remaining = if active
		&& target > 0
		&& !storage::under_pressure(&mut **locked.tx(), space).await?
		&& !has_waiter(&mut **locked.tx(), space).await?
	{
		target
	} else {
		0
	};
	let mut changed = false;
	for pod in pods.iter().filter(|p| p.task_id.is_none()) {
		let state = PodState::parse(&pod.state);
		if remaining > 0
			&& settings.as_ref().is_some_and(|s| {
				s.image == pod.image
					&& recorded_capacity(pod) == s.task_capacity.unwrap_or_default()
					&& recorded_reservation(pod) == Some(s.task_reservation)
			}) && matches!(state, Some(PodState::Pooled | PodState::Provisioning))
		{
			remaining -= 1;
		} else if state.is_some_and(PodState::live) && state != Some(PodState::Draining) {
			lifecycle::retire_warm(locked.tx(), pod.id, now).await?;
			changed = true;
		}
	}
	if let Some(mut settings) = settings {
		let size = settings.task_capacity.unwrap_or_default();
		let budget = settings.capacity();
		settings.use_task_capacity(size);
		for _ in 0..remaining {
			if !budget.can_place(occupied(&pods), required(&settings, size.storage_bytes)) {
				break;
			}
			let row = lifecycle::pod_template(
				Uuid::new_v4(),
				tenant,
				space,
				None,
				None,
				&settings.image,
				size,
				settings.task_reservation,
				now,
			);
			pods.push(lifecycle::insert_warm(locked.tx(), row, now).await?);
			changed = true;
		}
	}
	locked.commit().await?;
	if changed {
		outbox::wake();
	}
	Ok(())
}

/// Drain unassigned Pods before choosing a Task for offload. The Pod machine
/// retires them and returns their charges only after the Runner confirms.
pub(super) async fn drain_unused(
	tx: crate::database::native::Open<'_, crate::database::native::Transaction>,
	tenant: &str,
	space: Uuid,
) -> Result<bool> {
	let mut locked = Locked::space(tx, tenant, space).await?;
	use reinhardt::query::{Expr, ExprTrait as _};
	let spares: Vec<TaskPod> = crate::database::lock_order::queries::query_all_models(
		&mut **locked.tx(),
		crate::database::lock_order::LockResource::ExecutionTaskPods,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		reinhardt::query::Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(reinhardt::query::Alias::new(TaskPod::table_name()))
			.and_where(reinhardt::query::Expr::col("scratch_space_id").eq(Expr::value(space)))
			.and_where(reinhardt::query::Expr::col("task_id").is_null())
			.order_by("id", reinhardt::query::Order::Asc)
			.to_owned(),
		Some("id"),
	)
	.await?;
	let draining = !spares.is_empty();
	let now = Utc::now();
	for pod in spares {
		if pod.state != PodState::Draining.as_str() {
			lifecycle::retire_warm(locked.tx(), pod.id, now).await?;
		}
	}
	locked.commit().await?;
	if draining {
		outbox::wake();
	}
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

#[cfg(test)]
mod tests {
	use super::*;
	use crate::apps::execution::test_database::{DatabaseFixture, database};
	use crate::database::{fixture::PoolFixture as _, test_root};
	use aidash_domain::nodes::DeploymentId;

	#[rstest::rstest]
	#[tokio::test]
	async fn warm_pool_yields_to_the_slot_before_reading_space_settings(
		#[future] database: DatabaseFixture,
	) {
		let db = database.await;
		db.tenant("acme").await;
		let store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			DeploymentId::parse("aidash://pool-locks").unwrap(),
		)
		.await
		.unwrap();
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let space = store
			.create_thread(&scope, "alice", "Warm pool")
			.await
			.unwrap()
			.scratch_space_id;
		let mut owner = store.control_pool.begin(&scope).await.unwrap();
		Locked::slot_in(&mut *owner, "acme", space).await.unwrap();
		crate::apps::workspaces::repositories::scratch::load(&mut *owner, "acme", space)
			.await
			.unwrap()
			.unwrap();

		// Both resources are busy. Reading settings first would return SQLSTATE 55P03.
		let result = sweep::bounded(test_root(async |outside| {
			reconcile_space(outside, &store, "acme", space, 1).await
		}))
		.await;
		assert!(matches!(
			result,
			Err(Error::SweepBusy("Space capacity ledger"))
		));
		owner.commit().await.unwrap();
	}
}
