//! Persistence of the Duties a Topology document holds (#1659, ADR 0266).
//!
//! The transaction that applies a document holds its Task already, so it never
//! takes a Duty's row: it only marks a seat as ended, and the scheduler ends the
//! Duty in the order every other writer locks it.
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use chrono::{DateTime, Utc};
use reinhardt::db::{backends::TransactionExecutor, orm::Model};
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SelectStatement, SimpleExpr,
};
use uuid::Uuid;

use crate::apps::workspaces::models::{duty_plan_waits::DutyPlanWait, duty_seats::DutySeat};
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

/// Saves what the document says about a seat that keeps its Duty. The result of a Task
/// that is done is owed already, so dropping `send_result` then changes nothing.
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
			.value_expr(
				Alias::new("send_result"),
				if send_result {
					Expr::value(true).into()
				} else {
					owed()
				},
			)
			.value(Alias::new("wait_id"), wait)
			.and_where(Expr::col("id").eq(Expr::value(seat)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}

/// Whether a seat that ends now still has to send its team's result: it is not
/// settled yet, the Task that reached it is done, and the scheduler has yet to
/// tell the Duty.
fn owed() -> SimpleExpr {
	Expr::col("send_result")
		.eq(true)
		.and(Expr::col("settled_at").is_null())
		.and(Expr::col("task_id").not_in_subquery(open_tasks()))
}

/// Marks seats of `thread` as ended and stops waiting for their events: those
/// in `seats`, or all of them. Settled rows may still hold an unanswered wait
/// (for example a standing Duty whose Task finished before its event arrived),
/// so retirement releases their wait and sets `ended_at` without resending a
/// result.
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
			.and_where(Expr::col("ended_at").is_null());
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
	// orm-query-exception: the rows to end are a subquery, and only these columns may change
	native::query(
		&Query::update()
			.table(Alias::new("duty_seats"))
			.value(Alias::new("ended_at"), Utc::now())
			.value_expr(Alias::new("send_result"), owed())
			.and_where(Expr::col("id").in_subquery(ending("id")))
			.to_string(PostgresQueryBuilder),
	)
	.execute(tx)
	.await?;
	Ok(())
}

/// What a stop of the team on `thread` leaves of its Duties: the ones its document
/// created end, and nothing waits for an event any more. A standing Duty stays named
/// until the Task ends, so it still learns what came of the team.
pub(crate) async fn stop(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	thread: Uuid,
) -> Result<()> {
	let open = open(&mut *tx, tenant, thread).await?;
	for wait in open.iter().filter_map(|seat| seat.wait_id) {
		release_wait(&mut *tx, wait).await?;
	}
	let created: Vec<Uuid> = open
		.iter()
		.filter(|seat| !seat.standing)
		.map(|seat| seat.id)
		.collect();
	end(tx, tenant, thread, Some(&created)).await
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

/// Whether `run` registered this wait and nothing gave it up since. A new Run of the
/// Card waits on its own.
pub(crate) async fn waits_for(
	tx: &mut dyn TransactionExecutor,
	wait: Uuid,
	run: Uuid,
) -> Result<bool> {
	Ok(!DutyPlanWait::objects()
		.filter(DutyPlanWait::field_id().eq(wait))
		.filter(DutyPlanWait::field_run_id().eq(run))
		.filter(DutyPlanWait::field_released_at().is_null())
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.is_empty())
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

/// Which of `duties` were created by a Topology document (Duty Seats).
pub(crate) async fn created_among(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duties: &[Uuid],
) -> Result<std::collections::HashSet<Uuid>> {
	if duties.is_empty() {
		return Ok(Default::default());
	}
	Ok(DutySeat::objects()
		.filter(DutySeat::field_tenant().eq(tenant.to_owned()))
		.filter(DutySeat::field_standing().eq(false))
		.filter(DutySeat::field_duty_id().is_in(duties.to_vec()))
		.all_with_executor(tx)
		.await
		.map_err(framework)?
		.into_iter()
		.map(|seat| seat.duty_id)
		.collect())
}

/// The Tasks that are not done, as a subquery.
fn open_tasks() -> SelectStatement {
	// orm-query-exception: used as a subquery
	Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("tasks"))
		.and_where(Expr::col("status").is_in(["OPEN", "CLAIMED", "RUNNING", "BLOCKED"]))
		.to_owned()
}

/// Whether the row of `duties` in the surrounding query is a Duty Seat whose
/// document let it go or whose Card is done. It holds from the moment that
/// commits, so such a Duty starts nothing while the scheduler has yet to end it.
pub(crate) fn over() -> Expr {
	let column = |table: &str, name: &str| Expr::col((Alias::new(table), Alias::new(name)));
	Expr::exists(
		// orm-query-exception: a correlated subquery
		Query::select()
			.expr(Expr::value(1_i32))
			.from(Alias::new("duty_seats"))
			.and_where(
				column("duty_seats", "tenant").equals((Alias::new("duties"), Alias::new("tenant"))),
			)
			.and_where(
				column("duty_seats", "duty_id").equals((Alias::new("duties"), Alias::new("id"))),
			)
			.and_where(column("duty_seats", "standing").eq(false))
			.and_where(
				column("duty_seats", "ended_at").is_not_null().or(column(
					"duty_seats",
					"root_task_id",
				)
				.not_in_subquery(open_tasks())),
			)
			.to_owned(),
	)
}

/// [`over`] for one Duty.
pub(crate) async fn is_over(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	duty: Uuid,
) -> Result<bool> {
	Ok(native::query_scalar::<Uuid>(
		// orm-query-exception: filters by a correlated subquery
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("duties"))
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("id").eq(Expr::value(duty)))
			.and_where(over())
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?
	.is_some())
}

