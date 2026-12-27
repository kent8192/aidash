//! Local Task lifecycle lock order. The caller may already own a worker Run or
//! a Journal. Never queue behind an earlier resource in that transaction.
use crate::database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking};
use crate::{Error, Result, database::native};
use aidash_domain::Task;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait as _, IntoIden as _, Order, PostgresQueryBuilder, Query,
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
			.and_where(
				Expr::col(("threads", "id")).in_subquery(
					Query::select()
						.column("thread_id")
						.from("tasks")
						.and_where(Expr::col("id").eq(Expr::value(id)))
						.to_owned(),
				),
			)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?
	.ok_or_else(|| Error::NotFound("task".into()))?;
	let thread: Uuid = location.try_get("id")?;
	let tenant: String = location.try_get("tenant")?;
	let node: String = location.try_get("node")?;
	let conducted: bool = location.try_get("conducted")?;
	// Lock conducted Threads at Share before event_keys takes KeyShare on the
	// same row, avoiding a KeyShare -> Share mode upgrade.
	if conducted {
		lock_conducted(tx, thread).await?;
	}
	// Only the scoped security-definer function can lock Directory rows as a worker.
	lock_order::lock_event_keys(tx, &tenant, Some(&node), Some(thread)).await?;
	if !conducted {
		let now_conducted: bool = native::query_scalar(
			&Query::select()
				.column("conducted")
				.from("threads")
				.and_where(Expr::col("id").eq(Expr::value(thread)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut *tx)
		.await?;
		if now_conducted {
			return Err(Error::TransactionPending);
		}
	}
	let mut task_query = Query::select();
	task_query
		.column(ColumnRef::Asterisk)
		.from("tasks")
		.and_where(Expr::col("id").eq(Expr::value(id)));
	let row = crate::database::contention::row(
		"tasks",
		id,
		lock_order::query_one(
			tx,
			LockResource::Tasks,
			vec![LockKey::Uuid(id)],
			LockMode::Update,
			Some(NonBlocking::Nowait),
			task_query,
		),
	)
	.await?;
	let task: Task = serde_json::from_value(
		reinhardt::db::orm::QueryRow::from_backend_row(row.into_inner()).data,
	)?;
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

/// Locks the inbox head of every Run of `task`, as gate_remote_task_terminal
/// does when the Task ends (execution 0315), so no input is admitted past
/// that check. Senders lock the same head before they insert an input.
/// Inbox heads are leaf locks: this waits, and only NOWAIT locks follow it.
/// Local admission participates even when no Run exists yet. There is no
/// task_id FK on task_executions (a peer's Home can live in another Cell).
pub(crate) async fn run_inboxes(tx: &mut dyn TransactionExecutor, task: Uuid) -> Result<()> {
	task_inboxes(tx, &[task]).await
}

/// [`run_inboxes`] for every one of `tasks`, whose Runs share one key order.
pub(crate) async fn task_inboxes(tx: &mut dyn TransactionExecutor, tasks: &[Uuid]) -> Result<()> {
	if tasks.is_empty() {
		return Ok(());
	}
	let runs = native::query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("task_executions")
			.and_where(Expr::col("task_id").is_in(tasks.iter().copied().map(Expr::value)))
			.order_by("id", Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
	.await?;
	for run in runs {
		crate::apps::execution::models::RunInbox::lock_ordered(&mut *tx, run).await?;
	}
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
		let acquired = lock_order::try_advisory_xact(
			tx,
			LockResource::AdvisoryThreadWait,
			LockKey::Uuid(target),
			vec![SimpleExpr::FunctionCall(
				"hashtextextended".into_iden(),
				vec![
					Expr::value(format!("aidash:thread-wait:{target}")).into(),
					Expr::value(71_500_644_i64).into(),
				],
			)],
		)
		.await?;
		if !acquired {
			return Err(advisory_busy("Task wake"));
		}
	}
	Ok(())
}

pub(crate) async fn terminal(tx: &mut dyn TransactionExecutor, task: &Task) -> Result<()> {
	run_inboxes(tx, task.id).await?;
	after_runs(tx, task).await
}

/// Bulk stops acquire all affected Runs and their Subnodes before entering
/// storage. The worker also needs to recheck its lease at that boundary.
pub(crate) async fn after_runs(tx: &mut dyn TransactionExecutor, task: &Task) -> Result<()> {
	// A remote completion consumes the exact input receipts while the Home
	// Task is protected. Never wait behind an acknowledgement after Fold.
	let mut fence_query = Query::select();
	fence_query
		.column("run_id")
		.from("remote_run_message_fences")
		.and_where(Expr::col("task_id").eq(Expr::value(task.id)))
		.order_by("idempotency_key", Order::Asc);
	lock_order::scalar_all::<Uuid>(
		tx,
		LockResource::RemoteRunMessageFences,
		vec![LockKey::Uuid(task.id)],
		LockMode::Update,
		Some(NonBlocking::Nowait),
		fence_query,
	)
	.await?;
	wakes(tx, task.id).await?;
	super::super::task_pods::lock_for_finalization(tx, task).await?;
	super::super::tools::script::settlement::task_ended(tx, task.id).await
}

pub(super) async fn receiving_completion_pending(
	tx: &mut dyn TransactionExecutor,
	thread: Uuid,
) -> Result<bool> {
	// orm-query-exception: subquery ties the frozen Run to this exact receiving Thread.
	let admission = Query::select()
		.column("incoming_admission")
		.from("threads")
		.and_where(Expr::col("id").eq(Expr::value(thread)))
		.to_owned();
	let pending = Query::select()
		.column("id")
		.from("task_executions")
		.and_where(Expr::col("id").in_subquery(admission))
		.and_where(Expr::cust("context->'final_settlement' IS NOT NULL"))
		.and_where(Expr::cust("context->'final_completion' IS NOT NULL"))
		.to_owned();
	native::query_scalar(
		&Query::select()
			.expr(Expr::exists(pending))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(tx)
	.await
}

/// A new Task's conducted Thread must stay open until the insert commits.
/// guard_conducted_task_write shares the row; take it first, without
/// waiting. The trigger takes the Thread hierarchy key only for an INSERT
/// with both a parent and dependencies (execution 0315).
pub(super) async fn insert_target(tx: &mut dyn TransactionExecutor, thread: Uuid) -> Result<()> {
	let conducted = native::query_scalar::<bool>(
		&Query::select()
			.column("conducted")
			.from("threads")
			.and_where(Expr::col("id").eq(Expr::value(thread)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	match conducted {
		Some(true) => lock_conducted(tx, thread).await?,
		Some(false) => {
			let mut query = Query::select();
			query
				.column("conducted")
				.from("threads")
				.and_where(Expr::col("id").eq(Expr::value(thread)));
			let locked = lock_order::scalar_optional::<bool>(
				tx,
				LockResource::Threads,
				vec![LockKey::Uuid(thread)],
				LockMode::KeyShare,
				Some(NonBlocking::Nowait),
				query,
			)
			.await?;
			if locked == Some(true) {
				return Err(Error::TransactionPending);
			}
		}
		None => {}
	}
	Ok(())
}

async fn lock_conducted(tx: &mut dyn TransactionExecutor, thread: Uuid) -> Result<()> {
	// guard_conducted_task_write (execution 0315) shares the row.
	let mut query = Query::select();
	query
		.column(Alias::new("id"))
		.from("threads")
		.and_where(Expr::col("id").eq(Expr::value(thread)));
	crate::database::contention::row(
		"threads",
		thread,
		lock_order::query_one(
			tx,
			LockResource::Threads,
			vec![LockKey::Uuid(thread)],
			LockMode::Share,
			Some(NonBlocking::Nowait),
			query,
		),
	)
	.await?;
	Ok(())
}
