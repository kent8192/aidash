//! A Thread wipe is resumable at the existing Runner receipt boundary.
//! Never carry the queue selection transaction into placement or storage.
use super::*;
use aidash_application::tenancy::TenancyScope;
use reinhardt::query::{
	Expr, ExprTrait as _, Order, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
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
		let thread = crate::database::lock_order::scalar_optional::<Uuid>(
			&mut *tx,
			crate::database::lock_order::LockResource::Threads,
			vec![crate::database::lock_order::LockKey::Uuid(self.thread)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			Some(crate::database::lock_order::NonBlocking::Nowait),
			Query::select()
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
				.to_owned(),
		)
		.await?;
		if thread.is_none() {
			return Err(Error::TransactionPending);
		}
		crate::database::lock_order::scalar_optional::<Uuid>(
			tx,
			crate::database::lock_order::LockResource::ScratchSpaces,
			vec![crate::database::lock_order::LockKey::Uuid(self.space)],
			crate::database::lock_order::LockMode::Share,
			Some(crate::database::lock_order::NonBlocking::Nowait),
			Query::select()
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
				.to_owned(),
		)
		.await?
		.ok_or(Error::TransactionPending)?;
		Ok(())
	}

	async fn finish(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		cleared: Option<(bases::Current, Vec<WipeCandidate>)>,
	) -> Result<()> {
		let mut tx = store
			.control_pool
			.begin_with(outside, &TenancyScope::tenant(self.tenant)?)
			.await?;
		self.lock(&mut **tx, cleared.is_some()).await?;
		if let Some((current, receipts)) = cleared {
			locks::space(&mut **tx, self.tenant, self.space).await?;
			if bases::current(&mut **tx, self.space).await? != current {
				return Err(Error::TransactionPending);
			}
			// Placement may have changed while issuing a different Layer's
			// command. Every remaining incarnation needs its own receipt.
			locks::space_rows(
				&mut **tx,
				self.space,
				&["execution_task_pods", "execution_task_layers"],
			)
			.await?;
			for remaining in candidates(&mut tx, self.space).await? {
				if !receipts.contains(&remaining) {
					return Err(Error::TransactionPending);
				}
			}
		}
		let updated = crate::database::lock_order::execute_update_for_mode(
			&mut **tx,
			crate::database::lock_order::LockResource::Threads,
			vec![crate::database::lock_order::LockKey::Uuid(self.thread)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value("scratch_wipe_requested", false)
					.and_where(Expr::col("id").eq(Expr::value(self.thread)))
					.and_where(Expr::col("tenant").eq(self.tenant.to_owned()))
					.and_where(Expr::col("xmin").cast_as("text").eq(self.ticket.to_owned()));
			},
		)
		.await?;
		if updated != 1 {
			return Err(Error::TransactionPending);
		}
		tx.commit().await?;
		Ok(())
	}
}

pub(super) async fn place_for_wipe(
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

/// What a Thread wipe still needs on one Task Layer.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum WipeNeed {
	Done,
	/// The volume exists without this wipe's receipt.
	Wipe,
	/// The volume is absent, but a stored copy may still hold the Thread's
	/// files.
	StoredCopy,
}

/// Decide from the Runner's answer and the Layer's stored copies. The Runner
/// does not count an absent volume as wiped; the server knows whether a copy
/// of the Layer exists that a restore would bring back.
pub(super) fn wipe_need(
	status: aidash_integrations::runner::ThreadWipeStatus,
	slot: &aidash_domain::scratch::lifecycle::Slot,
) -> WipeNeed {
	use aidash_integrations::runner::VolumePresence;
	if status.wiped {
		return WipeNeed::Done;
	}
	match status.volume {
		VolumePresence::Present => WipeNeed::Wipe,
		VolumePresence::Absent if slot.layer.restore.is_some() || slot.newest_saved().is_some() => {
			WipeNeed::StoredCopy
		}
		VolumePresence::Absent => WipeNeed::Done,
	}
}

