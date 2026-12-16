//! Server-owned placement and lease renewal.
use super::super::models::task_pods::{SpaceBaseVersion, TaskLayer, TaskPod};
use crate::{Error, Result, store::Store};
use aidash_application::{
	ports::capabilities::execution_pod::ExecutionPodSettings, scratch::space_base::TaskPlacement,
};
use aidash_domain::scratch::{
	execution_pod::{ExecutionFence, LEASE_DURATION, PodCapacity, TaskPodReservation},
	space_base::SpaceBaseManifest,
};
use chrono::{DateTime, Utc};
use reinhardt::{
	core::exception::Error as DbError,
	db::{backends::TransactionExecutor, orm::Model},
};
use std::num::NonZeroU64;
use uuid::Uuid;

/// A lost Pod keeps its reservation in the Space's budget this long after it
/// was last seen, unless the Runner reports it gone sooner (#1503 decision 15).
pub(super) const LOST_BUDGET_WINDOW: chrono::Duration = chrono::Duration::minutes(6);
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
		);
	let pod = if crate::database::sweep::active() {
		pod.select_for_update().nowait().all_with_executor(tx).await
	} else {
		// lock-wait: foreground writes hold their exact generation through commit.
		pod.select_for_update().all_with_executor(tx).await
	}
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
		);
	let layer = if crate::database::sweep::active() {
		layer
			.select_for_update()
			.nowait()
			.all_with_executor(tx)
			.await
	} else {
		// lock-wait: foreground writes hold their exact generation through commit.
		layer.select_for_update().all_with_executor(tx).await
	}
	.map_err(DbError::from)?;
	if layer.is_empty() {
		return Err(Error::Conflict("stale Task generation".into()));
	}
	Ok(())
}

