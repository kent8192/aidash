//! Why a Task waits for room for its Task Pod, and for how long (#1384
//! decisions 10 and 11, #1503).
use super::super::super::models::task_pods::{TaskLayer, TaskPod};
use crate::{
	Result,
	database::{
		lock_order::{self, LockKey, LockMode, LockResource, NonBlocking},
		native::Transaction,
	},
	store::Store,
};
use aidash_application::{
	ports::capabilities::execution_pod::ExecutionPodSettings,
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::scratch::{
	execution_pod::PodCapacity,
	lifecycle::{CheckpointState, LayerState, MaterializationState},
};
use chrono::{DateTime, Utc};
use reinhardt::{
	core::exception::Error as DbError,
	db::{backends::TransactionExecutor, orm::Model},
	query::{
		Alias, Expr, ExprTrait as _, OnConflict, PostgresQueryBuilder, Query,
		QueryStatementBuilder as _,
	},
};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

/// Holders named in a reason; the rest are counted.
const NAMED_HOLDERS: usize = 10;

/// Why a Task waits for room for its Task Pod. The kind keeps a stronger
/// reason from being overwritten by a later, weaker placement attempt (#1503).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaitKind {
	/// The Space's own budget is full.
	Budget,
	/// The Task is waiting for its own checkpoint before reusing the Pod.
	Checkpoint,
	/// The cluster could not provision the Task Layer's volume.
	Cluster,
	/// The scheduler reports the Pod Unschedulable.
	Unschedulable,
	/// The node deferred a request resize.
	ResizeDeferred,
	/// The Pod was evicted or OOM-killed; it is not recreated until this clears.
	Evicted,
	/// The Task's Pods keep ending early; the next placement waits (#1503 D12).
	Backoff,
	/// A Work Queue item waited out the deadline and goes back to its queue.
	Returned,
	/// Task Layer writes are held while node pressure clears or a ceiling is hit.
	Storage,
}

impl WaitKind {
	pub(super) const fn as_str(self) -> &'static str {
		match self {
			Self::Budget => "budget",
			Self::Checkpoint => "checkpoint",
			Self::Cluster => "cluster",
			Self::Unschedulable => "unschedulable",
			Self::ResizeDeferred => "resize_deferred",
			Self::Evicted => "evicted",
			Self::Backoff => "backoff",
			Self::Returned => "returned",
			Self::Storage => "storage",
		}
	}

	/// The capacity deadline governs only shortages. A Task waiting for its
	/// own checkpoint, or its Checkpoint Tree, waits on progress instead
	/// (ADR 0255 §3c).
	const fn shortage(self) -> bool {
		!matches!(self, Self::Checkpoint)
	}

	fn parse(value: &str) -> Self {
		match value {
			"cluster" => Self::Cluster,
			"checkpoint" => Self::Checkpoint,
			"unschedulable" => Self::Unschedulable,
			"resize_deferred" => Self::ResizeDeferred,
			"evicted" => Self::Evicted,
			"backoff" => Self::Backoff,
			"returned" => Self::Returned,
			"storage" => Self::Storage,
			_ => Self::Budget,
		}
	}

	/// A later placement attempt must not replace this reason: it already says
	/// why the Task cannot be placed or write.
	fn holds(self) -> bool {
		!matches!(
			self,
			Self::Budget | Self::Cluster | Self::Checkpoint | Self::Backoff
		)
	}
}

/// These rows keep retry state without requesting resource reclamation,
/// Work Queue throttling or an unresolved capacity notice.
pub(crate) const NON_PRESSURE_WAITS: [&str; 3] = [
	WaitKind::Returned.as_str(),
	WaitKind::Backoff.as_str(),
	WaitKind::Checkpoint.as_str(),
];

/// A Task that is waiting for room for its Task Pod.
pub(crate) struct CapacityWait {
	pub since: DateTime<Utc>,
	pub reason: String,
}

struct StoredWait {
	kind: WaitKind,
	reason: String,
	since: DateTime<Utc>,
}

/// A wait keeps its start while a shortage follows a shortage; a change
/// between a shortage and a checkpoint wait starts the clock afresh.
fn kept_since(existing: Option<&StoredWait>, kind: WaitKind, now: DateTime<Utc>) -> DateTime<Utc> {
	existing
		.filter(|wait| wait.kind.shortage() == kind.shortage())
		.map_or(now, |wait| wait.since)
}

pub(super) fn gib(bytes: u64) -> String {
	let tenths = bytes.saturating_mul(10) / (1 << 30);
	format!("{}.{} GiB", tenths / 10, tenths % 10)
}

