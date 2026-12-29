//! Typed query, advisory-lock and tracked DML entry points for
//! `database::lock_order` (ADR 0256). Every call flows through
//! `poison::Remembering` so rank/mode checks and savepoint marks survive
//! `lend()/restore()` and erased `dyn TransactionExecutor` boundaries.
use super::{
	FreshInsert, KeyColumn, LockKey, LockMode, LockResource, NonBlocking, Reply, Request,
	RequestEntry, run_scoped,
};
use crate::database::{
	Record,
	limits::{current_setting, set_local},
	native,
};
use crate::{Error, Result};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{
	Alias, DeleteStatement, Expr, ExprTrait, InsertStatement, IntoIden, LockBehavior, Order,
	PostgresQueryBuilder, Query, QueryStatementBuilder, SelectStatement, SimpleExpr,
	UpdateStatement,
};
use uuid::Uuid;

fn make_request(
	entries: Vec<RequestEntry>,
	blocking: bool,
	record_column: Option<KeyColumn>,
	record_true_only: bool,
	record_if_affected: bool,
) -> (Request, Reply) {
	make_request_fresh(
		entries,
		blocking,
		record_column,
		record_true_only,
		record_if_affected,
		None,
	)
}

fn make_request_fresh(
	entries: Vec<RequestEntry>,
	blocking: bool,
	record_column: Option<KeyColumn>,
	record_true_only: bool,
	record_if_affected: bool,
	fresh_insert: Option<FreshInsert>,
) -> (Request, Reply) {
	let reply = Reply::default();
	let request = Request {
		entries,
		blocking,
		proof_column: None,
		returned_keys: record_column,
		record_true_only,
		record_if_affected,
		fresh_insert,
		reply: reply.clone(),
	};
	(request, reply)
}

fn apply_lock(
	query: &mut SelectStatement,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	lock_tables: Option<&[&str]>,
) {
	query.lock(mode.sql());
	if let Some(tables) = lock_tables {
		query.lock_tables(tables.iter().copied().map(Alias::new));
	}
	if let Some(wait) = behavior {
		query.lock_behavior(match wait {
			NonBlocking::Nowait => LockBehavior::Nowait,
			NonBlocking::SkipLocked => LockBehavior::SkipLocked,
		});
	}
}

fn entry_vec(resource: LockResource, keys: Vec<LockKey>, mode: LockMode) -> Vec<RequestEntry> {
	keys.into_iter()
		.map(|key| RequestEntry {
			resource,
			key,
			mode,
		})
		.collect()
}

/// Refuse every lock wait of `tx` until [`restore_waits`], for a statement that
/// takes no `NOWAIT`. One millisecond is far below `deadlock_timeout`, so a
/// refused statement cannot take part in a wait cycle, and PostgreSQL reports it
/// as `55P03` like `NOWAIT` does. A refusal rolls back, which also restores the
/// setting.
async fn refuse_waits(tx: &mut dyn TransactionExecutor) -> Result<String> {
	let previous = current_setting(tx, "lock_timeout").await?;
	set_local(tx, "lock_timeout", "1ms".into()).await?;
	Ok(previous)
}

async fn restore_waits(tx: &mut dyn TransactionExecutor, previous: String) -> Result<()> {
	set_local(tx, "lock_timeout", previous).await
}

async fn run_scoped_native<T, F>(
	request: Request,
	reply: Reply,
	fut: F,
) -> Result<(T, Option<super::Receipt>)>
where
	F: std::future::Future<Output = Result<T>>,
{
	let result = super::REQUEST
		.scope(std::cell::RefCell::new(Some(request)), fut)
		.await;
	let receipt = std::sync::Arc::into_inner(reply).and_then(|cell| cell.into_inner());
	if matches!(receipt, Some(Err(_))) {
		return Err(Error::LockOrderViolation);
	}
	let value = result?;
	let receipt = receipt.transpose()?;
	Ok((value, receipt))
}

