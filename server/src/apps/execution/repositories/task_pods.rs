//! Server-owned placement and lease renewal.
use super::super::models::task_pods::{SpaceBaseVersion, TaskLayer, TaskPod};
use crate::{Error, Result, store::Store};
use aidash_application::{
	ports::capabilities::execution_pod::ExecutionPodSettings,
	scratch::space_base::{PodStart, TaskPlacement},
};
use aidash_domain::scratch::{
	execution_pod::{ExecutionFence, LEASE_DURATION, PodCapacity, TaskPodReservation},
	lifecycle::{Event, LayerState, PodState},
	space_base::SpaceBaseManifest,
};
use chrono::{DateTime, Utc};
use reinhardt::{
	core::exception::Error as DbError,
	db::{backends::TransactionExecutor, orm::Model},
};
use std::num::NonZeroU64;
use uuid::Uuid;

/// The first delay between two placements of a Task whose Pod ended early, and
/// the ceiling it doubles up to (#1503 decision 12).
const PLACEMENT_BACKOFF_START_MS: i64 = 10_000;
const PLACEMENT_BACKOFF_MAX_MS: i64 = 300_000;
/// A Pod that stayed Ready this long resets its Task's placement backoff.
const READY_RESET_WINDOW: chrono::Duration = chrono::Duration::minutes(10);

fn generation(n: i64) -> Result<NonZeroU64> {
	u64::try_from(n)
		.ok()
		.and_then(NonZeroU64::new)
		.ok_or_else(|| Error::Invalid("invalid execution generation".into()))
}

/// Keep the source incarnation current until the caller commits its write.
pub(crate) async fn lock_generation(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	fence: ExecutionFence,
) -> Result<()> {
	let pod = TaskPod::objects()
		.filter(TaskPod::field_tenant().eq(tenant.to_owned()))
		.filter(TaskPod::field_id().eq(fence.pod_id))
		.filter(TaskPod::field_task_id().eq(Some(fence.task_id)))
		.filter(
			TaskPod::field_generation().eq(i64::try_from(fence.pod_generation.get())
				.map_err(|_| Error::Conflict("stale Pod generation".into()))?),
		)
		.select_for_update()
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or_else(|| Error::Conflict("stale Task Pod generation".into()))?;
	let layer = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(pod.layer_id.ok_or(Error::Forbidden)?))
		.filter(TaskLayer::field_tenant().eq(tenant.to_owned()))
		.filter(TaskLayer::field_task_id().eq(fence.task_id))
		.filter(
			TaskLayer::field_task_generation().eq(i64::try_from(fence.task_generation.get())
				.map_err(|_| Error::Conflict("stale Task generation".into()))?),
		)
		.select_for_update()
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?;
	if layer.is_empty() {
		return Err(Error::Conflict("stale Task generation".into()));
	}
	Ok(())
}

#[cfg(test)]
pub(super) async fn base(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	space: Uuid,
) -> Result<SpaceBaseVersion> {
	let blobs = store.capabilities.blob_store().await?;
	base_with(blobs.as_ref(), tx, tenant, space).await
}

async fn base_with(
	blobs: &dyn aidash_application::ports::blob_store::BlobStore,
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	space: Uuid,
) -> Result<SpaceBaseVersion> {
	if let Some(version) = SpaceBaseVersion::objects()
		.filter(SpaceBaseVersion::field_scratch_space_id().eq(space))
		.filter(SpaceBaseVersion::field_is_current().eq(true))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
	{
		return Ok(version);
	}
	bases::install_with(blobs, tx, tenant, space, &SpaceBaseManifest::default()).await
}

pub(super) fn to_binding(
	pod: &TaskPod,
	layer: &TaskLayer,
	version: SpaceBaseVersion,
) -> Result<TaskPlacement> {
	Ok(TaskPlacement {
		fence: ExecutionFence {
			pod_id: pod.id,
			pod_generation: generation(pod.generation)?,
			task_id: layer.task_id,
			task_generation: generation(layer.task_generation)?,
		},
		scratch_space_id: pod.scratch_space_id,
		layer_id: layer.id,
		capacity: recorded_capacity(pod),
		reservation: recorded_reservation(pod),
		base_manifest: version.digest,
		inherited: layer
			.inherited_snapshot
			.as_ref()
			.map(|p| serde_json::from_value(p.0.clone()))
			.transpose()?,
		patch: layer
			.boot_patch
			.as_ref()
			.map(|p| serde_json::from_value(p.0.clone()))
			.transpose()?,
		manifest_bytes: version.manifest_bytes as u64,
	})
}

pub(super) fn recorded_capacity(pod: &TaskPod) -> PodCapacity {
	PodCapacity {
		cpu_millis: pod.cpu_millis as u32,
		memory_bytes: pod.memory_bytes as u64,
		storage_bytes: pod.storage_bytes as u64,
	}
}

pub(super) fn recorded_reservation(pod: &TaskPod) -> Option<TaskPodReservation> {
	Some(TaskPodReservation {
		start_cpu_millis: pod.start_cpu_millis? as u32,
		start_memory_bytes: pod.start_memory_bytes? as u64,
		floor_cpu_millis: pod.floor_cpu_millis? as u32,
		floor_memory_bytes: pod.floor_memory_bytes? as u64,
	})
}

fn reservation(pod: &TaskPod) -> PodCapacity {
	PodCapacity {
		cpu_millis: pod.start_cpu_millis.unwrap_or(pod.cpu_millis) as u32,
		memory_bytes: pod.start_memory_bytes.unwrap_or(pod.memory_bytes) as u64,
		storage_bytes: 0,
	}
}

/// A Pod row holds its requests while an incarnation may still run: a live
/// one, or one that ended without proof that it stopped (`retiring`,
/// ADR 0217). Its storage is counted separately and follows the volume.
pub(super) fn occupies(pod: &TaskPod) -> bool {
	PodState::parse(&pod.state).is_some_and(PodState::live) || retiring(pod)
}

/// The row has an incarnation that ended without proof that it stopped.
pub(super) fn retiring(pod: &TaskPod) -> bool {
	pod.retiring.0.as_array().is_some_and(|old| !old.is_empty())
}

