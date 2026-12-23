//! Tenant-controlled reach of built-in cross-Run memory.
mod requester;
use crate::database::lock_order::{self, GatewayLock, LockKey, LockMode, LockResource};
use crate::{Error, Result, database::native};
use aidash_domain::memory::Bank;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
pub(crate) use requester::may_read;
use uuid::Uuid;

/// The Duty that owns the requesting Run's Task, if any. A Duty's facts cross
/// every Thread of that Duty even where the Tenant keeps memory per Thread.
pub(crate) async fn run_duty(
	lease: &mut super::access::Lease<'_>,
	run: &aidash_domain::RunMetadata,
	tenant: &str,
) -> Result<Option<Uuid>> {
	task_duty(lease, run.task_id, run.thread_id, tenant).await
}

async fn task_duty(
	lease: &mut super::access::Lease<'_>,
	task: Uuid,
	thread: Uuid,
	tenant: &str,
) -> Result<Option<Uuid>> {
	let card_duty = crate::apps::workspaces::repositories::duties::own_duty(
		Expr::col(("tasks", "thread_id")).into(),
		Expr::col(("tasks", "tenant")).into(),
	);
	Ok(native::query_scalar(
		&Query::select()
			.expr(reinhardt::query::Func::coalesce(vec![
				Expr::col(("tasks", "duty_id")).into(),
				card_duty,
			]))
			.from("tasks")
			.and_where(Expr::col(("tasks", "id")).eq(Expr::value(task)))
			.and_where(Expr::col(("tasks", "thread_id")).eq(Expr::value(thread)))
			.and_where(Expr::col(("tasks", "tenant")).eq(tenant))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **lease.tx())
	.await?
	.flatten())
}

pub(crate) fn duty_threads(tenant: &str, duty: Uuid) -> reinhardt::query::SelectStatement {
	let cards = Query::select()
		.distinct()
		.column("thread_id")
		.from("tasks")
		.and_where(Expr::col("tenant").eq(tenant))
		.and_where(Expr::col("duty_id").eq(Expr::value(duty)))
		.to_owned();
	Query::select()
		.column("id")
		.from("threads")
		.and_where(Expr::col("tenant").eq(tenant))
		.cond_where(
			reinhardt::query::Condition::any()
				.add(Expr::col("id").in_subquery(cards.clone()))
				.add(Expr::col("card_thread_id").in_subquery(cards)),
		)
		.to_owned()
}
