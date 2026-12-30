//! The persistence seam of the Task Layer state machines (#1731, ADR 0217).
//!
//! This module is the only writer of the state columns of Task Layers, Task
//! Pods and checkpoints. It loads one Task Layer's slot under the Scratch
//! Space lock, runs `lifecycle::next`, stores what it returned and, in the
//! same transaction, records the commands for the outbox. Commands that only
//! change this database (returning a reservation, a notice, a warning,
//! forgetting a row) are carried out here, so the reservation follows the
//! volume in the transaction that moved it.
use super::*;
use crate::apps::execution::models::task_pods::{LayerCheckpoint, TaskLayerCommand};
use crate::database::native::Transaction;
use aidash_domain::agent_result::PodNotice;
use aidash_domain::scratch::lifecycle::{
	self, Checkpoint, CheckpointKey, CheckpointState, CheckpointTree, Command, Event, Ignored,
	Incarnation, Layer, LayerState, Materialization, MaterializationError,
	MaterializationErrorKind, MaterializationState, ObservationKind, Outcome, Phase, Pod, PodState,
	Purpose, Slot, Step, Storage, StorageState,
};
use chrono::SubsecRound as _;
use reinhardt::db::orm::Json;

/// The rows behind one slot.
#[derive(Clone, Debug)]
pub(crate) struct Rows {
	pub layer: TaskLayer,
	pub pod: Option<TaskPod>,
	/// In capture order.
	pub checkpoints: Vec<LayerCheckpoint>,
	/// The row to insert when the event gives the slot its first Pod. Its
	/// state columns are overwritten from the slot.
	pub template: Option<TaskPod>,
}

/// What `apply` did.
#[derive(Debug)]
pub(crate) struct Applied {
	pub step: Step,
	pub rows: Rows,
}

/// The database keeps microseconds; the reducer must see the same clock.
pub(crate) fn clock(now: DateTime<Utc>) -> DateTime<Utc> {
	now.trunc_subsecs(6)
}

fn invalid(what: &str) -> Error {
	Error::Invalid(format!("invalid Task Layer {what}"))
}

fn int(n: NonZeroU64) -> Result<i64> {
	i64::try_from(n.get()).map_err(|_| invalid("generation"))
}

fn layer_of(row: &TaskLayer) -> Result<Layer> {
	Ok(Layer {
		id: row.id,
		task_id: row.task_id,
		task_generation: generation(row.task_generation)?,
		state: LayerState::parse(&row.state).ok_or_else(|| invalid("state"))?,
		purpose: row
			.purpose
			.as_deref()
			.map(|p| Purpose::parse(p).ok_or_else(|| invalid("purpose")))
			.transpose()?,
		outcome: row
			.outcome
			.as_deref()
			.map(|o| Outcome::parse(o).ok_or_else(|| invalid("outcome")))
			.transpose()?,
		task_ended: row.task_ended,
		discarded: row.discarded,
		thread_deleted: row.thread_deleted,
		has_volume: row.has_volume,
		claim_uid: row.claim_uid.clone(),
		lost: row.lost,
		restore: row.restore.clone(),
	})
}

pub(crate) fn pod_of(row: &TaskPod) -> Result<Pod> {
	Ok(Pod {
		id: row.id,
		generation: generation(row.generation)?,
		state: PodState::parse(&row.state).ok_or_else(|| invalid("Pod state"))?,
		task_id: row.task_id,
		uid: row.uid.clone(),
		node: row.node.clone(),
		ready: row.ready,
		lease_expires_at: row.lease_expires_at,
		stop_at: row.stop_at,
		retiring: serde_json::from_value::<Vec<Incarnation>>(row.retiring.0.clone())?,
	})
}

fn key_of(row: &LayerCheckpoint) -> Result<CheckpointKey> {
	match row.kind.as_str() {
		"stint" => Ok(CheckpointKey::Stint(
			row.stint_id.ok_or_else(|| invalid("checkpoint"))?,
		)),
		"copy" => Ok(CheckpointKey::Copy(row.id)),
		"final" => Ok(CheckpointKey::Final(generation(
			row.final_generation.ok_or_else(|| invalid("checkpoint"))?,
		)?)),
		_ => Err(invalid("checkpoint kind")),
	}
}

fn materialization_of(row: &LayerCheckpoint) -> Result<Materialization> {
	let state = MaterializationState::parse(&row.materialization_state)
		.ok_or_else(|| invalid("materialization state"))?;
	let error = match (
		&row.materialization_error_kind,
		&row.materialization_error_detail,
	) {
		(Some(kind), Some(detail)) => Some(MaterializationError {
			kind: MaterializationErrorKind::parse(kind)
				.ok_or_else(|| invalid("materialization error"))?,
			detail: detail.clone(),
		}),
		(None, None) => None,
		_ => return Err(invalid("materialization error")),
	};
	let bytes = |value: Option<i64>| {
		value
			.map(|n| u64::try_from(n).map_err(|_| invalid("Checkpoint Tree footprint")))
			.transpose()
	};
	let tree = match (
		row.output_upper_manifest_version_id,
		row.output_effective_work_version_id,
		row.output_inherited_layout_version_id,
		bytes(row.retained_bytes)?,
		bytes(row.restore_uncompressed_bytes)?,
	) {
		(
			Some(upper_manifest),
			Some(effective_work),
			Some(inherited_layout),
			Some(retained_bytes),
			Some(restore_bytes),
		) => Some(CheckpointTree {
			upper_manifest,
			effective_work,
			inherited_layout,
			retained_bytes,
			restore_bytes,
		}),
		(None, None, None, None, None) => None,
		_ => return Err(invalid("Checkpoint Tree")),
	};
	Ok(Materialization {
		state,
		attempts: u32::try_from(row.materialization_attempts)
			.map_err(|_| invalid("materialization attempts"))?,
		error,
		requested_at: row.materialization_requested_at,
		updated_at: row.materialization_updated_at,
		tree,
	})
}

fn checkpoint_of(row: &LayerCheckpoint) -> Result<Checkpoint> {
	Ok(Checkpoint {
		id: Some(row.id),
		key: key_of(row)?,
		state: CheckpointState::parse(&row.state).ok_or_else(|| invalid("checkpoint state"))?,
		digest: row.digest.clone(),
		attempts: u32::try_from(row.attempts).map_err(|_| invalid("checkpoint attempts"))?,
		requested: row.requested,
		retry_at: row.retry_at,
		materialization: materialization_of(row)?,
		// The row's provenance moves only when a step sends a new request.
		request_generation: row
			.requested
			.then(|| generation(row.task_generation))
			.transpose()?,
	})
}

/// The slot the rows hold.
pub(crate) fn slot_of(rows: &Rows) -> Result<Slot> {
	let row = &rows.layer;
	let phase = match (&row.phase, row.phase_since) {
		(Some(phase), Some(since)) => {
			Some((serde_json::from_value::<Phase>(phase.0.clone())?, since))
		}
		(None, None) => None,
		_ => return Err(invalid("phase")),
	};
	Ok(Slot {
		layer: layer_of(row)?,
		pod: rows.pod.as_ref().map(pod_of).transpose()?,
		checkpoints: rows
			.checkpoints
			.iter()
			.map(checkpoint_of)
			.collect::<Result<_>>()?,
		storage: Storage {
			state: StorageState::parse(&row.storage_phase)
				.ok_or_else(|| invalid("storage phase"))?,
			target: row
				.storage_target
				.map(|t| u64::try_from(t).map_err(|_| invalid("storage target")))
				.transpose()?,
			held: row.storage_held,
			clear_since: row.storage_clear_since,
		},
		phase,
		warned: row.warned,
	})
}

/// Compare copies of lifecycle state without changing the stored lease.
/// Healthy polls advance the lease while the Runner is answering. A
/// receipt covers the same placement and copies across such renewals.
/// Keep all identity, state, generation, claim and checkpoint evidence.
pub(super) fn wipe_receipt_slot(rows: &Rows) -> Result<Slot> {
	let mut slot = slot_of(rows)?;
	if let Some(pod) = &mut slot.pod {
		pod.lease_expires_at = None;
	}
	// A Checkpoint Tree publishing during the wipe changes no copy.
	for checkpoint in &mut slot.checkpoints {
		checkpoint.materialization = Materialization::default();
	}
	Ok(slot)
}

