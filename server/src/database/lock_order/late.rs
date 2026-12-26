//! Locked reads of rows that a caller may reach out of rank order.
//!
//! The same work can start from a job, a Run or a request, so it cannot always
//! know what its transaction holds already. A row that is due waits as usual. A
//! row that is late is asked for with `NOWAIT` and refused with `55P03`, which
//! the caller's retry handles (ADR 0256 section 1.8).
use super::{LockKey, LockMode, LockResource, late_in, queries};
use crate::Result;
use crate::database::Record;
use crate::database::native::{Decode, Row};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::SelectStatement;
use serde::de::DeserializeOwned;

/// `record_column` names the UUID column of the locked rows, if `keys` does not
/// name them.
pub(crate) async fn query_all(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	query: SelectStatement,
	record_column: Option<&'static str>,
) -> Result<Vec<Row>> {
	let behavior = late_in(&mut *tx, resource, &keys).await?;
	queries::query_all(
		tx,
		resource,
		keys,
		mode,
		behavior,
		query,
		None,
		record_column,
	)
	.await
}

/// [`query_all`] for rows read as the ORM model `T`.
pub(crate) async fn query_all_models<T: DeserializeOwned>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	query: SelectStatement,
	record_column: Option<&'static str>,
) -> Result<Vec<T>> {
	let behavior = late_in(&mut *tx, resource, &keys).await?;
	queries::query_all_models(tx, resource, keys, mode, behavior, query, record_column).await
}

/// [`query_all`] for rows read as `T`.
pub(crate) async fn query_all_as<T: Decode>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	query: SelectStatement,
	record_column: Option<&'static str>,
) -> Result<Vec<T>> {
	let behavior = late_in(&mut *tx, resource, &keys).await?;
	queries::query_all_as(tx, resource, keys, mode, behavior, query, record_column).await
}

pub(crate) async fn query_optional(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	query: SelectStatement,
) -> Result<Option<Row>> {
	let behavior = late_in(&mut *tx, resource, &keys).await?;
	queries::query_optional(tx, resource, keys, mode, behavior, query, None).await
}

/// [`query_optional`] for a row read as the ORM model `T`.
pub(crate) async fn query_optional_model<T: DeserializeOwned>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	query: SelectStatement,
) -> Result<Option<T>> {
	let behavior = late_in(&mut *tx, resource, &keys).await?;
	queries::query_optional_model(tx, resource, keys, mode, behavior, query).await
}

pub(crate) async fn query_one(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	query: SelectStatement,
) -> Result<Row> {
	let behavior = late_in(&mut *tx, resource, &keys).await?;
	queries::query_one(tx, resource, keys, mode, behavior, query).await
}

/// [`query_one`] for a row read as the record `T`.
pub(crate) async fn query_one_record<T: Record>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	query: SelectStatement,
) -> Result<T> {
	let behavior = late_in(&mut *tx, resource, &keys).await?;
	queries::query_one_record(tx, resource, keys, mode, behavior, query).await
}

pub(crate) async fn scalar_optional<T>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	query: SelectStatement,
) -> Result<Option<T>>
where
	T: DeserializeOwned + Send + 'static,
{
	let behavior = late_in(&mut *tx, resource, &keys).await?;
	queries::scalar_optional(tx, resource, keys, mode, behavior, query).await
}

pub(crate) async fn scalar_one<T>(
	tx: &mut dyn TransactionExecutor,
	resource: LockResource,
	keys: Vec<LockKey>,
	mode: LockMode,
	query: SelectStatement,
) -> Result<T>
where
	T: DeserializeOwned + Send + 'static,
{
	let behavior = late_in(&mut *tx, resource, &keys).await?;
	queries::scalar_one(tx, resource, keys, mode, behavior, query).await
}
