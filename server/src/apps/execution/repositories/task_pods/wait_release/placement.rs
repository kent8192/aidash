//! Reclaim against a committed capacity request, outside Tool authorization.
//! A pass can free resources. Only a newly authorized caller can place a Pod.
use super::*;
use reinhardt::query::{ExprTrait as _, LockBehavior, LockType, QueryStatementBuilder as _};

pub(super) struct Request<'a> {
	pub tenant: &'a str,
	pub space: Uuid,
	pub task: Uuid,
	pub since: DateTime<Utc>,
	pub kind: waits::WaitKind,
}

impl Request<'_> {
	/// Discovery can race cancellation, successful placement and a new wait.
	/// Neither a stale snapshot nor a missed wake is a reason to evict a Pod.
	async fn current(&self, tx: &mut Transaction) -> Result<bool> {
		let sql = Query::select()
			.column(("tasks", "id"))
			.from("execution_task_capacity_waits")
			.inner_join("tasks", Expr::col(("tasks", "id")).equals(("execution_task_capacity_waits", "task_id")))
			.inner_join("threads", Expr::col(("threads", "id")).equals(("tasks", "thread_id")))
			.and_where(Expr::col(("tasks", "id")).eq(Expr::value(self.task)))
			.and_where(Expr::col(("threads", "scratch_space_id")).eq(Expr::value(self.space)))
			.and_where(Expr::col(("tasks", "status")).is_not_in(ENDED_TASKS))
			.and_where(Expr::col(("execution_task_capacity_waits", "kind")).eq(self.kind.as_str()))
			.and_where(Expr::col(("execution_task_capacity_waits", "since")).eq(Expr::value(self.since)))
			// This is a single optional maintenance candidate. Lock only that
			// wait so a concurrent clear cannot be undone by a late update.
			.lock(LockType::Update)
			.lock_tables([Alias::new("execution_task_capacity_waits")])
			.lock_behavior(LockBehavior::Nowait)
			.to_string(PostgresQueryBuilder);
		Ok(query_scalar::<Uuid>(&sql)
			.scalar_optional(&mut **tx)
			.await?
			.is_some())
	}

	/// Recompute the request under the Space lock. No settings or authorization
	/// from the failed Tool are carried into this maintenance pass.
	async fn need(&self, store: &Store) -> Result<Option<ExecutionPodSettings>> {
		let (Some(bound), Some(runner)) =
			(store.in_process.get(), store.capabilities.0.runner.as_ref())
		else {
			return Ok(None);
		};
		let mut owner = store
			.control_pool
			.begin(&TenancyScope::tenant(self.tenant)?)
			.await?;
		let Some(mut locked) = LockedSpace::try_acquire(
			&mut owner,
			self.tenant,
			self.space,
			PlacementMode::Maintenance,
		)
		.await?
		else {
			return Err(Error::SweepBusy("placement Space"));
		};
		let tx = &mut *locked.tx;
		if !self.current(tx).await? {
			return Ok(None);
		}
		let Some(row) = scratch::read(&mut **tx, self.tenant, self.space).await? else {
			return Ok(None);
		};
		let policy = &bound.config.scratch_policy;
		let Ok(mut settings) = pod_settings(&row, self.tenant, policy, &runner.image) else {
			return Ok(None);
		};
		let effective = storage::effective(store, &mut **tx, self.tenant).await?;
		settings.task_reservation = effective.reservation;
		let mut target = effective.capacity;
		let existing = TaskPod::objects()
			.filter(TaskPod::field_task_id().eq(Some(self.task)))
			.limit(1)
			.all_with_executor(&mut **tx)
			.await
			.map_err(DbError::from)?;
		if existing.is_empty() {
			let layer = TaskLayer::objects()
				.filter(TaskLayer::field_task_id().eq(self.task))
				.filter(TaskLayer::field_scratch_space_id().eq(self.space))
				.filter(TaskLayer::field_discarded_at().is_null())
				.all_with_executor(&mut **tx)
				.await
				.map_err(DbError::from)?
				.pop();
			target.storage_bytes = storage::size(
				store,
				&mut locked,
				self.task,
				target.storage_bytes,
				layer.as_ref(),
			)
			.await?
			.bytes;
		} else if self.kind == waits::WaitKind::Cluster {
			// A placed Pod needs no new volume. Pending scheduler admission
			// has its own path based on the submitted operation.
			return Ok(None);
		}
		settings.task_capacity = Some(target);
		owner.commit().await?;
		Ok(Some(settings))
	}

	pub(super) async fn maintain(&self, store: &Store) -> Result<()> {
		let cluster_wide = self.kind == waits::WaitKind::Cluster;
		// A previous placement's cached shortage is insufficient evidence to
		// evict an idle holder. Query before opening the control transaction.
		let free = if cluster_wide {
			cluster::refresh(store).await
		} else {
			cluster::largest_free_bytes(store).await
		};
		let Some(settings) = self.need(store).await? else {
			return Ok(());
		};
		let reason = if cluster_wide {
			let Some(reason) = cluster::refusal(
				free,
				settings.task_capacity.unwrap_or_default().storage_bytes,
			) else {
				return Ok(());
			};
			Some(reason)
		} else {
			if can_fit_in_space(store, self.tenant, self.space, self.task, &settings).await? {
				return Ok(());
			}
			None
		};
		let outcome = release_for_capacity(
			store,
			self.tenant,
			self.space,
			self.task,
			cluster_wide,
			Some(&settings),
		)
		.await?;
		if outcome.released_any {
			// The next request must sample the Runner after the confirmed purge.
			cluster::invalidate(store);
			return Ok(());
		}
		if outcome.contended {
			return Err(Error::SweepBusy("placement holder"));
		}
		// Keep the original since and the reason for a volume shortage. Never
		// recreate a cleared wait to attach a late live-process observation.
		let mut tx = store
			.control_pool
			.begin(&TenancyScope::tenant(self.tenant)?)
			.await?;
		require_space_nowait(&mut *tx, self.tenant, self.space).await?;
		if !self.current(&mut tx).await? {
			return Ok(());
		}
		if !outcome.live_blocked.is_empty() {
			waits::record_with_live(
				&mut tx,
				self.tenant,
				self.space,
				self.task,
				&settings,
				reason,
				self.kind,
				&outcome.live_blocked,
			)
			.await?;
		}
		tx.commit().await?;
		notify_unresolvable(
			store,
			self.tenant,
			self.space,
			self.task,
			&outcome.live_blocked,
			cluster_wide,
		)
		.await
	}
}