/// Resume each retained layer through ordinary placement. Receipts let a wipe
/// progress across more stopped layers than the Space can run at once.
pub(crate) async fn wipe_thread(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	wipe: &ThreadWipe<'_>,
	budget: Option<&ExecutionPodSettings>,
) -> Result<()> {
	let Some(budget) = budget else {
		return wipe.finish(outside, store, None).await;
	};
	let ThreadWipe {
		tenant,
		space,
		thread,
		ticket,
		deleted,
		..
	} = *wipe;
	if deleted {
		discard_deleted(outside, store, wipe).await?;
	}
	let current = bases::remove_thread(outside, store, wipe).await?;
	let reader = crate::bootstrap::operation_runner(store)?;
	let external =
		|error: aidash_application::ports::capabilities::execution_pod::ExecutionPodError| {
			Error::from(error)
		};
	// Every Layer that holds a volume or a copy is checked, whatever its
	// state; one that cannot be cleared now keeps the wipe from completing.
	let (receipts, blocked) = async {
		let mut receipts = Vec::new();
		let mut blocked = None;
		for candidate in wipe_candidates(outside, store, tenant, space).await? {
			let status = match &candidate.placement {
				Some(placement) => {
					let probe = reader
						.thread_wipe_probe(outside, placement, thread, ticket)
						.await
						.map_err(external)?;
					if probe.status.wiped {
						candidate.confirm(&probe, ticket)?;
					}
					probe.status
				}
				// Nothing to ask: a volume without a Pod row counts as present
				// and unwiped, and a Layer without one answers like an absent claim.
				None => aidash_integrations::runner::ThreadWipeStatus {
					wiped: false,
					volume: if candidate.volume {
						aidash_integrations::runner::VolumePresence::Present
					} else {
						aidash_integrations::runner::VolumePresence::Absent
					},
				},
			};
			let mut tx = store
				.control_pool
				.begin_with(outside, &TenancyScope::tenant(tenant)?)
				.await?;
			wipe.lock(&mut **tx, true).await?;
			locks::space(&mut **tx, tenant, space).await?;
			let Some(rows) = lifecycle::load(&mut **tx, candidate.layer).await? else {
				// The Layer is gone, and its copies with it.
				tx.commit().await?;
				continue;
			};
			let slot = lifecycle::wipe_receipt_slot(&rows)?;
			if candidate.slot != slot {
				return Err(Error::TransactionPending);
			}
			let need = wipe_need(status, &slot);
			let prior = match (need, &candidate.placement) {
				(WipeNeed::Done, _) => {
					receipts.push(candidate.clone());
					tx.commit().await?;
					continue;
				}
				(WipeNeed::StoredCopy, _) => {
					tx.commit().await?;
					// Fail closed: no path clears the Thread's files from a stored
					// copy, and restoring the copy would bring them back.
					blocked.get_or_insert(Error::Conflict(format!(
					"Task Layer {} has no volume, but a stored copy of it may still hold the Thread's files; the wipe waits.",
					candidate.layer
				)));
					continue;
				}
				(WipeNeed::Wipe, Some(placement)) if slot.layer.state == LayerState::Active => {
					placement.clone()
				}
				(WipeNeed::Wipe, _) => {
					tx.commit().await?;
					// Only an Active Layer has a sandbox to clear its volume; this
					// one is being saved, released or recovered (#1731).
					blocked.get_or_insert(Error::Conflict(format!(
						"Task Layer {} is {} with its volume; the wipe waits until it is active again or released.",
						candidate.layer,
						slot.layer.state.as_str()
					)));
					continue;
				}
			};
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
			await_running(outside, store, &binding).await?;
			let writer = bound_runner(store, tenant, binding.clone()).await?;
			aidash_application::capabilities::pod::try_ensure_staged(outside, &writer, &settings)
				.await
				.map_err(external)?;
			// Every remote phase runs without a database owner. A superseded
			// ticket, generation or replacement volume cannot acknowledge this wipe.
			// Read the prior receipt before rechecking the database ticket.
			// A later wipe between this check and dispatch changes the receipt,
			// so the Runner must compare it again under its placement lock.
			let probe = reader
				.thread_wipe_probe(outside, &binding, thread, ticket)
				.await
				.map_err(external)?;
			let target = wipe.target(outside, store, &binding).await?;
			let expected = target.confirm(&probe, ticket)?;
			if !probe.status.wiped {
				writer
					.wipe_thread_layer(outside, &settings, thread, ticket, expected)
					.await
					.map_err(external)?;
				let after = reader
					.thread_wipe_probe(outside, &binding, thread, ticket)
					.await
					.map_err(external)?;
				target.confirm(&after, ticket)?;
				if !after.status.wiped {
					return Err(Error::TransactionPending);
				}
			}
			receipts.push(target);
		}
		Ok::<(Vec<WipeCandidate>, Option<Error>), Error>((receipts, blocked))
	}
	.await?;
	if let Some(error) = blocked {
		return Err(error);
	}
	wipe.finish(outside, store, Some((current, receipts))).await
}

impl ThreadWipe<'_> {
	async fn target(
		&self,
		outside: &mut aidash_application::OutsideTx,
		store: &Store,
		binding: &TaskPlacement,
	) -> Result<WipeCandidate> {
		let mut tx = store
			.control_pool
			.begin_with(outside, &TenancyScope::tenant(self.tenant)?)
			.await?;
		self.lock(&mut **tx, true).await?;
		locks::space(&mut **tx, self.tenant, self.space).await?;
		lock_generation(&mut **tx, self.tenant, binding.fence).await?;
		let rows = lifecycle::load(&mut **tx, binding.layer_id)
			.await?
			.ok_or(Error::TransactionPending)?;
		let slot = lifecycle::wipe_receipt_slot(&rows)?;
		if slot.layer.state != LayerState::Active
			|| !slot.layer.has_volume
			|| rows.layer.scratch_space_id != self.space
			|| pinned_placement(
				&mut **tx,
				rows.pod.as_ref().ok_or(Error::TransactionPending)?,
			)
			.await? != *binding
		{
			return Err(Error::TransactionPending);
		}
		tx.commit().await?;
		Ok(WipeCandidate {
			layer: binding.layer_id,
			volume: true,
			placement: Some(binding.clone()),
			slot,
		})
	}
}