async fn advisory_mode(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	mode: LockMode,
	expr: SimpleExpr,
	try_lock: bool,
) -> Result<bool> {
	advisory_as(tx, resource, key, mode, expr, try_lock, !try_lock).await
}

async fn advisory_as(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	mode: LockMode,
	expr: SimpleExpr,
	try_lock: bool,
	blocking: bool,
) -> Result<bool> {
	let sql = Query::select()
		.expr_as(expr, Alias::new("locked_ok"))
		.to_string(PostgresQueryBuilder);
	let (request, reply) = make_request(
		vec![RequestEntry {
			resource,
			key,
			mode,
		}],
		blocking,
		None,
		try_lock,
		false,
	);
	super::require_tracker(tx).await?;
	let (row, receipt) = run_scoped(request, reply, tx.fetch_one(&sql, vec![])).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	if try_lock {
		row.get::<bool>("locked_ok")
			.map_err(|error| Error::Framework(error.into()))
	} else {
		Ok(true)
	}
}

/// Acquire a blocking transaction-scoped advisory lock tracked under `resource`.
pub async fn advisory_xact(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	args: Vec<SimpleExpr>,
) -> Result<()> {
	advisory_mode(
		tx,
		resource,
		key,
		LockMode::Update,
		SimpleExpr::FunctionCall("pg_advisory_xact_lock".into_iden(), args),
		false,
	)
	.await?;
	Ok(())
}

/// Acquire a blocking shared transaction-scoped advisory lock tracked under `resource`.
pub async fn advisory_xact_shared(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	args: Vec<SimpleExpr>,
) -> Result<()> {
	advisory_mode(
		tx,
		resource,
		key,
		LockMode::Share,
		SimpleExpr::FunctionCall("pg_advisory_xact_lock_shared".into_iden(), args),
		false,
	)
	.await?;
	Ok(())
}

/// [`advisory_xact`] for a key its caller may have found late: a request that
/// precedes a held lock is refused with `55P03` instead of waiting.
pub(crate) async fn advisory_xact_late(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	args: Vec<SimpleExpr>,
) -> Result<()> {
	advisory_late(tx, resource, key, LockMode::Update, args).await
}

/// [`advisory_xact_shared`] in the manner of [`advisory_xact_late`].
pub(crate) async fn advisory_xact_shared_late(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	args: Vec<SimpleExpr>,
) -> Result<()> {
	advisory_late(tx, resource, key, LockMode::Share, args).await
}

async fn advisory_late(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	mode: LockMode,
	args: Vec<SimpleExpr>,
) -> Result<()> {
	let function = match mode {
		LockMode::Share => "pg_advisory_xact_lock_shared",
		_ => "pg_advisory_xact_lock",
	};
	let behavior = super::late_in(tx, resource, std::slice::from_ref(&key)).await?;
	let previous = match behavior {
		Some(_) => Some(refuse_waits(tx).await?),
		None => None,
	};
	advisory_as(
		tx,
		resource,
		key,
		mode,
		SimpleExpr::FunctionCall(function.into_iden(), args),
		false,
		behavior.is_none(),
	)
	.await?;
	if let Some(previous) = previous {
		restore_waits(tx, previous).await?;
	}
	Ok(())
}

/// Try to acquire a nonblocking transaction-scoped advisory lock tracked under `resource`.
pub async fn try_advisory_xact(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	args: Vec<SimpleExpr>,
) -> Result<bool> {
	advisory_mode(
		tx,
		resource,
		key,
		LockMode::Update,
		SimpleExpr::FunctionCall("pg_try_advisory_xact_lock".into_iden(), args),
		true,
	)
	.await
}

/// Try to acquire a nonblocking shared transaction-scoped advisory lock tracked under `resource`.
pub async fn try_advisory_xact_shared(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	args: Vec<SimpleExpr>,
) -> Result<bool> {
	advisory_mode(
		tx,
		resource,
		key,
		LockMode::Share,
		SimpleExpr::FunctionCall("pg_try_advisory_xact_lock_shared".into_iden(), args),
		true,
	)
	.await
}

