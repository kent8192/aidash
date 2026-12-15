//! Read-only gateway row locks. The database functions derive their Tenant from
//! the transaction. Only an explicitly opened Deployment transaction keeps a
//! shared maintenance query's direct lock.
use super::native::{self, Transaction};
use crate::Result;
use aidash_application::tenancy::TenancyScope;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
};

pub(crate) fn deployment(tx: &Transaction) -> bool {
	matches!(tx.scope(), Some(TenancyScope::Deployment(_)))
}

/// Check the database scope when a caller has only the transaction executor.
pub(crate) async fn in_deployment_scope(tx: &mut dyn TransactionExecutor) -> Result<bool> {
	found(tx, "public.aidash_deployment_scope()", vec![]).await
}

pub(crate) async fn found(
	tx: &mut dyn TransactionExecutor,
	function: &'static str,
	args: Vec<SimpleExpr>,
) -> Result<bool> {
	let sql = Query::select()
		.expr(SimpleExpr::CustomWithExpr(function.into(), args))
		.to_string(PostgresQueryBuilder);
	native::query_scalar(&sql).scalar_one(tx).await
}

/// A set-returning function runs once in the inner projection. Expanding its
/// composite result in the outer projection retains the statement's exact rows.
pub(crate) fn locked_rows(
	function: &'static str,
	args: Vec<SimpleExpr>,
	scalar_column: Option<&'static str>,
) -> String {
	let rows = Query::select()
		.expr_as(
			SimpleExpr::CustomWithExpr(function.into(), args),
			Alias::new("held"),
		)
		.to_owned();
	let mut selected = Query::select();
	if let Some(column) = scalar_column {
		selected.expr_as(Expr::col("held"), Alias::new(column));
	} else {
		selected.expr(Expr::cust("(held).*"));
	}
	selected
		.from_subquery(rows, Alias::new("locked_rows"))
		.to_string(PostgresQueryBuilder)
}

pub(crate) async fn select(
	tx: &mut Transaction,
	mut query: reinhardt::query::SelectStatement,
	mode: reinhardt::query::LockType,
	function: &'static str,
	args: Vec<SimpleExpr>,
) -> Result<reinhardt::query::SelectStatement> {
	if deployment(tx) {
		query.lock(mode);
	} else if !found(tx, function, args).await? {
		// A later insert cannot replace the row that the lock statement missed.
		query.and_where(Expr::value(false));
	}
	Ok(query)
}
