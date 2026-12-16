//! The Space lock protects membership, including the absence of a Pod. Row
//! locks also fence renewals, checkpoint claims and commands already in flight.
use super::*;
use crate::database::native::query_scalar;
use reinhardt::query::{
	Expr, ExprTrait as _, LockBehavior, LockType, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _,
};

pub(super) async fn space(tx: &mut dyn TransactionExecutor, tenant: &str, id: Uuid) -> Result<()> {
	if !try_lock_space(tx, tenant, id).await? {
		return Err(Error::TransactionPending);
	}
	Ok(())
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
	for layer in layers(tx, space, task, false).await? {
		for table in ["execution_layer_checkpoints", "execution_layer_captures"] {
			query_scalar::<Uuid>(
				&Query::select()
					.column("id")
					.from(table)
					.and_where(Expr::col("layer_id").eq(Expr::value(layer)))
					.order_by("id", Order::Asc)
					.lock(LockType::Update)
					.lock_behavior(LockBehavior::Nowait)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_all(&mut *tx)
			.await?;
		}
	}
	Ok(())
}

pub(crate) async fn lock_for_finalization(
	tx: &mut dyn TransactionExecutor,
	task: &aidash_domain::Task,
) -> Result<()> {
	let (_, space) = lock_thread_space(tx, task.thread_id).await?;
	layers(&mut *tx, space, task.id, true).await?;
	Ok(())
}

/// A Space purge cascades beyond live placements, including retained Layers
/// with no Pod. Reserve the whole deletion set before the first Runner call.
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