fn write_layer(row: &mut TaskLayer, slot: &Slot) -> Result<()> {
	let layer = &slot.layer;
	debug_assert_eq!(row.id, layer.id);
	row.task_id = layer.task_id;
	row.task_generation = int(layer.task_generation)?;
	row.state = layer.state.as_str().to_owned();
	row.purpose = layer.purpose.map(|p| p.as_str().to_owned());
	row.outcome = layer.outcome.map(|o| o.as_str().to_owned());
	row.task_ended = layer.task_ended;
	row.discarded = layer.discarded;
	row.thread_deleted = layer.thread_deleted;
	row.has_volume = layer.has_volume;
	row.claim_uid = layer.claim_uid.clone();
	row.lost = layer.lost;
	row.restore = layer.restore.clone();
	row.phase = slot
		.phase
		.map(|(phase, _)| serde_json::to_value(phase).map(Json))
		.transpose()?;
	row.phase_since = slot.phase.map(|(_, since)| since);
	row.warned = slot.warned;
	row.storage_phase = slot.storage.state.as_str().to_owned();
	row.storage_target = slot
		.storage
		.target
		.map(|t| i64::try_from(t).map_err(|_| invalid("storage target")))
		.transpose()?;
	row.storage_held = slot.storage.held;
	row.storage_clear_since = slot.storage.clear_since;
	Ok(())
}

/// The Pod's state columns, plus the attached data its transitions decide:
/// the placement backoff of an incarnation that ended early (#1503 D12) and
/// when it first reported Ready.
fn write_pod(row: &mut TaskPod, pod: &Pod, now: DateTime<Utc>) -> Result<()> {
	let previous = row.generation;
	row.generation = int(pod.generation)?;
	if row.generation != previous {
		row.ensured_at = None;
		row.last_active_at = now;
		match pod.state {
			PodState::Lost => {
				// A Pod that stayed Ready long enough resets the count;
				// otherwise the next placement waits twice as long.
				let healthy = row
					.ready_since
					.is_some_and(|since| now - since >= READY_RESET_WINDOW);
				if healthy {
					row.placement_backoff_ms = 0;
					row.next_placement_at = None;
				} else {
					row.placement_backoff_ms = next_backoff(row.placement_backoff_ms);
					row.next_placement_at =
						Some(now + chrono::Duration::milliseconds(row.placement_backoff_ms));
				}
			}
			PodState::Stopped => {
				row.placement_backoff_ms = 0;
				row.next_placement_at = None;
			}
			_ => {}
		}
		row.ready_since = None;
	}
	if pod.ready && row.ready_since.is_none() {
		row.ready_since = Some(now);
	}
	if !pod.ready {
		row.ready_since = None;
	}
	row.state = pod.state.as_str().to_owned();
	row.task_id = pod.task_id;
	row.uid = pod.uid.clone();
	// An unscheduled Pod reports an empty node name; storing none keeps a
	// `node_gone` from ever matching it.
	row.node = pod.node.clone().filter(|node| !node.is_empty());
	row.ready = pod.ready;
	row.lease_expires_at = pod.lease_expires_at;
	row.stop_at = pod.stop_at;
	let retiring: Vec<Incarnation> = pod
		.retiring
		.iter()
		.cloned()
		.map(|mut old| {
			old.node = old.node.filter(|node| !node.is_empty());
			old
		})
		.collect();
	row.retiring = Json(serde_json::to_value(&retiring)?);
	if !pod.state.live() {
		row.ensured_at = None;
	}
	Ok(())
}

fn write_checkpoint(
	row: &mut LayerCheckpoint,
	checkpoint: &Checkpoint,
	position: usize,
) -> Result<()> {
	row.state = checkpoint.state.as_str().to_owned();
	row.digest = checkpoint.digest.clone();
	row.attempts =
		i32::try_from(checkpoint.attempts).map_err(|_| invalid("checkpoint attempts"))?;
	row.requested = checkpoint.requested;
	row.retry_at = checkpoint.retry_at;
	row.position = i64::try_from(position).map_err(|_| invalid("checkpoint position"))?;
	write_materialization(row, &checkpoint.materialization)?;
	match checkpoint.key {
		CheckpointKey::Stint(stint) => {
			row.kind = "stint".into();
			row.stint_id = Some(stint);
			row.final_generation = None;
		}
		CheckpointKey::Copy(_) => {
			row.kind = "copy".into();
			row.stint_id = None;
			row.final_generation = None;
		}
		CheckpointKey::Final(generation) => {
			row.kind = "final".into();
			row.stint_id = None;
			row.final_generation = Some(int(generation)?);
		}
	}
	Ok(())
}

fn write_materialization(row: &mut LayerCheckpoint, m: &Materialization) -> Result<()> {
	let bytes = |n: u64| i64::try_from(n).map_err(|_| invalid("Checkpoint Tree footprint"));
	row.materialization_state = m.state.as_str().to_owned();
	row.materialization_attempts =
		i32::try_from(m.attempts).map_err(|_| invalid("materialization attempts"))?;
	row.materialization_error_kind = m.error.as_ref().map(|e| e.kind.as_str().to_owned());
	row.materialization_error_detail = m.error.as_ref().map(|e| e.detail.clone());
	row.materialization_requested_at = m.requested_at;
	row.materialization_updated_at = m.updated_at;
	row.output_upper_manifest_version_id = m.tree.map(|t| t.upper_manifest);
	row.output_effective_work_version_id = m.tree.map(|t| t.effective_work);
	row.output_inherited_layout_version_id = m.tree.map(|t| t.inherited_layout);
	row.retained_bytes = m.tree.map(|t| bytes(t.retained_bytes)).transpose()?;
	row.restore_uncompressed_bytes = m.tree.map(|t| bytes(t.restore_bytes)).transpose()?;
	Ok(())
}

/// A new Task Pod row for `layer`'s Task, with the attributes placement
/// decided. The state columns are placeholders that `store` overwrites from
/// the slot.
#[allow(clippy::too_many_arguments)]
pub(crate) fn pod_template(
	id: Uuid,
	tenant: &str,
	space: Uuid,
	task: Option<Uuid>,
	layer: Option<Uuid>,
	image: &str,
	capacity: PodCapacity,
	start: TaskPodReservation,
	now: DateTime<Utc>,
) -> TaskPod {
	let fresh = Pod::new(id, task);
	TaskPod::build()
		.id(id)
		.tenant(tenant.to_owned())
		.scratch_space_id(space)
		.task_id(task)
		.layer_id(layer)
		.generation(fresh.generation.get() as i64)
		.state(fresh.state.as_str().to_owned())
		.image(image.to_owned())
		.cpu_millis(capacity.cpu_millis as i32)
		.memory_bytes(capacity.memory_bytes as i64)
		.storage_bytes(capacity.storage_bytes as i64)
		.start_cpu_millis(Some(start.start_cpu_millis as i32))
		.floor_cpu_millis(Some(start.floor_cpu_millis as i32))
		.start_memory_bytes(Some(start.start_memory_bytes as i64))
		.floor_memory_bytes(Some(start.floor_memory_bytes as i64))
		.reservation_cpu_millis(Some(start.start_cpu_millis as i32))
		.reservation_memory_bytes(Some(start.start_memory_bytes as i64))
		.ready_since(None)
		.base_update(None)
		.placement_backoff_ms(0)
		.next_placement_at(None)
		.lease_expires_at(None)
		.last_active_at(now)
		.uid(None)
		.node(None)
		.ready(false)
		.stop_at(None)
		.retiring(Json(serde_json::json!([])))
		.ensured_at(None)
		.finish()
}

/// Insert a new Task Layer in its first state.
pub(crate) async fn insert_layer(tx: &mut Transaction, mut row: TaskLayer) -> Result<TaskLayer> {
	let slot = Slot::new(Layer::new(row.id, row.task_id));
	write_layer(&mut row, &slot)?;
	TaskLayer::objects()
		.insert_with_executor(&mut **tx, &row)
		.await
		.map_err(DbError::from)?;
	Ok(row)
}

