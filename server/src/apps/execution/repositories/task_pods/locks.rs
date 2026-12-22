//! The Space lock protects membership, including the absence of a Pod. Row
//! locks also fence renewals, checkpoint claims and commands already in flight.
use super::*;
use crate::database::native::query_scalar;
use reinhardt::query::{
	Expr, ExprTrait as _, LockBehavior, LockType, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _,
};

/// Hold `id` until the transaction ends. No other Space Base can be published in
/// it meanwhile. A busy Space makes the caller start its transaction again.
pub(crate) async fn space(tx: &mut dyn TransactionExecutor, tenant: &str, id: Uuid) -> Result<()> {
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
	query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("execution_task_pods")
			.and_where(Expr::col("scratch_space_id").eq(Expr::value(space)))
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.order_by("id", Order::Asc)
			.lock(LockType::Update)
			.lock_behavior(LockBehavior::Nowait)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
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
	query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("execution_task_layers")
			.and_where(Expr::col("scratch_space_id").eq(Expr::value(space)))
			.and_where(affected)
			.order_by("id", Order::Asc)
			.lock(LockType::Update)
			.lock_behavior(LockBehavior::Nowait)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(tx)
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
	for table in ["execution_layer_checkpoints", "execution_layer_captures"] {
		query_scalar::<Uuid>(
			&Query::select()
				.column("id")
				.from(table)
				.and_where(Expr::col("layer_id").is_in(ids.iter().copied().map(Expr::value)))
				.order_by("id", Order::Asc)
				.lock(LockType::Update)
				.lock_behavior(LockBehavior::Nowait)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut *tx)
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
	query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("messages")
			.and_where(Expr::exists(completed))
			.order_by("id", Order::Asc)
			.lock(LockType::NoKeyUpdate)
			.lock_behavior(LockBehavior::Nowait)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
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
		query_scalar::<Uuid>(
			&Query::select()
				.column("id")
				.from(table)
				.and_where(Expr::col("scratch_space_id").eq(Expr::value(space)))
				.order_by("id", Order::Asc)
				.lock(LockType::Update)
				.lock_behavior(LockBehavior::Nowait)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut *tx)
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
