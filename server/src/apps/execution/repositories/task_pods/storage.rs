//! Adaptive Task Layer storage (ADR 0210). Decisions are durable before a
//! request crosses the Runner boundary. Neither polling nor PVC growth holds
//! the Space lock, so lease renewal and command completion can still run.
use super::{boot_patch::BootPatch, *};
use crate::database::native::Transaction;
use aidash_application::{
	ports::capabilities::runner::RunnerTransport,
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::scratch::{
	execution_pod::{EffectivePodCapacity, PodCapacityPolicy},
	layer_storage::{History, Policy, Sample},
};
use reinhardt::{
	db::orm::Json,
	query::{Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _},
};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

pub(super) mod reconcile;
pub(crate) use reconcile::tick;

#[derive(Clone, Copy, Debug, Deserialize, Default)]
#[serde(default)]
pub(super) struct Profile {
	pub adaptive: bool,
	pub minimum_bytes: u64,
	pub unit_bytes: u64,
}

impl Profile {
	pub(super) fn policy(self, effective: &EffectivePodCapacity, ceiling: u64) -> Option<Policy> {
		if !self.adaptive || self.unit_bytes == 0 || !effective.adaptive_storage {
			return None;
		}
		Policy::new(
			effective.floor_storage_bytes.min(ceiling),
			effective.start_storage_bytes.min(ceiling),
			ceiling,
			self.minimum_bytes.max(1),
			self.unit_bytes.max(1),
		)
	}
}

#[derive(Default, Clone, Debug, Deserialize, Serialize)]
#[serde(default)]
struct State {
	generation: i64,
	claim_uid: String,
	readings: VecDeque<(i64, u64)>,
	peak: u64,
	mounted_capacity: u64,
	pool_free: Option<u64>,
	unit: u64,
	short_since: Option<i64>,
	/// When the write hold began; the hold itself is the storage machine's
	/// (`TaskLayer::storage_held`).
	hold_since: Option<i64>,
	/// The growth the storage machine is waiting for (`growing`), with what
	/// confirms it. Bookkeeping only; cleared once the machine leaves it.
	pending: Option<Increase>,
	notice: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Increase {
	since: i64,
	last_attempt: i64,
	previous_capacity: u64,
	target: u64,
}

impl State {
	fn read(layer: &TaskLayer) -> Result<Self> {
		Ok(layer
			.storage_state
			.as_ref()
			.map(|j| serde_json::from_value(j.0.clone()))
			.transpose()?
			.unwrap_or_default())
	}

	fn save(&self, layer: &mut TaskLayer) -> Result<()> {
		layer.storage_state = Some(Json(serde_json::to_value(self)?));
		Ok(())
	}
}

pub(super) fn notice(layer: &TaskLayer) -> Result<Option<String>> {
	if !layer.has_volume {
		return Ok(None);
	}
	Ok(State::read(layer)?.notice)
}

pub(crate) async fn write_hold(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	task: Uuid,
) -> Result<Option<String>> {
	let layer = TaskLayer::objects()
		.filter(TaskLayer::field_tenant().eq(tenant.to_owned()))
		.filter(TaskLayer::field_task_id().eq(task))
		.filter(TaskLayer::field_has_volume().eq(true))
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?
		.pop();
	let Some(layer) = layer else {
		return Ok(None);
	};
	if !layer.storage_held {
		return Ok(None);
	}
	let state = State::read(&layer)?;
	// Only reconcile clears a hold, and it reads only leased Pods. Without one,
	// holding would also block the placement of the replacement that can
	// measure and release the hold. The new Pod's readings set it again.
	let mut pods = TaskPod::objects()
		.filter(TaskPod::field_layer_id().eq(Some(layer.id)))
		.filter(TaskPod::field_task_id().eq(Some(task)))
		.limit(1)
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?;
	heartbeat::overlay(&mut *tx, &mut pods, &mut []).await?;
	let leased = pods
		.iter()
		.any(|p| p.lease_expires_at.is_some_and(|end| end > Utc::now()));
	Ok(leased.then(|| {
		state
			.notice
			.unwrap_or_else(|| "Task Layer is waiting for writable space".into())
	}))
}

/// Pin old Layers before the process can accept settings changes. A previous
/// operator may have expanded one above today's default.
pub(crate) async fn pin_existing(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	policy: &PodCapacityPolicy,
) -> Result<()> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
	store
		.pool
		.scoped_with(outside, &scope, async |tx| heartbeat::seed(&mut **tx).await)
		.await?;
	let mut ceilings = std::collections::HashMap::new();
	loop {
		// One transaction per batch: a second read of the table would ask again
		// for rows this one still holds, and a batch keeps its result alone.
		let done = store
			.pool
			.scoped_with(outside, &scope, async |tx| {
				let rows: Vec<TaskLayer> = crate::database::lock_order::queries::query_all_models(
					&mut **tx,
					crate::database::lock_order::LockResource::ExecutionTaskLayers,
					vec![crate::database::lock_order::LockKey::All],
					crate::database::lock_order::LockMode::Update,
					None,
					reinhardt::query::Query::select()
						.column(reinhardt::query::ColumnRef::Asterisk)
						.from(reinhardt::query::Alias::new(TaskLayer::table_name()))
						.and_where(reinhardt::query::Expr::col("storage_ceiling_bytes").is_null())
						.order_by("id", reinhardt::query::Order::Asc)
						.limit(128)
						.to_owned(),
					Some("id"),
				)
				.await?;
				if rows.is_empty() {
					return Ok(true);
				}
				for mut layer in rows {
					let ceiling = match ceilings.get(&layer.tenant) {
						Some(n) => *n,
						None => {
							let effective =
								crate::apps::identity::repositories::execution_settings::task_pod_capacity(
									&mut **tx,
									&layer.tenant,
									policy,
								)
								.await?;
							let n = effective.capacity.storage_bytes as i64;
							ceilings.insert(layer.tenant.clone(), n);
							n
						}
					};
					layer.storage_ceiling_bytes = Some(layer.storage_bytes.max(ceiling));
					TaskLayer::objects()
						.save_with_executor(&mut **tx, &layer)
						.await
						.map_err(DbError::from)?;
				}
				Ok(false)
			})
			.await?;
		if done {
			return Ok(());
		}
	}
}

pub(super) async fn effective(
	store: &Store,
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<EffectivePodCapacity> {
	effective_with_policy(
		store
			.in_process
			.get()
			.map(|runtime| &runtime.config.scratch_policy.task_pods),
		tx,
		tenant,
	)
	.await
}

async fn effective_with_policy(
	policy: Option<&PodCapacityPolicy>,
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
) -> Result<EffectivePodCapacity> {
	let Some(policy) = policy else {
		return Ok(PodCapacityPolicy::default().describe(&Default::default()));
	};
	crate::apps::identity::repositories::execution_settings::task_pod_capacity(tx, tenant, policy)
		.await
}

/// Use the journal's actual Participant identity. Queue names are local to a
/// Topology. Unrelated Tasks, including other uses of the Agent, share nothing.
async fn history_key(tx: &mut Transaction, task: Uuid) -> Result<Option<String>> {
	use crate::apps::identity::services::execution::conductor::{journal, work_queues};
	if super::super::work_queue_signals::queue_item_root(tx, task)
		.await?
		.is_none()
	{
		return Ok(None);
	}
	let row = crate::database::native::query(
		&Query::select()
			.columns([("threads", "card_thread_id"), ("tasks", "thread_id")])
			.from("tasks")
			.inner_join(
				"threads",
				Expr::col(("tasks", "thread_id")).equals(("threads", "id")),
			)
			.and_where(Expr::col(("tasks", "id")).eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut **tx)
	.await?;
	let card = row
		.try_get::<Option<Uuid>>("card_thread_id")?
		.unwrap_or(row.try_get("thread_id")?);
	let Some(saved) = journal::read(&mut **tx, card).await? else {
		return Ok(None);
	};
	let Some((queue, _, participant)) = work_queues::participant_location(&saved.runtime, task)
	else {
		return Ok(None);
	};
	Ok(Some(serde_json::to_string(&(
		card,
		saved.subnode,
		queue,
		participant,
	))?))
}

// The first Layer in a group owns its bounded history. The Space lock
// serializes observations and placements for all Participants of the queue.
async fn history(
	tx: &mut dyn TransactionExecutor,
	space: Uuid,
	key: &str,
) -> Result<Option<(TaskLayer, History)>> {
	let Some(layer) = crate::database::lock_order::queries::query_all_models::<TaskLayer>(
		tx,
		crate::database::lock_order::LockResource::ExecutionTaskLayers,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		crate::database::sweep::active()
			.then_some(crate::database::lock_order::NonBlocking::Nowait),
		reinhardt::query::Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(reinhardt::query::Alias::new(TaskLayer::table_name()))
			.and_where(reinhardt::query::Expr::col("scratch_space_id").eq(Expr::value(space)))
			.and_where(reinhardt::query::Expr::col("history_key").eq(key.to_owned()))
			.and_where(reinhardt::query::Expr::col("storage_history").is_not_null())
			.order_by("id", reinhardt::query::Order::Asc)
			.limit(1)
			.to_owned(),
		Some("id"),
	)
	.await?
	.pop() else {
		return Ok(None);
	};
	let h = serde_json::from_value(
		layer
			.storage_history
			.as_ref()
			.ok_or(Error::Internal(
				"a Task Layer has no storage history".into(),
			))?
			.0
			.clone(),
	)?;
	Ok(Some((layer, h)))
}

#[derive(Debug)]
pub(super) struct Size {
	pub bytes: u64,
	pub ceiling: u64,
	pub history_key: Option<String>,
	pub warm: u64,
}

/// What a new volume of `layer` is filled with beyond its base.
struct Restored {
	/// What restoring the copy the Layer selected writes, as its Checkpoint
	/// Tree verified it (ADR 0255 §2c). `None` until that tree is ready, and
	/// for a Layer that restores no copy.
	verified: Option<i64>,
	/// What installing the patch that copy lacks writes on top.
	patch: i64,
}

async fn restored(tx: &mut Transaction, layer: &TaskLayer) -> Result<Restored> {
	let copy = if !layer.has_volume && layer.restore.is_some() {
		inherit::choose(tx, None, layer).await?
	} else {
		None
	};
	let Some(copy) = copy else {
		return Ok(Restored {
			verified: None,
			patch: 0,
		});
	};
	let captured = BootPatch::captured(&copy)?;
	Ok(Restored {
		verified: copy.restore_uncompressed_bytes.filter(|_| {
			copy.materialization_state
				== aidash_domain::scratch::lifecycle::MaterializationState::Ready.as_str()
		}),
		patch: boot_patch::lacking(layer, copy.id, captured.as_ref())?
			.map_or(Ok(0), |patch| patch.restore_bytes())?,
	})
}

/// The volume a placement asks for, or what it has to know first.
pub(super) enum Sizing {
	Volume(Size),
	/// The archive is larger than the ceiling allows. It counts tar headers and
	/// padding, so only the tree of this checkpoint tells whether what it
	/// restores fits.
	Checkpoint(Uuid),
}

/// The size of a new volume for `task`. Until a Stowed Layer's Checkpoint Tree
/// is ready, the size of its archive stands in for what it restores. That may
/// ask for a larger volume, but it refuses the placement only once the tree
/// can no longer answer. The caller commits the request for the tree with its
/// wait.
pub(super) async fn size(
	locked: &mut Locked<'_>,
	tenant: &str,
	space: Uuid,
	task: Uuid,
	configured: u64,
	layer: Option<&TaskLayer>,
) -> Result<Sizing> {
	let ceiling = layer
		.and_then(|l| l.storage_ceiling_bytes)
		.map_or(configured, |n| n as u64);
	let fixed = Size {
		bytes: ceiling,
		ceiling,
		history_key: None,
		warm: ceiling,
	};
	let Some(profile) = locked.storage_profile() else {
		return Ok(Sizing::Volume(fixed));
	};
	let capacity_policy = locked.capacity_policy().cloned();
	let tx = locked.tx();
	let settings = effective_with_policy(capacity_policy.as_ref(), &mut **tx, tenant).await?;
	let Some(policy) = profile.policy(&settings, ceiling) else {
		return Ok(Sizing::Volume(fixed));
	};
	let key = if let Some(row) = layer {
		row.history_key.clone()
	} else {
		history_key(tx, task).await?
	};
	let bytes = if let Some(row) = layer {
		let Restored { verified, patch } = restored(tx, row).await?;
		let Some(saved) = verified.or(row.restore_bytes) else {
			// A pre-migration archive without a measured footprint needs its
			// last known allocation. Do not guess from the compressed size.
			return Ok(Sizing::Volume(Size {
				bytes: row.storage_bytes as u64,
				warm: policy.floor,
				history_key: key,
				ceiling,
			}));
		};
		let saved = saved.saturating_add(patch);
		match policy.restore(saved as u64, State::read(row)?.peak) {
			Some(bytes) => bytes,
			None => {
				if verified.is_none()
					&& let Some(checkpoint) = inherit::request_restored(tx, row).await?
				{
					return Ok(Sizing::Checkpoint(checkpoint));
				}
				return Err(Error::TaskPodCapacityPending(
					aidash_application::CapacityPending {
						reason: format!(
							"Task Layer restore needs at least {saved} bytes plus filesystem overhead, ceiling {ceiling} bytes. The saved copy has been retained."
						),
						waited_seconds: 0,
					},
				));
			}
		}
	} else if let Some(key) = &key
		&& let Some((_, h)) = history(&mut **tx, space, key).await?
	{
		h.start(policy)
	} else {
		policy.start
	};
	Ok(Sizing::Volume(Size {
		bytes,
		ceiling,
		history_key: key,
		warm: policy.floor,
	}))
}

pub(super) fn restoring(layer: &mut TaskLayer) -> Result<()> {
	layer.storage_pool = None;
	layer.pending_bytes = None;
	State {
		peak: State::read(layer)?.peak,
		..State::default()
	}
	.save(layer)
}

/// Keep room for a running writer ahead of fresh placements. A Layer
/// already at its ceiling cannot benefit from stopping unrelated starts.
pub(super) async fn under_pressure(tx: &mut dyn TransactionExecutor, space: Uuid) -> Result<bool> {
	for layer in TaskLayer::objects()
		.filter(TaskLayer::field_scratch_space_id().eq(space))
		.filter(TaskLayer::field_has_volume().eq(true))
		.filter(TaskLayer::field_storage_state().is_not_null())
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?
	{
		let state = State::read(&layer)?;
		if state.short_since.is_some()
			&& state
				.readings
				.back()
				.is_some_and(|(at, _)| Utc::now().timestamp() - at <= 30)
		{
			return Ok(true);
		}
	}
	Ok(false)
}