pub(super) async fn base(
	store: &Store,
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
	bases::install(store, tx, tenant, space, &SpaceBaseManifest::default()).await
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

/// A lost Pod keeps its reservation for [`LOST_BUDGET_WINDOW`] unless the
/// Runner confirmed it gone; a stopped Pod keeps only its storage (#1503 D15).
pub(super) fn occupies(pod: &TaskPod, now: DateTime<Utc>) -> bool {
	match pod.state.as_str() {
		"stopped" => false,
		"lost" => pod.gone_at.is_none() && pod.last_active_at + LOST_BUDGET_WINDOW > now,
		_ => true,
	}
}

/// What placed Pods count against the Space's budget. Storage is counted for
/// every row, including stopped and lost ones that still hold a volume.
pub(super) fn occupied(pods: &[TaskPod], now: DateTime<Utc>) -> PodCapacity {
	let mut used = PodCapacity {
		cpu_millis: 0,
		memory_bytes: 0,
		storage_bytes: 0,
	};
	for p in pods {
		used.storage_bytes = used.storage_bytes.saturating_add(p.storage_bytes as u64);
		if occupies(p, now) {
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

pub(super) async fn lock_space(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	space: Uuid,
) -> Result<()> {
	use reinhardt::query::{
		Expr, PostgresQueryBuilder, Query, QueryStatementBuilder as _, SimpleExpr,
	};
	crate::database::native::query(
		&Query::select()
			.expr(SimpleExpr::CustomWithExpr(
				"pg_advisory_xact_lock(hashtextextended(?, 0))".into(),
				vec![Expr::value(format!("task-pods:{tenant}:{space}")).into()],
			))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	Ok(())
}

pub(super) async fn try_lock_space(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	space: Uuid,
) -> Result<bool> {
	use reinhardt::query::{
		Expr, PostgresQueryBuilder, Query, QueryStatementBuilder as _, SimpleExpr,
	};
	crate::database::native::query_scalar::<bool>(
		&Query::select()
			.expr(SimpleExpr::CustomWithExpr(
				"pg_try_advisory_xact_lock(hashtextextended(?, 0))".into(),
				vec![Expr::value(format!("task-pods:{tenant}:{space}")).into()],
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
}

/// A busy capacity ledger cannot be read as an empty Space.
async fn require_space_nowait(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	space: Uuid,
) -> Result<()> {
	if try_lock_space(tx, tenant, space).await? {
		Ok(())
	} else {
		Err(Error::SweepBusy("Space capacity ledger"))
	}
}

/// Take available Space locks in the same order as placement, before locking
/// any Pod rows (#1459). Keep busy Spaces out of the multi-row transaction.
async fn lock_pod_spaces(
	tx: &mut dyn TransactionExecutor,
	pods: &[TaskPod],
) -> Result<std::collections::BTreeSet<Uuid>> {
	let mut groups = std::collections::BTreeMap::new();
	for pod in pods {
		groups
			.entry((pod.tenant.as_str(), pod.scratch_space_id))
			.or_insert_with(Vec::new)
			.push(pod.id);
	}
	let mut locked = std::collections::BTreeSet::new();
	for ((tenant, space), ids) in groups {
		if try_lock_space(&mut *tx, tenant, space).await? {
			locked.extend(ids);
		}
	}
	Ok(locked)
}

/// When cleanup owns the Space, only advance a live deadline. No reservation,
/// Task Layer, wait or incarnation changes are safe here. The transaction takes
/// a single uncontended row and never waits for the Space or a second Pod.
async fn renew_while_busy(
	store: &Store,
	scope: &aidash_application::tenancy::TenancyScope,
	row: &Renewal,
	at: DateTime<Utc>,
) -> Result<bool> {
	if row.gone || row.ended.is_some() {
		return Ok(false);
	}
	let mut tx = store.pool.begin(scope).await?;
	let Some(mut pod) = TaskPod::objects()
		.filter(TaskPod::field_id().eq(row.pod_id))
		.filter(TaskPod::field_generation().eq(row.generation))
		.select_for_update()
		.skip_locked()
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(false);
	};
	let now = Utc::now();
	let Some(deadline) = pod.lease_expires_at.filter(|deadline| *deadline > now) else {
		return Ok(false);
	};
	let extended = at + LEASE_DURATION;
	if extended <= now {
		return Ok(false);
	}
	if extended > deadline {
		pod.lease_expires_at = Some(extended);
		TaskPod::objects()
			.save_with_executor(&mut *tx, &pod)
			.await
			.map_err(DbError::from)?;
	}
	tx.commit().await?;
	Ok(true)
}

async fn lock_thread_space(
	tx: &mut crate::database::native::Transaction,
	thread: Uuid,
) -> Result<(String, Uuid)> {
	use reinhardt::query::{
		Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let location = crate::database::native::query(
		&Query::select()
			.columns(["tenant", "scratch_space_id"])
			.from("threads")
			.and_where(Expr::col("id").eq(Expr::value(thread)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut **tx)
	.await?;
	let tenant: String = location.try_get("tenant")?;
	let space: Uuid = location.try_get("scratch_space_id")?;
	lock_space(&mut **tx, &tenant, space).await?;
	Ok((tenant, space))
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
/// the old Task's Layer instead of starting from the Space Base. The Pod's
/// incarnation ends here, which advances both generations, so the old Pod's
/// lease renewal and every write it still holds fail their fence. Run in the
/// same transaction that cancels `from`, so cleanup never prunes or releases
/// the Layer in between. Returns false when `from` never had a Layer.
pub(crate) async fn hand_over(
	tx: &mut crate::database::native::Transaction,
	from: Uuid,
	to: Uuid,
) -> Result<bool> {
	let Some(found) = TaskPod::objects()
		.filter(TaskPod::field_task_id().eq(Some(from)))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		// A released Layer has no volume to give: the new Task starts from the
		// tree stored for it instead.
		if let Some(layer) = TaskLayer::objects()
			.filter(TaskLayer::field_task_id().eq(from))
			.all_with_executor(&mut **tx)
			.await
			.map_err(DbError::from)?
			.pop()
			.filter(|l| l.discarded_at.is_none())
		{
			inspection::require_complete(&layer)?;
			record_layer_source(tx, &layer.tenant, to, from).await?;
		}
		return Ok(false);
	};
	lock_space(&mut **tx, &found.tenant, found.scratch_space_id).await?;
	let Some(mut pod) = TaskPod::objects()
		.filter(TaskPod::field_id().eq(found.id))
		.filter(TaskPod::field_task_id().eq(Some(from)))
		.select_for_update()
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(false);
	};
	let Some(layer_id) = pod.layer_id else {
		return Ok(false);
	};
	if TaskPod::objects()
		.filter(TaskPod::field_task_id().eq(Some(to)))
		.limit(1)
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.is_some()
	{
		return Err(Error::Conflict(
			"The new Task already has a Task Layer.".into(),
		));
	}
	let mut layer = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(layer_id))
		.select_for_update()
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or_else(|| Error::Conflict("Task Layer missing".into()))?;
	inspection::require_complete(&layer)?;
	if layer.released_at.is_some() {
		if layer.discarded_at.is_none() {
			record_layer_source(tx, &layer.tenant, to, from).await?;
		}
		return Ok(false);
	}
	let mut notices: Vec<String> = layer
		.stint_notices
		.as_ref()
		.and_then(|notices| serde_json::from_value(notices.0.clone()).ok())
		.unwrap_or_default();
	notices.push(format!(
		"This Task continues in the Task Layer of Task {from}, which the Topology restart replaced."
	));
	layer.stint_notices = Some(reinhardt::db::orm::Json(serde_json::to_value(notices)?));
	let state = if pod.state == "stopped" {
		"stopped"
	} else {
		"lost"
	};
	// The Pod names its Layer together with the Layer's Task, and that key is
	// not deferrable: the Pod lets go of the Layer while it changes Task, in the
	// ended state it keeps (a running Pod must name a Task).
	pod.state = state.to_owned();
	pod.task_id = None;
	pod.layer_id = None;
	TaskPod::objects()
		.save_with_executor(&mut **tx, &pod)
		.await
		.map_err(DbError::from)?;
	layer.task_id = to;
	// Clear completion outputs from the predecessor Task so the reopened Task
	// is not mistaken for an already-completed child during parent Fold.
	layer.result_version_id = None;
	layer.result_parked = None;
	layer.completion_sequence = None;
	layer.cleanup_receipt = None;
	TaskLayer::objects()
		.save_with_executor(&mut **tx, &layer)
		.await
		.map_err(DbError::from)?;
	pod.task_id = Some(to);
	pod.layer_id = Some(layer_id);
	end_incarnation(&mut **tx, &mut pod, state).await?;
	pod.placement_backoff_ms = 0;
	pod.next_placement_at = None;
	TaskPod::objects()
		.save_with_executor(&mut **tx, &pod)
		.await
		.map_err(DbError::from)?;
	bases::collect_versions(&mut **tx, pod.scratch_space_id).await?;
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
	lock_space(&mut **tx, tenant, space).await?;
	let locked = LockedSpace {
		tx,
		tenant,
		space,
		mode: PlacementMode::Maintenance,
	};
	Ok(try_place(store, locked, task, &mut settings.clone())
		.await?
		.ok())
}

/// An expected placement delay. Only resource shortages can benefit from
/// releasing another Task's Pod.
pub(crate) enum PlacementWait {
	Budget,
	Cluster(String),
	Checkpoint,
}

#[derive(Clone, Copy)]
enum PlacementMode {
	Maintenance,
	Tool { cluster_free: Option<u64> },
}

impl PlacementMode {
	/// Every reservation counts against the budget. Skipping even a single
	/// locked Pod would let a new claim spend the same capacity twice.
	async fn required<M: Model>(
		self,
		tx: &mut dyn TransactionExecutor,
		rows: reinhardt::db::orm::SelectForUpdate<M>,
	) -> Result<Vec<M>> {
		let result = match self {
			Self::Tool { .. } => rows.nowait().all_with_executor(tx).await,
			Self::Maintenance if crate::database::sweep::active() => {
				rows.nowait().all_with_executor(tx).await
			}
			Self::Maintenance => rows.all_with_executor(tx).await,
		};
		Ok(result.map_err(DbError::from)?)
	}
}

/// Single-use proof for the allocation below. The exclusive borrow prevents
/// replacing the transaction or rolling it back between sizing and placement.
struct LockedSpace<'a> {
	tx: &'a mut crate::database::native::Transaction,
	tenant: &'a str,
	space: Uuid,
	mode: PlacementMode,
}

impl<'a> LockedSpace<'a> {
	async fn try_acquire(
		tx: &'a mut crate::database::native::Transaction,
		tenant: &'a str,
		space: Uuid,
		mode: PlacementMode,
	) -> Result<Option<Self>> {
		Ok(try_lock_space(&mut **tx, tenant, space)
			.await?
			.then_some(Self {
				tx,
				tenant,
				space,
				mode,
			}))
	}
}

/// Called only in a dedicated placement transaction. Keep visibility checks,
/// admission, commit and subsequent credential issuance outside this boundary.
pub(super) async fn place_for_tool(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	space: Uuid,
	task: Uuid,
	settings: &mut ExecutionPodSettings,
	cluster_free: Option<u64>,
) -> Result<std::result::Result<TaskPlacement, PlacementWait>> {
	use reinhardt::core::exception::{DatabaseError, DatabaseErrorKind};
	// A foreign key, unique index or nested write can still acquire a lock
	// implicitly. Bound those waits for this transaction only (ADR 0113).
	crate::database::authority_change::limit_locks(&mut **tx, std::time::Duration::from_millis(1))
		.await?;
	let Some(locked) =
		LockedSpace::try_acquire(tx, tenant, space, PlacementMode::Tool { cluster_free }).await?
	else {
		// pg_try_advisory_xact_lock returns false instead of raising the
		// lock_not_available error that NOWAIT returns for an occupied row.
		return Err(Error::Framework(
			DatabaseError::new(
				DatabaseErrorKind::Transaction,
				"Task Pod Space lock is busy",
			)
			.with_code("55P03")
			.into(),
		));
	};
	try_place(store, locked, task, settings).await
}

/// Sizing and the placement decision use the same Space and row set.
async fn try_place(
	store: &Store,
	mut locked: LockedSpace<'_>,
	task: Uuid,
	settings: &mut ExecutionPodSettings,
) -> Result<std::result::Result<TaskPlacement, PlacementWait>> {
	let (tenant, space, mode) = (locked.tenant, locked.space, locked.mode);
	let tx = &mut *locked.tx;
	let now = Utc::now();
	let mut pods = mode
		.required(
			&mut **tx,
			TaskPod::objects()
				.filter(TaskPod::field_scratch_space_id().eq(space))
				.order_by(&["id"])
				.select_for_update(),
		)
		.await?;
	for pod in &mut pods {
		if pod.lease_expires_at.is_some_and(|deadline| deadline <= now) {
			end_incarnation_for(&mut **tx, pod, "lost", mode).await?;
		}
	}
	let existing = pods.iter().find(|p| p.task_id == Some(task));
	let mut existing_layer = if let Some(id) = existing.and_then(|pod| pod.layer_id) {
		Some(
			mode.required(
				&mut **tx,
				TaskLayer::objects()
					.filter(TaskLayer::field_id().eq(id))
					.select_for_update(),
			)
			.await?
			.pop()
			.ok_or_else(|| Error::Conflict("Task Layer missing".into()))?,
		)
	} else if existing.is_none() {
		mode.required(
			&mut **tx,
			TaskLayer::objects()
				.filter(TaskLayer::field_tenant().eq(tenant.to_owned()))
				.filter(TaskLayer::field_task_id().eq(task))
				.select_for_update(),
		)
		.await?
		.pop()
		.filter(|l| l.discarded_at.is_none() && l.scratch_space_id == space)
	} else {
		None
	};
	// A refusal may rely on an eviction without ever updating the wait.
	// Resolve competing writes before using it in any placement decision.
	let blocked = waits::blocks_placement(
		tx,
		task,
		existing.is_some_and(|p| p.lease_expires_at.is_some()),
		mode,
	)
	.await?;
	let mut size = settings.task_capacity.unwrap_or_default();
	let mut sizing = None;
	let mut warm = size;
	if existing.is_none() {
		let target = storage::size(
			store,
			&mut locked,
			task,
			size.storage_bytes,
			existing_layer.as_ref(),
		)
		.await?;
		size.storage_bytes = target.bytes;
		if let PlacementMode::Tool { cluster_free } = mode {
			// A released Layer also needs a new volume. Existing Pods do not.
			settings.task_capacity = Some(size);
			if let Some(reason) = cluster::refusal(cluster_free, target.bytes) {
				return Ok(Err(PlacementWait::Cluster(reason)));
			}
		}
		if storage::under_pressure(&mut **locked.tx, space).await? {
			return Ok(Err(PlacementWait::Budget));
		}
		warm.storage_bytes = target.warm;
		sizing = Some(target);
	}
	let tx = locked.tx;
	let pooled_candidate = pods.iter().find(|p| {
		p.state == "pooled"
			&& p.task_id.is_none()
			&& p.image == settings.image
			&& recorded_capacity(p) == warm
			&& recorded_reservation(p) == Some(settings.task_reservation)
			&& p.lease_expires_at.is_some_and(|d| d > now)
	});
	let pooled = if existing.is_none() && existing_layer.is_none() {
		pooled_candidate
	} else {
		None
	};
	let budget = settings.capacity();
	// An evicted Pod is not recreated until its capacity wait clears (#1503
	// decision 10), and a Task whose Pods keep ending soon waits out a backoff
	// before the next placement (#1503 decision 12).
	if blocked {
		return Ok(Err(PlacementWait::Budget));
	}
	if existing.is_some_and(|pod| {
		matches!(pod.state.as_str(), "lost" | "stopped")
			&& pod.next_placement_at.is_some_and(|at| at > now)
	}) {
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
		storage_bytes: existing.map_or(size.storage_bytes, |p| p.storage_bytes as u64),
	};
	if existing.is_none_or(|pod| matches!(pod.state.as_str(), "lost" | "stopped"))
		&& !budget.can_place(occupied(&[], now), first)
	{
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
	if let Some(p) = existing {
		// Reusing the row would overwrite the old charge before its retirement.
		if p.state == "lost" && occupies(p, now) {
			return Ok(Err(PlacementWait::Budget));
		}
		if matches!(p.state.as_str(), "lost" | "stopped") {
			// The retained volume is already in `occupied`; only the Pod's
			// requests are new.
			let start = PodCapacity {
				storage_bytes: 0,
				..first
			};
			if !budget.can_place(occupied(&pods, now), start) {
				if let Some(mut spare) = pooled_candidate.cloned() {
					spare.state = "draining".into();
					spare.lease_expires_at = None;
					TaskPod::objects()
						.save_with_executor(&mut **tx, &spare)
						.await
						.map_err(DbError::from)?;
				}
				return Ok(Err(PlacementWait::Budget));
			}
		}
	} else if let Some(spare) = pooled {
		let extra = size
			.storage_bytes
			.saturating_sub(spare.storage_bytes as u64);
		if occupied(&pods, now).storage_bytes.saturating_add(extra) > budget.storage_bytes {
			return Ok(Err(PlacementWait::Budget));
		}
	} else if !budget.can_place(occupied(&pods, now), first) {
		if existing_layer.is_some()
			&& let Some(mut spare) = pooled_candidate.cloned()
		{
			spare.state = "draining".into();
			spare.lease_expires_at = None;
			TaskPod::objects()
				.save_with_executor(&mut **tx, &spare)
				.await
				.map_err(DbError::from)?;
		}
		return Ok(Err(PlacementWait::Budget));
	}
	if let Some(id) = existing.and_then(|p| p.layer_id) {
		use crate::apps::execution::models::task_pods::LayerCheckpoint;
		let pending = LayerCheckpoint::objects()
			.filter(LayerCheckpoint::field_layer_id().eq(id))
			.filter(LayerCheckpoint::field_state().eq("pending".to_string()));
		let pending = match mode {
			PlacementMode::Tool { .. } => {
				pending
					.select_for_update()
					.nowait()
					.all_with_executor(&mut **tx)
					.await
			}
			PlacementMode::Maintenance => pending.limit(1).all_with_executor(&mut **tx).await,
		}
		.map_err(DbError::from)?;
		if !pending.is_empty() {
			return Ok(Err(PlacementWait::Checkpoint));
		}
	}
	let prior = existing.or(pooled);
	let resuming_released = prior.is_none() && existing_layer.is_some();
	let layer = if existing.is_some_and(|pod| pod.layer_id.is_some()) {
		existing_layer
			.take()
			.ok_or_else(|| Error::Conflict("Task Layer missing".into()))?
	} else if let Some(mut l) = existing_layer.take() {
		l.released_at = None;
		l.last_active_at = now;
		l.storage_bytes = size.storage_bytes as i64;
		storage::restoring(&mut l)?;
		TaskLayer::objects()
			.save_with_executor(&mut **tx, &l)
			.await
			.map_err(DbError::from)?;
		l
	} else {
		let version = base(store, tx, tenant, space).await?;
		let (space_ancestor_id, version, inherited, retry_notice) =
			fold::child_base(store, tx, tenant, space, task, version).await?;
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
		stint::first(store, tx, &mut l, &version, mode).await?;
		if let Some(notice) = retry_notice {
			let mut notices: Vec<String> = l
				.stint_notices
				.as_ref()
				.and_then(|notices| serde_json::from_value(notices.0.clone()).ok())
				.unwrap_or_default();
			notices.push(notice);
			l.stint_notices = Some(reinhardt::db::orm::Json(serde_json::to_value(notices)?));
		}
		TaskLayer::objects()
			.insert_with_executor(&mut **tx, &l)
			.await
			.map_err(DbError::from)?;
		l
	};
	let pod_id = if resuming_released {
		Uuid::new_v4()
	} else {
		layer.id
	};
	let mut p = prior.cloned().unwrap_or_else(|| {
		TaskPod::build()
			.id(pod_id)
			.tenant(tenant.to_owned())
			.scratch_space_id(space)
			.task_id(Some(task))
			.layer_id(Some(layer.id))
			.generation(1)
			.state("provisioning".to_string())
			.image(settings.image.clone())
			.cpu_millis(size.cpu_millis as i32)
			.memory_bytes(size.memory_bytes as i64)
			.storage_bytes(size.storage_bytes as i64)
			.start_cpu_millis(Some(start.start_cpu_millis as i32))
			.floor_cpu_millis(Some(start.floor_cpu_millis as i32))
			.start_memory_bytes(Some(start.start_memory_bytes as i64))
			.floor_memory_bytes(Some(start.floor_memory_bytes as i64))
			.reservation_cpu_millis(Some(start.start_cpu_millis as i32))
			.reservation_memory_bytes(Some(start.start_memory_bytes as i64))
			.ready_since(None)
			.placement_backoff_ms(0)
			.next_placement_at(None)
			.gone_at(None)
			.lease_expires_at(Some(now + LEASE_DURATION))
			.last_active_at(now)
			.finish()
	});
	if prior.is_none() {
		TaskPod::objects()
			.insert_with_executor(&mut **tx, &p)
			.await
			.map_err(DbError::from)?;
	} else {
		let was_pooled = p.state == "pooled";
		if matches!(p.state.as_str(), "pooled" | "stopped" | "lost") {
			if was_pooled {
				p.storage_bytes = size.storage_bytes as i64;
			} else {
				// A new incarnation asks for the resolved start reservation; a
				// claimed warm Pod keeps the requests it was created with.
				p.start_cpu_millis = Some(start.start_cpu_millis as i32);
				p.floor_cpu_millis = Some(start.floor_cpu_millis as i32);
				p.start_memory_bytes = Some(start.start_memory_bytes as i64);
				p.floor_memory_bytes = Some(start.floor_memory_bytes as i64);
				p.reservation_cpu_millis = Some(start.start_cpu_millis as i32);
				p.reservation_memory_bytes = Some(start.start_memory_bytes as i64);
			}
			p.task_id = Some(task);
			p.layer_id = Some(layer.id);
			p.state = "provisioning".to_string();
			p.ready_since = None;
			p.gone_at = None;
			p.lease_expires_at = Some(now + LEASE_DURATION);
		}
		p.last_active_at = now;
		TaskPod::objects()
			.save_with_executor(&mut **tx, &p)
			.await
			.map_err(DbError::from)?;
	}
	let version = SpaceBaseVersion::objects()
		.filter(SpaceBaseVersion::field_id().eq(layer.base_version_id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or_else(|| Error::Conflict("pinned Space Base missing".into()))?;
	waits::clear_placement_wait(tx, task).await?;
	Ok(Ok(to_binding(&p, &layer, version)?))
}

/// Fence a Pod that never finished provisioning. The caller holds the
/// Space lock. The old generation stays charged until the Runner confirms
/// retirement or its lost budget window expires.
pub(super) async fn retire_provisioning(
	tx: &mut crate::database::native::Transaction,
	space: Uuid,
	task: Uuid,
) -> Result<()> {
	if let Some(mut pod) = TaskPod::objects()
		.filter(TaskPod::field_scratch_space_id().eq(space))
		.filter(TaskPod::field_task_id().eq(Some(task)))
		.filter(TaskPod::field_state().eq("provisioning".to_owned()))
		.select_for_update()
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
	{
		end_incarnation(&mut **tx, &mut pod, "lost").await?;
	}
	Ok(())
}

pub(super) async fn end_incarnation(
	tx: &mut dyn TransactionExecutor,
	pod: &mut TaskPod,
	state: &str,
) -> Result<()> {
	end_incarnation_for(tx, pod, state, PlacementMode::Maintenance).await
}

async fn end_incarnation_for(
	tx: &mut dyn TransactionExecutor,
	pod: &mut TaskPod,
	state: &str,
	mode: PlacementMode,
) -> Result<()> {
	let now = Utc::now();
	pod.state = state.to_owned();
	pod.generation = pod
		.generation
		.checked_add(1)
		.ok_or_else(|| Error::Conflict("Pod generation exhausted".into()))?;
	pod.lease_expires_at = None;
	pod.last_active_at = now;
	if state == "stopped" {
		// A Task that ended normally is not churning.
		pod.placement_backoff_ms = 0;
		pod.next_placement_at = None;
	} else {
		// A Pod that stayed Ready long enough resets the count; otherwise the
		// next placement waits twice as long, up to five minutes (#1503 D12).
		let healthy = pod
			.ready_since
			.is_some_and(|since| now - since >= READY_RESET_WINDOW);
		if healthy {
			pod.placement_backoff_ms = 0;
			pod.next_placement_at = None;
		} else {
			pod.placement_backoff_ms = next_backoff(pod.placement_backoff_ms);
			pod.next_placement_at =
				Some(now + chrono::Duration::milliseconds(pod.placement_backoff_ms));
		}
	}
	pod.ready_since = None;
	TaskPod::objects()
		.save_with_executor(tx, pod)
		.await
		.map_err(DbError::from)?;
	if let Some(id) = pod.layer_id {
		let mut layer = mode
			.required(
				tx,
				TaskLayer::objects()
					.filter(TaskLayer::field_id().eq(id))
					.select_for_update(),
			)
			.await?
			.pop()
			.ok_or_else(|| Error::Conflict("Task Layer missing".into()))?;
		layer.task_generation = layer
			.task_generation
			.checked_add(1)
			.ok_or_else(|| Error::Conflict("Task generation exhausted".into()))?;
		TaskLayer::objects()
			.save_with_executor(tx, &layer)
			.await
			.map_err(DbError::from)?;
	}
	Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum PodEnd {
	Lost,
	Stopped,
	/// The Runner deleted a Pod that ran for five minutes without the
	/// bootstrap receipt (#1503 decision 13): the incarnation is lost and the
	/// placement backoff applies.
	#[serde(rename = "startup_failed")]
	StartupFailed,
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
	fn kind(self) -> waits::WaitKind {
		match self {
			Self::Unschedulable => waits::WaitKind::Unschedulable,
			Self::ResizeDeferred => waits::WaitKind::ResizeDeferred,
			Self::Evicted => waits::WaitKind::Evicted,
		}
	}

	fn reason(self) -> &'static str {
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

pub(crate) async fn renew(
	tx: &mut crate::database::native::Transaction,
	report: &Renewal,
	now: DateTime<Utc>,
) -> Result<bool> {
	let Some(mut p) = TaskPod::objects()
		.filter(TaskPod::field_id().eq(report.pod_id))
		.select_for_update()
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(false);
	};
	let current = report.generation == p.generation;
	let previous = report.generation.checked_add(1) == Some(p.generation)
		&& matches!(p.state.as_str(), "lost" | "stopped");
	if current && report.ended == Some(PodEnd::StartupFailed) {
		p.ready_since = None;
	}
	if report.gone {
		if current && p.lease_expires_at.is_some() {
			let state = if matches!(report.ended, Some(PodEnd::Stopped)) {
				"stopped"
			} else {
				"lost"
			};
			end_incarnation(&mut **tx, &mut p, state).await?;
		}
		if (current || previous) && p.lease_expires_at.is_none() {
			if p.gone_at.is_none() {
				p.gone_at = Some(now);
				TaskPod::objects()
					.save_with_executor(&mut **tx, &p)
					.await
					.map_err(DbError::from)?;
			}
			if let Some(task) = p.task_id {
				waits::clear_reported(tx, task).await?;
			}
		}
		return Ok(false);
	}
	if !current || p.lease_expires_at.is_none() {
		// Lease expiry can fence the incarnation before its eviction report arrives.
		if previous
			&& p.state == "lost"
			&& p.gone_at.is_none()
			&& report.capacity == Some(PodCapacityReport::Evicted)
			&& let Some(task) = p.task_id
		{
			let capacity = PodCapacityReport::Evicted;
			waits::record_reported(tx, &p.tenant, task, capacity.kind(), capacity.reason()).await?;
		}
		return Ok(false);
	}
	if let Some(reservation) = &report.reservation {
		p.reservation_cpu_millis = i32::try_from(reservation.cpu_millis).ok();
		p.reservation_memory_bytes = i64::try_from(reservation.memory_bytes).ok();
	}
	let live = p.lease_expires_at.is_some_and(|d| d > Utc::now());
	if !live || report.ended.is_some() {
		let state = if live && matches!(report.ended, Some(PodEnd::Stopped)) {
			"stopped"
		} else {
			"lost"
		};
		end_incarnation(&mut **tx, &mut p, state).await?;
		if state == "lost"
			&& let Some(task) = p.task_id
			&& let Some(capacity) = report.capacity
		{
			waits::record_reported(
				&mut *tx,
				&p.tenant,
				task,
				capacity.kind(),
				capacity.reason(),
			)
			.await?;
		}
		return Ok(false);
	}
	if report.ready && p.ready_since.is_none() {
		p.ready_since = Some(now);
	}
	if !report.ready {
		p.ready_since = None;
	}
	p.lease_expires_at = p.lease_expires_at.max(Some(now + LEASE_DURATION));
	p.state = if !report.ready {
		"provisioning"
	} else if p.task_id.is_some() {
		"running"
	} else {
		"pooled"
	}
	.into();
	TaskPod::objects()
		.save_with_executor(&mut **tx, &p)
		.await
		.map_err(DbError::from)?;
	if let Some(task) = p.task_id {
		match report.capacity {
			Some(capacity) => {
				waits::record_reported(
					&mut *tx,
					&p.tenant,
					task,
					capacity.kind(),
					capacity.reason(),
				)
				.await?;
			}
			None => waits::clear_reported(tx, task).await?,
		}
	}
	Ok(true)
}

#[derive(serde::Deserialize)]
struct RenewalBatch {
	#[serde(default)]
	warm_pool_size: u8,
	observed_at: i64,
	pods: Vec<Renewal>,
}
#[derive(Clone, Debug, Default, serde::Deserialize)]
pub(crate) struct Renewal {
	pub pod_id: Uuid,
	pub generation: i64,
	#[serde(default)]
	pub ready: bool,
	#[serde(default)]
	pub ended: Option<PodEnd>,
	/// The Pod's current pod-level requests (#1503).
	#[serde(default)]
	pub reservation: Option<RenewalReservation>,
	/// Why the node cannot take or grow the Pod (#1503); absent when it can.
	#[serde(default)]
	pub capacity: Option<PodCapacityReport>,
	/// The Runner confirmed the Pod of this (id, generation) no longer exists.
	#[serde(default)]
	pub gone: bool,
}

#[derive(Clone, Copy, Debug, serde::Deserialize)]
pub(crate) struct RenewalReservation {
	pub cpu_millis: u32,
	pub memory_bytes: u64,
}

pub(crate) async fn maintain(store: &Store) -> Result<()> {
	use aidash_application::{
		ports::capabilities::runner::RunnerTransport,
		tenancy::{DeploymentScopeReason, TenancyScope},
	};
	let scope = TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
	let now = Utc::now();
	let mut tx = store.pool.begin(&scope).await?;
	// Placement, expansion and warm-pool reconciliation take the Space lock before
	// any Pod row. Take the same locks first, in one order, then lock the rows in
	// id order; the filter is evaluated again under the locks.
	let due = TaskPod::objects()
		.filter(TaskPod::field_lease_expires_at().lte(Some(now)))
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?;
	let locked = lock_pod_spaces(&mut *tx, &due).await?;
	if !locked.is_empty() {
		let expired = TaskPod::objects()
			.filter(TaskPod::field_id().is_in(locked.into_iter().collect::<Vec<_>>()))
			.filter(TaskPod::field_lease_expires_at().lte(Some(now)))
			.order_by(&["id"])
			.select_for_update()
			.all_with_executor(&mut *tx)
			.await
			.map_err(DbError::from)?;
		for mut pod in expired {
			end_incarnation(&mut *tx, &mut pod, "lost").await?;
		}
	}
	tx.commit().await?;
	let reply = crate::bootstrap::operation_runner(store)?
		.request("GET", "/v3/task-pods/leases", None)
		.await?;
	let mut batch: RenewalBatch = serde_json::from_value(reply)?;
	let Some(at) = DateTime::<Utc>::from_timestamp(batch.observed_at, 0) else {
		return Ok(());
	};
	if at > Utc::now() + chrono::Duration::seconds(1) || at + LEASE_DURATION <= Utc::now() {
		return Ok(());
	}
	let mut tx = store.pool.begin(&scope).await?;
	// `renew` locks one Pod row per report entry. Hold the Space locks of all of
	// them first so a concurrent placement holding a Space cannot wait on a row
	// this transaction holds while this transaction waits on a row it holds.
	let reported = TaskPod::objects()
		.filter(TaskPod::field_id().is_in(batch.pods.iter().map(|p| p.pod_id).collect::<Vec<_>>()))
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?;
	let locked = lock_pod_spaces(&mut *tx, &reported).await?;
	batch.pods.sort_by_key(|p| p.pod_id);
	let mut confirmed = Vec::new();
	let mut retire = Vec::new();
	for row in &batch.pods {
		if locked.contains(&row.pod_id) && renew(&mut tx, row, at).await? {
			confirmed.push(serde_json::json!({"pod_id":row.pod_id,"generation":row.generation}));
		} else if !row.gone
			&& row.ended.is_none()
			&& reported.iter().any(|pod| {
				pod.id == row.pod_id && pod.task_id.is_some() && pod.generation > row.generation
			}) {
			// Replay the fence on each live report, even after the Work Queue
			// consumed its return marker or a confirmation was lost.
			retire.push(serde_json::json!({"pod_id":row.pod_id,"generation":row.generation}));
		}
	}
	tx.commit().await?;
	// Never hold a Pod from a busy Space while acquiring other Space locks.
	for row in &batch.pods {
		if !locked.contains(&row.pod_id)
			&& reported
				.iter()
				.any(|pod| pod.id == row.pod_id && pod.generation == row.generation)
			&& renew_while_busy(store, &scope, row, at).await?
		{
			confirmed.push(serde_json::json!({"pod_id":row.pod_id,"generation":row.generation}));
		}
	}
	if !confirmed.is_empty() || !retire.is_empty() {
		crate::bootstrap::operation_runner(store)?
			.request(
				"POST",
				"/v3/task-pods/leases/confirm",
				Some(&serde_json::json!({
					"expires_at": (at + LEASE_DURATION).timestamp(),
					"pods": confirmed,
					"retire": retire,
				})),
			)
			.await?;
	}
	Ok(())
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
}

/// A Space Base segment the Runner accepted counts as a Runner observation
/// (ADR 0195): extend the live lease of each Task Pod still provisioning for the
/// Space. A lapsed lease is never revived, because `maintain()` may already have
/// ended that incarnation.
async fn extend_staging(store: &Store, space: Uuid) -> Result<()> {
	use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
	let mut tx = store
		.control_pool
		.begin(&TenancyScope::Deployment(
			DeploymentScopeReason::CapabilityMaintenance,
		))
		.await?;
	let now = Utc::now();
	let pods = TaskPod::objects()
		.filter(TaskPod::field_scratch_space_id().eq(space))
		.filter(TaskPod::field_state().eq("provisioning".to_owned()))
		.filter(TaskPod::field_task_id().is_not_null())
		.select_for_update()
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?;
	for mut pod in pods {
		let Some(lease) = pod.lease_expires_at.filter(|lease| *lease > now) else {
			continue;
		};
		let extended = now + LEASE_DURATION;
		if extended > lease {
			pod.lease_expires_at = Some(extended);
			TaskPod::objects()
				.save_with_executor(&mut *tx, &pod)
				.await
				.map_err(DbError::from)?;
		}
	}
	tx.commit().await?;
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
		placements.push(pinned_placement(&mut *tx, &pod).await?);
	}
	tx.commit().await?;
	Ok(placements)
}

pub(super) async fn pinned_placement(
	tx: &mut dyn TransactionExecutor,
	pod: &TaskPod,
) -> Result<TaskPlacement> {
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
	to_binding(pod, &layer, version)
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
	pinned_placement(tx, &pod).await
}

mod bases;
pub(crate) mod cleanup;
pub(crate) mod cluster;
pub(crate) mod fold;
pub(crate) mod inspection;
mod preservation;
mod snapshot;
pub(crate) mod stint;
pub(crate) mod unsaved;
pub(crate) mod view;
pub(crate) mod wait_release;
pub(crate) mod waits;

pub(crate) mod checkpoints;

#[cfg(test)]
mod tests;

/// Reserve expansion under the same Space lock as new claims; the kubelet patch is idempotent.
pub(crate) async fn expand(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	space: Uuid,
	task: Uuid,
	bytes: u64,
	limit: u64,
) -> Result<()> {
	lock_space(tx, tenant, space).await?;
	let pods = TaskPod::objects()
		.filter(TaskPod::field_scratch_space_id().eq(space))
		.select_for_update()
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?;
	let mut pod = pods
		.iter()
		.find(|p| p.task_id == Some(task))
		.cloned()
		.ok_or_else(|| Error::NotFound("Task Pod".into()))?;
	let current = pod.storage_bytes as u64;
	if bytes < current {
		return Err(Error::Invalid(
			"Task Layer expansion cannot shrink a PVC".into(),
		));
	}
	let total = occupied(&pods, Utc::now())
		.storage_bytes
		.checked_add(bytes - current);
	if total.is_none_or(|n| n > limit) {
		return Err(Error::QueueLimit);
	}
	let id = pod.layer_id.ok_or(Error::Forbidden)?;
	let mut layer = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(id))
		.select_for_update()
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?
		.pop()
		.ok_or(Error::Forbidden)?;
	if bytes > layer.storage_ceiling_bytes.unwrap_or(layer.storage_bytes) as u64 {
		return Err(Error::Invalid(
			"Task Layer expansion exceeds the recorded storage ceiling".into(),
		));
	}
	if bytes == current {
		return Ok(());
	}
	if layer.pending_bytes.is_some() {
		return Err(Error::Conflict(
			"Task Layer expansion already pending".into(),
		));
	}
	if pod.tenant != tenant || layer.tenant != tenant || layer.task_id != task {
		return Err(Error::Forbidden);
	}
	storage::reconcile::reserve_operator(tx, &pod, &mut layer, bytes).await?;
	pod.storage_bytes =
		i64::try_from(bytes).map_err(|_| Error::Invalid("Task Layer size overflow".into()))?;
	layer.storage_bytes = pod.storage_bytes;
	TaskLayer::objects()
		.save_with_executor(tx, &layer)
		.await
		.map_err(DbError::from)?;
	TaskPod::objects()
		.save_with_executor(tx, &pod)
		.await
		.map_err(DbError::from)?;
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
		lock_space(&mut *tx, tenant, space).await?;
		let tasks = Query::select()
			.column("id")
			.from("tasks")
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.to_owned();
		let owned = crate::database::native::query_scalar::<Uuid>(
			&Query::select()
				.column("task_id")
				.from("execution_task_layers")
				.and_where(Expr::col("scratch_space_id").eq(Expr::value(space)))
				.and_where(Expr::col("task_id").in_subquery(tasks))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut *tx)
		.await?;
		for task in owned {
			inspection::purge(store, &mut *tx, tenant, space, task, false).await?;
		}
		tx.commit().await?;
	}
	bases::remove_thread(store, tenant, space, thread).await?;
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
			continue;
		}
		let mut tx = store
			.control_pool
			.begin(&TenancyScope::tenant(tenant)?)
			.await?;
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
		let writer = bound_runner(store, tenant, binding).await?;
		aidash_application::capabilities::pod::try_ensure_staged(&writer, &settings)
			.await
			.map_err(external)?;
		writer
			.wipe_thread_layer(&settings, thread, ticket)
			.await
			.map_err(external)?;
	}
	Ok(())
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
	lock_space(&mut **tx, tenant, space).await?;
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
	for table in ["execution_task_layers", "execution_space_base_versions"] {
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

async fn current_deadline(store: &Store, placement: &TaskPlacement, cleanup: bool) -> Result<i64> {
	let fence = placement.fence;
	use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
	use reinhardt::query::{
		Expr, ExprTrait as _, JoinType, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let scope = TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
	let mut tx = store.control_pool.begin(&scope).await?;
	let deadline = crate::database::native::query_scalar::<Option<DateTime<Utc>>>(
		&Query::select()
			.column(("execution_task_pods", "lease_expires_at"))
			.from("execution_task_pods")
			.join(
				JoinType::InnerJoin,
				"execution_task_layers",
				Expr::col(("execution_task_pods", "layer_id"))
					.equals(("execution_task_layers", "id")),
			)
			.and_where(
				Expr::col(("execution_task_pods", "scratch_space_id"))
					.eq(Expr::value(placement.scratch_space_id)),
			)
			.and_where(
				Expr::col(("execution_task_layers", "id")).eq(Expr::value(placement.layer_id)),
			)
			.and_where(
				Expr::col(("execution_task_layers", "scratch_space_id"))
					.eq(Expr::value(placement.scratch_space_id)),
			)
			.and_where(Expr::col(("execution_task_pods", "task_id")).eq(Expr::value(fence.task_id)))
			.and_where(Expr::col(("execution_task_pods", "id")).eq(Expr::value(fence.pod_id)))
			.and_where(
				Expr::col(("execution_task_pods", "generation"))
					.eq(fence.pod_generation.get() as i64),
			)
			.and_where(
				Expr::col(("execution_task_layers", "task_id")).eq(Expr::value(fence.task_id)),
			)
			.and_where(
				Expr::col(("execution_task_layers", "task_generation"))
					.eq(fence.task_generation.get() as i64),
			)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	tx.commit().await?;
	let now = Utc::now();
	let deadline = deadline
		.ok_or_else(|| Error::Conflict("stale Task Pod generation".into()))?
		.or_else(|| cleanup.then_some(now + LEASE_DURATION))
		.ok_or_else(|| Error::Conflict("Task Pod lease is inactive".into()))?;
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
		.pruned_generation(None)
		.prune_retry_at(None)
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
		.volume_status(None)
		.preservation_blocked(None)
		.released_at(None)
		.retake_attempts(None)
		.retake_at(None)
		.unsaved_at(None)
		.discarded_at(None)
		.discarded_by(None)
		.finish()
}