async fn current(tx: &mut Transaction, task: Uuid) -> Result<Option<StoredWait>> {
	let row = crate::database::native::query(
		&Query::select()
			.columns(["kind", "reason", "since"].map(Alias::new))
			.from("execution_task_capacity_waits")
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut **tx)
	.await?;
	let Some(row) = row else {
		return Ok(None);
	};
	let kind: String = row.try_get("kind")?;
	Ok(Some(StoredWait {
		kind: WaitKind::parse(&kind),
		reason: row.try_get("reason")?,
		since: row.try_get("since")?,
	}))
}

/// Write the wait; every caller computes `since` with `kept_since` or carries
/// one it read. The checkpoint an earlier wait pinned stays: a shortage that
/// comes between does not send the Task to a newer one (ADR 0255 §2c).
async fn upsert(
	tx: &mut Transaction,
	tenant: &str,
	task: Uuid,
	since: DateTime<Utc>,
	kind: WaitKind,
	reason: &str,
) -> Result<()> {
	write(tx, tenant, task, since, kind, reason, None).await
}

/// `pin` replaces the pinned checkpoint, with none when it holds `None`.
async fn write(
	tx: &mut Transaction,
	tenant: &str,
	task: Uuid,
	since: DateTime<Utc>,
	kind: WaitKind,
	reason: &str,
	pin: Option<Option<Uuid>>,
) -> Result<()> {
	let mut changed = vec!["since", "reason", "kind"];
	if pin.is_some() {
		changed.push("checkpoint_id");
	}
	crate::database::native::query(
		&Query::insert()
			.into_table(Alias::new("execution_task_capacity_waits"))
			.columns(
				[
					"task_id",
					"tenant",
					"since",
					"reason",
					"kind",
					"checkpoint_id",
				]
				.map(Alias::new),
			)
			.values_panic([
				Expr::value(task),
				Expr::value(tenant.to_owned()),
				Expr::value(since),
				Expr::value(reason.to_owned()),
				Expr::value(kind.as_str().to_owned()),
				Expr::value(pin.flatten()),
			])
			.on_conflict(
				OnConflict::columns(["task_id"])
					.update_columns(changed)
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	Ok(())
}

/// The layers a person may discard to free room: unsaved ones, and missing
/// volumes whose copies are being recovered, with why (#1710).
async fn unsaved_layers(tx: &mut Transaction, space: Uuid) -> Result<Discardable> {
	Ok(TaskLayer::objects()
		.filter(TaskLayer::field_scratch_space_id().eq(space))
		.filter(TaskLayer::field_state().is_in([
			LayerState::Unsaved.as_str(),
			LayerState::Recovering.as_str(),
		]))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.into_iter()
		.filter(super::unsaved::discardable)
		.map(|layer| {
			let why = (layer.state == LayerState::Recovering.as_str())
				.then(|| "its volume is missing and its saved copies are being checked".to_owned());
			(layer.id, why)
		})
		.collect())
}

/// Discardable layers; a blocked preservation carries its reason.
type Discardable = HashMap<Uuid, Option<String>>;

/// Say what keeps `task` from being placed, naming what holds the room, and
/// record when it began to wait. The first wait sets `since`; later ones keep
/// it and refresh the reason. Run in the transaction whose placement failed,
/// which holds the Space lock.
pub(crate) async fn record(
	tx: &mut Transaction,
	tenant: &str,
	space: Uuid,
	task: Uuid,
	settings: &ExecutionPodSettings,
	cluster: Option<String>,
	kind: WaitKind,
) -> Result<CapacityWait> {
	record_with_live(
		tx,
		tenant,
		space,
		task,
		settings,
		cluster,
		kind,
		&HashSet::new(),
	)
	.await
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_with_live(
	tx: &mut Transaction,
	tenant: &str,
	space: Uuid,
	task: Uuid,
	settings: &ExecutionPodSettings,
	cluster: Option<String>,
	kind: WaitKind,
	live_blocked: &HashSet<Uuid>,
) -> Result<CapacityWait> {
	let existing = current(tx, task).await?;
	if let Some(existing) = existing.as_ref().filter(|wait| wait.kind.holds()) {
		return Ok(CapacityWait {
			since: existing.since,
			reason: existing.reason.clone(),
		});
	}
	if kind == WaitKind::Checkpoint {
		return record_checkpoint(tx, tenant, task, None).await;
	}
	let now = Utc::now();
	let pods = TaskPod::objects()
		.filter(TaskPod::field_scratch_space_id().eq(space))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?;
	let reason = match cluster {
		Some(reason) => {
			let named = named_holders(&pods, task);
			let details = details(tx, &named).await?;
			let unsaved = unsaved_layers(tx, space).await?;
			let (held, hint) = summarize_holders(&pods, task, &details, &unsaved, live_blocked);
			if held.is_empty() {
				reason
			} else {
				format!(
					"{} Held by: {}.{}",
					reason.trim_end(),
					held.join(", "),
					hint
				)
			}
		}
		None => {
			if let Some(wait) = existing
				.as_ref()
				.filter(|wait| wait.kind == WaitKind::Backoff)
				&& pods.iter().any(|pod| {
					pod.task_id == Some(task) && pod.next_placement_at.is_some_and(|at| at > now)
				}) {
				return Ok(CapacityWait {
					since: wait.since,
					reason: wait.reason.clone(),
				});
			}
			let named = named_holders(&pods, task);
			let details = details(tx, &named).await?;
			let unsaved = unsaved_layers(tx, space).await?;
			describe_with_live(&pods, task, settings, &details, &unsaved, live_blocked)
		}
	};
	let since = kept_since(existing.as_ref(), kind, now);
	upsert(tx, tenant, task, since, kind, &reason).await?;
	Ok(CapacityWait { since, reason })
}

/// Record that `task` waits for a checkpoint: the one it pinned, when it
/// asked for a copy, or its own Layer's save. Run in the placement
/// transaction, which holds the Space lock.
pub(crate) async fn record_checkpoint(
	tx: &mut Transaction,
	tenant: &str,
	task: Uuid,
	checkpoint: Option<Uuid>,
) -> Result<CapacityWait> {
	let existing = current(tx, task).await?;
	if let Some(existing) = existing.as_ref().filter(|wait| wait.kind.holds()) {
		return Ok(CapacityWait {
			since: existing.since,
			reason: existing.reason.clone(),
		});
	}
	let since = kept_since(existing.as_ref(), WaitKind::Checkpoint, Utc::now());
	let reason =
		"The Task's Pod cannot be placed until its Task Layer checkpoint is saved.".to_owned();
	write(
		tx,
		tenant,
		task,
		since,
		WaitKind::Checkpoint,
		&reason,
		Some(checkpoint),
	)
	.await?;
	Ok(CapacityWait { since, reason })
}

/// The checkpoint `task` pinned on its first checkpoint wait, if any, whatever
/// it waits for now. Inheritance stays on it while it is still saved or being
/// captured, so a parent that keeps saving newer checkpoints cannot starve the
/// waiter (ADR 0255 §2c). The pin goes with the wait, once the Task is placed.
pub(crate) async fn pinned_checkpoint(tx: &mut Transaction, task: Uuid) -> Result<Option<Uuid>> {
	Ok(crate::database::native::query_scalar::<Option<Uuid>>(
		&Query::select()
			.column("checkpoint_id")
			.from("execution_task_capacity_waits")
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?
	.flatten())
}

/// Whether the checkpoint `task` pinned is still on its way: its capture is
/// outstanding, or it is saved and its Checkpoint Tree is being built. Such a
/// wait ends on progress, not on the capacity deadline (ADR 0255 §3c); an
/// unpinned one, or one whose checkpoint stopped, keeps the deadline.
pub(crate) async fn checkpoint_progressing(tx: &mut Transaction, task: Uuid) -> Result<bool> {
	let progressing = crate::database::native::query_scalar::<i32>(
		&Query::select()
			.expr(Expr::value(1))
			.from("execution_task_capacity_waits")
			.inner_join(
				"execution_layer_checkpoints",
				Expr::col(("execution_layer_checkpoints", "id"))
					.equals(("execution_task_capacity_waits", "checkpoint_id")),
			)
			.and_where(
				Expr::col(("execution_task_capacity_waits", "task_id")).eq(Expr::value(task)),
			)
			.and_where(
				Expr::col(("execution_task_capacity_waits", "kind"))
					.eq(WaitKind::Checkpoint.as_str()),
			)
			.cond_where(
				reinhardt::query::Condition::any()
					.add(
						Expr::col(("execution_layer_checkpoints", "state"))
							.eq(CheckpointState::Pending.as_str())
							.and(Expr::col(("execution_layer_checkpoints", "requested")).eq(true)),
					)
					.add(
						Expr::col(("execution_layer_checkpoints", "state"))
							.eq(CheckpointState::Saved.as_str())
							.and(
								Expr::col(("execution_layer_checkpoints", "materialization_state"))
									.eq(MaterializationState::Pending.as_str()),
							),
					),
			)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	Ok(progressing.is_some())
}

/// Let every Task that waits for `checkpoint` try its placement again now
/// instead of after its backoff (ADR 0255 §3c). Called once the checkpoint's
/// tree is ready or failed for good. A Run that is recording its retry at this
/// moment, or a crash before this commits, costs only the rest of that backoff:
/// the retry stored with the Run still comes.
pub(super) async fn retry_checkpoint_waiters(
	outside: &mut aidash_application::OutsideTx,
	store: &Store,
	checkpoint: Uuid,
) -> Result<()> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
	let mut tx = store.control_pool.begin_with(outside, &scope).await?;
	let runs = lock_order::queries::query_all(
		&mut **tx,
		LockResource::TaskExecutions,
		vec![LockKey::All],
		LockMode::NoKeyUpdate,
		Some(NonBlocking::SkipLocked),
		Query::select()
			.column(("task_executions", "id"))
			.from("task_executions")
			.inner_join(
				"execution_task_capacity_waits",
				Expr::col(("execution_task_capacity_waits", "task_id"))
					.equals(("task_executions", "task_id")),
			)
			.and_where(
				Expr::col(("execution_task_capacity_waits", "checkpoint_id"))
					.eq(Expr::value(checkpoint)),
			)
			.and_where(
				Expr::col(("execution_task_capacity_waits", "kind"))
					.eq(WaitKind::Checkpoint.as_str()),
			)
			.and_where(Expr::col(("task_executions", "lease_owner")).is_null())
			.and_where(Expr::cust(
				"(task_executions.pending #>> '{recovery,retry,at}')::timestamptz > clock_timestamp()",
			))
			.to_owned(),
		Some(&["task_executions"]),
		Some("id"),
	)
	.await?
	.into_iter()
	.map(|row| row.try_get::<Uuid>("id"))
	.collect::<Result<Vec<_>>>()?;
	if !runs.is_empty() {
		lock_order::execute_update_for_mode(
			&mut **tx,
			LockResource::TaskExecutions,
			runs.iter().copied().map(LockKey::Uuid).collect(),
			LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value_expr(
						Alias::new("pending"),
						Expr::cust(
							"jsonb_set(pending, '{recovery,retry,at}', to_jsonb(clock_timestamp()))",
						),
					)
					.and_where(Expr::col("id").is_in(runs.iter().copied().map(Expr::value)));
			},
		)
		.await?;
	}
	tx.commit().await
}

fn preserves_existing_on_report(existing: WaitKind, incoming: WaitKind) -> bool {
	matches!(existing, WaitKind::Evicted | WaitKind::Returned)
		|| (existing == WaitKind::Backoff && incoming == WaitKind::Backoff)
		|| (existing == WaitKind::Storage
			&& !matches!(incoming, WaitKind::Evicted | WaitKind::Returned))
}

fn kind_blocks_placement(kind: WaitKind, has_live_pod: bool) -> bool {
	match kind {
		WaitKind::Evicted | WaitKind::Returned => true,
		WaitKind::Unschedulable | WaitKind::ResizeDeferred => has_live_pod,
		_ => false,
	}
}

/// A Pending Pod can reach the scheduler before storage capacity is published.
/// Name reservations in this Space without attributing the node's refusal to
/// any particular holder or loading each holder's history on every heartbeat.
pub(super) async fn record_pod_capacity(
	tx: &mut Transaction,
	tenant: &str,
	space: Uuid,
	task: Uuid,
	report: super::PodCapacityReport,
) -> Result<()> {
	let mut reason = report.reason().to_owned();
	if matches!(report, super::PodCapacityReport::Unschedulable) {
		let pods = TaskPod::objects()
			.filter(TaskPod::field_scratch_space_id().eq(space))
			.all_with_executor(&mut **tx)
			.await
			.map_err(DbError::from)?;
		let (held, _) = summarize_holders(
			&pods,
			task,
			&HashMap::new(),
			&HashMap::new(),
			&HashSet::new(),
		);
		if !held.is_empty() {
			reason.push_str(&format!(
				" Storage held in this Space by: {}.",
				held.join(", ")
			));
		}
	}
	record_reported(tx, tenant, task, report.kind(), &reason).await
}

/// Record a reason the node itself reported, or the placement backoff
/// (#1503 decisions 9, 10 and 12). A later, weaker placement attempt keeps it.
pub(crate) async fn record_reported(
	tx: &mut Transaction,
	tenant: &str,
	task: Uuid,
	kind: WaitKind,
	reason: &str,
) -> Result<()> {
	let now = Utc::now();
	let existing = current(tx, task).await?;
	if existing
		.as_ref()
		.is_some_and(|wait| preserves_existing_on_report(wait.kind, kind))
	{
		return Ok(());
	}
	let since = kept_since(existing.as_ref(), kind, now);
	upsert(tx, tenant, task, since, kind, reason).await
}

/// Record or refresh a Task Layer storage write hold wait for `task`.
///
/// Preserves the start of the capacity wait it refreshes or replaces so
/// work queues and notices keep the full wait duration, and never overwrites
/// `WaitKind::Returned`.
pub(crate) async fn record_storage(
	tx: &mut Transaction,
	tenant: &str,
	task: Uuid,
	reason: &str,
) -> Result<CapacityWait> {
	let now = Utc::now();
	let existing = current(tx, task).await?;
	if let Some(returned) = existing
		.as_ref()
		.filter(|wait| wait.kind == WaitKind::Returned)
	{
		return Ok(CapacityWait {
			since: returned.since,
			reason: returned.reason.clone(),
		});
	}
	// A Storage hold keeps its start; so does any capacity wait it replaces,
	// as it always has.
	let since = kept_since(existing.as_ref(), WaitKind::Storage, now);
	upsert(tx, tenant, task, since, WaitKind::Storage, reason).await?;
	Ok(CapacityWait {
		since,
		reason: reason.to_owned(),
	})
}

/// Clear a Task Layer storage write hold wait for `task` when writes resume.
///
/// Leaves non-storage waits untouched.
pub(crate) async fn clear_storage(tx: &mut Transaction, task: Uuid) -> Result<()> {
	clear_kinds(tx, task, [WaitKind::Storage]).await
}

/// Return the active Task Layer storage write hold wait for `task`, if any.
pub(crate) async fn storage_wait(tx: &mut Transaction, task: Uuid) -> Result<Option<CapacityWait>> {
	Ok(current(tx, task)
		.await?
		.filter(|wait| wait.kind == WaitKind::Storage)
		.map(|wait| CapacityWait {
			since: wait.since,
			reason: wait.reason,
		}))
}

/// The wait ends once the Task is placed.
pub(crate) async fn clear(tx: &mut Transaction, task: Uuid) -> Result<()> {
	crate::database::native::query(
		&Query::delete()
			.from_table(Alias::new("execution_task_capacity_waits"))
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	Ok(())
}

/// A healthy renewal or a confirmed absence clears the Runner's wait.
pub(super) async fn has_reported(tx: &mut Transaction, task: Uuid) -> Result<bool> {
	Ok(current(tx, task).await?.is_some_and(|wait| {
		matches!(
			wait.kind,
			WaitKind::Unschedulable | WaitKind::ResizeDeferred | WaitKind::Evicted
		)
	}))
}

pub(super) async fn clear_reported(tx: &mut dyn TransactionExecutor, task: Uuid) -> Result<()> {
	clear_kinds(
		tx,
		task,
		[
			WaitKind::Unschedulable,
			WaitKind::ResizeDeferred,
			WaitKind::Evicted,
		],
	)
	.await
}

pub(crate) async fn clear_placement_wait(tx: &mut Transaction, task: Uuid) -> Result<()> {
	clear_kinds(
		tx,
		task,
		[
			WaitKind::Budget,
			WaitKind::Cluster,
			WaitKind::Checkpoint,
			WaitKind::Backoff,
		],
	)
	.await
}

async fn clear_kinds(
	tx: &mut dyn TransactionExecutor,
	task: Uuid,
	kinds: impl IntoIterator<Item = WaitKind>,
) -> Result<()> {
	crate::database::native::query(
		&Query::delete()
			.from_table(Alias::new("execution_task_capacity_waits"))
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.and_where(Expr::col("kind").is_in(kinds.into_iter().map(WaitKind::as_str)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}

/// A Work Queue item waited out the deadline: its Task is released to the
/// queue, and the completion that follows takes this marker (#1503 D11).
pub(crate) async fn mark_returned(
	tx: &mut Transaction,
	tenant: &str,
	task: Uuid,
	item: Uuid,
	wait: &CapacityWait,
) -> Result<()> {
	upsert(
		tx,
		tenant,
		task,
		wait.since,
		WaitKind::Returned,
		&wait.reason,
	)
	.await?;
	if item != task {
		upsert(
			tx,
			tenant,
			item,
			wait.since,
			WaitKind::Returned,
			&wait.reason,
		)
		.await?;
	}
	Ok(())
}

pub(crate) async fn returned_reason(tx: &mut Transaction, task: Uuid) -> Result<Option<String>> {
	Ok(current(tx, task)
		.await?
		.filter(|wait| wait.kind == WaitKind::Returned)
		.map(|wait| wait.reason))
}

/// Take the marker a returned Work Queue item left for its completion.
pub(crate) async fn take_returned(tx: &mut Transaction, task: Uuid) -> Result<bool> {
	let taken: Option<Uuid> = crate::database::native::query_scalar(
		&Query::delete()
			.from_table(Alias::new("execution_task_capacity_waits"))
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.and_where(Expr::col("kind").eq(WaitKind::Returned.as_str().to_owned()))
			.returning([Alias::new("task_id")])
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	Ok(taken.is_some())
}

/// Keep a pending command in its prepared retry loop while its Pod waits
/// for capacity. Commands already started keep using the existing lease.
pub(super) async fn blocks_placement(
	tx: &mut Transaction,
	task: Uuid,
	has_live_pod: bool,
	mode: super::PlacementMode,
) -> Result<bool> {
	let mut query = Query::select();
	query
		.column("kind")
		.from("execution_task_capacity_waits")
		.and_where(Expr::col("task_id").eq(Expr::value(task)));
	let kind: Option<String> = if matches!(mode, super::PlacementMode::Tool { .. }) {
		lock_order::scalar_optional(
			&mut **tx,
			LockResource::ExecutionTaskCapacityWaits,
			vec![LockKey::Uuid(task)],
			LockMode::Update,
			Some(NonBlocking::Nowait),
			query,
		)
		.await?
	} else {
		crate::database::native::query_scalar::<String>(&query.to_string(PostgresQueryBuilder))
			.scalar_optional(&mut **tx)
			.await?
	};
	Ok(kind.is_some_and(|kind| kind_blocks_placement(WaitKind::parse(&kind), has_live_pod)))
}

/// What a Task holding room is doing, for the reason a waiting Task reads.
pub(super) struct Detail {
	status: String,
	/// The Task's Card, which the reason links.
	thread: Uuid,
	/// The Run's control or phase and when it last changed.
	run: Option<(String, DateTime<Utc>)>,
}

/// The Tasks whose holders a reason names, largest first.
fn named_holders(pods: &[TaskPod], task: Uuid) -> Vec<Uuid> {
	let mut holders: Vec<&TaskPod> = pods
		.iter()
		.filter(|pod| pod.storage_bytes > 0 && pod.task_id.is_some_and(|id| id != task))
		.collect();
	holders.sort_by_key(|pod| std::cmp::Reverse(pod.storage_bytes));
	holders
		.into_iter()
		.filter_map(|pod| pod.task_id)
		.take(NAMED_HOLDERS)
		.collect()
}

async fn details(tx: &mut Transaction, tasks: &[Uuid]) -> Result<HashMap<Uuid, Detail>> {
	let mut found = HashMap::new();
	for &id in tasks {
		let Some(task) = crate::database::native::query(
			&Query::select()
				.columns(["status", "thread_id"])
				.from("tasks")
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **tx)
		.await?
		else {
			continue;
		};
		let status: String = task.try_get("status")?;
		let thread: Uuid = task.try_get("thread_id")?;
		let run = crate::database::native::query(
			&Query::select()
				.columns(["phase", "control", "updated_at"])
				.from("task_executions")
				.and_where(Expr::col("task_id").eq(Expr::value(id)))
				.order_by("created_at", reinhardt::query::Order::Desc)
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **tx)
		.await?
		.map(|row| {
			let phase: String = row.try_get("phase")?;
			let control: String = row.try_get("control")?;
			let since: DateTime<Utc> = row.try_get("updated_at")?;
			Ok::<_, crate::Error>((if control == "ACTIVE" { phase } else { control }, since))
		})
		.transpose()?;
		found.insert(
			id,
			Detail {
				status,
				thread,
				run,
			},
		);
	}
	Ok(found)
}

fn lower(state: &str) -> String {
	state.to_lowercase().replace('_', " ")
}

fn summarize_holders(
	pods: &[TaskPod],
	task: Uuid,
	details: &HashMap<Uuid, Detail>,
	unsaved: &Discardable,
	live_blocked: &HashSet<Uuid>,
) -> (Vec<String>, &'static str) {
	let mut holders = Vec::new();
	for pod in pods {
		if pod.storage_bytes > 0 && pod.task_id != Some(task) {
			holders.push((
				pod.storage_bytes as u64,
				match pod.task_id {
					Some(id) => {
						let size = gib(pod.storage_bytes as u64);
						let short_id = id.to_string()[..8].to_owned();
						// The product's Card link: the collaboration page of the Task's Thread.
						let card = details.get(&id).map_or_else(String::new, |detail| {
							format!(" (Card /collaboration?channel={})", detail.thread)
						});
						let discardable = pod.layer_id.and_then(|layer| unsaved.get(&layer));
						if let Some(Some(why)) = discardable {
							format!(
								"Task {short_id}…{card}: {size} (preservation blocked: {why} — discarding frees {size})"
							)
						} else if discardable.is_some() {
							format!(
								"Task {short_id}…{card}: {size} (could not be saved — discarding frees {size})"
							)
						} else {
							let what = details.get(&id).map_or_else(String::new, |detail| {
								let run = match &detail.run {
									Some((state, since)) => format!(
										"Run {} since {}",
										lower(state),
										since.format("%H:%M UTC")
									),
									None => "no Run".into(),
								};
								format!("Task {}, ", lower(&detail.status)) + &run + ", "
							});
							let live = if live_blocked.contains(&id) {
								", live process prevents release"
							} else {
								""
							};
							format!(
								"Task {short_id}…{card}: {size} ({what}Pod {}{live})",
								pod.state
							)
						}
					}
					None => format!("spare Pod: {}", gib(pod.storage_bytes as u64)),
				},
			));
		}
	}
	holders.sort_by_key(|holder| std::cmp::Reverse(holder.0));
	let more = holders.len().saturating_sub(NAMED_HOLDERS);
	let mut named: Vec<String> = holders
		.into_iter()
		.take(NAMED_HOLDERS)
		.map(|(_, text)| text)
		.collect();
	if more > 0 {
		named.push(format!("{more} more"));
	}
	let hint = if unsaved.is_empty() {
		""
	} else {
		" A Task Layer that could not be saved is listed on the Scratch Space page, where a person can discard it."
	};
	(named, hint)
}

fn describe_with_live(
	pods: &[TaskPod],
	task: Uuid,
	settings: &ExecutionPodSettings,
	details: &HashMap<Uuid, Detail>,
	unsaved: &Discardable,
	live_blocked: &HashSet<Uuid>,
) -> String {
	let budget = settings.capacity();
	let size = settings.task_capacity.unwrap_or_default();
	// The budget counts the Pod's starting requests, not its capacity (#1503 D8).
	let own = pods.iter().find(|pod| pod.task_id == Some(task));
	let need = PodCapacity {
		cpu_millis: settings.task_reservation.start_cpu_millis,
		memory_bytes: settings.task_reservation.start_memory_bytes,
		storage_bytes: if own.is_some() { 0 } else { size.storage_bytes },
	};
	let used = super::occupied(pods);
	if own.is_some_and(|pod| pod.state == "lost" && super::occupies(pod)) {
		return "The Task is waiting for its lost Pod to retire before reusing its reservation."
			.into();
	}
	let (named, hint) = summarize_holders(pods, task, details, unsaved, live_blocked);
	let mut short = Vec::new();
	let free = budget.storage_bytes.saturating_sub(used.storage_bytes);
	if free < need.storage_bytes {
		short.push(format!(
			"storage {} free of {}, {} needed",
			gib(free),
			gib(budget.storage_bytes),
			gib(need.storage_bytes)
		));
	}
	let cpu = budget.cpu_millis.saturating_sub(used.cpu_millis);
	if cpu < need.cpu_millis {
		short.push(format!(
			"CPU {cpu} mCPU free of {}, {} needed",
			budget.cpu_millis, need.cpu_millis
		));
	}
	let memory = budget.memory_bytes.saturating_sub(used.memory_bytes);
	if memory < need.memory_bytes {
		short.push(format!(
			"memory {} free of {}, {} needed",
			gib(memory),
			gib(budget.memory_bytes),
			gib(need.memory_bytes)
		));
	}
	if short.is_empty() {
		return "The Task is waiting for another placement attempt.".into();
	}
	format!(
		"The Task's Pod does not fit in its Scratch Space: {}. Held by: {}.{hint}",
		short.join("; "),
		if named.is_empty() {
			"nothing".into()
		} else {
			named.join(", ")
		}
	)
}

#[cfg(test)]
mod tests {
	use super::*;

	fn pod(task: Uuid, layer: Uuid, state: &str) -> TaskPod {
		TaskPod::build()
			.id(Uuid::new_v4())
			.tenant("acme".to_owned())
			.scratch_space_id(Uuid::nil())
			.layer_id(Some(layer))
			.task_id(Some(task))
			.generation(1)
			.state(state.to_owned())
			.image("image".to_owned())
			.cpu_millis(1000)
			.memory_bytes(2 << 30)
			.storage_bytes(20 << 30)
			.start_cpu_millis(Some(250))
			.floor_cpu_millis(None)
			.start_memory_bytes(Some(512 << 20))
			.floor_memory_bytes(None)
			.reservation_cpu_millis(Some(250))
			.reservation_memory_bytes(Some(512 << 20))
			.ready_since(None)
			.base_update(None)
			.placement_backoff_ms(0)
			.next_placement_at(None)
			.lease_expires_at(None)
			.last_active_at(Utc::now())
			.uid(None)
			.node(None)
			.ready(false)
			.stop_at(None)
			.retiring(reinhardt::db::orm::Json(serde_json::json!([])))
			.ensured_at(None)
			.finish()
	}

	#[test]
	fn the_reason_says_what_each_holder_is_doing_and_which_layers_were_not_saved() {
		let (paused, lost, stuck) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
		let card = Uuid::new_v4();
		let (paused_layer, lost_layer, stuck_layer) =
			(Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
		let pods = [
			pod(paused, paused_layer, "stopped"),
			pod(lost, lost_layer, "lost"),
			pod(stuck, stuck_layer, "stopped"),
		];
		let since = DateTime::parse_from_rfc3339("2026-12-08T08:21:00Z")
			.unwrap()
			.with_timezone(&Utc);
		let details = HashMap::from([(
			paused,
			Detail {
				status: "RUNNING".into(),
				thread: card,
				run: Some(("PAUSED".into(), since)),
			},
		)]);
		let settings = ExecutionPodSettings {
			fallback_images: Vec::new(),
			command_slots: 8,
			scratch_space_id: Uuid::nil().to_string(),
			image: "image".into(),
			cpu: 8,
			cpu_millis: None,
			task_capacity: Some(PodCapacity {
				cpu_millis: 1000,
				memory_bytes: 2 << 30,
				storage_bytes: 20 << 30,
			}),
			task_reservation: Default::default(),
			memory_bytes: 16 << 30,
			capacity_bytes: 40 << 30,
			docker_enabled: false,
			tenant_id: None,
		};
		let reason = describe_with_live(
			&pods,
			Uuid::new_v4(),
			&settings,
			&details,
			&HashMap::from([
				(lost_layer, None),
				(
					stuck_layer,
					Some("its volume is missing and its saved copies are being checked".to_owned()),
				),
			]),
			&HashSet::new(),
		);
		assert!(
			reason.contains(&format!(
				"Task {}… (Card /collaboration?channel={card}): 20.0 GiB (Task running, Run paused since 08:21 UTC, Pod stopped)",
				&paused.to_string()[..8]
			)),
			"{reason}"
		);
		assert!(
			reason.contains(&format!(
				"Task {}…: 20.0 GiB (could not be saved — discarding frees 20.0 GiB)",
				&lost.to_string()[..8]
			)),
			"{reason}"
		);
		assert!(
			reason.contains(&format!(
				"Task {}…: 20.0 GiB (preservation blocked: its volume is missing and its saved copies are being checked — discarding frees 20.0 GiB)",
				&stuck.to_string()[..8]
			)),
			"{reason}"
		);
		assert!(reason.contains("Scratch Space page"), "{reason}");
	}

	#[test]
	fn gib_keeps_one_decimal() {
		assert_eq!(super::gib(20 << 30), "20.0 GiB");
		assert_eq!(super::gib((14 << 30) + (1 << 29)), "14.5 GiB");
	}

	#[test]
	fn describe_with_live_reports_live_holder_with_reservation_and_lost_retirement() {
		let blocker = Uuid::new_v4();
		let waiter = Uuid::new_v4();
		let card = Uuid::new_v4();
		let mut blocker_pod = pod(blocker, Uuid::new_v4(), "running");
		blocker_pod.start_cpu_millis = Some(1000);
		blocker_pod.start_memory_bytes = Some(2 << 30);
		blocker_pod.storage_bytes = 20 << 30;
		let details = HashMap::from([(
			blocker,
			Detail {
				status: "WAITING".into(),
				thread: card,
				run: None,
			},
		)]);
		let settings = ExecutionPodSettings {
			fallback_images: Vec::new(),
			command_slots: 8,
			scratch_space_id: Uuid::nil().to_string(),
			image: "image".into(),
			cpu: 1,
			cpu_millis: None,
			task_capacity: Some(PodCapacity {
				cpu_millis: 1000,
				memory_bytes: 2 << 30,
				storage_bytes: 20 << 30,
			}),
			task_reservation: aidash_domain::scratch::execution_pod::TaskPodReservation {
				start_cpu_millis: 500,
				floor_cpu_millis: 250,
				start_memory_bytes: 1 << 30,
				floor_memory_bytes: 512 << 20,
			},
			memory_bytes: 2 << 30,
			capacity_bytes: 40 << 30,
			docker_enabled: false,
			tenant_id: Some("acme".into()),
		};
		let reason = describe_with_live(
			&[blocker_pod],
			waiter,
			&settings,
			&details,
			&HashMap::new(),
			&HashSet::from([blocker]),
		);
		assert!(
			reason.contains("CPU 0 mCPU free of 1000, 500 needed"),
			"{reason}"
		);
		assert!(reason.contains("live process prevents release"), "{reason}");

		// A lost Pod whose end was not proved still holds its reservation.
		let mut lost_own = pod(waiter, Uuid::new_v4(), "lost");
		lost_own.generation = 2;
		lost_own.retiring = reinhardt::db::orm::Json(
			serde_json::json!([{"generation": 1, "uid": null, "node": null}]),
		);
		let retiring = describe_with_live(
			&[lost_own],
			waiter,
			&settings,
			&HashMap::new(),
			&HashMap::new(),
			&HashSet::new(),
		);
		assert!(
			retiring.contains("waiting for its lost Pod to retire"),
			"{retiring}"
		);
	}

	#[test]
	fn storage_wait_kind_holds_but_does_not_block_placement() {
		assert_eq!(
			WaitKind::parse(WaitKind::Storage.as_str()),
			WaitKind::Storage
		);
		assert!(WaitKind::Storage.holds());
		assert!(!kind_blocks_placement(WaitKind::Storage, false));
		assert!(!kind_blocks_placement(WaitKind::Storage, true));
		assert!(preserves_existing_on_report(
			WaitKind::Storage,
			WaitKind::Unschedulable
		));
		assert!(preserves_existing_on_report(
			WaitKind::Storage,
			WaitKind::Backoff
		));
		assert!(!preserves_existing_on_report(
			WaitKind::Storage,
			WaitKind::Evicted
		));
	}
}