/// Insert a Task Layer that has no volume: a parent that delegated all its
/// work, or a tree read without a sandbox. It is Stowed without a copy, so a
/// later placement makes its volume and its Task's end releases it empty.
pub(crate) async fn insert_without_volume(
	tx: &mut Transaction,
	mut row: TaskLayer,
) -> Result<TaskLayer> {
	let mut layer = Layer::new(row.id, row.task_id);
	layer.state = LayerState::Stowed;
	layer.has_volume = false;
	write_layer(&mut row, &Slot::new(layer))?;
	TaskLayer::objects()
		.insert_with_executor(&mut **tx, &row)
		.await
		.map_err(DbError::from)?;
	Ok(row)
}

/// Load the slot of `layer_id`: the Scratch Space lock first, then its rows
/// in a fixed order (Pod, Layer, checkpoints by id).
pub(crate) async fn load(tx: &mut dyn TransactionExecutor, layer_id: Uuid) -> Result<Option<Rows>> {
	let Some(found) = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(layer_id))
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(None);
	};
	Locked::slot_in(&mut *tx, &found.tenant, found.scratch_space_id).await?;
	let sweeping = crate::database::sweep::active()
		.then_some(crate::database::lock_order::NonBlocking::Nowait);
	use reinhardt::query::{Expr, ExprTrait as _};
	// A placement has locked its Space's Pods by ID already, and it loads one
	// slot after another. The Space row above keeps every other writer of these
	// rows out, so a late one is free or belongs to this transaction.
	let every = [crate::database::lock_order::LockKey::All];
	let pods = crate::database::lock_order::LockResource::ExecutionTaskPods;
	let behavior = match sweeping {
		Some(behavior) => Some(behavior),
		None => crate::database::lock_order::late_in(&mut *tx, pods, &every).await?,
	};
	let pod: Option<TaskPod> = crate::database::lock_order::queries::query_all_models(
		&mut *tx,
		pods,
		every.to_vec(),
		crate::database::lock_order::LockMode::Update,
		behavior,
		reinhardt::query::Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(reinhardt::query::Alias::new(TaskPod::table_name()))
			.and_where(reinhardt::query::Expr::col("layer_id").eq(Expr::value(layer_id)))
			.order_by("id", reinhardt::query::Order::Asc)
			.to_owned(),
		Some("id"),
	)
	.await?
	.pop();
	let layers = crate::database::lock_order::LockResource::ExecutionTaskLayers;
	let key = vec![crate::database::lock_order::LockKey::Uuid(layer_id)];
	let behavior = match sweeping {
		Some(behavior) => Some(behavior),
		None => crate::database::lock_order::late_in(&mut *tx, layers, &key).await?,
	};
	let Some(layer) = crate::database::lock_order::queries::query_optional_model::<TaskLayer>(
		&mut *tx,
		layers,
		key,
		crate::database::lock_order::LockMode::Update,
		behavior,
		reinhardt::query::Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(reinhardt::query::Alias::new(TaskLayer::table_name()))
			.and_where(reinhardt::query::Expr::col("id").eq(Expr::value(layer_id)))
			.to_owned(),
	)
	.await?
	else {
		return Ok(None);
	};
	let copies = crate::database::lock_order::LockResource::ExecutionLayerCheckpoints;
	let behavior = match sweeping {
		Some(behavior) => Some(behavior),
		None => crate::database::lock_order::late_in(&mut *tx, copies, &every).await?,
	};
	let mut checkpoints: Vec<LayerCheckpoint> =
		crate::database::lock_order::queries::query_all_models(
			&mut *tx,
			copies,
			every.to_vec(),
			crate::database::lock_order::LockMode::Update,
			behavior,
			reinhardt::query::Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(reinhardt::query::Alias::new(LayerCheckpoint::table_name()))
				.and_where(reinhardt::query::Expr::col("layer_id").eq(Expr::value(layer_id)))
				.order_by("id", reinhardt::query::Order::Asc)
				.to_owned(),
			Some("id"),
		)
		.await?;
	checkpoints.sort_by_key(|c| c.position);
	let mut layer = layer;
	let mut pod = pod;
	heartbeat::overlay(tx, pod.as_mut_slice(), std::slice::from_mut(&mut layer)).await?;
	Ok(Some(Rows {
		layer,
		pod,
		checkpoints,
		template: None,
	}))
}