/// Execute a locked `SELECT ... FOR <mode> [NOWAIT|SKIP LOCKED]` returning all rows.
#[allow(clippy::too_many_arguments)]
pub async fn query_all(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	mut query: SelectStatement,
	lock_tables: Option<&[&str]>,
	record_column: Option<&'static str>,
) -> Result<Vec<native::Row>> {
	let blocking = behavior.is_none();
	apply_lock(&mut query, mode, behavior, lock_tables);
	let sql = query.to_string(PostgresQueryBuilder);
	let (request, reply) = make_request(
		entry_vec(resource, keys, mode),
		blocking,
		record_column.map(|col| (resource, mode, col)),
		false,
		false,
	);
	super::require_tracker(tx).await?;
	let (rows, receipt) =
		run_scoped_native(request, reply, native::query(&sql).fetch_all(tx)).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(rows)
}

/// Execute a locked `SELECT ...` with multiple registered resource entries
/// (for joined lock queries).
pub(crate) async fn query_all_multi(
	tx: &mut dyn TransactionExecutor,
	entries: Vec<(LockResource, LockKey, LockMode)>,
	behavior: Option<NonBlocking>,
	mut query: SelectStatement,
	lock_tables: Option<&[&str]>,
) -> Result<Vec<native::Row>> {
	let blocking = behavior.is_none();
	let mode = entries
		.first()
		.map_or(LockMode::Share, |(_, _, mode)| *mode);
	apply_lock(&mut query, mode, behavior, lock_tables);
	let sql = query.to_string(PostgresQueryBuilder);
	let request_entries = entries
		.into_iter()
		.map(|(resource, key, mode)| RequestEntry {
			resource,
			key,
			mode,
		})
		.collect();
	let (request, reply) = make_request(request_entries, blocking, None, false, false);
	super::require_tracker(tx).await?;
	let (rows, receipt) =
		run_scoped_native(request, reply, native::query(&sql).fetch_all(tx)).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(rows)
}

/// Attach a row lock directly to a CTE subquery (which will be embedded in a
/// larger statement executed through [`query_cte_all`]).
pub(crate) fn lock_cte(cte: &mut SelectStatement, mode: LockMode) {
	apply_lock(cte, mode, None, None);
}

/// Execute a statement that already carries one or more locked CTEs built with
/// [`lock_cte`], recording every entry with `Remembering` in strict rank order.
pub(crate) async fn query_cte_all(
	tx: &mut dyn TransactionExecutor,
	entries: Vec<(LockResource, LockKey, LockMode)>,
	sql: &str,
	values: reinhardt::query::Values,
) -> Result<Vec<reinhardt::db::backends::Row>> {
	let request_entries = entries
		.into_iter()
		.map(|(resource, key, mode)| RequestEntry {
			resource,
			key,
			mode,
		})
		.collect();
	let (request, reply) = make_request(request_entries, true, None, false, false);
	super::require_tracker(tx).await?;
	let (rows, receipt) = run_scoped(
		request,
		reply,
		tx.fetch_all(sql, reinhardt::db::orm::execution::convert_values(values)),
	)
	.await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(rows)
}

/// Execute a locked `SELECT ...` returning at most one row.
pub async fn query_optional(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	mut query: SelectStatement,
	lock_tables: Option<&[&str]>,
) -> Result<Option<native::Row>> {
	let blocking = behavior.is_none();
	apply_lock(&mut query, mode, behavior, lock_tables);
	let sql = query.to_string(PostgresQueryBuilder);
	let (request, reply) = make_request(
		entry_vec(resource, keys, mode),
		blocking,
		None,
		false,
		false,
	);
	super::require_tracker(tx).await?;
	let (row, receipt) =
		run_scoped_native(request, reply, native::query(&sql).fetch_optional(tx)).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(row)
}

