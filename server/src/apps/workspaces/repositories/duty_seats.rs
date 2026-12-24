//! Persistence of the Duties a Topology document holds (#1659, ADR 0264).
//!
//! The transaction that applies a document holds its Task already, so it never
//! takes a Duty's row: it only marks a seat as ended, and the scheduler ends the
//! Duty in the order every other writer locks it.
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use chrono::{DateTime, Utc};
use reinhardt::db::{backends::TransactionExecutor, orm::Model};
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SelectStatement,
};
use uuid::Uuid;

use crate::apps::workspaces::models::duty_seats::DutySeat;
use crate::database::native::{self, Pool};
use crate::{Error, Result};

fn framework(error: impl Into<reinhardt::core::exception::Error>) -> Error {
	Error::from(error.into())
}

/// What the current document of `thread` holds.
pub(crate) async fn open(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	thread: Uuid,
) -> Result<Vec<DutySeat>> {
	DutySeat::objects()
		.filter(DutySeat::field_tenant().eq(tenant.to_owned()))
		.filter(DutySeat::field_thread_id().eq(thread))
		.filter(DutySeat::field_ended_at().is_null())
		.filter(DutySeat::field_settled_at().is_null())
		.order_by(&["name"])
		.all_with_executor(tx)
		.await
		.map_err(framework)
}

pub(crate) async fn insert(tx: &mut dyn TransactionExecutor, seat: &DutySeat) -> Result<()> {
	DutySeat::objects()
		.insert_with_executor(tx, seat)
		.await
		.map_err(framework)?;
	Ok(())
}

