//! The Space lock protects membership, including the absence of a Pod. Row
//! locks also fence renewals, checkpoint claims and commands already in flight.
use super::*;
use crate::database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking};
use reinhardt::query::{Expr, ExprTrait as _, Order, Query};

pub(super) async fn space(tx: &mut dyn TransactionExecutor, tenant: &str, id: Uuid) -> Result<()> {
	if Locked::try_slot_in(tx, tenant, id).await? {
		Ok(())
	} else if crate::database::sweep::active() {
		Err(Error::SweepBusy("Space capacity ledger"))
	} else {
		Err(Error::TransactionPending)
	}
}

/// Lock Pods before Layers and their dependents. A child without a published
/// result is unrelated to Fold and must remain free to work.
pub(super) async fn layers(
	tx: &mut dyn TransactionExecutor,
	space: Uuid,
	task: Uuid,
	children: bool,
) -> Result<Vec<Uuid>> {
	let mut pod_query = Query::select();
	pod_query
		.column("id")
		.from("execution_task_pods")
		.and_where(Expr::col("scratch_space_id").eq(Expr::value(space)))
		.and_where(Expr::col("task_id").eq(Expr::value(task)))
		.order_by("id", Order::Asc);
	lock_order::scalar_all::<Uuid>(
		tx,
		LockResource::ExecutionTaskPods,
		vec![LockKey::Pair(space, task)],
		LockMode::Update,
		Some(NonBlocking::Nowait),
		pod_query,
	)
	.await?;
	let mut affected = Expr::col("task_id").eq(Expr::value(task));
	if children {
		let child_ids = Query::select()
			.column("id")
			.from("tasks")
			.and_where(Expr::col("parent_id").eq(Expr::value(task)))
			.to_owned();
		affected = affected.or(Expr::col("task_id")
			.in_subquery(child_ids)
			.and(Expr::col("result_version_id").is_not_null()));
	}
	let mut layer_query = Query::select();
	layer_query
		.column("id")
		.from("execution_task_layers")
		.and_where(Expr::col("scratch_space_id").eq(Expr::value(space)))
		.and_where(affected)
		.order_by("id", Order::Asc);
	lock_order::scalar_all::<Uuid>(
		tx,
		LockResource::ExecutionTaskLayers,
		vec![LockKey::Pair(space, task)],
		LockMode::Update,
		Some(NonBlocking::Nowait),
		layer_query,
	)
	.await
}

/// DELETE cascades to checkpoint and capture rows. Find a busy checkpoint
/// before telling the Runner to remove the only remaining volume.
pub(super) async fn before_delete(
	tx: &mut dyn TransactionExecutor,
	space: Uuid,
	task: Uuid,
) -> Result<()> {
	let ids = layers(tx, space, task, false).await?;
	dependents(tx, &ids).await
}

async fn dependents(tx: &mut dyn TransactionExecutor, ids: &[Uuid]) -> Result<()> {
	if ids.is_empty() {
		return Ok(());
	}
	let keys: Vec<LockKey> = ids.iter().copied().map(LockKey::Uuid).collect();
	for (table, resource) in [
		(
			"execution_layer_checkpoints",
			LockResource::ExecutionLayerCheckpoints,
		),
		(
			"execution_layer_captures",
			LockResource::ExecutionLayerCaptures,
		),
	] {
		let mut query = Query::select();
		query
			.column("id")
			.from(table)
			.and_where(Expr::col("layer_id").is_in(ids.iter().copied().map(Expr::value)))
			.order_by("id", Order::Asc);
		lock_order::scalar_all::<Uuid>(
			tx,
			resource,
			keys.clone(),
			LockMode::Update,
			Some(NonBlocking::Nowait),
			query,
		)
		.await?;
	}
	Ok(())
}