/// Execute a locked `SELECT ...` returning exactly one row.
pub async fn query_one(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	mut query: SelectStatement,
) -> Result<native::Row> {
	let blocking = behavior.is_none();
	apply_lock(&mut query, mode, behavior, None);
	let sql = query.to_string(PostgresQueryBuilder);
	let (request, reply) = make_request(
		entry_vec(resource, keys, mode),
		blocking,
		None,
		false,
		false,
	);
	super::require_tracker(tx).await?;
	let (row, receipt) =
		run_scoped_native(request, reply, native::query(&sql).fetch_one(tx)).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(row)
}

/// Execute a locked `SELECT` returning an optional scalar.
pub async fn scalar_optional<T>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	mut query: SelectStatement,
) -> Result<Option<T>>
where
	T: serde::de::DeserializeOwned + Send + 'static,
{
	let blocking = behavior.is_none();
	apply_lock(&mut query, mode, behavior, None);
	let sql = query.to_string(PostgresQueryBuilder);
	let (request, reply) = make_request(
		entry_vec(resource, keys, mode),
		blocking,
		None,
		false,
		false,
	);
	super::require_tracker(tx).await?;
	let (value, receipt) = run_scoped_native(
		request,
		reply,
		native::query_scalar(&sql).scalar_optional(tx),
	)
	.await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(value)
}

/// Execute a locked `SELECT` returning one scalar.
pub async fn scalar_one<T>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	mut query: SelectStatement,
) -> Result<T>
where
	T: serde::de::DeserializeOwned + Send + 'static,
{
	let blocking = behavior.is_none();
	apply_lock(&mut query, mode, behavior, None);
	let sql = query.to_string(PostgresQueryBuilder);
	let (request, reply) = make_request(
		entry_vec(resource, keys, mode),
		blocking,
		None,
		false,
		false,
	);
	super::require_tracker(tx).await?;
	let (value, receipt) =
		run_scoped_native(request, reply, native::query_scalar(&sql).scalar_one(tx)).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(value)
}

/// Execute a locked `SELECT` returning all scalars.
pub async fn scalar_all<T>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	mut query: SelectStatement,
) -> Result<Vec<T>>
where
	T: serde::de::DeserializeOwned + Send + 'static,
{
	let blocking = behavior.is_none();
	apply_lock(&mut query, mode, behavior, None);
	let sql = query.to_string(PostgresQueryBuilder);
	let (request, reply) = make_request(
		entry_vec(resource, keys, mode),
		blocking,
		None,
		false,
		false,
	);
	super::require_tracker(tx).await?;
	let (values, receipt) =
		run_scoped_native(request, reply, native::query_scalar(&sql).scalar_all(tx)).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(values)
}

/// Execute a locked `SELECT` returning UUIDs from `column` and recording every
/// locked row in `Tracker::history.held`.
pub(crate) async fn locked_ids(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	query: SelectStatement,
	column: &'static str,
) -> Result<Vec<Uuid>> {
	let rows = query_all(
		tx,
		resource,
		keys,
		mode,
		behavior,
		query,
		None,
		Some(column),
	)
	.await?;
	rows.into_iter()
		.map(|row| row.try_get::<Uuid>(column))
		.collect()
}

/// Execute a locked `SELECT` decoding all rows by their column names.
pub(crate) async fn query_all_as<T>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	query: SelectStatement,
	record_column: Option<&'static str>,
) -> Result<Vec<T>>
where
	T: native::Named,
{
	let rows = query_all(
		tx,
		resource,
		keys,
		mode,
		behavior,
		query,
		None,
		record_column,
	)
	.await?;
	rows.iter().map(|row| T::decode(row, &[])).collect()
}

/// Execute a locked `SELECT` decoding all rows as a Reinhardt ORM model via `QueryRow`.
pub(crate) async fn query_all_models<T>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	query: SelectStatement,
	record_column: Option<&'static str>,
) -> Result<Vec<T>>
where
	T: serde::de::DeserializeOwned,
{
	let rows = query_all(
		tx,
		resource,
		keys,
		mode,
		behavior,
		query,
		None,
		record_column,
	)
	.await?;
	rows.into_iter().map(native::Row::into_model).collect()
}

