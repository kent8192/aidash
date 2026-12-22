//! Reclaim against a committed capacity request, outside Tool authorization.
//! A pass can free resources. Only a newly authorized caller can place a Pod.
use super::*;
use reinhardt::query::{LockBehavior, LockType};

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
	pub(super) async fn current(&self, tx: &mut Transaction) -> Result<bool> {
		let sql = Query::select()
			.column(("tasks", "id"))
			.from("execution_task_capacity_waits")
			.inner_join("tasks", Expr::col(("tasks", "id")).equals(("execution_task_capacity_waits", "task_id")))
			.inner_join("threads", Expr::col(("threads", "id")).equals(("tasks", "thread_id")))
			.and_where(Expr::col(("tasks", "id")).eq(Expr::value(self.task)))
			.and_where(Expr::col(("tasks", "tenant")).eq(self.tenant.to_owned()))
			.and_where(Expr::col(("execution_task_capacity_waits", "tenant")).eq(self.tenant.to_owned()))
			.and_where(Expr::col(("threads", "scratch_space_id")).eq(Expr::value(self.space)))
			.and_where(Expr::col(("tasks", "status")).is_not_in(ENDED_TASKS))
			.and_where(Expr::col(("execution_task_capacity_waits", "kind")).eq(self.kind.as_str()))
			.and_where(Expr::col(("execution_task_capacity_waits", "since")).eq(Expr::value(self.since)))
			// The Task transition and the wait are independent writers.
			// Neither may cross a retirement or Stow decision.
			.lock(LockType::NoKeyUpdate)
			.lock_tables([Alias::new("tasks"), Alias::new("execution_task_capacity_waits")])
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
		let owner = store
			.control_pool
			.begin(&TenancyScope::tenant(self.tenant)?)
			.await?;
		let policy = &bound.config.scratch_policy;
		let mut locked = Locked::space(owner, self.tenant, self.space)
			.await?
			.with_storage(cluster::profile(store), Some(policy.task_pods.clone()));
		let tx = locked.tx();
		if !self.current(tx).await? {
			return Ok(None);
		}
		let Some(row) = scratch::read(&mut **tx, self.tenant, self.space).await? else {
			return Ok(None);
		};
		let Ok(mut settings) = pod_settings(&row, self.tenant, policy, &runner.image) else {
			return Ok(None);
		};
		let effective = storage::effective(store, &mut **tx, self.tenant).await?;
		settings.task_reservation = effective.reservation;
		let mut target = effective.capacity;
		let layer = TaskLayer::objects()
			.filter(TaskLayer::field_task_id().eq(self.task))
			.filter(TaskLayer::field_scratch_space_id().eq(self.space))
			.select_for_update()
			.nowait()
			.all_with_executor(&mut **tx)
			.await
			.map_err(DbError::from)?
			.into_iter()
			.find(|l| !(l.state == LayerState::Released.as_str() && l.discarded));
		if layer.as_ref().is_some_and(|l| {
			l.task_ended
				|| !matches!(
					LayerState::parse(&l.state),
					Some(LayerState::Active | LayerState::Stowed)
				)
		}) {
			return Ok(None);
		}
		if !layer.as_ref().is_some_and(|l| l.has_volume) {
			let sized = storage::size(
				&mut locked,
				self.tenant,
				self.space,
				self.task,
				target.storage_bytes,
				layer.as_ref(),
			)
			.await?;
			// What it needs is not known yet, so nothing is released for it.
			let storage::Sizing::Volume(sized) = sized else {
				return Ok(None);
			};
			target.storage_bytes = sized.bytes;
		} else if self.kind == waits::WaitKind::Cluster {
			// A placed Pod needs no new volume. Pending scheduler admission
			// has its own path based on the submitted operation.
			return Ok(None);
		}
		settings.task_capacity = Some(target);
		locked.commit().await?;
		Ok(Some(settings))
	}

	pub(super) async fn maintain(&self, store: &Store) -> Result<()> {
		let cluster_wide = self.kind == waits::WaitKind::Cluster;
		// A previous placement's cached shortage is insufficient evidence to
		// evict an idle holder. Query before opening the control transaction.
		let free = crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				if cluster_wide {
					cluster::refresh(outside, store).await
				} else {
					cluster::largest_free_bytes(outside, store).await
				}
			},
		))
		.await;
		let Some(settings) = self.need(store).await? else {
			return Ok(());
		};
		let reason = if cluster_wide {
			// Recomputing the request may overlap another poll or a
			// release. Never evict using a shortage that has disappeared.
			if free != cluster::observed_free_bytes(store) {
				return Ok(());
			}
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
		let outcome = release_for_request(
			store,
			self.tenant,
			self.space,
			self.task,
			cluster_wide,
			Some(&settings),
			Some(self),
		)
		.await?;
		if outcome.released_any {
			// A stow or a warm retirement still owns its reservation until the receipt.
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
		locks::space(&mut *tx, self.tenant, self.space).await?;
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