/// Whether nothing open still holds this seat back from settlement. A standing seat
/// that still owes its team's result waits for `task_id`, even if `root_task_id`
/// closed first.
fn ready_to_settle() -> Condition {
	Condition::any()
		.add(Expr::col("ended_at").is_not_null())
		.add(
			Condition::all()
				.add(Expr::col("root_task_id").not_in_subquery(open_tasks()))
				.add(
					Expr::col("standing")
						.eq(false)
						.or(Expr::col("send_result").eq(false)),
				),
		)
		.add(
			Condition::all()
				.add(Expr::col("send_result").eq(true))
				.add(Expr::col("task_id").not_in_subquery(open_tasks())),
		)
}

/// Seats that still ask for something: ended ones, those whose Card is done and
/// those whose team is done and sends its result. Oldest first, across Tenants,
/// from past the `(created_at, id)` a previous page ended at.
pub(crate) async fn due(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	after: Option<(DateTime<Utc>, Uuid)>,
	limit: u64,
) -> Result<Vec<(String, Uuid, DateTime<Utc>)>> {
	let scope = TenancyScope::Deployment(DeploymentScopeReason::DutyTicks);
	// orm-query-exception: filters by subqueries on another table
	let mut due = Query::select();
	due.columns(["tenant", "id", "created_at"].map(Alias::new))
		.from(Alias::new("duty_seats"))
		.and_where(Expr::col("settled_at").is_null())
		.cond_where(ready_to_settle())
		.order_by(Alias::new("created_at"), Order::Asc)
		.order_by(Alias::new("id"), Order::Asc)
		.limit(limit);
	// An empty condition would leave a dangling AND.
	if let Some((at, id)) = after {
		due.cond_where(
			Condition::any()
				.add(Expr::col("created_at").gt(Expr::value(at)))
				.add(
					Condition::all()
						.add(Expr::col("created_at").eq(Expr::value(at)))
						.add(Expr::col("id").gt(Expr::value(id))),
				),
		);
	}
	native::query_as(&due.to_string(PostgresQueryBuilder))
		.columns(&["tenant", "id", "created_at"])
		.fetch_all(pool.in_scope_with(outside, &scope))
		.await
}

/// A seat nobody settled yet. A document may end it at any time: what it owes is
/// decided by the row [`settle`] returns.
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

/// Settles the seat and returns it as it was at that moment, or None when another
/// replica was first or `task_id` has not finished yet. A document that ended it
/// since [`unsettled`] read it is in it.
pub(crate) async fn settle(
	tx: &mut dyn TransactionExecutor,
	id: Uuid,
	now: DateTime<Utc>,
) -> Result<Option<DutySeat>> {
	// orm-query-exception: a conditional update decides which replica settles the seat
	native::query(
		&Query::update()
			.table(Alias::new("duty_seats"))
			.value(Alias::new("settled_at"), now)
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("settled_at").is_null())
			.cond_where(ready_to_settle())
			.returning_all()
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(tx)
	.await?
	.map(native::Row::into_model)
	.transpose()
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