/// Execute a locked `SELECT` decoding at most one row as a Reinhardt ORM model via `QueryRow`.
pub(crate) async fn query_optional_model<T>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	query: SelectStatement,
) -> Result<Option<T>>
where
	T: serde::de::DeserializeOwned,
{
	let row = query_optional(tx, resource, keys, mode, behavior, query, None).await?;
	row.map(native::Row::into_model).transpose()
}

/// Execute a locked `SELECT` decoding at most one row by its column names.
pub(crate) async fn query_optional_as<T>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	query: SelectStatement,
) -> Result<Option<T>>
where
	T: native::Named,
{
	let row = query_optional(tx, resource, keys, mode, behavior, query, None).await?;
	row.as_ref().map(|row| T::decode(row, &[])).transpose()
}

/// Execute a locked `SELECT` decoding at most one row with explicit column names.
pub(crate) async fn query_optional_columns<T>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	query: SelectStatement,
	columns: &[&str],
) -> Result<Option<T>>
where
	T: native::Decode,
{
	let row = query_optional(tx, resource, keys, mode, behavior, query, None).await?;
	row.as_ref().map(|row| T::decode(row, columns)).transpose()
}

/// Execute a locked `SELECT` decoding one row with explicit column names.
pub(crate) async fn query_one_columns<T>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	query: SelectStatement,
	columns: &[&str],
) -> Result<T>
where
	T: native::Decode,
{
	let row = query_one(tx, resource, keys, mode, behavior, query).await?;
	T::decode(&row, columns)
}

/// Execute a locked `SELECT` decoding one row by its column names.
pub(crate) async fn query_one_as<T>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	query: SelectStatement,
) -> Result<T>
where
	T: native::Named,
{
	let row = query_one(tx, resource, keys, mode, behavior, query).await?;
	T::decode(&row, &[])
}

/// Execute a locked `SELECT` decoding all rows as a domain `Record`.
pub(crate) async fn query_all_record<T: Record>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	query: SelectStatement,
) -> Result<Vec<T>> {
	let rows = query_all(tx, resource, keys, mode, behavior, query, None, None).await?;
	rows.iter().map(T::decode).collect()
}

/// Execute a locked `SELECT` decoding at most one domain `Record`.
pub(crate) async fn query_optional_record<T: Record>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	query: SelectStatement,
) -> Result<Option<T>> {
	let row = query_optional(tx, resource, keys, mode, behavior, query, None).await?;
	row.as_ref().map(T::decode).transpose()
}

/// Execute a locked `SELECT` decoding one domain `Record`.
pub(crate) async fn query_one_record<T: Record>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	behavior: Option<NonBlocking>,
	query: SelectStatement,
) -> Result<T> {
	let row = query_one(tx, resource, keys, mode, behavior, query).await?;
	T::decode(&row)
}

/// Execute a guarded `UPDATE`/`DELETE`/`INSERT` tracked by `Remembering`.
pub(crate) async fn execute_dml(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	sql: &str,
	record_if_affected: bool,
) -> Result<u64> {
	execute_dml_as(tx, resource, keys, mode, sql, record_if_affected, true).await
}

async fn execute_dml_as(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	sql: &str,
	record_if_affected: bool,
	blocking: bool,
) -> Result<u64> {
	let (request, reply) = make_request(
		entry_vec(resource, keys, mode),
		blocking,
		None,
		false,
		record_if_affected,
	);
	super::require_tracker(tx).await?;
	let (result, receipt) = run_scoped(request, reply, tx.execute(sql, vec![])).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(result.rows_affected)
}

