//! Writer-side queries can read the pending suffix. Public pages, SSE,
//! incremental indexing and historical cutoffs only use published cursors.
use super::publication::{BUFFER, pending};
use crate::Result;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SelectStatement,
};
use uuid::Uuid;

/// Start a writer projection. PostgreSQL sorts NULL last for ASC, first for
/// DESC. Order by sequence and then ordinal in the same direction. A sequence
/// cutoff automatically excludes pending rows, which have no sequence yet.
pub(crate) async fn readable(tx: &mut dyn TransactionExecutor) -> Result<SelectStatement> {
	let fields = ["id", "tenant", "node", "thread_id", "kind", "data"];
	let mut rows = Query::select();
	rows.columns(fields)
		.column("sequence")
		.expr_as(Expr::cust("NULL::bigint"), Alias::new("ordinal"))
		.from("events");
	if pending(tx).await? {
		rows.union_all(
			Query::select()
				.columns(fields)
				.expr_as(Expr::cust("NULL::bigint"), Alias::new("sequence"))
				.column("ordinal")
				.from(("pg_temp", BUFFER))
				.to_owned(),
		);
	}
	Ok(Query::select()
		.from_subquery(rows, Alias::new("events"))
		.to_owned())
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum CompletionOrder {
	Published(Option<i64>),
	Pending(i64),
}

pub(crate) async fn completion_order(
	tx: &mut dyn TransactionExecutor,
	layer: Uuid,
	task: Uuid,
	stored: Option<i64>,
) -> Result<CompletionOrder> {
	if pending(tx).await? {
		let ordinal = crate::database::native::query_scalar::<i64>(
			&Query::select()
				.column("ordinal")
				.from(("pg_temp", BUFFER))
				.and_where(Expr::col("layer_id").eq(Expr::value(layer)))
				.and_where(Expr::col("completion_task").eq(Expr::value(task)))
				.order_by("ordinal", Order::Desc)
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?;
		if let Some(ordinal) = ordinal {
			return Ok(CompletionOrder::Pending(ordinal));
		}
	}
	if stored.is_some() {
		return Ok(CompletionOrder::Published(stored));
	}
	// Results created before the Layer sequence column have only an event.
	let previous = crate::database::native::query_scalar::<i64>(
		&Query::select()
			.column("sequence")
			.from("events")
			.and_where(Expr::col("kind").eq("task.completed"))
			.and_where(Expr::cust_with_values(
				"data -> 'task' ->> 'id' = ?",
				[task.to_string()],
			))
			.order_by("sequence", Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await?;
	Ok(CompletionOrder::Published(previous))
}