/// The row runs or starts an incarnation now.
pub(super) fn live(pod: &TaskPod) -> bool {
	PodState::parse(&pod.state).is_some_and(PodState::live)
}

/// What placed Pods count against the Space's budget. Storage is counted for
/// every row: `ReturnReservation` gives it back once the volume is gone.
pub(super) fn occupied(pods: &[TaskPod]) -> PodCapacity {
	let mut used = PodCapacity {
		cpu_millis: 0,
		memory_bytes: 0,
		storage_bytes: 0,
	};
	for p in pods {
		used.storage_bytes = used.storage_bytes.saturating_add(p.storage_bytes as u64);
		if occupies(p) {
			let reserved = reservation(p);
			used.cpu_millis = used.cpu_millis.saturating_add(reserved.cpu_millis);
			used.memory_bytes = used.memory_bytes.saturating_add(reserved.memory_bytes);
		}
	}
	used
}

/// The budget a new placement asks for: the start reservation plus the storage
/// its Task Layer needs.
pub(super) fn required(settings: &ExecutionPodSettings, storage_bytes: u64) -> PodCapacity {
	PodCapacity {
		cpu_millis: settings.task_reservation.start_cpu_millis,
		memory_bytes: settings.task_reservation.start_memory_bytes,
		storage_bytes,
	}
}

/// The next delay between two placements of a Task whose Pod ended early
/// (#1503 decision 12): ten seconds, doubling to five minutes.
fn next_backoff(previous_ms: i64) -> i64 {
	let doubled = if previous_ms <= 0 {
		PLACEMENT_BACKOFF_START_MS
	} else {
		previous_ms.saturating_mul(2)
	};
	doubled.clamp(PLACEMENT_BACKOFF_START_MS, PLACEMENT_BACKOFF_MAX_MS)
}