/// A Task Layer a Thread wipe must check, and the placement to ask the
/// Runner about when the Layer still has its volume.
#[derive(Clone, PartialEq)]
struct WipeCandidate {
	slot: aidash_domain::scratch::lifecycle::Slot,
	layer: Uuid,
	volume: bool,
	placement: Option<TaskPlacement>,
}

impl WipeCandidate {
	fn confirm<'a>(
		&self,
		probe: &'a aidash_integrations::runner::ThreadWipeProbe,
		ticket: &str,
	) -> Result<&'a aidash_integrations::runner::ThreadWipePrecondition> {
		let expected = probe
			.precondition
			.as_ref()
			.ok_or(Error::TransactionPending)?;
		if probe.status.volume != aidash_integrations::runner::VolumePresence::Present
			|| expected.claim_uid.is_empty()
			|| self.slot.layer.claim_uid.as_deref() != Some(expected.claim_uid.as_str())
			|| probe.status.wiped != (expected.receipt.as_deref() == Some(ticket))
		{
			return Err(Error::TransactionPending);
		}
		Ok(expected)
	}
}

/// Every Task Layer of the Space that holds a volume or a stored copy (a
/// restore copy or a saved checkpoint), in any state.
async fn wipe_candidates(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	tenant: &str,
	space: Uuid,
) -> Result<Vec<WipeCandidate>> {
	use aidash_application::tenancy::TenancyScope;
	let mut tx = store
		.control_pool
		.begin_with(outside, &TenancyScope::tenant(tenant)?)
		.await?;
	locks::space(&mut **tx, tenant, space).await?;
	let result = candidates(&mut tx, space).await?;
	tx.commit().await?;
	Ok(result)
}

async fn candidates(
	tx: &mut crate::database::native::Transaction,
	space: Uuid,
) -> Result<Vec<WipeCandidate>> {
	let layers = TaskLayer::objects()
		.filter(TaskLayer::field_scratch_space_id().eq(space))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?;
	let mut candidates = Vec::new();
	for layer in layers {
		let Some(rows) = lifecycle::load(tx, layer.id).await? else {
			continue;
		};
		let slot = lifecycle::wipe_receipt_slot(&rows)?;
		let copy = slot.layer.restore.is_some() || slot.newest_saved().is_some();
		if !rows.layer.has_volume && !copy {
			continue;
		}
		let placement = match (&rows.pod, rows.layer.has_volume) {
			(Some(pod), true) => Some(pinned_placement(&mut **tx, pod).await?),
			_ => None,
		};
		candidates.push(WipeCandidate {
			slot,
			layer: layer.id,
			volume: rows.layer.has_volume,
			placement,
		});
	}
	Ok(candidates)
}

async fn discard_deleted(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	wipe: &ThreadWipe<'_>,
) -> Result<()> {
	let ThreadWipe {
		thread,
		tenant,
		space,
		..
	} = *wipe;
	let scope = TenancyScope::tenant(tenant)?;

	let mut tx = store.control_pool.begin_with(outside, &scope).await?;
	wipe.lock(&mut **tx, true).await?;
	let tasks = Query::select()
		.column("id")
		.from("tasks")
		.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
		.order_by("id", Order::Asc)
		.to_owned();
	crate::database::lock_order::scalar_all::<Uuid>(
		&mut **tx,
		crate::database::lock_order::LockResource::Tasks,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		tasks,
	)
	.await?;
	locks::space(&mut **tx, tenant, space).await?;
	locks::deletion_set(&mut **tx, space).await?;
	let tasks = Query::select()
		.column("id")
		.from("tasks")
		.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
		.to_owned();
	let owned = crate::database::native::query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("execution_task_layers")
			.and_where(Expr::col("scratch_space_id").eq(Expr::value(space)))
			.and_where(Expr::col("thread_deleted").eq(false))
			.and_where(Expr::col("task_id").in_subquery(tasks))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut **tx)
	.await?;
	// The Layer machine discards each Layer, deletes its volume once no
	// sandbox can write and then forgets it (ADR 0217).
	for layer in owned {
		lifecycle::apply(&mut tx, layer, &Event::ThreadDeleted, Utc::now()).await?;
	}
	tx.commit().await?;
	outbox::wake();
	Ok(())
}
