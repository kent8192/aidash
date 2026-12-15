//! Recoverable stops for the exact remote Tasks of a planned team.
use crate::{Error, Result, database::native, federation::Federation};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::{Task, TaskStatus};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, LockType, OnConflict, Order, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};
use uuid::Uuid;

const JOBS: &str = "task_plan_node_stops";

pub(crate) async fn enqueue(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	subnode: Uuid,
	conductor: Uuid,
	tasks: impl Iterator<Item = Uuid>,
) -> Result<()> {
	let mut query = Query::insert();
	query.into_table(Alias::new(JOBS)).columns(
		[
			"task_id",
			"tenant",
			"card_id",
			"conductor_run_id",
			"retry_at",
		]
		.map(Alias::new),
	);
	let mut tasks = tasks.peekable();
	if tasks.peek().is_none() {
		return Ok(());
	}
	for task in tasks {
		query.values_panic([
			Expr::value(task),
			Expr::value(tenant),
			Expr::value(subnode),
			Expr::value(conductor),
			Expr::value(chrono::Utc::now()),
		]);
	}
	query.on_conflict(
		OnConflict::column(Alias::new("task_id"))
			.do_nothing()
			.to_owned(),
	);
	native::query(&query.to_string(PostgresQueryBuilder))
		.execute(tx)
		.await?;
	Ok(())
}

pub(crate) async fn requested(tx: &mut dyn TransactionExecutor, task: Uuid) -> Result<bool> {
	let job: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("task_id"))
			.from(Alias::new(JOBS))
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?;
	Ok(job.is_some())
}

pub(crate) async fn requested_for_grant(
	tx: &mut dyn TransactionExecutor,
	grant: Uuid,
) -> Result<bool> {
	let task: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("task_id"))
			.from(Alias::new("authorization_remote_grants"))
			.and_where(Expr::col("id").eq(Expr::value(grant)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await?;
	match task {
		Some(task) => requested(tx, task).await,
		None => Ok(false),
	}
}

pub(in super::super) async fn pending(
	tx: &mut dyn TransactionExecutor,
	tasks: impl Iterator<Item = Uuid>,
) -> Result<bool> {
	let mut tasks = tasks.peekable();
	if tasks.peek().is_none() {
		return Ok(false);
	}
	let job: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("task_id"))
			.from(Alias::new(JOBS))
			.and_where(Expr::col("task_id").is_in(tasks.map(Expr::value)))
			.and_where(Expr::col("confirmed_at").is_null())
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?;
	Ok(job.is_some())
}

pub(crate) async fn reconcile(f: &Federation) -> Result<()> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::GenerationReconcile);
	let jobs: Vec<(Uuid, String, Uuid, Uuid)> = native::query_as(
		&Query::select()
			.columns(["task_id", "tenant", "card_id", "conductor_run_id"].map(Alias::new))
			.from(Alias::new(JOBS))
			.and_where(Expr::col("retry_at").lte(Expr::current_timestamp()))
			.and_where(Expr::col("confirmed_at").is_null())
			.order_by(Alias::new("retry_at"), Order::Asc)
			.order_by(Alias::new("task_id"), Order::Asc)
			.limit(16)
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["task_id", "tenant", "card_id", "conductor_run_id"])
	.fetch_all(f.store.pool.in_scope(&scope))
	.await?;
	for (task, tenant, subnode, conductor) in jobs {
		let scope = TenancyScope::tenant(&tenant)?;
		let reserved = native::query(
			&Query::update()
				.table(Alias::new(JOBS))
				.value_expr(
					Alias::new("retry_at"),
					Expr::current_timestamp().add(Expr::value("30 seconds").cast_as("interval")),
				)
				.and_where(Expr::col("task_id").eq(Expr::value(task)))
				.and_where(Expr::col("retry_at").lte(Expr::current_timestamp()))
				.and_where(Expr::col("confirmed_at").is_null())
				.to_string(PostgresQueryBuilder),
		)
		.execute(f.store.pool.in_scope(&scope))
		.await?;
		if reserved.rows_affected() == 0 {
			continue;
		}
		if let Err(error) = settle(f, &scope, &tenant, task, subnode, conductor).await {
			tracing::warn!(%task, %error, "Task Plan Node stop remains queued");
		}
	}
	super::super::migration::nodes::reconcile(f, &scope).await
}