/// Record that `task`'s Task Layer starts from a snapshot of `source`'s Layer
/// although `source` is not its parent: a Work Queue item and the Participant
/// that enqueued it (#1386). Read once, when the Layer is placed.
pub(crate) async fn record_layer_source(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	task: Uuid,
	source: Uuid,
) -> Result<()> {
	use reinhardt::query::{
		Alias, Expr, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	if task == source {
		return Ok(());
	}
	crate::database::native::query(
		&Query::insert()
			.into_table(Alias::new("execution_task_layer_sources"))
			.columns(["task_id", "tenant", "source_task_id", "created_at"].map(Alias::new))
			.values_panic([
				Expr::value(task),
				Expr::value(tenant.to_owned()),
				Expr::value(source),
				Expr::value(Utc::now()),
			])
			.on_conflict(OnConflict::columns(["task_id"]).do_nothing().to_owned())
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	Ok(())
}

/// The Task whose Layer `task` starts from without being its child (#1386).
pub(super) async fn layer_source(
	tx: &mut crate::database::native::Transaction,
	task: Uuid,
) -> Result<Option<Uuid>> {
	use reinhardt::query::{
		Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	crate::database::native::query_scalar::<Uuid>(
		&Query::select()
			.column("source_task_id")
			.from("execution_task_layer_sources")
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await
}

/// Give `from`'s Task Layer, volume included, to `to` (#1384 decision 5). A
/// Topology restart replaces a Participant's Task: the new Task takes over
/// the old Task's Layer instead of starting from the Space Base. The Layer
/// machine ends the Pod's incarnation and advances both generations
/// (`HandedOver`, ADR 0194), so the old Pod's writes fail their fence. Run in
/// the same transaction that cancels `from`, so its end never releases the
/// Layer in between. Returns false when `from` has no Layer to give.
pub(crate) async fn hand_over(
	tx: &mut crate::database::native::Transaction,
	from: Uuid,
	to: Uuid,
) -> Result<bool> {
	let Some(found) = TaskLayer::objects()
		.filter(TaskLayer::field_task_id().eq(from))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.into_iter()
		.find(|layer| !(layer.state == LayerState::Released.as_str() && layer.discarded))
	else {
		return Ok(false);
	};
	let Some(mut rows) = lifecycle::load(tx, found.id).await? else {
		return Ok(false);
	};
	inspection::require_complete(&rows.layer)?;
	if rows.layer.state == LayerState::Released.as_str() {
		// A released Layer has no volume to give: the new Task starts from the
		// tree stored for it instead.
		record_layer_source(tx, &rows.layer.tenant, to, from).await?;
		return Ok(false);
	}
	if !TaskLayer::objects()
		.filter(TaskLayer::field_task_id().eq(to))
		.limit(1)
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.is_empty()
	{
		return Err(Error::Conflict(
			"The new Task already has a Task Layer.".into(),
		));
	}
	let layer = &mut rows.layer;
	let mut notices: Vec<String> = layer
		.stint_notices
		.as_ref()
		.and_then(|notices| serde_json::from_value(notices.0.clone()).ok())
		.unwrap_or_default();
	notices.push(format!(
		"This Task continues in the Task Layer of Task {from}, which the Topology restart replaced."
	));
	layer.stint_notices = Some(reinhardt::db::orm::Json(serde_json::to_value(notices)?));
	// Clear completion outputs from the predecessor Task so the reopened Task
	// is not mistaken for an already-completed child during parent Fold.
	layer.result_version_id = None;
	layer.result_parked = None;
	layer.completion_sequence = None;
	layer.fold_pending = false;
	layer.cleanup_receipt = None;
	let space = layer.scratch_space_id;
	lifecycle::apply_rows(tx, rows, &Event::HandedOver { task_id: to }, Utc::now()).await?;
	bases::collect_versions(&mut **tx, space).await?;
	Ok(true)
}

/// A wipe can retry any deferred placement without reclaiming other Pods.
pub(crate) async fn place(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	space: Uuid,
	task: Uuid,
	settings: &ExecutionPodSettings,
) -> Result<Option<TaskPlacement>> {
	Ok(try_place(store, tx, tenant, space, task, settings)
		.await?
		.ok())
}

/// An expected placement delay. Only resource shortages can benefit from
/// releasing another Task's Pod.
#[derive(Debug)]
pub(crate) enum PlacementWait {
	Budget,
	Cluster(String),
	Checkpoint,
}

/// Preserve the decision made under the Space lock even if a checkpoint
/// finishes before the caller records the wait. The Layer machine decides
/// whether the Task gets a Pod (`Place`); this function decides whether the
/// Space has room for it.
pub(crate) async fn try_place(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	space: Uuid,
	task: Uuid,
	settings: &ExecutionPodSettings,
) -> Result<std::result::Result<TaskPlacement, PlacementWait>> {
	let blobs = store.capabilities.blob_store().await?;
	let mut locked = Locked::borrow(tx, tenant, space)
		.await?
		.with_blobs(blobs)
		.with_deployment(store.deployment.clone())
		.with_storage(
			cluster::profile(store),
			store
				.in_process
				.get()
				.map(|r| r.config.scratch_policy.task_pods.clone()),
		);
	place_locked(&mut locked, tenant, space, task, settings).await
}

async fn place_locked(
	locked: &mut Locked<'_>,
	tenant: &str,
	space: Uuid,
	task: Uuid,
	settings: &ExecutionPodSettings,
) -> Result<std::result::Result<TaskPlacement, PlacementWait>> {
	let blobs = locked.blob_arc()?;
	let tx = locked.tx();
	let now = lifecycle::clock(Utc::now());
	let pods = TaskPod::objects()
		.filter(TaskPod::field_scratch_space_id().eq(space))
		.select_for_update()
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?;
	// A discarded Layer of a Task that goes on is left behind; the Task
	// starts a new one from the Space Base, as before #1731.
	let current = TaskLayer::objects()
		.filter(TaskLayer::field_tenant().eq(tenant.to_owned()))
		.filter(TaskLayer::field_task_id().eq(task))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.into_iter()
		.find(|l| {
			l.scratch_space_id == space
				&& !(l.state == LayerState::Released.as_str() && l.discarded)
		});
	let mut rows = match current {
		Some(layer) => lifecycle::load(tx, layer.id).await?,
		None => None,
	};
	if let Some(found) = &rows {
		match LayerState::parse(&found.layer.state) {
			Some(LayerState::Active | LayerState::Stowed) if !found.layer.task_ended => {}
			Some(LayerState::Released) | None => {
				return Err(Error::Conflict(
					"The Task ended; its Task Layer is released.".into(),
				));
			}
			// The volume is being saved, verified or deleted; the Task gets a
			// Pod once the Layer is Active or Stowed again.
			_ => return Ok(Err(PlacementWait::Checkpoint)),
		}
	}
	// A Pod whose lease ran out is Lost before it is reused.
	if let Some(found) = rows.take() {
		let expired = found
			.pod
			.as_ref()
			.is_some_and(|p| live(p) && p.lease_expires_at.is_some_and(|at| at <= now));
		rows = Some(if expired {
			lifecycle::apply_rows(tx, found, &Event::Tick, now)
				.await?
				.rows
		} else {
			found
		});
	}
	let existing = rows.as_ref().and_then(|r| r.pod.as_ref());
	let has_volume = rows.as_ref().is_some_and(|r| r.layer.has_volume);
	if let Some(found) = &rows
		&& let Some(pod) = &found.pod
		&& live(pod)
	{
		if pod.state == PodState::Draining.as_str() {
			return Ok(Err(PlacementWait::Checkpoint));
		}
		// A Pod the node cannot schedule or grow holds new commands under the
		// capacity deadline (#1503 decision 9).
		if waits::blocks_placement(tx, task, true).await? {
			return Ok(Err(PlacementWait::Budget));
		}
		// Already placed: the Pod is starting or running.
		let version = stint::version(tx, found.layer.base_version_id).await?;
		waits::clear_placement_wait(tx, task).await?;
		return Ok(Ok(to_binding(pod, &found.layer, version)?));
	}
	let mut size = settings.task_capacity.unwrap_or_default();
	let mut sizing = None;
	let mut warm = size;
	if !has_volume {
		if storage::under_pressure(&mut **tx, space).await? {
			return Ok(Err(PlacementWait::Budget));
		}
		let target = storage::size(
			locked,
			tenant,
			space,
			task,
			size.storage_bytes,
			rows.as_ref().map(|r| &r.layer),
		)
		.await?;
		size.storage_bytes = target.bytes;
		warm.storage_bytes = target.warm;
		sizing = Some(target);
	}
	let tx = locked.tx();
	let pooled_candidate = pods.iter().find(|p| {
		p.state == PodState::Pooled.as_str()
			&& p.task_id.is_none()
			&& !retiring(p)
			&& p.image == settings.image
			&& recorded_capacity(p) == warm
			&& recorded_reservation(p) == Some(settings.task_reservation)
			&& p.lease_expires_at.is_some_and(|d| d > now)
	});
	let pooled = if rows.is_none() {
		pooled_candidate
	} else {
		None
	};
	let budget = settings.capacity();
	// An evicted Pod is not recreated until its capacity wait clears (#1503
	// decision 10), and a Task whose Pods keep ending soon waits out a backoff
	// before the next placement (#1503 decision 12).
	if waits::blocks_placement(tx, task, false).await? {
		return Ok(Err(PlacementWait::Budget));
	}
	if existing.is_some_and(|pod| pod.next_placement_at.is_some_and(|at| at > now)) {
		waits::record_reported(
			tx,
			tenant,
			task,
			waits::WaitKind::Backoff,
			"The Task's Pod is waiting out the backoff between consecutive placements after it ended early.",
		)
		.await?;
		return Ok(Err(PlacementWait::Budget));
	}
	let start = settings
		.task_reservation
		.within(existing.map_or(size, recorded_capacity));
	let first = PodCapacity {
		cpu_millis: start.start_cpu_millis,
		memory_bytes: start.start_memory_bytes,
		storage_bytes: if has_volume {
			existing.map_or(0, |p| p.storage_bytes as u64)
		} else {
			size.storage_bytes
		},
	};
	if !budget.can_place(occupied(&[]), first) {
		return Err(Error::Invalid(format!(
			"Scratch Space cannot fit one Task Pod. Required: {} mCPU, {} bytes of memory, {} bytes of storage. Configured: {} mCPU, {} bytes of memory, {} bytes of storage. Ask a Scratch Space administrator to raise the limit.",
			first.cpu_millis,
			first.memory_bytes,
			first.storage_bytes,
			budget.cpu_millis,
			budget.memory_bytes,
			budget.storage_bytes,
		)));
	}
	let fits = if let Some(p) = existing {
		// Reusing the row would overwrite the old charge before its retirement.
		if retiring(p) {
			return Ok(Err(PlacementWait::Budget));
		}
		// A retained volume is already in `occupied`; only the Pod's requests
		// are new.
		let ask = PodCapacity {
			storage_bytes: if has_volume { 0 } else { first.storage_bytes },
			..first
		};
		budget.can_place(occupied(&pods), ask)
	} else if let Some(spare) = pooled {
		let extra = size
			.storage_bytes
			.saturating_sub(spare.storage_bytes as u64);
		occupied(&pods).storage_bytes.saturating_add(extra) <= budget.storage_bytes
	} else {
		budget.can_place(occupied(&pods), first)
	};
	if !fits {
		// A Layer cannot take a Warm Pod, so an unclaimed one in its way
		// drains to make room.
		if rows.is_some()
			&& let Some(spare) = pooled_candidate
		{
			lifecycle::retire_warm(tx, spare.id, now).await?;
		}
		return Ok(Err(PlacementWait::Budget));
	}
	let mut rows = match rows {
		Some(mut found) => {
			if !found.layer.has_volume {
				// A Stowed Layer gets a new volume of the size placement chose.
				found.layer.last_active_at = now;
				found.layer.storage_bytes = size.storage_bytes as i64;
				storage::restoring(&mut found.layer)?;
			}
			found
		}
		None => {
			let version = base_with(blobs.as_ref(), tx, tenant, space).await?;
			let (space_ancestor_id, version, inherited, retry_notice) =
				match fold::child_base(locked, tenant, space, task, version).await? {
					Ok(base) => base,
					Err(wait) => return Ok(Err(wait)),
				};
			let tx = locked.tx();
			let mut l = new_layer(
				pooled.map_or_else(Uuid::new_v4, |p| p.id),
				tenant,
				space,
				task,
				space_ancestor_id,
				&version,
				inherited.as_ref(),
				size.storage_bytes as i64,
			);
			let sizing = sizing.ok_or(Error::Forbidden)?;
			l.storage_ceiling_bytes = Some(sizing.ceiling as i64);
			l.history_key = sizing.history_key;
			stint::first(blobs.as_ref(), tx, &mut l, &version).await?;
			if let Some(notice) = retry_notice {
				let mut notices: Vec<String> = l
					.stint_notices
					.as_ref()
					.and_then(|notices| serde_json::from_value(notices.0.clone()).ok())
					.unwrap_or_default();
				notices.push(notice);
				l.stint_notices = Some(reinhardt::db::orm::Json(serde_json::to_value(notices)?));
			}
			let l = lifecycle::insert_layer(tx, l).await?;
			lifecycle::Rows {
				layer: l,
				pod: None,
				checkpoints: Vec::new(),
				template: None,
			}
		}
	};
	let tx = locked.tx();
	let pod_id = match (&rows.pod, pooled) {
		(Some(pod), _) => pod.id,
		(None, Some(spare)) => {
			if !lifecycle::adopt_warm(tx, &mut rows, spare.id).await? {
				return Ok(Err(PlacementWait::Budget));
			}
			spare.id
		}
		(None, None) => {
			// The first Pod row of a Layer shares its id, as before #1731.
			let id = if pods.iter().any(|p| p.id == rows.layer.id) {
				Uuid::new_v4()
			} else {
				rows.layer.id
			};
			rows.template = Some(lifecycle::pod_template(
				id,
				tenant,
				space,
				Some(task),
				Some(rows.layer.id),
				&settings.image,
				size,
				start,
				now,
			));
			id
		}
	};
	if let Some(pod) = rows.pod.as_mut() {
		if pod.state == PodState::Pooled.as_str() {
			// A claimed Warm Pod keeps the requests it was created with.
			pod.storage_bytes = size.storage_bytes as i64;
		} else {
			// A new incarnation asks for the resolved start reservation.
			pod.start_cpu_millis = Some(start.start_cpu_millis as i32);
			pod.floor_cpu_millis = Some(start.floor_cpu_millis as i32);
			pod.start_memory_bytes = Some(start.start_memory_bytes as i64);
			pod.floor_memory_bytes = Some(start.floor_memory_bytes as i64);
			pod.reservation_cpu_millis = Some(start.start_cpu_millis as i32);
			pod.reservation_memory_bytes = Some(start.start_memory_bytes as i64);
		}
	}
	let applied = lifecycle::apply_rows(tx, rows, &Event::Place { pod_id }, now).await?;
	let pod = applied
		.rows
		.pod
		.as_ref()
		.ok_or_else(|| Error::Conflict("Task Pod missing after placement".into()))?;
	let version = stint::version(tx, applied.rows.layer.base_version_id).await?;
	waits::clear_placement_wait(tx, task).await?;
	Ok(Ok(to_binding(pod, &applied.rows.layer, version)?))
}

/// Whether the server saw the placed Pod run (#1731 contract: a command
/// runs only on a Pod the server saw Running). A Pod still starting gets its
/// `EnsurePod` and an observation poll here once: the background loops may
/// be busy or, in a test, not running. Never waits.
pub(crate) async fn pod_start(store: &Store, placement: &TaskPlacement) -> Result<PodStart> {
	let seen = seen_start(store, placement).await?;
	if seen != PodStart::Starting {
		return Ok(seen);
	}
	if let Err(error) = outbox::run_layer_now(store, placement.layer_id).await {
		tracing::debug!(%error, layer_id = %placement.layer_id, "Task Pod request deferred");
	}
	if let Err(error) = observations::poll(store).await {
		tracing::debug!(%error, "Task Pod observation poll failed");
	}
	seen_start(store, placement).await
}

async fn seen_start(store: &Store, placement: &TaskPlacement) -> Result<PodStart> {
	use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
	let scope = TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
	let generation = i64::try_from(placement.fence.pod_generation.get())
		.map_err(|_| Error::Conflict("stale Task Pod generation".into()))?;
	let mut tx = store.control_pool.begin(&scope).await?;
	let pod = TaskPod::objects()
		.filter(TaskPod::field_id().eq(placement.fence.pod_id))
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop();
	tx.commit().await?;
	Ok(match pod {
		Some(pod) if pod.generation == generation => match PodState::parse(&pod.state) {
			Some(PodState::Running) => PodStart::Running,
			Some(PodState::Provisioning) => PodStart::Starting,
			_ => PodStart::Replaced,
		},
		_ => PodStart::Replaced,
	})
}

/// Wait until the server saw the placed Pod run, for a caller that is not a
/// tool call and holds no transaction (a Thread wipe).
pub(crate) async fn await_running(store: &Store, placement: &TaskPlacement) -> Result<()> {
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(1800);
	loop {
		match pod_start(store, placement).await? {
			PodStart::Running => return Ok(()),
			PodStart::Starting => {}
			PodStart::Replaced => {
				return Err(Error::Conflict(
					"The Task's Pod was replaced before it started.".into(),
				));
			}
		}
		if tokio::time::Instant::now() >= deadline {
			return Err(Error::Conflict(
				"The Task's Pod did not start within 30 minutes.".into(),
			));
		}
		tokio::time::sleep(std::time::Duration::from_secs(1)).await;
	}
}

/// Give up the placement of a Task whose Pod never started: the Layer is
/// Stowed (`Wait`), which stops the Pod and frees its room. The caller holds
/// the Space lock.
pub(super) async fn retire_provisioning(
	tx: &mut crate::database::native::Transaction,
	space: Uuid,
	task: Uuid,
) -> Result<()> {
	let Some(pod) = TaskPod::objects()
		.filter(TaskPod::field_scratch_space_id().eq(space))
		.filter(TaskPod::field_task_id().eq(Some(task)))
		.filter(TaskPod::field_state().eq(PodState::Provisioning.as_str().to_owned()))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(());
	};
	let Some(layer) = pod.layer_id else {
		return Ok(());
	};
	let Some(rows) = lifecycle::load(tx, layer).await? else {
		return Ok(());
	};
	if rows.layer.state == LayerState::Active.as_str() && !rows.layer.task_ended {
		lifecycle::apply_rows(tx, rows, &Event::Wait, Utc::now()).await?;
	}
	Ok(())
}

/// What the Runner reports about the node's room for a Task Pod (#1503).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PodCapacityReport {
	Unschedulable,
	ResizeDeferred,
	Evicted,
}

impl PodCapacityReport {
	pub(super) fn kind(self) -> waits::WaitKind {
		match self {
			Self::Unschedulable => waits::WaitKind::Unschedulable,
			Self::ResizeDeferred => waits::WaitKind::ResizeDeferred,
			Self::Evicted => waits::WaitKind::Evicted,
		}
	}

	pub(super) fn reason(self) -> &'static str {
		match self {
			Self::Unschedulable => {
				"The Task's Pod is waiting for room on a node (the scheduler reports Unschedulable)."
			}
			Self::ResizeDeferred => {
				"The Task's Pod asked to grow its requests and the node deferred the resize."
			}
			Self::Evicted => "The Task's Pod was evicted or ended under memory pressure.",
		}
	}
}

/// The lease reconciliation pass: Runner observations, then the server clock
/// for every slot with something due (#1731).
pub(crate) async fn maintain(store: &Store) -> Result<()> {
	let polled = observations::poll(store).await;
	let ticked = events::tick(store).await;
	polled.and(ticked)
}

pub(crate) mod pool;
pub(crate) mod storage;

#[async_trait::async_trait]
impl aidash_application::scratch::space_base::TaskPodDirectory for Store {
	async fn expires_at(
		&self,
		placement: &TaskPlacement,
		cleanup: bool,
	) -> aidash_application::Result<i64> {
		current_deadline(self, placement, cleanup)
			.await
			.map_err(Into::into)
	}

	async fn placements(
		&self,
		space: Option<Uuid>,
		run: Option<Uuid>,
		operation: Option<Uuid>,
	) -> aidash_application::Result<Vec<TaskPlacement>> {
		lookup(self, space, run, operation)
			.await
			.map_err(Into::into)
	}

	async fn extend_staging_leases(&self, space: Uuid) -> aidash_application::Result<()> {
		extend_staging(self, space).await.map_err(Into::into)
	}

	async fn pod_start(&self, placement: &TaskPlacement) -> aidash_application::Result<PodStart> {
		pod_start(self, placement).await.map_err(Into::into)
	}
}

/// A Space Base segment the Runner accepted used to extend the lease of each
/// Pod still provisioning. A Provisioning incarnation has no lease until the
/// Runner reports it started (#1731), so there is nothing to extend.
async fn extend_staging(_store: &Store, _space: Uuid) -> Result<()> {
	Ok(())
}

async fn lookup(
	store: &Store,
	space: Option<Uuid>,
	run: Option<Uuid>,
	operation: Option<Uuid>,
) -> Result<Vec<TaskPlacement>> {
	use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
	use reinhardt::query::{
		Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let mut tx = store
		.control_pool
		.begin(&TenancyScope::Deployment(
			DeploymentScopeReason::CapabilityMaintenance,
		))
		.await?;
	let run = if let Some(id) = run {
		Some(id)
	} else if let Some(id) = operation {
		let mut owner = None;
		for table in ["core_operations", "core_live_previews"] {
			owner = crate::database::native::query_scalar::<Uuid>(
				&Query::select()
					.column("run_id")
					.from(table)
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut *tx)
			.await?;
			if owner.is_some() {
				break;
			}
		}
		Some(owner.ok_or_else(|| Error::NotFound("Task Pod operation".into()))?)
	} else {
		None
	};
	let mut query = TaskPod::objects().filter(TaskPod::field_task_id().is_not_null());
	if let Some(space) = space {
		query = query.filter(TaskPod::field_scratch_space_id().eq(space));
	}
	if let Some(run) = run {
		let task = crate::database::native::query_scalar::<Uuid>(
			&Query::select()
				.column("task_id")
				.from("task_executions")
				.and_where(Expr::col("id").eq(Expr::value(run)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?
		.ok_or_else(|| Error::NotFound("Task execution".into()))?;
		query = query.filter(TaskPod::field_task_id().eq(Some(task)));
	} else if space.is_none() {
		return Err(Error::Forbidden);
	}
	let mut placements = Vec::new();
	for pod in query
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
	{
		// A Pod row outlives its volume (#1731): only a Layer that still holds
		// its volume has a placement to reach. An ended Task's Layer is saved
		// while its Pod runs to its stop time, and that Pod still answers for
		// the Run's commands and Background processes.
		let (layer, placement) = pinned_layer(&mut *tx, &pod).await?;
		if layer.has_volume {
			placements.push(placement);
		}
	}
	tx.commit().await?;
	Ok(placements)
}

/// The Layer is Active: its volume exists and the Task may use it.
pub(super) async fn active_layer(tx: &mut dyn TransactionExecutor, layer: Uuid) -> Result<bool> {
	Ok(TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(layer))
		.filter(TaskLayer::field_state().eq(LayerState::Active.as_str().to_owned()))
		.limit(1)
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.is_some())
}

pub(super) async fn pinned_placement(
	tx: &mut dyn TransactionExecutor,
	pod: &TaskPod,
) -> Result<TaskPlacement> {
	Ok(pinned_layer(tx, pod).await?.1)
}

/// The Pod's Layer and the placement pinned to that incarnation.
pub(super) async fn pinned_layer(
	tx: &mut dyn TransactionExecutor,
	pod: &TaskPod,
) -> Result<(TaskLayer, TaskPlacement)> {
	let layer = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(pod.layer_id.ok_or(Error::Forbidden)?))
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or(Error::Forbidden)?;
	let version = SpaceBaseVersion::objects()
		.filter(SpaceBaseVersion::field_id().eq(layer.base_version_id))
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or(Error::Forbidden)?;
	let binding = to_binding(pod, &layer, version)?;
	Ok((layer, binding))
}

pub(crate) async fn existing(
	tx: &mut dyn TransactionExecutor,
	space: Uuid,
	task: Uuid,
) -> Result<TaskPlacement> {
	let pod = TaskPod::objects()
		.filter(TaskPod::field_scratch_space_id().eq(space))
		.filter(TaskPod::field_task_id().eq(Some(task)))
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or_else(|| Error::NotFound("Task Pod".into()))?;
	let placement = pinned_placement(tx, &pod).await?;
	if !active_layer(tx, placement.layer_id).await? {
		return Err(Error::NotFound("Task Pod".into()));
	}
	Ok(placement)
}

/// The placement of `task`'s Task Layer while the Layer still holds its
/// volume, in any state: a read of the volume itself (a checkpoint stream)
/// needs no live sandbox, so a Layer being saved or released can still be
/// read. NotFound once the volume is gone.
pub(crate) async fn volume_placement(
	tx: &mut dyn TransactionExecutor,
	space: Uuid,
	task: Uuid,
) -> Result<TaskPlacement> {
	let pod = TaskPod::objects()
		.filter(TaskPod::field_scratch_space_id().eq(space))
		.filter(TaskPod::field_task_id().eq(Some(task)))
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or_else(|| Error::NotFound("Task Pod".into()))?;
	let held = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(pod.layer_id.ok_or(Error::Forbidden)?))
		.filter(TaskLayer::field_has_volume().eq(true))
		.filter(TaskLayer::field_lost().eq(false))
		.limit(1)
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.is_some();
	if !held {
		return Err(Error::NotFound("Task Pod".into()));
	}
	pinned_placement(tx, &pod).await
}

mod bases;
pub(crate) mod cluster;
pub(crate) mod events;
pub(crate) mod fold;
pub(crate) mod inspection;
pub(crate) mod lifecycle;
pub(crate) mod locked;
pub(crate) use locked::Locked;
pub(crate) mod observations;
pub(crate) mod outbox;
mod preservation;
mod snapshot;
pub(crate) mod stint;
pub(crate) mod unsaved;
pub(crate) mod view;
pub(crate) mod wait_release;
pub(crate) mod waits;

#[cfg(test)]
mod tests;

/// Reserve expansion under the same Space lock as new claims; the storage
/// machine requests it (`GrowthWanted`) and the outbox sends it.
pub(crate) async fn expand(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	space: Uuid,
	task: Uuid,
	bytes: u64,
	limit: u64,
) -> Result<()> {
	let mut locked = Locked::borrow(tx, tenant, space).await?;
	let tx = locked.tx();
	let pods = TaskPod::objects()
		.filter(TaskPod::field_scratch_space_id().eq(space))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?;
	let found = pods
		.iter()
		.find(|p| p.task_id == Some(task))
		.cloned()
		.ok_or_else(|| Error::NotFound("Task Pod".into()))?;
	let current = found.storage_bytes as u64;
	if bytes < current {
		return Err(Error::Invalid(
			"Task Layer expansion cannot shrink a PVC".into(),
		));
	}
	let total = occupied(&pods).storage_bytes.checked_add(bytes - current);
	if total.is_none_or(|n| n > limit) {
		return Err(Error::QueueLimit);
	}
	let id = found.layer_id.ok_or(Error::Forbidden)?;
	let mut rows = lifecycle::load(tx, id).await?.ok_or(Error::Forbidden)?;
	if bytes
		> rows
			.layer
			.storage_ceiling_bytes
			.unwrap_or(rows.layer.storage_bytes) as u64
	{
		return Err(Error::Invalid(
			"Task Layer expansion exceeds the recorded storage ceiling".into(),
		));
	}
	if bytes == current {
		return Ok(());
	}
	if rows.layer.pending_bytes.is_some() {
		return Err(Error::Conflict(
			"Task Layer expansion already pending".into(),
		));
	}
	let Some(pod) = rows.pod.clone().filter(|pod| pod.id == found.id) else {
		return Err(Error::Forbidden);
	};
	if pod.tenant != tenant || rows.layer.tenant != tenant || rows.layer.task_id != task {
		return Err(Error::Forbidden);
	}
	storage::reconcile::reserve_operator(&mut **tx, &pod, &mut rows.layer, bytes).await?;
	let bytes_i64 =
		i64::try_from(bytes).map_err(|_| Error::Invalid("Task Layer size overflow".into()))?;
	rows.layer.storage_bytes = bytes_i64;
	if let Some(pod) = rows.pod.as_mut() {
		pod.storage_bytes = bytes_i64;
	}
	let applied = lifecycle::apply_rows(
		tx,
		rows,
		&Event::GrowthWanted {
			target: bytes,
			fits: true,
		},
		Utc::now(),
	)
	.await?;
	if applied.step.ignored.is_some() {
		// The caller rolls the reservation back with this error.
		return Err(Error::Conflict(
			"Task Layer expansion needs a running Pod and no growth under way".into(),
		));
	}
	outbox::wake();
	Ok(())
}

pub(crate) async fn bound_runner(
	store: &Store,
	tenant: &str,
	binding: TaskPlacement,
) -> Result<aidash_integrations::runner::RunnerHttp> {
	let mut runner = crate::bootstrap::operation_runner(store)?;
	runner.placement = Some(aidash_integrations::runner::BoundTaskPod {
		placement: binding,
		tenant: tenant.to_owned(),
		blobs: store.capabilities.blob_store().await?,
	});
	Ok(runner)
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

/// What a Thread wipe still needs on one Task Layer.
#[derive(Debug, PartialEq, Eq)]
enum WipeNeed {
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
fn wipe_need(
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
	store: &Store,
	tenant: &str,
	space: Uuid,
	thread: Uuid,
	ticket: &str,
	deleted: bool,
	budget: &ExecutionPodSettings,
) -> Result<()> {
	use aidash_application::tenancy::TenancyScope;
	if deleted {
		use reinhardt::query::{
			Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
		};
		let mut tx = store
			.control_pool
			.begin(&TenancyScope::tenant(tenant)?)
			.await?;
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
		.scalar_all(&mut *tx)
		.await?;
		// The Layer machine discards each Layer, deletes its volume once no
		// sandbox can write and then forgets it (ADR 0217).
		for layer in owned {
			lifecycle::apply(&mut tx, layer, &Event::ThreadDeleted, Utc::now()).await?;
		}
		tx.commit().await?;
		outbox::wake();
	}
	bases::remove_thread(store, tenant, space, thread).await?;
	let reader = crate::bootstrap::operation_runner(store)?;
	let external =
		|error: aidash_application::ports::capabilities::execution_pod::ExecutionPodError| {
			Error::from(error)
		};
	// Every Layer that holds a volume or a copy is checked, whatever its
	// state; one that cannot be cleared now keeps the wipe from completing.
	let mut blocked = None;
	for candidate in wipe_candidates(store, tenant, space).await? {
		let status = match &candidate.placement {
			Some(placement) => reader
				.thread_wipe_confirmed(placement, thread, ticket)
				.await
				.map_err(external)?,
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
			.begin(&TenancyScope::tenant(tenant)?)
			.await?;
		let Some(rows) = lifecycle::load(&mut tx, candidate.layer).await? else {
			// The Layer is gone, and its copies with it.
			tx.commit().await?;
			continue;
		};
		let slot = lifecycle::slot_of(&rows)?;
		let need = wipe_need(status, &slot);
		let prior = match (need, &candidate.placement) {
			(WipeNeed::Done, _) => {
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
		await_running(store, &binding).await?;
		let writer = bound_runner(store, tenant, binding).await?;
		aidash_application::capabilities::pod::try_ensure_staged(&writer, &settings)
			.await
			.map_err(external)?;
		writer
			.wipe_thread_layer(&settings, thread, ticket)
			.await
			.map_err(external)?;
	}
	blocked.map_or(Ok(()), Err)
}

/// A Task Layer a Thread wipe must check, and the placement to ask the
/// Runner about when the Layer still has its volume.
struct WipeCandidate {
	layer: Uuid,
	volume: bool,
	placement: Option<TaskPlacement>,
}

/// Every Task Layer of the Space that holds a volume or a stored copy (a
/// restore copy or a saved checkpoint), in any state.
async fn wipe_candidates(store: &Store, tenant: &str, space: Uuid) -> Result<Vec<WipeCandidate>> {
	use aidash_application::tenancy::TenancyScope;
	let mut tx = store
		.control_pool
		.begin(&TenancyScope::tenant(tenant)?)
		.await?;
	let layers = TaskLayer::objects()
		.filter(TaskLayer::field_scratch_space_id().eq(space))
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?;
	let mut candidates = Vec::new();
	for layer in layers {
		let Some(rows) = lifecycle::load(&mut tx, layer.id).await? else {
			continue;
		};
		let slot = lifecycle::slot_of(&rows)?;
		let copy = slot.layer.restore.is_some() || slot.newest_saved().is_some();
		if !rows.layer.has_volume && !copy {
			continue;
		}
		let placement = match (&rows.pod, rows.layer.has_volume) {
			(Some(pod), true) => Some(pinned_placement(&mut *tx, pod).await?),
			_ => None,
		};
		candidates.push(WipeCandidate {
			layer: layer.id,
			volume: rows.layer.has_volume,
			placement,
		});
	}
	tx.commit().await?;
	Ok(candidates)
}

/// Called under the Scratch Space wipe transaction. A lost external reply leaves
/// ownership intact, so the next attempt repeats the same generation and PVC.
pub(crate) async fn purge_space(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	space: Uuid,
) -> Result<()> {
	use aidash_application::ports::capabilities::{
		execution_pod::ExecutionPodRuntime, runner::RunnerTransport,
	};
	let mut locked = Locked::borrow(tx, tenant, space).await?;
	let tx = locked.tx();
	let pods = TaskPod::objects()
		.filter(TaskPod::field_scratch_space_id().eq(space))
		.select_for_update()
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?;
	let transport = crate::bootstrap::operation_runner(store)?;
	for pod in pods {
		if let Some(layer) = pod.layer_id {
			let layer = TaskLayer::objects()
				.filter(TaskLayer::field_id().eq(layer))
				.all_with_executor(&mut **tx)
				.await
				.map_err(DbError::from)?
				.pop()
				.ok_or(Error::Forbidden)?;
			let version = SpaceBaseVersion::objects()
				.filter(SpaceBaseVersion::field_id().eq(layer.base_version_id))
				.all_with_executor(&mut **tx)
				.await
				.map_err(DbError::from)?
				.pop()
				.ok_or(Error::Forbidden)?;
			let binding = to_binding(&pod, &layer, version)?;
			bound_runner(store, tenant, binding)
				.await?
				.delete(&space.to_string())
				.await
				.map_err(Error::from)?;
		} else {
			let request = serde_json::json!({
				"action": "retire", "pod_id": pod.id,
				"generation": pod.generation, "scratch_space_id": space,
			});
			let reply = transport
				.request("POST", "/v3/task-pool/reconcile", Some(&request))
				.await?;
			if reply["retired"] != true {
				return Err(Error::Conflict("pool retirement unconfirmed".into()));
			}
		}
		TaskPod::objects()
			.delete_with_executor(&mut **tx, pod.id)
			.await
			.map_err(DbError::from)?;
	}
	// This authenticated cleanup is the only migration operation on #1176 volumes.
	let reply = transport
		.request(
			"POST",
			"/v3/legacy-spaces/purge",
			Some(&serde_json::json!({"scratch_space_id":space})),
		)
		.await?;
	if reply["deleted"] != true {
		return Err(Error::Conflict(
			"legacy Scratch Space retirement unconfirmed".into(),
		));
	}
	use reinhardt::query::{
		Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	for table in [
		"execution_task_layer_commands",
		"execution_task_layers",
		"execution_space_base_versions",
	] {
		crate::database::native::query(
			&Query::delete()
				.from_table(table)
				.and_where(Expr::col("tenant").eq(tenant.to_owned()))
				.and_where(Expr::col("scratch_space_id").eq(Expr::value(space)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
	}
	Ok(())
}

/// The lease deadline the Runner may hold for a call at `placement`. The
/// generations must be current; a cleanup call may also address an
/// incarnation that ended without proof it stopped (`retiring`, #1731). A
/// Provisioning incarnation has no lease until the Runner reports it
/// started; its calls get one lease interval.
async fn current_deadline(store: &Store, placement: &TaskPlacement, cleanup: bool) -> Result<i64> {
	use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
	let fence = placement.fence;
	let stale = || Error::Conflict("stale Task Pod generation".into());
	let scope = TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
	let mut tx = store.control_pool.begin(&scope).await?;
	let pod = TaskPod::objects()
		.filter(TaskPod::field_id().eq(fence.pod_id))
		.filter(TaskPod::field_scratch_space_id().eq(placement.scratch_space_id))
		.filter(TaskPod::field_task_id().eq(Some(fence.task_id)))
		.filter(TaskPod::field_layer_id().eq(Some(placement.layer_id)))
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop();
	let layer = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(placement.layer_id))
		.filter(TaskLayer::field_scratch_space_id().eq(placement.scratch_space_id))
		.filter(TaskLayer::field_task_id().eq(fence.task_id))
		.filter(
			TaskLayer::field_task_generation()
				.eq(i64::try_from(fence.task_generation.get()).map_err(|_| stale())?),
		)
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop();
	tx.commit().await?;
	let (Some(pod), Some(_)) = (pod, layer) else {
		return Err(stale());
	};
	let generation = i64::try_from(fence.pod_generation.get()).map_err(|_| stale())?;
	let now = Utc::now();
	let deadline = if pod.generation == generation {
		pod.lease_expires_at
			.or_else(|| live(&pod).then_some(now + LEASE_DURATION))
			.or_else(|| cleanup.then_some(now + LEASE_DURATION))
	} else if cleanup
		&& lifecycle::pod_of(&pod)?
			.retiring
			.iter()
			.any(|old| old.generation == fence.pod_generation)
	{
		Some(now + LEASE_DURATION)
	} else {
		return Err(stale());
	};
	let deadline = deadline.ok_or_else(|| Error::Conflict("Task Pod lease is inactive".into()))?;
	if deadline <= now {
		return Err(Error::Conflict("expired Task Pod lease".into()));
	}
	Ok(deadline.timestamp())
}

#[allow(clippy::too_many_arguments)]
fn new_layer(
	id: Uuid,
	tenant: &str,
	space: Uuid,
	task: Uuid,
	space_ancestor_id: Uuid,
	version: &SpaceBaseVersion,
	inherited: Option<&SpaceBaseVersion>,
	storage_bytes: i64,
) -> TaskLayer {
	TaskLayer::build()
		.id(id)
		.tenant(tenant.to_owned())
		.scratch_space_id(space)
		.task_id(task)
		.task_generation(1)
		.base_version(version.id)
		.inherited_version_id(inherited.map(|v| v.id))
		.inherited_snapshot(inherited.map(|v| {
			reinhardt::db::orm::Json(
				serde_json::json!({"id":v.id,"digest":v.digest,"manifest_bytes":v.manifest_bytes}),
			)
		}))
		.space_ancestor_id(Some(space_ancestor_id))
		.result_version_id(None)
		.result_parked(None)
		.completion_sequence(None)
		.retained_version_id(None)
		.retained_bytes(None)
		.last_stint_id(None)
		.stint_notices(None)
		.cleanup_receipt(None)
		.patch_version_id(None)
		.boot_patch(None)
		.storage_bytes(storage_bytes)
		.storage_ceiling_bytes(Some(storage_bytes))
		.restore_bytes(None)
		.storage_state(None)
		.storage_pool(None)
		.pending_bytes(None)
		.storage_history(None)
		.history_key(None)
		.last_active_at(Utc::now())
		.stint_delta(None)
		.discarded_at(None)
		.discarded_by(None)
		// The state columns are placeholders; `lifecycle::insert_layer`
		// writes the first state of the Layer machine.
		.state(String::new())
		.purpose(None)
		.outcome(None)
		.task_ended(false)
		.discarded(false)
		.thread_deleted(false)
		.has_volume(false)
		.claim_uid(None)
		.lost(false)
		.restore(None)
		.phase(None)
		.phase_since(None)
		.warned(false)
		.storage_phase(String::new())
		.storage_target(None)
		.storage_held(false)
		.storage_clear_since(None)
		.fold_pending(false)
		.finish()
}
