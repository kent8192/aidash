//! Requests that happen once under an idempotency key (#1657, ADR 0106). The key
//! stays known when nothing else shows the request any more.
use crate::apps::collections::models::AppRequestKeyRow;
use crate::database::{
	lock_order::{self, LockKey, LockMode, LockResource},
	native,
};
use crate::{Error, Result};
use chrono::Utc;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::Model;
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, OnConflict, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _,
};
use serde_json::Value;
use uuid::Uuid;

/// One caller's key for one request, with the digest of what it asks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RequestKey {
	pub id: Uuid,
	pub digest: String,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Claim {
	/// Nobody made this request before.
	New,
	/// It was made before; holds what [`keep`] stored for a repeat.
	Repeated(Option<Value>),
}

/// Takes `key` in the caller's transaction, so a request that fails gives it
/// back. Of two equal requests at once, first ones or repeats, the second waits
/// for the first and sees what it kept. Another request under the same key is
/// refused.
pub(crate) async fn claim(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	node: &str,
	key: &RequestKey,
) -> Result<Claim> {
	let taken = native::query(
		&Query::insert()
			.into_table(Alias::new("app_request_keys"))
			.columns(["id", "tenant", "node", "request_digest", "created_at"].map(Alias::new))
			.from_subquery(
				Query::select()
					.expr(Expr::value(key.id))
					.expr(Expr::value(tenant))
					.expr(Expr::value(node))
					.expr(Expr::value(key.digest.as_str()))
					.expr(Expr::value(Utc::now()))
					.to_owned(),
			)
			.on_conflict(
				OnConflict::columns([Alias::new("id")])
					.do_nothing()
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?
	.rows_affected();
	if taken == 1 {
		return Ok(Claim::New);
	}
	let known = hold(tx, tenant, key.id)
		.await?
		.filter(|row| row.request_digest == key.digest)
		.ok_or_else(|| {
			Error::Conflict("this idempotency key was used for another request".into())
		})?;
	Ok(Claim::Repeated(known.result.map(|result| result.0)))
}

/// What is stored under a claimed key, which this transaction then holds.
pub(crate) async fn kept(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
) -> Result<Option<Value>> {
	Ok(hold(tx, tenant, id)
		.await?
		.and_then(|row| row.result)
		.map(|result| result.0))
}

/// Stores what a repeat of the request needs.
pub(crate) async fn keep(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
	result: Value,
) -> Result<()> {
	native::query(
		// orm-query-exception: writes one column of a row it does not read
		&Query::update()
			.table(Alias::new("app_request_keys"))
			.value_expr(Alias::new("result"), Expr::value(result))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant)))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	Ok(())
}

/// Locks the row of a key. Someone who took it earlier may still change it.
async fn hold(
	tx: &mut dyn TransactionExecutor,
	tenant: &str,
	id: Uuid,
) -> Result<Option<AppRequestKeyRow>> {
	Ok(lock_order::late::query_all_models(
		tx,
		LockResource::AppRequestKeys,
		vec![LockKey::Uuid(id)],
		LockMode::Update,
		// orm-query-exception: the ranked row lock takes a built query
		Query::select()
			.column(ColumnRef::Asterisk)
			.from(Alias::new(AppRequestKeyRow::table_name()))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("tenant").eq(Expr::value(tenant.to_owned())))
			.to_owned(),
		None,
	)
	.await?
	.pop())
}