async fn settle(
	f: &Federation,
	scope: &TenancyScope,
	tenant: &str,
	task_id: Uuid,
	subnode: Uuid,
	conductor: Uuid,
) -> Result<()> {
	let mut tx = f.store.pool.begin(scope).await?;
	crate::authorization::Authorization::load_with_mode(&mut tx, tenant, true).await?;
	crate::transactions::gate::read_in(&mut tx).await?;
	let task: Option<Task> = crate::database::query_as(
		&Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(task_id)))
			.lock(LockType::Update)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *tx)
	.await?;
	let Some(task) = task else {
		native::query(
			&Query::delete()
				.from_table(Alias::new(JOBS))
				.and_where(Expr::col("task_id").eq(Expr::value(task_id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await?;
		tx.commit().await?;
		return Ok(());
	};
	let recorded_subnode: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("node_handoff_card_id"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("id").eq(Expr::value(task.id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await?;
	if recorded_subnode != Some(subnode) {
		return Err(Error::Forbidden);
	}

	// Grant preparation locks this Task and checks its status again before
	// inserting a grant. Close unclaimed work under that same lock.
	if task.status == TaskStatus::Open {
		f.store
			.transition_in(
				&mut tx,
				task.id,
				task.revision,
				&task.created_by,
				TaskStatus::Cancelled,
			)
			.await?;
	}
	// Returning the completed result is itself evidence that the peer ended.
	let grants: Vec<Uuid> = if task.status == TaskStatus::Completed {
		vec![]
	} else {
		native::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("authorization_remote_grants"))
				.and_where(Expr::col("task_id").eq(Expr::value(task.id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(&mut *tx)
		.await?
	};
	tx.commit().await?;
	let mut settled = true;
	for grant in grants {
		settled &= crate::apps::identity::repositories::home_execution::stop_planned_grant(
			f, tenant, grant,
		)
		.await?;
	}
	if !settled {
		return Ok(());
	}
	crate::apps::execution::models::subnode_journal::batch::transaction!(
		&f.store.pool,
		scope,
		async |tx| {
			let complete: Option<String> = native::query_scalar(
				&Query::select()
					.column(Alias::new("status"))
					.from(Alias::new("tasks"))
					.and_where(Expr::col("id").eq(Expr::value(task_id)))
					.and_where(Expr::col("status").is_in([
						"COMPLETED",
						"FAILED",
						"CANCELLED",
						"ABANDONED",
					]))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut **tx)
			.await?;
			if let Some(status) = complete {
				let confirmed = native::query(
					&Query::update()
						.table(Alias::new(JOBS))
						.value_expr(Alias::new("confirmed_at"), Expr::current_timestamp())
						.and_where(Expr::col("confirmed_at").is_null())
						.and_where(Expr::col("task_id").eq(Expr::value(task_id)))
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut **tx)
				.await?;
				if confirmed.rows_affected() == 1 {
					if let Some(mut subnode) =
						super::super::journal::read(&mut **tx, subnode).await?
						&& subnode.state.pending_node_stops.contains(&task_id)
					{
						subnode
							.change(
								&mut **tx,
								aidash_domain::topology::journal::Change::NodeStopConfirmed {
									task: task_id,
								},
								format!("node-stop-confirmed:{task_id}"),
							)
							.await?;
					}
					crate::apps::execution::models::RunInput::request_wake(
						&mut **tx,
						conductor,
						&format!("thread_task:{task_id}:{status}"),
					)
					.await?;
				}
			}
			Ok(())
		},
	)
	.await?;
	f.notify.notify_waiters();
	Ok(())
}
