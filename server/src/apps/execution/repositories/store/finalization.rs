//! Local Task lifecycle lock order. The caller may already own a worker Run or
//! a Journal. Never queue behind an earlier resource in that transaction.
use crate::{Error, Result, database::native};
use aidash_domain::Task;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	ColumnRef, Expr, ExprTrait as _, LockBehavior, LockType, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};
use uuid::Uuid;

/// Only a refused advisory lock is evidence of sweep contention. Leave
/// foreground retries and unrelated Atomic Transaction errors unchanged.
fn advisory_busy(resource: &'static str) -> Error {
	if crate::database::sweep::active() {
		Error::SweepBusy(resource)
	} else {
		Error::TransactionPending
	}
}

/// Reserve the event FK parents and the conducted Thread before locking the
/// Task. The discovery read is only a hint until the Task confirms its Thread.
pub(crate) async fn task(tx: &mut dyn TransactionExecutor, id: Uuid) -> Result<Task> {
	let location = native::query(
		&Query::select()
			.columns([
				("threads", "id"),
				("threads", "conducted"),
				("threads", "tenant"),
				("threads", "node"),
			])
			.from("threads")
			.inner_join(
				"tenants",
				Expr::col(("tenants", "name")).equals(("threads", "tenant")),
			)
			.inner_join(
				"node_names",
				Expr::col(("node_names", "tenant"))
					.equals(("threads", "tenant"))
					.and(Expr::col(("node_names", "name")).equals(("threads", "node"))),
			)
			.and_where(
				Expr::col(("threads", "id")).in_subquery(
					Query::select()
						.column("thread_id")
						.from("tasks")
						.and_where(Expr::col("id").eq(Expr::value(id)))
						.to_owned(),
				),
			)
			.lock(LockType::KeyShare)
			.lock_tables(["threads"])
			.lock_behavior(LockBehavior::Nowait)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?
	.ok_or_else(|| Error::NotFound("task".into()))?;
	let thread: Uuid = location.try_get("id")?;
	// Only the scoped security-definer function can lock Directory rows as a worker.
	native::query(
		&Query::select()
			.expr(SimpleExpr::CustomWithExpr(
				"public.aidash_lock_event_keys(?, ?, ?)".into(),
				vec![
					Expr::value(location.try_get::<String>("tenant")?).into(),
					Expr::value(location.try_get::<String>("node")?).into(),
					Expr::value(thread).into(),
				],
			))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	if location.try_get::<bool>("conducted")? {
		lock_conducted(tx, thread).await?;
	}
	let task: Task = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from("tasks")
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.lock(LockType::Update)
			.lock_behavior(LockBehavior::Nowait)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *tx)
	.await?;
	if task.thread_id != thread {
		return Err(Error::TransactionPending);
	}
	Ok(task)
}

/// The caller has frozen membership (Thread deletion or a locked team).
/// Reserve the live Tasks in a stable order before touching any Run. A Task
/// ending between discovery and acquisition no longer needs cancellation.
pub(crate) async fn active(
	tx: &mut dyn TransactionExecutor,
	scope: SimpleExpr,
) -> Result<Vec<Task>> {
	let ids = native::query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("tasks")
			.and_where(scope)
			.and_where(Expr::col("status").is_not_in([
				"COMPLETED",
				"FAILED",
				"CANCELLED",
				"ABANDONED",
			]))
			.order_by("id", Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
	.await?;
	let mut locked = Vec::with_capacity(ids.len());
	for id in ids {
		let task = task(&mut *tx, id).await?;
		if !task.status.is_terminal() {
			locked.push(task);
		}
	}
	Ok(locked)
}

/// Local admission participates even when no Run exists yet. There is no
/// task_id FK on task_executions (a peer's Home can live in another Cell).
pub(crate) async fn runs(tx: &mut dyn TransactionExecutor, task: Uuid) -> Result<()> {
	// gate_remote_task_terminal takes UPDATE, including for terminal Runs.
	native::query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("task_executions")
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.order_by("tenant", Order::Asc)
			.order_by("id", Order::Asc)
			.lock(LockType::Update)
			.lock_behavior(LockBehavior::Nowait)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
	.await?;
	Ok(())
}

/// Reserve only the live producers notified by aidash_thread_task_activation
/// (execution/0150). This is the same key as RunInput::request_wake.
pub(super) async fn wakes(tx: &mut dyn TransactionExecutor, task: Uuid) -> Result<()> {
	let mut targets = std::collections::BTreeSet::new();
	for (table, resource, run) in [
		("authorization_task_origins", "task_id", "source_run_id"),
		("authorization_run_outputs", "resource_id", "run_id"),
	] {
		let mut query = Query::select();
		query
			.column(("task_executions", "id"))
			.from(table)
			.inner_join(
				"task_executions",
				Expr::col((table, run))
					.equals(("task_executions", "id"))
					.and(Expr::col((table, "tenant")).equals(("task_executions", "tenant"))),
			)
			.and_where(Expr::col((table, resource)).eq(Expr::value(task)))
			.and_where(Expr::col(("task_executions", "phase")).is_not_in([
				"COMPLETED",
				"FAILED",
				"CANCELLED",
			]));
		if table == "authorization_run_outputs" {
			query.and_where(Expr::col("resource_kind").eq("delegated_task"));
		}
		targets.extend(
			native::query_scalar::<Uuid>(&query.to_string(PostgresQueryBuilder))
				.scalar_all(&mut *tx)
				.await?,
		);
	}
	for target in targets {
		let acquired = native::query_scalar::<bool>(
			&Query::select()
				.expr(SimpleExpr::CustomWithExpr(
					"pg_try_advisory_xact_lock(hashtextextended(?, ?))".into(),
					vec![
						Expr::value(format!("aidash:thread-wait:{target}")).into(),
						Expr::value(71_500_644_i64).into(),
					],
				))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut *tx)
		.await?;
		if !acquired {
			return Err(advisory_busy("Task wake"));
		}
	}
	Ok(())
}

pub(crate) async fn terminal(tx: &mut dyn TransactionExecutor, task: &Task) -> Result<()> {
	runs(tx, task.id).await?;
	after_runs(tx, task).await
}

/// Bulk stops acquire all affected Runs and their Subnodes before entering
/// storage. The worker also needs to recheck its lease at that boundary.
pub(crate) async fn after_runs(tx: &mut dyn TransactionExecutor, task: &Task) -> Result<()> {
	// A remote completion consumes the exact input receipts while the Home
	// Task is protected. Never wait behind an acknowledgement after Fold.
	native::query_scalar::<Uuid>(
		&Query::select()
			.column("run_id")
			.from("remote_run_message_fences")
			.and_where(Expr::col("task_id").eq(Expr::value(task.id)))
			.order_by("idempotency_key", Order::Asc)
			.lock(LockType::Update)
			.lock_behavior(LockBehavior::Nowait)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
	.await?;
	wakes(tx, task.id).await?;
	super::super::task_pods::lock_for_finalization(tx, task).await
}

/// The statement trigger on task INSERT takes this schema-wide key. Take
/// it before the parent row, even when the caller already owns a Card.
pub(super) async fn hierarchy(tx: &mut dyn TransactionExecutor, thread: Uuid) -> Result<()> {
	use reinhardt::query::IntoIden as _;
	let acquired = native::query_scalar::<bool>(
		&Query::select()
			.expr(SimpleExpr::FunctionCall(
				"pg_try_advisory_xact_lock".into_iden(),
				vec![
					Expr::value(70_721_021_i32).into(),
					SimpleExpr::FunctionCall(
						"hashtext".into_iden(),
						vec![Expr::value("public").into()],
					),
				],
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await?;
	if !acquired {
		return Err(advisory_busy("Task hierarchy"));
	}
	// The insert trigger locks conducted Threads even for child Tasks.
	let conducted = native::query_scalar::<bool>(
		&Query::select()
			.column("conducted")
			.from("threads")
			.and_where(Expr::col("id").eq(Expr::value(thread)))
			.lock(LockType::KeyShare)
			.lock_behavior(LockBehavior::Nowait)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	if conducted == Some(true) {
		lock_conducted(tx, thread).await?;
	}
	Ok(())
}

async fn lock_conducted(tx: &mut dyn TransactionExecutor, thread: Uuid) -> Result<()> {
	// guard_conducted_task_write and close_conducted_thread (0074).
	native::query(
		&Query::select()
			.column("id")
			.from("threads")
			.and_where(Expr::col("id").eq(Expr::value(thread)))
			.lock(LockType::NoKeyUpdate)
			.lock_behavior(LockBehavior::Nowait)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *tx)
	.await?;
	Ok(())
}
