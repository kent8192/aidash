//! Who may report, confirm and waive a Deliverable Taint, and which Conductor
//! hears about it (ADR 0253 Sections 3 and 5.5, #1510).

use crate::{Result, database::native, store::Store};
use reinhardt::query::{
	Alias, Expr, ExprTrait, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use uuid::Uuid;

/// The Conductor Run that works on `root_task` now. A closed Root has none, so
/// news about its Deliverables never writes to its Thread.
pub(super) async fn conductor_of_root(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	root_task: Uuid,
) -> Result<Option<Uuid>> {
	native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("task_id").eq(Expr::value(root_task)))
			.and_where(Expr::col("phase").is_not_in(["COMPLETED", "FAILED", "CANCELLED"]))
			.order_by(Alias::new("created_at"), Order::Desc)
			.order_by(Alias::new("id"), Order::Desc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(tx)
	.await
}

/// Tell the Conductor of `root_task` once per `key`, in the transaction that
/// recorded what it is about.
pub(crate) async fn wake_root(
	tx: &mut native::Transaction,
	store: &Store,
	root_task: Uuid,
	text: &str,
	key: String,
) -> Result<()> {
	let Some(conductor) = conductor_of_root(&mut **tx, root_task).await? else {
		return Ok(());
	};
	super::work_queues::notify_run_caused(store, tx, conductor, text, key, None).await
}
