//! One owned native transaction journals semantic dependencies before worker context disclosure.
use crate::{Result as NativeResult, database::native::Transaction, store::Store};
use aidash_application::{OutsideTx, Result};
use reinhardt::query::{Expr, QueryStatementBuilder as _, SimpleExpr};
use uuid::Uuid;

/// Journal every retrieved semantic dependency for `run` in one transaction of its own.
pub(crate) async fn record_dependencies(
	outside: &mut OutsideTx,
	store: &Store,
	scope: &aidash_application::tenancy::TenancyScope,
	run: Uuid,
	entries: &[(Uuid, i64)],
) -> Result<()> {
	let result: NativeResult<()> = store
		.pool
		.scoped_with(outside, scope, async |tx| journal(tx, run, entries).await)
		.await;
	result.map_err(Into::into)
}

/// Journal the dependencies in the caller's transaction, whose commit makes them durable.
pub(crate) async fn journal(
	tx: &mut Transaction,
	run: Uuid,
	entries: &[(Uuid, i64)],
) -> NativeResult<()> {
	for &(entry, revision) in entries {
		let query_bind_1 = run;
		let query_bind_2 = entry;
		let query_bind_3 = revision;
		crate::database::native::query(&format!(
			"{} ON CONFLICT DO NOTHING",
			reinhardt::query::Query::insert()
				.into_table(reinhardt::query::Alias::new("semantic_run_reads"))
				.columns([
					reinhardt::query::Alias::new("run_id"),
					reinhardt::query::Alias::new("entry_id"),
					reinhardt::query::Alias::new("revision"),
					reinhardt::query::Alias::new("tenant"),
				])
				.from_subquery(
					reinhardt::query::Query::select()
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_2.to_owned()).into()],
						))
						.expr(SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_3.to_owned()).into()],
						))
						.expr(crate::database::scope::tenant_of(
							"task_executions",
							"id",
							query_bind_1,
						))
						.to_owned(),
				)
				.to_owned()
				.to_string(reinhardt::query::PostgresQueryBuilder)
		))
		.execute(&mut **tx)
		.await?;
	}
	Ok(())
}