/// Pre-lock every Pod, target Layer, pending command and checkpoint of a Space
/// purge in strict ADR 0256 order (`2190 -> 2200 -> 2210 -> 2220`) before
/// applying transitions across multiple Layers and Warm Pods.
pub(super) async fn load_for_purge(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	space: Uuid,
	layer_ids: &[Uuid],
) -> Result<(Vec<Rows>, Vec<TaskPod>)> {
	use reinhardt::query::{Expr, ExprTrait as _};
	let mut pods: Vec<TaskPod> = crate::database::lock_order::queries::query_all_models(
		&mut *tx,
		crate::database::lock_order::LockResource::ExecutionTaskPods,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		reinhardt::query::Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(reinhardt::query::Alias::new(TaskPod::table_name()))
			.and_where(reinhardt::query::Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(reinhardt::query::Expr::col("scratch_space_id").eq(Expr::value(space)))
			.order_by("id", reinhardt::query::Order::Asc)
			.to_owned(),
		Some("id"),
	)
	.await?;
	if layer_ids.is_empty() {
		pods.retain(|p| p.layer_id.is_none());
		heartbeat::overlay(tx, &mut pods, &mut []).await?;
		return Ok((Vec::new(), pods));
	}
	let sorted = crate::database::lock_order::SortedIds::new(layer_ids.iter().copied());
	let layers: Vec<TaskLayer> = crate::database::lock_order::queries::query_all_models(
		&mut *tx,
		crate::database::lock_order::LockResource::ExecutionTaskLayers,
		sorted
			.iter()
			.copied()
			.map(crate::database::lock_order::LockKey::Uuid)
			.collect(),
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		reinhardt::query::Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(reinhardt::query::Alias::new(TaskLayer::table_name()))
			.and_where(
				reinhardt::query::Expr::col("id").is_in(sorted.iter().copied().map(Expr::value)),
			)
			.order_by("id", reinhardt::query::Order::Asc)
			.to_owned(),
		Some("id"),
	)
	.await?;
	let _: Vec<TaskLayerCommand> = crate::database::lock_order::queries::query_all_models(
		&mut *tx,
		crate::database::lock_order::LockResource::ExecutionTaskLayerCommands,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		reinhardt::query::Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(reinhardt::query::Alias::new(TaskLayerCommand::table_name()))
			.and_where(reinhardt::query::Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(reinhardt::query::Expr::col("scratch_space_id").eq(Expr::value(space)))
			.order_by("id", reinhardt::query::Order::Asc)
			.to_owned(),
		Some("id"),
	)
	.await?;
	let checkpoints: Vec<LayerCheckpoint> = crate::database::lock_order::queries::query_all_models(
		&mut *tx,
		crate::database::lock_order::LockResource::ExecutionLayerCheckpoints,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		reinhardt::query::Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(reinhardt::query::Alias::new(LayerCheckpoint::table_name()))
			.and_where(
				reinhardt::query::Expr::col("layer_id")
					.is_in(sorted.iter().copied().map(Expr::value)),
			)
			.order_by("id", reinhardt::query::Order::Asc)
			.to_owned(),
		Some("id"),
	)
	.await?;
	let mut checkpoints_by_layer = std::collections::BTreeMap::<Uuid, Vec<LayerCheckpoint>>::new();
	for checkpoint in checkpoints {
		checkpoints_by_layer
			.entry(checkpoint.layer_id)
			.or_default()
			.push(checkpoint);
	}
	let mut layers = layers;
	heartbeat::overlay(tx, &mut pods, &mut layers).await?;
	let mut pods_by_layer = std::collections::BTreeMap::<Uuid, TaskPod>::new();
	let mut warm_pods = Vec::new();
	for pod in pods {
		match pod.layer_id {
			Some(layer_id) => {
				pods_by_layer.insert(layer_id, pod);
			}
			None => warm_pods.push(pod),
		}
	}
	let rows = layers
		.into_iter()
		.map(|layer| {
			let id = layer.id;
			let mut layer_checkpoints = checkpoints_by_layer.remove(&id).unwrap_or_default();
			layer_checkpoints.sort_by_key(|c| c.position);
			Rows {
				layer,
				pod: pods_by_layer.remove(&id),
				checkpoints: layer_checkpoints,
				template: None,
			}
		})
		.collect();
	Ok((rows, warm_pods))
}

/// Apply `apply_warm` to an already locked Warm Pod row.
pub(super) async fn apply_warm_row(
	tx: &mut dyn TransactionExecutor,
	row: TaskPod,
	observation: Option<(Option<NonZeroU64>, &ObservationKind)>,
	now: DateTime<Utc>,
) -> Result<Option<TaskPod>> {
	let now = clock(now);
	let pod_id = row.id;
	let mut row = row;
	heartbeat::recheck(tx, &mut row, None, now).await?;
	let before = pod_of(&row)?;
	let (pod, commands, ignored) = before.next_warm(observation, now);
	if let Some(why) = ignored {
		count_ignored(why, &Event::Tick, None, Some(pod_id));
	}
	if pod == before && commands.is_empty() {
		return Ok(Some(row));
	}
	store_warm_exec(tx, row, &pod, &commands, now).await
}

/// Apply `retire_warm` to an already locked Warm Pod row.
pub(super) async fn retire_warm_row(
	tx: &mut dyn TransactionExecutor,
	row: TaskPod,
	now: DateTime<Utc>,
) -> Result<Option<TaskPod>> {
	let now = clock(now);
	let (pod, commands) = pod_of(&row)?.retire();
	store_warm_exec(tx, row, &pod, &commands, now).await
}

async fn store_warm_exec(
	tx: &mut dyn TransactionExecutor,
	mut row: TaskPod,
	pod: &Pod,
	commands: &[Command],
	now: DateTime<Utc>,
) -> Result<Option<TaskPod>> {
	write_pod(&mut row, pod, now)?;
	TaskPod::objects()
		.save_with_executor(&mut *tx, &row)
		.await
		.map_err(DbError::from)?;
	for command in commands {
		if matches!(command, Command::ForgetPod) {
			discard_commands(tx, None, Some(row.id)).await?;
			TaskPod::objects()
				.delete_with_executor(&mut *tx, row.id)
				.await
				.map_err(DbError::from)?;
			return Ok(None);
		}
		queue(
			tx,
			&row.tenant,
			row.scratch_space_id,
			None,
			Some(row.id),
			command,
			now,
		)
		.await?;
	}
	Ok(Some(row))
}

/// Store `slot` over `rows`, returning the rows as stored.
async fn store(
	tx: &mut dyn TransactionExecutor,
	mut rows: Rows,
	step: &Step,
	now: DateTime<Utc>,
) -> Result<Rows> {
	let slot = &step.slot;
	let handed_over = rows.layer.task_id != slot.layer.task_id;
	// The reservation follows the volume: a Layer that gets a volume again
	// counts its size once more (`ReturnReservation` gave it back).
	let regains_volume = !rows.layer.has_volume && slot.layer.has_volume;
	// The Pod names its Layer together with the Layer's Task, and that key is
	// not deferrable: on a hand-over the Pod lets go of the Layer while the
	// Layer changes Task (ADR 0194).
	if handed_over {
		rows.layer.discarded_at = None;
		rows.layer.discarded_by = None;
	}
	if handed_over && let Some(row) = rows.pod.as_mut() {
		if let Some(pod) = &slot.pod {
			write_pod(row, pod, now)?;
		}
		row.task_id = None;
		row.layer_id = None;
		TaskPod::objects()
			.save_with_executor(&mut *tx, row)
			.await
			.map_err(DbError::from)?;
	}
	// A cached inventory must be strictly newer than the first observation
	// of this claim before it can prove its absence.
	if slot.layer.claim_uid.is_some() && rows.layer.claim_uid != slot.layer.claim_uid {
		rows.layer.last_active_at = rows.layer.last_active_at.max(now);
	}
	write_layer(&mut rows.layer, slot)?;
	// Its Pod wrote the whole patch before it got ready.
	if slot
		.pod
		.as_ref()
		.is_some_and(|pod| pod.state == PodState::Running)
	{
		boot_patch::mark(&mut rows.layer, true)?;
	}
	TaskLayer::objects()
		.save_with_executor(&mut *tx, &rows.layer)
		.await
		.map_err(DbError::from)?;
	match (&slot.pod, rows.pod.as_mut()) {
		(Some(pod), Some(row)) => {
			write_pod(row, pod, now)?;
			if regains_volume {
				row.storage_bytes = rows.layer.storage_bytes;
			}
			row.layer_id = Some(rows.layer.id);
			TaskPod::objects()
				.save_with_executor(&mut *tx, row)
				.await
				.map_err(DbError::from)?;
		}
		(Some(pod), None) => {
			let mut row = rows
				.template
				.take()
				.ok_or_else(|| Error::Conflict("a new Task Pod needs its placement".into()))?;
			if row.id != pod.id {
				return Err(Error::Conflict(
					"the Task Pod row does not match its slot".into(),
				));
			}
			write_pod(&mut row, pod, now)?;
			if regains_volume {
				row.storage_bytes = rows.layer.storage_bytes;
			}
			row.layer_id = Some(rows.layer.id);
			TaskPod::objects()
				.insert_with_executor(&mut *tx, &row)
				.await
				.map_err(DbError::from)?;
			rows.pod = Some(row);
		}
		(None, Some(_)) => {
			return Err(Error::Conflict("a Task Pod row has no slot Pod".into()));
		}
		(None, None) => {}
	}
	let mut stored = Vec::with_capacity(slot.checkpoints.len());
	for (position, checkpoint) in slot.checkpoints.iter().enumerate() {
		let existing = rows
			.checkpoints
			.iter()
			.position(|row| key_of(row).is_ok_and(|key| key == checkpoint.key));
		match existing {
			Some(index) => {
				let mut row = rows.checkpoints.swap_remove(index);
				let before = row.clone();
				// A request may survive a hand-over until its answer deadline.
				// Only the step issuing a new command changes its provenance.
				if checkpoint.requested
					&& step.commands.contains(&Command::TakeSnapshot {
						checkpoint: checkpoint.key,
						task_generation: slot.layer.task_generation,
					}) {
					row.task_generation = rows.layer.task_generation;
					row.pod_generation = rows.pod.as_ref().map(|p| p.generation);
					row.pod_id = rows.pod.as_ref().map(|p| p.id);
				}
				write_checkpoint(&mut row, checkpoint, position)?;
				if row != before {
					LayerCheckpoint::objects()
						.save_with_executor(&mut *tx, &row)
						.await
						.map_err(DbError::from)?;
				}
				stored.push(row);
			}
			None => {
				let pod = rows.pod.as_ref();
				let id = checkpoint.id.unwrap_or_else(|| match checkpoint.key {
					CheckpointKey::Stint(stint) => stint,
					CheckpointKey::Copy(id) => id,
					CheckpointKey::Final(_) => Uuid::new_v4(),
				});
				let mut row = LayerCheckpoint::build()
					.id(id)
					.tenant(rows.layer.tenant.clone())
					.scratch_space_id(rows.layer.scratch_space_id)
					.layer(rows.layer.id)
					.pod_id(pod.map(|p| p.id))
					.pod_generation(pod.map(|p| p.generation))
					.task_generation(rows.layer.task_generation)
					.ended_at(now)
					.retry_at(None)
					.state(String::new())
					.digest(None)
					.kind(String::new())
					.stint_id(None)
					.final_generation(None)
					.position(0)
					.requested(false)
					.attempts(0)
					.input_base_version_id(None)
					.input_inherited_version_id(None)
					.input_patch_provenance(None)
					.space_ancestor_id(None)
					.space_ancestor_seq(None)
					.capture_task_generation(None)
					.derivation_format_version(None)
					.archive_bytes(None)
					.materialization_state(String::new())
					.materialization_attempts(0)
					.materialization_error_kind(None)
					.materialization_error_detail(None)
					.materialization_requested_at(None)
					.materialization_updated_at(None)
					.output_upper_manifest_version_id(None)
					.output_effective_work_version_id(None)
					.output_inherited_layout_version_id(None)
					.retained_bytes(None)
					.restore_uncompressed_bytes(None)
					.finish();
				write_checkpoint(&mut row, checkpoint, position)?;
				LayerCheckpoint::objects()
					.insert_with_executor(&mut *tx, &row)
					.await
					.map_err(DbError::from)?;
				stored.push(row);
			}
		}
	}
	for gone in rows.checkpoints.drain(..) {
		LayerCheckpoint::objects()
			.delete_with_executor(&mut *tx, gone.id)
			.await
			.map_err(DbError::from)?;
	}
	rows.checkpoints = stored;
	Ok(rows)
}

/// A server event the transition table refuses.
fn refused(refusal: lifecycle::Refusal) -> Error {
	Error::Conflict(refusal.to_string())
}

/// Count a report the reducer dropped (ADR 0217: dropped and counted).
pub(crate) fn count_ignored(why: Ignored, event: &Event, layer: Option<Uuid>, pod: Option<Uuid>) {
	let why = match why {
		Ignored::Stale => "stale",
		Ignored::Duplicate => "duplicate",
		Ignored::Unrelated => "unrelated",
		Ignored::Unexpected => "unexpected",
	};
	metrics::counter!("aidash_task_layer_ignored_total", "why" => why, "event" => event.name())
		.increment(1);
	tracing::debug!(
		?layer,
		?pod,
		why,
		event = event.name(),
		"Task Layer report ignored"
	);
}

/// Apply `event` to the slot of `layer_id`. `None` when the Layer is gone.
pub(crate) async fn apply(
	tx: &mut Transaction,
	layer_id: Uuid,
	event: &Event,
	now: DateTime<Utc>,
) -> Result<Option<Applied>> {
	let Some(rows) = load(tx, layer_id).await? else {
		return Ok(None);
	};
	apply_rows(tx, rows, event, now).await.map(Some)
}

/// Apply `event` to loaded rows. The caller may have set attached data and a
/// Pod template; the state columns come only from `lifecycle::next`.
pub(crate) async fn apply_rows(
	tx: &mut dyn TransactionExecutor,
	rows: Rows,
	event: &Event,
	now: DateTime<Utc>,
) -> Result<Applied> {
	let now = clock(now);
	let mut rows = rows;
	if let Some(pod) = &mut rows.pod {
		heartbeat::recheck(tx, pod, Some(&mut rows.layer), now).await?;
	}
	let slot = slot_of(&rows)?;
	// Disposable judgment volumes must never enter the Fold pipeline.
	let event = if rows.layer.judgment_source.is_some()
		&& !rows.layer.task_ended
		&& (matches!(event, Event::TaskEnded { .. })
			|| (matches!(event, Event::Tick)
				&& rows
					.pod
					.as_ref()
					.is_none_or(|p| p.lease_expires_at.is_none_or(|at| at <= now))))
	{
		&Event::ThreadDeleted
	} else {
		event
	};
	let step = lifecycle::next(&slot, event, now).map_err(refused)?;
	if let Some(why) = step.ignored {
		count_ignored(
			why,
			event,
			Some(rows.layer.id),
			rows.pod.as_ref().map(|p| p.id),
		);
	}
	// A stop receipt can arrive in the poll or from the outbox. A retiring
	// incarnation ending beside a live successor must not clear that Pod's
	// wait. The last confirmed stop also clears an expired Pod's hold.
	if step.ignored.is_none()
		&& let Event::Observed(observation) = event
		&& matches!(
			observation.kind,
			ObservationKind::PodGone { .. }
				| ObservationKind::TerminationConfirmed { .. }
				| ObservationKind::NodeGone { .. }
		) && let (Some(before), Some(after)) = (&slot.pod, &step.slot.pod)
		&& (before.generation != after.generation || after.quiet())
	{
		waits::clear_reported(&mut *tx, slot.layer.task_id).await?;
	}
	// Always store: the caller may have changed attached data on the rows.
	let mut rows = store(tx, rows, &step, now).await?;
	// The seam names a new Stint or final copy with its row id; the returned
	// slot carries that id, as the rows give it back.
	let mut step = step;
	for checkpoint in step.slot.checkpoints.iter_mut() {
		if checkpoint.id.is_none() {
			checkpoint.id = rows
				.checkpoints
				.iter()
				.find(|row| key_of(row).is_ok_and(|key| key == checkpoint.key))
				.map(|row| row.id);
		}
	}
	for command in &step.commands {
		rows = carry_out(tx, rows, event, command, now).await?;
	}
	Ok(Applied { step, rows })
}

/// Carry out a server-only command in this transaction, or queue a Runner or
/// blob-store command in the outbox.
async fn carry_out(
	tx: &mut dyn TransactionExecutor,
	mut rows: Rows,
	event: &Event,
	command: &Command,
	now: DateTime<Utc>,
) -> Result<Rows> {
	match command {
		Command::ReturnReservation => {
			// The Space counts each Pod row's storage (`occupied`): the volume
			// is gone, so its reservation is too, with any pending growth.
			if let Some(pod) = rows.pod.as_mut() {
				pod.storage_bytes = 0;
				TaskPod::objects()
					.save_with_executor(&mut *tx, pod)
					.await
					.map_err(DbError::from)?;
			}
			if rows.layer.pending_bytes.take().is_some() {
				TaskLayer::objects()
					.save_with_executor(&mut *tx, &rows.layer)
					.await
					.map_err(DbError::from)?;
			}
		}
		Command::WithdrawGrowth => {
			// Give back the increment reserved for a growth that was never
			// confirmed (ADR 0210); the recorded size returns to what the
			// volume holds.
			if let Some(pending) = rows.layer.pending_bytes.take() {
				rows.layer.storage_bytes = (rows.layer.storage_bytes - pending).max(1);
				TaskLayer::objects()
					.save_with_executor(&mut *tx, &rows.layer)
					.await
					.map_err(DbError::from)?;
				if let Some(pod) = rows.pod.as_mut() {
					pod.storage_bytes = (pod.storage_bytes - pending).max(0);
					TaskPod::objects()
						.save_with_executor(&mut *tx, pod)
						.await
						.map_err(DbError::from)?;
				}
			}
		}
		Command::NoticeFreshStart => {
			let mut notices: Vec<PodNotice> = rows
				.layer
				.stint_notices
				.as_ref()
				.and_then(|notices| serde_json::from_value(notices.0.clone()).ok())
				.unwrap_or_default();
			if !notices.contains(&PodNotice::FreshStart) {
				notices.push(PodNotice::FreshStart);
				rows.layer.stint_notices = Some(Json(serde_json::to_value(notices)?));
				TaskLayer::objects()
					.save_with_executor(&mut *tx, &rows.layer)
					.await
					.map_err(DbError::from)?;
			}
		}
		Command::Warn { phase, since } => {
			// The "still repeating" signal: once per Layer and phase.
			metrics::counter!("aidash_task_layer_waits_warned_total").increment(1);
			tracing::warn!(
				layer_id = %rows.layer.id,
				task_id = %rows.layer.task_id,
				?phase,
				%since,
				"Task Layer has waited ten minutes for a Runner report"
			);
		}
		Command::ForgetLayer => {
			// The Thread is gone. Unreferenced copies are left to blob-store
			// garbage collection.
			if let Some(pod) = rows.pod.take() {
				TaskPod::objects()
					.delete_with_executor(&mut *tx, pod.id)
					.await
					.map_err(DbError::from)?;
			}
			discard_commands(tx, Some(rows.layer.id), None).await?;
			TaskLayer::objects()
				.delete_with_executor(&mut *tx, rows.layer.id)
				.await
				.map_err(DbError::from)?;
			rows.checkpoints.clear();
		}
		Command::ForgetPod => {
			if let Some(pod) = rows.pod.take() {
				discard_commands(tx, None, Some(pod.id)).await?;
				TaskPod::objects()
					.delete_with_executor(&mut *tx, pod.id)
					.await
					.map_err(DbError::from)?;
			}
		}
		Command::MaterializeCheckpoint { checkpoint_id } => {
			let attempts = rows
				.checkpoints
				.iter()
				.find(|row| row.id == *checkpoint_id)
				.map_or(0, |row| row.materialization_attempts);
			let restart = !matches!(event, Event::MaterializationRequeued { .. });
			queue_materialize(tx, &rows.layer, *checkpoint_id, attempts, restart, now).await?;
		}
		Command::EnsurePod { .. }
		| Command::StopPod { .. }
		| Command::IdleStop { .. }
		| Command::DeletePod { .. }
		| Command::TakeSnapshot { .. }
		| Command::VerifyCopy { .. }
		| Command::DeleteVolume { .. }
		| Command::ExpandVolume { .. } => {
			queue(
				tx,
				&rows.layer.tenant,
				rows.layer.scratch_space_id,
				Some(&rows.layer),
				rows.pod.as_ref().map(|p| p.id),
				command,
				now,
			)
			.await?;
		}
	}
	Ok(rows)
}

/// Whether the outbox still holds this command of the Layer.
async fn is_queued(
	tx: &mut dyn TransactionExecutor,
	layer: Uuid,
	command: &Command,
) -> Result<bool> {
	let command = serde_json::to_value(command)?;
	let queued = TaskLayerCommand::objects()
		.filter(TaskLayerCommand::field_layer_id().eq(Some(layer)))
		.all_with_executor(tx)
		.await
		.map_err(DbError::from)?;
	Ok(queued.iter().any(|row| row.command.0 == command))
}

/// Record a command for the outbox.
async fn queue(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	space: Uuid,
	layer: Option<&TaskLayer>,
	pod: Option<Uuid>,
	command: &Command,
	now: DateTime<Utc>,
) -> Result<()> {
	// Every poll reports a Pod that is still idle.
	if matches!(command, Command::IdleStop { .. })
		&& let Some(layer) = layer
		&& is_queued(&mut *tx, layer.id, command).await?
	{
		return Ok(());
	}
	// Bind a volume deletion to the slot that emitted it before persisting
	// it. A retry must never take its generation from a new Layer owner.
	let mut payload = serde_json::to_value(command)?;
	if matches!(command, Command::DeleteVolume { .. }) {
		let owner = layer.ok_or_else(|| invalid("volume deletion owner"))?;
		payload["DeleteVolume"]["task_generation"] = owner.task_generation.into();
	}
	let row = TaskLayerCommand::build()
		.id(Uuid::new_v4())
		.tenant(tenant.to_owned())
		.scratch_space_id(space)
		.layer_id(layer.map(|owner| owner.id))
		.pod_id(pod)
		.command(Json(payload))
		.attempts(0)
		.next_attempt_at(now)
		.created_at(now)
		.command_kind(LIFECYCLE_COMMANDS.to_owned())
		.checkpoint_id(None)
		.claim_token(None)
		.claim_expires_at(None)
		.refusal(None)
		.finish();
	TaskLayerCommand::objects()
		.insert_with_executor(&mut *tx, &row)
		.await
		.map_err(DbError::from)?;
	Ok(())
}

/// The inputs a snapshot was asked against, fixed on its checkpoint when
/// the snapshot is saved (ADR 0255 §2b). The Materializer derives the
/// Checkpoint Tree from these, never from the live Layer, which a Stint
/// Rebase or a patch install may change before it runs.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Capture {
	pub base: Uuid,
	pub inherited: Option<Uuid>,
	pub space_ancestor: Option<Uuid>,
	/// See [`TaskLayer::space_ancestor_seq`].
	pub space_ancestor_seq: Option<i64>,
	pub patch_version: Option<Uuid>,
	/// The patch version and the boot patch as they were, never the patch
	/// a consumer would apply at read time.
	pub patch: serde_json::Value,
	pub task_generation: NonZeroU64,
}

impl Capture {
	pub(crate) fn of(layer: &TaskLayer, task_generation: NonZeroU64) -> Self {
		Self {
			base: layer.base_version_id,
			inherited: layer.inherited_version_id,
			space_ancestor: layer.space_ancestor_id,
			space_ancestor_seq: layer.space_ancestor_seq,
			patch_version: layer.patch_version_id,
			patch: serde_json::json!({
				"patch_version_id": layer.patch_version_id,
				"boot_patch": layer.boot_patch.as_ref().map(|patch| patch.0.clone()),
			}),
			task_generation,
		}
	}

	/// Whether the archive may hold what a command wrote over other inputs. The
	/// Runner reads the volume after these were fixed, and a Pod that started
	/// since brought its base and patch. A command runs only on a Pod the server
	/// saw run (#1731), so before that the archive at most lacks some of them.
	pub(crate) fn overtaken(&self, rows: &Rows) -> bool {
		let ran = rows.pod.as_ref().is_some_and(|pod| {
			matches!(
				PodState::parse(&pod.state),
				Some(PodState::Running | PodState::Draining)
			)
		});
		let now = Self::of(&rows.layer, self.task_generation);
		ran && (self.base, self.inherited, &self.patch) != (now.base, now.inherited, &now.patch)
	}
}

/// Fix the capture provenance of the checkpoint `key` whose snapshot the
/// step just saved: every accepted upload is a new archive, so its inputs
/// replace any earlier ones. Provenance is not lifecycle state; the
/// Materializer reads it and a legacy row without it cannot be derived.
pub(crate) async fn record_capture(
	tx: &mut dyn TransactionExecutor,
	rows: &mut Rows,
	key: CheckpointKey,
	capture: &Capture,
	archive_bytes: u64,
) -> Result<()> {
	let Some(row) = rows
		.checkpoints
		.iter_mut()
		.find(|row| key_of(row).is_ok_and(|k| k == key))
	else {
		return Ok(());
	};
	row.input_base_version_id = Some(capture.base);
	row.input_inherited_version_id = capture.inherited;
	row.space_ancestor_id = capture.space_ancestor;
	row.space_ancestor_seq = capture.space_ancestor_seq;
	row.input_patch_provenance = Some(Json(capture.patch.clone()));
	row.capture_task_generation = Some(int(capture.task_generation)?);
	row.derivation_format_version = Some(
		i32::try_from(lifecycle::DERIVATION_FORMAT).map_err(|_| invalid("derivation format"))?,
	);
	row.archive_bytes = Some(i64::try_from(archive_bytes).map_err(|_| invalid("archive size"))?);
	LayerCheckpoint::objects()
		.save_with_executor(&mut *tx, row)
		.await
		.map_err(DbError::from)?;
	Ok(())
}

/// The kind of the commands the Layer outbox runs.
pub(crate) const LIFECYCLE_COMMANDS: &str = "lifecycle";
/// The kind of the commands only the dedicated Materializer runs.
pub(crate) const MATERIALIZE_COMMANDS: &str = "materialize_checkpoint";

/// Record a checkpoint's materialize command for the Materializer (ADR 0255
/// §3b). It belongs to the Layer but to no Pod, so a Pod stop or replacement
/// never drops it. One command per checkpoint: with `restart`, a repeated
/// request or a counted failure reschedules the existing row after its backoff
/// and ends the claim it carries, whose worker can then neither renew nor
/// publish. The recovery of a lost command leaves an existing row as it is: a
/// second recovery must not end the claim of the worker the first one started.
async fn queue_materialize(
	tx: &mut dyn TransactionExecutor,
	layer: &TaskLayer,
	checkpoint: Uuid,
	attempts: i32,
	restart: bool,
	now: DateTime<Utc>,
) -> Result<()> {
	let due = match u32::try_from(attempts) {
		Ok(attempts) if attempts > 0 => now + lifecycle::materialize_backoff(attempts),
		_ => now,
	};
	let existing = TaskLayerCommand::objects()
		.filter(TaskLayerCommand::field_checkpoint_id().eq(Some(checkpoint)))
		.filter(TaskLayerCommand::field_command_kind().eq(MATERIALIZE_COMMANDS.to_owned()))
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.pop();
	if let Some(mut row) = existing {
		if !restart {
			return Ok(());
		}
		row.next_attempt_at = due;
		row.claim_token = None;
		row.claim_expires_at = None;
		TaskLayerCommand::objects()
			.save_with_executor(&mut *tx, &row)
			.await
			.map_err(DbError::from)?;
		return Ok(());
	}
	let command = Command::MaterializeCheckpoint {
		checkpoint_id: checkpoint,
	};
	let row = TaskLayerCommand::build()
		.id(Uuid::new_v4())
		.tenant(layer.tenant.clone())
		.scratch_space_id(layer.scratch_space_id)
		.layer_id(Some(layer.id))
		.pod_id(None)
		.command(Json(serde_json::to_value(&command)?))
		.attempts(0)
		.next_attempt_at(due)
		.created_at(now)
		.command_kind(MATERIALIZE_COMMANDS.to_owned())
		.checkpoint_id(Some(checkpoint))
		.claim_token(None)
		.claim_expires_at(None)
		.refusal(None)
		.finish();
	TaskLayerCommand::objects()
		.insert_with_executor(&mut *tx, &row)
		.await
		.map_err(DbError::from)?;
	Ok(())
}

/// The Task generation that issued a queued volume deletion. A row queued
/// before deletions were bound to their issuer has none.
pub(crate) fn deletion_generation(row: &TaskLayerCommand) -> Option<u64> {
	row.command.0["DeleteVolume"]["task_generation"].as_u64()
}

/// Retire a volume deletion that names no issuing generation. Nothing
/// proves which Layer owner asked for it, so it is never sent. When the
/// current slot is itself Releasing that volume and has no deletion of its
/// own generation queued, the slot gets a new deletion bound to it: the
/// command `next` queues on entering Releasing.
pub(crate) async fn reissue_unbound_deletion(
	tx: &mut dyn TransactionExecutor,
	rows: Option<&Rows>,
	unbound: &TaskLayerCommand,
	now: DateTime<Utc>,
) -> Result<()> {
	let command: Command = serde_json::from_value(unbound.command.0.clone())?;
	TaskLayerCommand::objects()
		.delete_with_executor(&mut *tx, unbound.id)
		.await
		.map_err(DbError::from)?;
	let (Some(rows), Command::DeleteVolume { claim_uid }) = (rows, command) else {
		return Ok(());
	};
	let slot = slot_of(rows)?;
	if !slot.layer.has_volume
		|| slot.layer.state != LayerState::Releasing
		|| claim_uid != slot.layer.claim_uid
	{
		return Ok(());
	}
	let generation = slot.layer.task_generation.get();
	let bound = TaskLayerCommand::objects()
		.filter(TaskLayerCommand::field_layer_id().eq(Some(rows.layer.id)))
		.all_with_executor(&mut *tx)
		.await
		.map_err(DbError::from)?
		.iter()
		.any(|peer| peer.id != unbound.id && deletion_generation(peer) == Some(generation));
	if bound {
		return Ok(());
	}
	queue(
		tx,
		&rows.layer.tenant,
		rows.layer.scratch_space_id,
		Some(&rows.layer),
		rows.pod.as_ref().map(|p| p.id),
		&Command::DeleteVolume { claim_uid },
		now,
	)
	.await
}

async fn discard_commands(
	tx: &mut dyn TransactionExecutor,
	layer: Option<Uuid>,
	pod: Option<Uuid>,
) -> Result<()> {
	use reinhardt::query::{Expr, ExprTrait as _};
	let mut query = reinhardt::query::Query::select();
	query
		.column(reinhardt::query::ColumnRef::Asterisk)
		.from(reinhardt::query::Alias::new(TaskLayerCommand::table_name()))
		.and_where(reinhardt::query::Expr::col("id").is_not_null());
	if let Some(layer) = layer {
		query.and_where(reinhardt::query::Expr::col("layer_id").eq(Expr::value(layer)));
	}
	if let Some(pod) = pod {
		query.and_where(reinhardt::query::Expr::col("pod_id").eq(Expr::value(pod)));
	}
	query.order_by("id", reinhardt::query::Order::Asc);
	// A targeted clear or Fold can forget a single Layer without a full
	// Space purge. Never block a worker acknowledging a sibling command.
	let rows: Vec<TaskLayerCommand> = crate::database::lock_order::queries::query_all_models(
		&mut *tx,
		crate::database::lock_order::LockResource::ExecutionTaskLayerCommands,
		vec![crate::database::lock_order::LockKey::All],
		crate::database::lock_order::LockMode::Update,
		Some(crate::database::lock_order::NonBlocking::Nowait),
		query,
		Some("id"),
	)
	.await?;
	for row in rows {
		TaskLayerCommand::objects()
			.delete_with_executor(&mut *tx, row.id)
			.await
			.map_err(DbError::from)?;
	}
	Ok(())
}

// --- Warm Pods: the Pod machine alone. -------------------------------------

/// A new Warm Pod row, requested from the Runner at once. The Pod machine
/// has no transition into a first warm incarnation, so the seam starts it
/// Provisioning, which is what `place` gives a Task Pod.
pub(crate) async fn insert_warm(
	tx: &mut Transaction,
	mut row: TaskPod,
	now: DateTime<Utc>,
) -> Result<TaskPod> {
	let now = clock(now);
	let mut pod = Pod::new(row.id, None);
	pod.state = PodState::Provisioning;
	write_pod(&mut row, &pod, now)?;
	row.layer_id = None;
	TaskPod::objects()
		.insert_with_executor(&mut **tx, &row)
		.await
		.map_err(DbError::from)?;
	let task_generation = NonZeroU64::MIN;
	queue(
		tx,
		&row.tenant,
		row.scratch_space_id,
		None,
		Some(row.id),
		&Command::EnsurePod {
			pod_generation: pod.generation,
			task_generation,
			claim_uid: None,
			restore: None,
			fresh: true,
		},
		now,
	)
	.await?;
	Ok(row)
}

/// Lock a Warm Pod row under its Scratch Space lock.
pub(super) async fn load_warm(tx: &mut Transaction, pod_id: Uuid) -> Result<Option<TaskPod>> {
	let Some(found) = TaskPod::objects()
		.filter(TaskPod::field_id().eq(pod_id))
		.all_with_executor(&mut **tx)
		.await
		.map_err(DbError::from)?
		.pop()
	else {
		return Ok(None);
	};
	let mut locked = Locked::borrow(tx, &found.tenant, found.scratch_space_id).await?;
	use reinhardt::query::{Expr, ExprTrait as _};
	let tx = locked.tx();
	let behavior = crate::database::sweep::active()
		.then_some(crate::database::lock_order::NonBlocking::Nowait);
	let mut row: Option<TaskPod> = crate::database::lock_order::queries::query_optional_model(
		&mut **tx,
		crate::database::lock_order::LockResource::ExecutionTaskPods,
		vec![crate::database::lock_order::LockKey::Uuid(pod_id)],
		crate::database::lock_order::LockMode::Update,
		behavior,
		reinhardt::query::Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(reinhardt::query::Alias::new(TaskPod::table_name()))
			.and_where(reinhardt::query::Expr::col("id").eq(Expr::value(pod_id)))
			.and_where(reinhardt::query::Expr::col("layer_id").is_null())
			.and_where(reinhardt::query::Expr::col("task_id").is_null())
			.to_owned(),
	)
	.await?;
	heartbeat::overlay(&mut **tx, row.as_mut_slice(), &mut []).await?;
	Ok(row)
}

async fn store_warm(
	tx: &mut Transaction,
	row: TaskPod,
	pod: &Pod,
	commands: &[Command],
	now: DateTime<Utc>,
) -> Result<Option<TaskPod>> {
	store_warm_exec(&mut **tx, row, pod, commands, now).await
}

/// A report or a clock tick for a Warm Pod. `None` when the row is gone.
pub(crate) async fn apply_warm(
	tx: &mut Transaction,
	pod_id: Uuid,
	observation: Option<(Option<NonZeroU64>, &ObservationKind)>,
	now: DateTime<Utc>,
) -> Result<Option<TaskPod>> {
	let now = clock(now);
	let Some(row) = load_warm(tx, pod_id).await? else {
		return Ok(None);
	};
	apply_warm_row(&mut **tx, row, observation, now).await
}

/// Retire a Warm Pod: it drains and is forgotten once it stopped.
pub(crate) async fn retire_warm(
	tx: &mut Transaction,
	pod_id: Uuid,
	now: DateTime<Utc>,
) -> Result<Option<TaskPod>> {
	let now = clock(now);
	let Some(row) = load_warm(tx, pod_id).await? else {
		return Ok(None);
	};
	let (pod, commands) = pod_of(&row)?.retire();
	store_warm(tx, row, &pod, &commands, now).await
}

/// Persist a Warm Pod's base-update decision and schedule or start its drain.
pub(crate) async fn apply_warm_base_update(
	tx: &mut Transaction,
	row: TaskPod,
	stop_at: DateTime<Utc>,
	now: DateTime<Utc>,
) -> Result<Option<TaskPod>> {
	let now = clock(now);
	let before = pod_of(&row)?;
	let (pod, commands) = before.schedule_warm_stop(stop_at, now);
	store_warm(tx, row, &pod, &commands, now).await
}

/// Give a Pooled Warm Pod to the slot in `rows`, which has no Pod: the next
/// `Place` in the same transaction provisions it for the Task instead of a
/// new row (`Pod::place` takes a Pooled Pod). A seam step, not a
/// transition. The caller must apply `Place` before it commits: an attached
/// row without a Task breaks the Pod CHECK.
pub(crate) async fn adopt_warm(
	tx: &mut Transaction,
	rows: &mut Rows,
	pod_id: Uuid,
) -> Result<bool> {
	use reinhardt::query::{Expr, ExprTrait as _};
	if rows.pod.is_some() {
		return Ok(false);
	}
	let Some(row) = crate::database::lock_order::queries::query_optional_model::<TaskPod>(
		&mut **tx,
		crate::database::lock_order::LockResource::ExecutionTaskPods,
		vec![crate::database::lock_order::LockKey::Uuid(pod_id)],
		crate::database::lock_order::LockMode::Update,
		None,
		reinhardt::query::Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(reinhardt::query::Alias::new(TaskPod::table_name()))
			.and_where(reinhardt::query::Expr::col("id").eq(Expr::value(pod_id)))
			.and_where(reinhardt::query::Expr::col("layer_id").is_null())
			.to_owned(),
	)
	.await?
	else {
		return Ok(false);
	};
	if row.state != PodState::Pooled.as_str()
		|| !row.retiring.0.as_array().is_some_and(Vec::is_empty)
	{
		return Ok(false);
	}
	let mut row = row;
	heartbeat::overlay(&mut **tx, std::slice::from_mut(&mut row), &mut []).await?;
	rows.pod = Some(row);
	Ok(true)
}

/// The Runner acknowledged `EnsurePod` for `generation` of `layer_id`'s Pod:
/// from now on its absence from a complete snapshot means it is gone
/// once the Runner's `settled_at` passes this time.
#[cfg(test)]
pub(crate) async fn record_ensured(
	tx: &mut Transaction,
	layer_id: Uuid,
	generation: NonZeroU64,
	now: DateTime<Utc>,
) -> Result<()> {
	record_ensured_with_claim(tx, layer_id, generation, None, None, now).await?;
	Ok(())
}

/// Record `EnsurePod` acknowledgement and, when the Runner's receipt already
/// names the mounted volume's `claim_uid`, record that claim on the Layer so
/// child inheritance, Folds, and final saves do not treat the volume as
/// unmounted while waiting for the next observation poll. Returns `true` when
/// `claim_uid` was newly recorded.
pub(crate) async fn record_ensured_with_claim(
	tx: &mut Transaction,
	layer_id: Uuid,
	generation: NonZeroU64,
	task_generation: Option<NonZeroU64>,
	claim_uid: Option<&str>,
	now: DateTime<Utc>,
) -> Result<bool> {
	let Some(mut rows) = load(tx, layer_id).await? else {
		return Ok(false);
	};
	let expected_generation = int(generation)?;
	let now = clock(now);
	let current_live = rows.pod.as_ref().is_some_and(|pod| {
		pod.generation == expected_generation
			&& PodState::parse(&pod.state).is_some_and(PodState::live)
	});
	if !current_live {
		return Ok(false);
	}
	if let Some(pod) = rows.pod.as_mut()
		&& pod.ensured_at.is_none()
	{
		pod.ensured_at = Some(now);
		TaskPod::objects()
			.save_with_executor(&mut **tx, pod)
			.await
			.map_err(DbError::from)?;
	}
	let matching_task_generation = match task_generation {
		Some(expected) => rows.layer.task_generation == int(expected)?,
		None => true,
	};
	if let Some(claim) = claim_uid.filter(|claim| !claim.is_empty())
		&& rows.layer.has_volume
		&& rows.layer.claim_uid.is_none()
		&& matching_task_generation
	{
		// A cached inventory must be strictly newer than the first record of
		// this claim before it can prove its absence.
		rows.layer.claim_uid = Some(claim.to_owned());
		rows.layer.last_active_at = rows.layer.last_active_at.max(now);
		TaskLayer::objects()
			.save_with_executor(&mut **tx, &rows.layer)
			.await
			.map_err(DbError::from)?;
		return Ok(true);
	}
	Ok(false)
}

/// Record the `EnsurePod` acknowledgement of a Warm Pod.
pub(crate) async fn record_warm_ensured(
	tx: &mut Transaction,
	pod_id: Uuid,
	generation: NonZeroU64,
	now: DateTime<Utc>,
) -> Result<()> {
	if let Some(mut pod) = load_warm(tx, pod_id).await?
		&& pod.generation == int(generation)?
		&& pod.ensured_at.is_none()
		&& PodState::parse(&pod.state).is_some_and(PodState::live)
	{
		pod.ensured_at = Some(clock(now));
		TaskPod::objects()
			.save_with_executor(&mut **tx, &pod)
			.await
			.map_err(DbError::from)?;
	}
	Ok(())
}

/// Forget a Released Layer a participant cleared: its rows go, and with them
/// its checkpoints. Refused while the Layer still holds a volume or a Pod
/// may run.
pub(crate) async fn forget_released(tx: &mut Transaction, rows: Rows) -> Result<()> {
	let slot = slot_of(&rows)?;
	if slot.layer.state != LayerState::Released || !slot.pod.as_ref().is_none_or(Pod::quiet) {
		return Err(Error::Conflict(
			"The Task Layer is still being saved or released; clear it once it is released.".into(),
		));
	}
	if let Some(pod) = &rows.pod {
		discard_commands(tx, None, Some(pod.id)).await?;
		TaskPod::objects()
			.delete_with_executor(&mut **tx, pod.id)
			.await
			.map_err(DbError::from)?;
	}
	discard_commands(tx, Some(rows.layer.id), None).await?;
	TaskLayer::objects()
		.delete_with_executor(&mut **tx, rows.layer.id)
		.await
		.map_err(DbError::from)?;
	Ok(())
}

/// Forget the stored copies of a Released Layer whose result its parent
/// still needs; the Layer row stays.
pub(crate) async fn forget_copies(tx: &mut Transaction, rows: &Rows) -> Result<()> {
	if rows.layer.state != LayerState::Released.as_str() {
		return Err(Error::Conflict(
			"The Task Layer is still being saved or released; clear it once it is released.".into(),
		));
	}
	for checkpoint in &rows.checkpoints {
		LayerCheckpoint::objects()
			.delete_with_executor(&mut **tx, checkpoint.id)
			.await
			.map_err(DbError::from)?;
	}
	Ok(())
}