/// Saves what the document says about a seat that keeps its Duty.
pub(crate) async fn rewrite(
	tx: &mut dyn TransactionExecutor,
	seat: Uuid,
	send_result: bool,
	wait: Option<Uuid>,
) -> Result<()> {
	// orm-query-exception: the scheduler may settle the row meanwhile, and saving the whole model would undo it
	native::query(
		&Query::update()
			.table(Alias::new("duty_seats"))
			.value(Alias::new("send_result"), send_result)
			.value(Alias::new("wait_id"), wait)
			.and_where(Expr::col("id").eq(Expr::value(seat)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}

/// Marks seats of `thread` as ended and stops waiting for their events: those
/// in `seats`, or all of them.
pub(crate) async fn end(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	thread: Uuid,
	seats: Option<&[Uuid]>,
) -> Result<()> {
	if seats.is_some_and(<[Uuid]>::is_empty) {
		return Ok(());
	}
	let ending = |column: &str| {
		// orm-query-exception: used as a subquery of an update
		let mut select = Query::select();
		select
			.column(Alias::new(column))
			.from(Alias::new("duty_seats"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("thread_id").eq(Expr::value(thread)))
			.and_where(Expr::col("ended_at").is_null())
			.and_where(Expr::col("settled_at").is_null());
		if let Some(seats) = seats {
			select.and_where(Expr::col("id").is_in(seats.iter().copied().map(Expr::value)));
		}
		select
	};
	release(
		&mut *tx,
		ending("wait_id")
			.and_where(Expr::col("wait_id").is_not_null())
			.to_owned(),
	)
	.await?;
	// orm-query-exception: the rows to end are a subquery, and only this column may change
	native::query(
		&Query::update()
			.table(Alias::new("duty_seats"))
			.value(Alias::new("ended_at"), Utc::now())
			.and_where(Expr::col("id").in_subquery(ending("id")))
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}

/// Stops waiting for the events `waits` selects, unless they already came.
async fn release(tx: &mut dyn TransactionExecutor, waits: SelectStatement) -> Result<()> {
	// orm-query-exception: the rows to release are a subquery
	native::query(
		&Query::update()
			.table(Alias::new("duty_plan_waits"))
			.value(Alias::new("released_at"), Utc::now())
			.and_where(Expr::col("id").in_subquery(waits))
			.and_where(Expr::col("event_id").is_null())
			.and_where(Expr::col("released_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}

/// [`release`] for one wait a document replaced.
pub(crate) async fn release_wait(tx: &mut dyn TransactionExecutor, wait: Uuid) -> Result<()> {
	release(
		tx,
		// orm-query-exception: used as a subquery of an update
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("duty_plan_waits"))
			.and_where(Expr::col("id").eq(Expr::value(wait)))
			.to_owned(),
	)
	.await
}

/// The document id of a Duty whose event `card` still waits for.
pub(crate) async fn awaited(
	tx: &mut dyn TransactionExecutor,
	card: Uuid,
) -> Result<Option<String>> {
	native::query_scalar(
		&Query::select()
			.column((Alias::new("duty_seats"), Alias::new("name")))
			.from(Alias::new("duty_seats"))
			.inner_join(
				Alias::new("duty_plan_waits"),
				Expr::col((Alias::new("duty_plan_waits"), Alias::new("id")))
					.equals((Alias::new("duty_seats"), Alias::new("wait_id"))),
			)
			.and_where(
				Expr::col((Alias::new("duty_plan_waits"), Alias::new("thread_id")))
					.eq(Expr::value(card)),
			)
			.and_where(Expr::col((Alias::new("duty_plan_waits"), Alias::new("event_id"))).is_null())
			.and_where(
				Expr::col((Alias::new("duty_plan_waits"), Alias::new("released_at"))).is_null(),
			)
			.and_where(Expr::col((Alias::new("duty_seats"), Alias::new("ended_at"))).is_null())
			.order_by((Alias::new("duty_seats"), Alias::new("name")), Order::Asc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await
}

/// Whether a document created this Duty.
pub(crate) async fn created(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
) -> Result<bool> {
	Ok(DutySeat::objects()
		.filter(DutySeat::field_tenant().eq(tenant.to_owned()))
		.filter(DutySeat::field_duty_id().eq(duty))
		.filter(DutySeat::field_standing().eq(false))
		.limit(1)
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.pop()
		.is_some())
}

/// Seats that still ask for something: ended ones, those whose Card is done and
/// those whose team is done and sends its result. Oldest first, across Tenants.
pub(crate) async fn due(pool: &Pool, limit: u64) -> Result<Vec<(String, Uuid)>> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::DutyTicks);
	let open = || {
		// orm-query-exception: used as a subquery
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("tasks"))
			.and_where(Expr::col("status").is_in(["OPEN", "CLAIMED", "RUNNING", "BLOCKED"]))
			.to_owned()
	};
	// orm-query-exception: filters by subqueries on another table
	native::query_as(
		&Query::select()
			.columns(["tenant", "id"].map(Alias::new))
			.from(Alias::new("duty_seats"))
			.and_where(Expr::col("settled_at").is_null())
			.and_where(
				Expr::col("ended_at")
					.is_not_null()
					.or(Expr::col("root_task_id").not_in_subquery(open()))
					.or(Expr::col("send_result")
						.eq(true)
						.and(Expr::col("task_id").not_in_subquery(open()))),
			)
			.order_by(Alias::new("created_at"), Order::Asc)
			.order_by(Alias::new("id"), Order::Asc)
			.limit(limit)
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["tenant", "id"])
	.fetch_all(pool.in_scope(&scope))
	.await
}

/// A seat nobody settled yet, read under the Duty's lock when it has one.
pub(crate) async fn unsettled(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
) -> Result<Option<DutySeat>> {
	Ok(DutySeat::objects()
		.filter(DutySeat::field_tenant().eq(tenant.to_owned()))
		.filter(DutySeat::field_id().eq(id))
		.filter(DutySeat::field_settled_at().is_null())
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.pop())
}

/// Whether this call settled the seat: another replica may have been first.
pub(crate) async fn settle(
	tx: &mut dyn TransactionExecutor,
	id: Uuid,
	now: DateTime<Utc>,
) -> Result<bool> {
	// orm-query-exception: a conditional update decides which replica settles the seat
	Ok(native::query(
		&Query::update()
			.table(Alias::new("duty_seats"))
			.value(Alias::new("settled_at"), now)
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("settled_at").is_null())
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?
	.rows_affected()
		== 1)
}

/// The Runs a Duty started that nobody asked to stop yet.
pub(crate) async fn working(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
) -> Result<Vec<Uuid>> {
	native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
			.and_where(Expr::col("control").ne("CANCELLED"))
			.and_where(
				Expr::col("task_id").in_subquery(
					Query::select()
						.column(Alias::new("task_id"))
						.from(Alias::new("duty_ticks"))
						.and_where(Expr::col("tenant").eq(tenant.to_owned()))
						.and_where(Expr::col("duty_id").eq(Expr::value(duty)))
						.and_where(Expr::col("task_id").is_not_null())
						.to_owned(),
				),
			)
			.order_by(Alias::new("id"), Order::Asc)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(tx)
	.await
}
