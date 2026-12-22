//! Stopping the Runs that work for something that has ended.
use super::interventions;
use crate::Result;
use crate::database::native;
use aidash_domain::entities::ControlSource;
use aidash_domain::intervention::Recovery;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	SelectStatement,
};
use uuid::Uuid;

/// Asks the open Runs of the Tasks `tasks` selects to stop, as the system does
/// when what they work for has ended. A worker then ends each Run and its Task.
pub(crate) async fn stop_runs(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	tasks: SelectStatement,
) -> Result<()> {
	let stopped = native::query_scalar::<Uuid>(
		&Query::update()
			.table(Alias::new("task_executions"))
			.value(Alias::new("control"), "CANCELLED")
			.value(Alias::new("control_source"), ControlSource::System.as_str())
			.value_expr(
				Alias::new("control_revision"),
				Expr::col("control_revision").add(Expr::value(1_i64)),
			)
			.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("task_id").in_subquery(tasks))
			.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
			.and_where(Expr::col("control").ne("CANCELLED"))
			.returning(["id"])
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
	.await?;
	for run in stopped {
		interventions::transition(tx, run, Recovery::Automatic, "")
			.await?
			.defer_to_sweep();
	}
	Ok(())
}