/// Execute a guarded `DELETE`.
pub(crate) async fn execute_delete(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	delete: &DeleteStatement,
	record_if_affected: bool,
) -> Result<u64> {
	let sql = delete.to_string(PostgresQueryBuilder);
	execute_dml(
		tx,
		resource,
		keys,
		LockMode::Update,
		&sql,
		record_if_affected,
	)
	.await
}

fn table_name(resource: LockResource) -> Result<&'static str> {
	let name = resource.name();
	if name.starts_with('@') {
		return Err(Error::LockOrderViolation);
	}
	Ok(name)
}

/// [`execute_insert_for_mode`] for a row its caller may have found late. An
/// upsert takes no `NOWAIT`, so a request that precedes a held lock may not wait
/// and is refused with `55P03`.
pub(crate) async fn execute_insert_late(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	mode: LockMode,
	build: impl FnOnce(&mut InsertStatement),
) -> Result<u64> {
	let behavior = super::late_in(tx, resource, std::slice::from_ref(&key)).await?;
	let previous = match behavior {
		Some(_) => Some(refuse_waits(tx).await?),
		None => None,
	};
	let mut insert = Query::insert();
	insert.into_table(Alias::new(table_name(resource)?));
	build(&mut insert);
	let sql = insert.to_string(PostgresQueryBuilder);
	let affected = execute_dml_as(
		tx,
		resource,
		vec![key],
		mode,
		&sql,
		true,
		behavior.is_none(),
	)
	.await?;
	if let Some(previous) = previous {
		restore_waits(tx, previous).await?;
	}
	Ok(affected)
}

/// Build and execute a tracked `INSERT` with an explicit PostgreSQL lock mode
/// whose target table is fixed to `resource`.
pub async fn execute_insert_for_mode(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	record_if_affected: bool,
	build: impl FnOnce(&mut InsertStatement),
) -> Result<u64> {
	let mut insert = Query::insert();
	insert.into_table(Alias::new(table_name(resource)?));
	build(&mut insert);
	let sql = insert.to_string(PostgresQueryBuilder);
	execute_dml(tx, resource, keys, mode, &sql, record_if_affected).await
}

/// Build and execute a tracked `INSERT ... RETURNING` returning at most one row.
pub(crate) async fn execute_insert_returning_optional(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	fresh_insert: Option<FreshInsert>,
	build: impl FnOnce(&mut InsertStatement),
) -> Result<Option<native::Row>> {
	let mut insert = Query::insert();
	insert.into_table(Alias::new(table_name(resource)?));
	build(&mut insert);
	let sql = insert.to_string(PostgresQueryBuilder);
	let (request, reply) = make_request_fresh(
		entry_vec(resource, keys, mode),
		true,
		None,
		false,
		true,
		fresh_insert,
	);
	super::require_tracker(tx).await?;
	let (row, receipt) =
		run_scoped_native(request, reply, native::query(&sql).fetch_optional(tx)).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(row)
}

/// Build and execute a tracked `INSERT ... RETURNING` for a fresh uncommitted row.
pub(crate) async fn execute_fresh_row_returning_optional(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	parent: Option<(LockResource, LockKey)>,
	build: impl FnOnce(&mut InsertStatement),
) -> Result<Option<native::Row>> {
	let fresh = match parent {
		None => FreshInsert::Root,
		Some((parent_res, parent_key)) => FreshInsert::ChildOf(parent_res, parent_key),
	};
	execute_insert_returning_optional(
		tx,
		resource,
		vec![key],
		LockMode::Update,
		Some(fresh),
		build,
	)
	.await
}