/// Consuming a detached child can delete its Layer. A merge conflict
/// also appends a notice to the child's existing completion message.
/// Reserve both before reading the first snapshot, without taking a late
/// UPDATE lock on the child Task through a locking join.
pub(super) async fn fold_children(tx: &mut dyn TransactionExecutor, ids: &[Uuid]) -> Result<()> {
	if ids.is_empty() {
		return Ok(());
	}
	let completed = Query::select()
		.expr(Expr::value(1))
		.from("tasks")
		.inner_join(
			"execution_task_layers",
			Expr::col(("execution_task_layers", "task_id")).equals(("tasks", "id")),
		)
		.and_where(
			Expr::col(("execution_task_layers", "id")).is_in(ids.iter().copied().map(Expr::value)),
		)
		.and_where(Expr::col(("tasks", "thread_id")).equals(("messages", "thread_id")))
		.and_where(Expr::col(("tasks", "completion_key")).equals(("messages", "idempotency_key")))
		.to_owned();
	let mut msg_query = Query::select();
	msg_query
		.column("id")
		.from("messages")
		.and_where(Expr::exists(completed))
		.order_by("id", Order::Asc);
	lock_order::scalar_all::<Uuid>(
		tx,
		LockResource::Messages,
		ids.iter().copied().map(LockKey::Uuid).collect(),
		LockMode::NoKeyUpdate,
		Some(NonBlocking::Nowait),
		msg_query,
	)
	.await?;
	dependents(tx, ids).await
}

pub(crate) async fn lock_for_finalization(
	tx: &mut dyn TransactionExecutor,
	task: &aidash_domain::Task,
) -> Result<()> {
	let (_, space) = Locked::thread_in(tx, task.thread_id).await?;
	let ids = layers(&mut *tx, space, task.id, true).await?;
	dependents(tx, &ids).await?;
	Ok(())
}

/// The outbox claims a command before inspecting its slot. A purge holds
/// the Space first, so it must yield on a busy command, including Warm Pod
/// commands without a Layer. A lease between calls holds no row lock.
pub(super) async fn deletion_set(tx: &mut dyn TransactionExecutor, space: Uuid) -> Result<()> {
	space_rows(
		tx,
		space,
		&[
			"execution_task_pods",
			"execution_task_layers",
			"execution_layer_checkpoints",
			"execution_layer_captures",
			"execution_task_layer_commands",
		],
	)
	.await
}

pub(super) async fn space_rows(
	tx: &mut dyn TransactionExecutor,
	space: Uuid,
	tables: &[&'static str],
) -> Result<()> {
	for &table in tables {
		let resource = match table {
			"execution_task_pods" => LockResource::ExecutionTaskPods,
			"execution_task_layers" => LockResource::ExecutionTaskLayers,
			"execution_layer_checkpoints" => LockResource::ExecutionLayerCheckpoints,
			"execution_layer_captures" => LockResource::ExecutionLayerCaptures,
			"execution_task_layer_commands" => LockResource::ExecutionTaskLayerCommands,
			"execution_space_base_versions" => LockResource::ExecutionSpaceBaseVersions,
			"execution_space_base_blobs" => LockResource::ExecutionSpaceBaseBlobs,
			other => return Err(Error::Invalid(format!("unregistered space table {other}"))),
		};
		let mut query = Query::select();
		query
			.column("id")
			.from(table)
			.and_where(Expr::col("scratch_space_id").eq(Expr::value(space)))
			.order_by("id", Order::Asc);
		lock_order::scalar_all::<Uuid>(
			tx,
			resource,
			vec![LockKey::Uuid(space)],
			LockMode::Update,
			Some(NonBlocking::Nowait),
			query,
		)
		.await?;
	}
	Ok(())
}

pub(super) async fn versions(tx: &mut dyn TransactionExecutor, space: Uuid) -> Result<()> {
	space_rows(
		tx,
		space,
		&[
			"execution_space_base_versions",
			"execution_space_base_blobs",
		],
	)
	.await
}
