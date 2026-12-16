//! A Thread wipe is resumable at the existing Runner receipt boundary.
//! Never carry the queue selection transaction into placement or storage.
use super::*;
use crate::database::native::{query, query_scalar};
use aidash_application::tenancy::TenancyScope;
use reinhardt::query::{
	Expr, ExprTrait as _, LockBehavior, LockType, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _,
};

pub(crate) struct ThreadWipe<'a> {
	pub tenant: &'a str,
	pub thread: Uuid,
	pub space: Uuid,
	pub ticket: &'a str,
	pub generation: i64,
	pub deleted: bool,
}

impl ThreadWipe<'_> {
	/// Use the same opaque xmin ticket as the Runner. It must never be
	/// compared numerically: transaction IDs wrap.
	pub(super) async fn lock(&self, tx: &mut dyn TransactionExecutor, active: bool) -> Result<()> {
		let thread = query_scalar::<Uuid>(
			&Query::select()
				.column("id")
				.from("threads")
				.and_where(Expr::col("id").eq(Expr::value(self.thread)))
				.and_where(Expr::col("tenant").eq(self.tenant.to_owned()))
				.and_where(Expr::col("scratch_space_id").eq(Expr::value(self.space)))
				.and_where(Expr::col("scratch_wipe_requested").eq(true))
				.and_where(Expr::col("xmin").cast_as("text").eq(self.ticket.to_owned()))
				.and_where(if self.deleted {
					Expr::col("deleted_at").is_not_null()
				} else {
					Expr::col("deleted_at").is_null()
				})
				.lock(LockType::NoKeyUpdate)
				.lock_behavior(LockBehavior::Nowait)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?;
		if thread.is_none() {
			return Err(Error::TransactionPending);
		}
		query_scalar::<Uuid>(
			&Query::select()
				.column("id")
				.from("scratch_spaces")
				.and_where(Expr::col("id").eq(Expr::value(self.space)))
				.and_where(Expr::col("tenant").eq(self.tenant.to_owned()))
				.and_where(Expr::col("wipe_generation").eq(self.generation))
				.and_where(Expr::col("wipe_completed_generation").eq(self.generation))
				.and_where(if active {
					Expr::col("state").eq("active")
				} else {
					Expr::col("state").ne("active")
				})
				.lock(LockType::Share)
				.lock_behavior(LockBehavior::Nowait)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(tx)
		.await?
		.ok_or(Error::TransactionPending)?;
		Ok(())
	}

	async fn finish(
		&self,
		store: &Store,
		cleared: Option<(bases::Current, Vec<TaskPlacement>)>,
	) -> Result<()> {
		let mut tx = store
			.control_pool
			.begin(&TenancyScope::tenant(self.tenant)?)
			.await?;
		self.lock(&mut *tx, cleared.is_some()).await?;
		if let Some((current, receipts)) = cleared {
			locks::space(&mut *tx, self.tenant, self.space).await?;
			if bases::current(&mut *tx, self.space).await? != current {
				return Err(Error::TransactionPending);
			}
			// Placement may have changed while issuing a different Layer's
			// command. Every remaining incarnation needs its own receipt.
			locks::space_rows(
				&mut *tx,
				self.space,
				&["execution_task_pods", "execution_task_layers"],
			)
			.await?;
			for pod in TaskPod::objects()
				.filter(TaskPod::field_scratch_space_id().eq(self.space))
				.filter(TaskPod::field_task_id().is_not_null())
				.all_with_executor(&mut *tx)
				.await
				.map_err(DbError::from)?
			{
				let placement = pinned_placement(&mut *tx, &pod).await?;
				if !receipts.contains(&placement) {
					return Err(Error::TransactionPending);
				}
			}
		}
		let updated = query(
			&Query::update()
				.table("threads")
				.value("scratch_wipe_requested", false)
				.and_where(Expr::col("id").eq(Expr::value(self.thread)))
				.and_where(Expr::col("tenant").eq(self.tenant.to_owned()))
				.and_where(Expr::col("xmin").cast_as("text").eq(self.ticket.to_owned()))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await?;
		if updated.rows_affected() != 1 {
			return Err(Error::TransactionPending);
		}
		tx.commit().await?;
		Ok(())
	}
}

async fn place_for_wipe(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	prior: &TaskPlacement,
	settings: &mut ExecutionPodSettings,
	policy: &aidash_domain::scratch::execution_pod::PodCapacityPolicy,
) -> Result<Option<TaskPlacement>> {
	let effective = crate::apps::identity::repositories::execution_settings::task_pod_capacity(
		&mut **tx, tenant, policy,
	)
	.await?;
	settings.task_capacity = Some(effective.capacity);
	settings.task_reservation = effective.reservation;
	place(
		store,
		tx,
		tenant,
		prior.scratch_space_id,
		prior.fence.task_id,
		settings,
	)
	.await
}

/// Resume each retained layer through ordinary placement. Receipts let a wipe
/// progress across more stopped layers than the Space can run at once.
pub(crate) async fn wipe_thread(
	store: &Store,
	wipe: &ThreadWipe<'_>,
	budget: Option<&ExecutionPodSettings>,
) -> Result<()> {
	let Some(budget) = budget else {
		return wipe.finish(store, None).await;
	};
	let ThreadWipe {
		tenant,
		space,
		thread,
		ticket,
		deleted,
		..
	} = *wipe;
	let scope = TenancyScope::tenant(tenant)?;
	if deleted {
		let mut tx = store.control_pool.begin(&scope).await?;
		wipe.lock(&mut *tx, true).await?;
		let tasks = Query::select()
			.column("id")
			.from("tasks")
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.order_by("id", Order::Asc)
			.lock(LockType::Update)
			.lock_behavior(LockBehavior::Nowait)
			.to_string(PostgresQueryBuilder);
		query_scalar::<Uuid>(&tasks).scalar_all(&mut *tx).await?;
		locks::space(&mut *tx, tenant, space).await?;
		let owned = crate::database::native::query_scalar::<Uuid>(
			&Query::select()
				.column("task_id")
				.from("execution_task_layers")
				.and_where(Expr::col("scratch_space_id").eq(Expr::value(space)))
				.and_where(
					Expr::col("task_id").in_subquery(
						Query::select()
							.column("id")
							.from("tasks")
							.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
							.to_owned(),
					),
				)
				.order_by("task_id", Order::Asc)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut *tx)
		.await?;
		for task in &owned {
			locks::before_delete(&mut *tx, space, *task).await?;
		}
		if !owned.is_empty() {
			locks::versions(&mut *tx, space).await?;
		}
		for task in owned {
			inspection::purge(store, &mut *tx, tenant, space, task, false).await?;
		}
		tx.commit().await?;
	}
	let current = bases::remove_thread(store, wipe).await?;
	let mut receipts = Vec::new();
	let reader = crate::bootstrap::operation_runner(store)?;
	let external =
		|error: aidash_application::ports::capabilities::execution_pod::ExecutionPodError| {
			Error::from(error)
		};
	for prior in lookup(store, Some(space), None, None).await? {
		if reader
			.thread_wipe_confirmed(&prior, thread, ticket)
			.await
			.map_err(external)?
		{
			receipts.push(prior);
			continue;
		}
		let mut tx = store.control_pool.begin(&scope).await?;
		wipe.lock(&mut *tx, true).await?;
		locks::space(&mut *tx, tenant, space).await?;
		locks::space_rows(
			&mut *tx,
			space,
			&["execution_task_pods", "execution_task_layers"],
		)
		.await?;
		lock_generation(&mut *tx, tenant, prior.fence).await?;
		let policy = &store
			.in_process
			.get()
			.ok_or_else(|| Error::Conflict("no execution policy".into()))?
			.config
			.scratch_policy
			.task_pods;
		let mut settings = budget.clone();
		let Some(binding) =
			place_for_wipe(store, &mut tx, tenant, &prior, &mut settings, policy).await?
		else {
			// Clearing a deleted Thread is not a tool call: it waits as long as
			// it takes, and says why (#1384 decision 10).
			let wait = waits::record(
				&mut tx,
				tenant,
				space,
				prior.fence.task_id,
				&settings,
				None,
				waits::WaitKind::Budget,
			)
			.await?;
			tx.commit().await?;
			return Err(Error::TaskPodCapacityPending(
				aidash_application::CapacityPending {
					reason: wait.reason,
					waited_seconds: (Utc::now() - wait.since).num_seconds().max(0) as u64,
				},
			));
		};
		settings.task_capacity = None;
		settings.use_task_placement(&binding);
		tx.commit().await?;
		let writer = bound_runner(store, tenant, binding.clone()).await?;
		aidash_application::capabilities::pod::try_ensure_staged(&writer, &settings)
			.await
			.map_err(external)?;
		// Runner v3 validates placement but does not order Thread tickets.
		// Serialize the destructive call with supersession and re-read the
		// receipt after staging so duplicate workers cannot clear twice.
		let mut tx = store.control_pool.begin(&scope).await?;
		wipe.lock(&mut *tx, true).await?;
		locks::space(&mut *tx, tenant, space).await?;
		locks::layers(&mut *tx, space, binding.fence.task_id, false).await?;
		lock_generation(&mut *tx, tenant, binding.fence).await?;
		if !reader
			.thread_wipe_confirmed(&binding, thread, ticket)
			.await
			.map_err(external)?
		{
			writer
				.wipe_thread_layer(&settings, thread, ticket)
				.await
				.map_err(external)?;
		}
		tx.commit().await?;
		receipts.push(binding);
	}
	wipe.finish(store, Some((current, receipts))).await
}