/// Build and execute a tracked `INSERT` for a fresh uncommitted row (either a
/// root table with a fresh UUID key, or a child row whose immutable parent was
/// inserted in this same transaction). A secondary unique index of a root table
/// is allowed only when no other transaction can insert the same value: it is
/// new as well, or a lock already held protects it.
pub async fn execute_fresh_row(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	parent: Option<(LockResource, LockKey)>,
	build: impl FnOnce(&mut InsertStatement),
) -> Result<u64> {
	let mut insert = Query::insert();
	insert.into_table(Alias::new(table_name(resource)?));
	build(&mut insert);
	let sql = insert.to_string(PostgresQueryBuilder);
	let fresh = match parent {
		None => FreshInsert::Root,
		Some((parent_res, parent_key)) => FreshInsert::ChildOf(parent_res, parent_key),
	};
	let (request, reply) = make_request_fresh(
		entry_vec(resource, vec![key], LockMode::Update),
		true,
		None,
		false,
		true,
		Some(fresh),
	);
	super::require_tracker(tx).await?;
	let (result, receipt) = run_scoped(request, reply, tx.execute(&sql, vec![])).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(result.rows_affected)
}

/// Build and execute a rank-checked `INSERT` (e.g. `ON CONFLICT DO NOTHING`)
/// that records `(resource, key)` in `Tracker::created` when a new row is
/// actually inserted.
pub(crate) async fn execute_checked_insert_for(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	build: impl FnOnce(&mut InsertStatement),
) -> Result<u64> {
	execute_checked_insert_as(tx, resource, key, FreshInsert::Checked, build).await
}

/// [`execute_checked_insert_for`] for a row that only another child of `parent`
/// could conflict with. It is never late when this transaction created the
/// parent: nobody else can name an uncommitted parent, so no conflicting child
/// is in progress and the insert has nothing to wait for.
pub(crate) async fn execute_checked_child_insert_for(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	parent: (LockResource, LockKey),
	build: impl FnOnce(&mut InsertStatement),
) -> Result<u64> {
	let fresh = FreshInsert::ChildOf(parent.0, parent.1);
	execute_checked_insert_as(tx, resource, key, fresh, build).await
}

async fn execute_checked_insert_as(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	key: LockKey,
	fresh: FreshInsert,
	build: impl FnOnce(&mut InsertStatement),
) -> Result<u64> {
	let mut insert = Query::insert();
	insert.into_table(Alias::new(table_name(resource)?));
	build(&mut insert);
	let sql = insert.to_string(PostgresQueryBuilder);
	let (request, reply) = make_request_fresh(
		entry_vec(resource, vec![key], LockMode::Update),
		true,
		None,
		false,
		true,
		Some(fresh),
	);
	super::require_tracker(tx).await?;
	let (result, receipt) = run_scoped(request, reply, tx.execute(&sql, vec![])).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(result.rows_affected)
}

/// Build and execute a tracked `UPDATE` with an explicit PostgreSQL lock mode
/// whose target table is fixed to `resource`.
pub async fn execute_update_for_mode(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	record_if_affected: bool,
	build: impl FnOnce(&mut UpdateStatement),
) -> Result<u64> {
	let mut update = Query::update();
	update.table(Alias::new(table_name(resource)?));
	build(&mut update);
	let sql = update.to_string(PostgresQueryBuilder);
	execute_dml(tx, resource, keys, mode, &sql, record_if_affected).await
}

/// Build and execute a tracked `UPDATE` whose target table is fixed to `resource`.
pub async fn execute_update_for(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	record_if_affected: bool,
	build: impl FnOnce(&mut UpdateStatement),
) -> Result<u64> {
	execute_update_for_mode(
		tx,
		resource,
		keys,
		LockMode::Update,
		record_if_affected,
		build,
	)
	.await
}

/// Build and execute a tracked `UPDATE ... RETURNING` returning at most one row.
pub(crate) async fn execute_update_returning_optional(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	build: impl FnOnce(&mut UpdateStatement),
) -> Result<Option<native::Row>> {
	let mut update = Query::update();
	update.table(Alias::new(table_name(resource)?));
	build(&mut update);
	let sql = update.to_string(PostgresQueryBuilder);
	let (request, reply) = make_request(entry_vec(resource, keys, mode), true, None, false, true);
	super::require_tracker(tx).await?;
	let (row, receipt) =
		run_scoped_native(request, reply, native::query(&sql).fetch_optional(tx)).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	Ok(row)
}

/// Update one row its caller names by ID and decode what `RETURNING` gives.
///
/// The statement changes no key column, so it takes the lock of `FOR NO KEY
/// UPDATE`. A row this transaction holds in a stronger mode keeps that mode. A
/// row found late cannot ask an `UPDATE` for `NOWAIT`, so it may not wait and is
/// refused with `55P03`.
pub(crate) async fn execute_row_update<T: Record>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	id: uuid::Uuid,
	build: impl FnOnce(&mut UpdateStatement),
) -> Result<Option<T>> {
	let mut update = Query::update();
	build(&mut update);
	execute_built_row_update(tx, resource, id, &mut update).await
}

/// [`execute_row_update`] for a statement that its caller has built and that
/// does not name the table: `resource` does.
pub(crate) async fn execute_built_row_update<T: Record>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	id: uuid::Uuid,
	update: &mut UpdateStatement,
) -> Result<Option<T>> {
	let sql = update
		.table(Alias::new(table_name(resource)?))
		.returning_all()
		.to_string(PostgresQueryBuilder);
	let keys = vec![LockKey::Uuid(id)];
	let behavior = super::late_in(tx, resource, &keys).await?;
	let previous = match behavior {
		Some(_) => Some(refuse_waits(tx).await?),
		None => None,
	};
	let (request, reply) = make_request(
		entry_vec(resource, keys, LockMode::NoKeyUpdate),
		behavior.is_none(),
		None,
		false,
		true,
	);
	super::require_tracker(tx).await?;
	let (row, receipt) =
		run_scoped_native(request, reply, native::query(&sql).fetch_optional(&mut *tx)).await?;
	receipt.ok_or(Error::LockOrderViolation)?;
	if let Some(previous) = previous {
		restore_waits(tx, previous).await?;
	}
	row.as_ref().map(T::decode).transpose()
}

/// Update every row that `matching` selects, in ascending order of its UUID.
///
/// An `UPDATE` locks the rows its plan happens to reach first, so this locks
/// them with an ordered read and then changes exactly the rows it holds
/// (ADR 0256 section 1.7).
pub(crate) async fn execute_ordered_update(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	mode: LockMode,
	matching: impl FnOnce(&mut SelectStatement),
	build: impl FnOnce(&mut UpdateStatement),
) -> Result<u64> {
	let changed = execute_ordered_update_ids(tx, resource, mode, matching, build).await?;
	Ok(changed.len() as u64)
}

/// [`execute_ordered_update`] that names the rows it changed.
pub(crate) async fn execute_ordered_update_ids(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	mode: LockMode,
	matching: impl FnOnce(&mut SelectStatement),
	build: impl FnOnce(&mut UpdateStatement),
) -> Result<Vec<Uuid>> {
	let mut rows = Query::select();
	rows.column(Alias::new("id"))
		.from(Alias::new(table_name(resource)?));
	matching(&mut rows);
	rows.order_by(Alias::new("id"), Order::Asc);
	let behavior = super::late_in(tx, resource, &[LockKey::All]).await?;
	let ids = locked_ids(tx, resource, vec![LockKey::All], mode, behavior, rows, "id").await?;
	if ids.is_empty() {
		return Ok(ids);
	}
	execute_update_for_mode(
		tx,
		resource,
		ids.iter().copied().map(LockKey::Uuid).collect(),
		mode,
		true,
		|update| {
			build(update);
			update.and_where(Expr::col("id").is_in(ids.iter().copied().map(Expr::value)));
		},
	)
	.await?;
	Ok(ids)
}

/// Build and execute a tracked `DELETE` whose target table is fixed to `resource`.
pub async fn execute_delete_for(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	record_if_affected: bool,
	build: impl FnOnce(&mut DeleteStatement),
) -> Result<u64> {
	let mut delete = Query::delete();
	delete.from_table(Alias::new(table_name(resource)?));
	build(&mut delete);
	execute_delete(tx, resource, keys, &delete, record_if_affected).await
}
