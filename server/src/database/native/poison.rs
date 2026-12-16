//! A transaction that remembers why it was aborted (#1450).
//!
//! After a statement fails, PostgreSQL refuses every later statement on that
//! transaction with `25P02`. A caller that swallowed the first error (a deadlock,
//! say) would otherwise see only `25P02`, which is not transient, and lose the
//! cause. This executor wraps the connection's own, so every statement on the
//! transaction passes through it, whichever API issued the statement. Streams are
//! the one exception: their per-row errors are not observed. A `COMMIT` of an
//! aborted transaction would silently roll back, so it fails with the cause.
use crate::apps::execution::models::event_records::publication::{Publication, SETTING};
use reinhardt::db::backends::error::{DatabaseError, PgvectorOperationKind, Result};
use reinhardt::db::backends::types::{RowLockCapabilities, RowStream};
use reinhardt::db::backends::{DatabaseType, QueryResult, QueryValue, Row, TransactionExecutor};

const IN_FAILED_TRANSACTION: &str = "25P02";

pub(in crate::database) struct Remembering {
	inner: Box<dyn TransactionExecutor>,
	/// The database error that most recently aborted the transaction. A statement
	/// that succeeds proves the transaction is not aborted, so it clears this.
	aborted_by: Option<DatabaseError>,
	staged_events: bool,
}

impl Remembering {
	pub(in crate::database) fn new(inner: Box<dyn TransactionExecutor>) -> Self {
		Self {
			inner,
			aborted_by: None,
			staged_events: false,
		}
	}

	/// Bind the writer policy to this PostgreSQL transaction before lending
	/// the executor. PostgreSQL restores the marker and buffered rows together
	/// on ROLLBACK TO, including nested ORM and erased executor savepoints.
	pub(in crate::database) async fn stage_events(&mut self) -> Result<()> {
		use reinhardt::db::orm::execution::convert_values;
		use reinhardt::query::{PostgresQueryBuilder, Query, QueryStatementBuilder};
		let (sql, values) = Query::select()
			.expr(crate::database::scope::set_config(SETTING, "staged".into()))
			.build(PostgresQueryBuilder);
		self.inner.execute(&sql, convert_values(values)).await?;
		self.staged_events = true;
		Ok(())
	}

	/// The only remaining owner action after successful preparation. Keep the
	/// same borrowed connection through publication and the terminal reply.
	async fn publish_and_commit(mut self: Box<Self>) -> Result<()> {
		if !self.staged_events {
			return self.inner.commit().await;
		}
		let mut publication = Publication::default();
		if let Err(cause) = publication.flush(self.inner.as_mut()).await {
			let rollback = self.inner.rollback().await;
			publication.aborted(&cause, rollback.is_ok());
			if let Err(error) = rollback {
				tracing::warn!(%error, "could not roll back event publication");
			}
			return Err(cause);
		}
		let committed = self.inner.commit().await;
		publication.finished(true, committed.is_ok());
		committed
	}

	fn observe<T>(&mut self, result: Result<T>) -> Result<T> {
		match result {
			Ok(value) => {
				self.aborted_by = None;
				Ok(value)
			}
			Err(error) => match error.database_error() {
				Some(database) if database.code() == Some(IN_FAILED_TRANSACTION) => {
					Err(self.aborted_by.clone().map_or(error, Into::into))
				}
				// Only an error the server raised aborts the transaction.
				Some(database) if database.code().is_some() => {
					self.aborted_by = Some(database.clone());
					Err(error)
				}
				_ => Err(error),
			},
		}
	}
}

#[async_trait::async_trait]
impl TransactionExecutor for Remembering {
	fn fetch_stream_generated<'a>(
		&'a mut self,
		built: (String, reinhardt::query::Values),
		chunk_size: usize,
		context: Option<PgvectorOperationKind>,
	) -> Result<RowStream<'a>> {
		self.inner
			.fetch_stream_generated(built, chunk_size, context)
	}
	async fn execute_generated(
		&mut self,
		built: (String, reinhardt::query::Values),
		context: Option<PgvectorOperationKind>,
	) -> Result<QueryResult> {
		let result = self.inner.execute_generated(built, context).await;
		self.observe(result)
	}
	async fn fetch_one_generated(
		&mut self,
		built: (String, reinhardt::query::Values),
		context: Option<PgvectorOperationKind>,
	) -> Result<Row> {
		let result = self.inner.fetch_one_generated(built, context).await;
		self.observe(result)
	}
	async fn fetch_all_generated(
		&mut self,
		built: (String, reinhardt::query::Values),
		context: Option<PgvectorOperationKind>,
	) -> Result<Vec<Row>> {
		let result = self.inner.fetch_all_generated(built, context).await;
		self.observe(result)
	}
	async fn fetch_optional_generated(
		&mut self,
		built: (String, reinhardt::query::Values),
		context: Option<PgvectorOperationKind>,
	) -> Result<Option<Row>> {
		let result = self.inner.fetch_optional_generated(built, context).await;
		self.observe(result)
	}
	async fn __fetch_one_generated(
		&mut self,
		sql: &str,
		values: reinhardt::query::Values,
		backend: DatabaseType,
		context: Option<PgvectorOperationKind>,
	) -> Result<Row> {
		let result = self
			.inner
			.__fetch_one_generated(sql, values, backend, context)
			.await;
		self.observe(result)
	}
	async fn __fetch_all_generated(
		&mut self,
		sql: &str,
		values: reinhardt::query::Values,
		backend: DatabaseType,
		context: Option<PgvectorOperationKind>,
	) -> Result<Vec<Row>> {
		let result = self
			.inner
			.__fetch_all_generated(sql, values, backend, context)
			.await;
		self.observe(result)
	}
	async fn execute_generated_with_context(
		&mut self,
		sql: &str,
		values: reinhardt::query::Values,
		context: Option<PgvectorOperationKind>,
	) -> Result<QueryResult> {
		let result = self
			.inner
			.execute_generated_with_context(sql, values, context)
			.await;
		self.observe(result)
	}
	async fn fetch_one_generated_with_context(
		&mut self,
		sql: &str,
		values: reinhardt::query::Values,
		context: Option<PgvectorOperationKind>,
	) -> Result<Row> {
		let result = self
			.inner
			.fetch_one_generated_with_context(sql, values, context)
			.await;
		self.observe(result)
	}
	async fn fetch_all_generated_with_context(
		&mut self,
		sql: &str,
		values: reinhardt::query::Values,
		context: Option<PgvectorOperationKind>,
	) -> Result<Vec<Row>> {
		let result = self
			.inner
			.fetch_all_generated_with_context(sql, values, context)
			.await;
		self.observe(result)
	}
	fn backend(&self) -> DatabaseType {
		self.inner.backend()
	}
	fn is_cockroachdb(&self) -> bool {
		self.inner.is_cockroachdb()
	}
	fn row_lock_capabilities(&self) -> RowLockCapabilities {
		self.inner.row_lock_capabilities()
	}
	fn supports_pgvector_error_hints(&self) -> bool {
		self.inner.supports_pgvector_error_hints()
	}
	async fn __execute_generated(
		&mut self,
		sql: &str,
		values: reinhardt::query::Values,
		backend: DatabaseType,
		context: Option<PgvectorOperationKind>,
	) -> Result<QueryResult> {
		let result = self
			.inner
			.__execute_generated(sql, values, backend, context)
			.await;
		self.observe(result)
	}
	async fn execute(&mut self, sql: &str, params: Vec<QueryValue>) -> Result<QueryResult> {
		let result = self.inner.execute(sql, params).await;
		self.observe(result)
	}
	async fn execute_with_context(
		&mut self,
		sql: &str,
		params: Vec<QueryValue>,
		context: Option<PgvectorOperationKind>,
	) -> Result<QueryResult> {
		let result = self.inner.execute_with_context(sql, params, context).await;
		self.observe(result)
	}
	async fn fetch_one(&mut self, sql: &str, params: Vec<QueryValue>) -> Result<Row> {
		let result = self.inner.fetch_one(sql, params).await;
		self.observe(result)
	}
	async fn fetch_one_with_context(
		&mut self,
		sql: &str,
		params: Vec<QueryValue>,
		context: Option<PgvectorOperationKind>,
	) -> Result<Row> {
		let result = self
			.inner
			.fetch_one_with_context(sql, params, context)
			.await;
		self.observe(result)
	}
	async fn fetch_all(&mut self, sql: &str, params: Vec<QueryValue>) -> Result<Vec<Row>> {
		let result = self.inner.fetch_all(sql, params).await;
		self.observe(result)
	}
	async fn fetch_all_with_context(
		&mut self,
		sql: &str,
		params: Vec<QueryValue>,
		context: Option<PgvectorOperationKind>,
	) -> Result<Vec<Row>> {
		let result = self
			.inner
			.fetch_all_with_context(sql, params, context)
			.await;
		self.observe(result)
	}
	fn fetch_stream<'a>(
		&'a mut self,
		sql: String,
		params: Vec<QueryValue>,
		chunk_size: usize,
	) -> Result<RowStream<'a>> {
		self.inner.fetch_stream(sql, params, chunk_size)
	}
	fn fetch_stream_with_context<'a>(
		&'a mut self,
		sql: String,
		params: Vec<QueryValue>,
		chunk_size: usize,
		context: Option<PgvectorOperationKind>,
	) -> Result<RowStream<'a>> {
		self.inner
			.fetch_stream_with_context(sql, params, chunk_size, context)
	}
	async fn fetch_optional(&mut self, sql: &str, params: Vec<QueryValue>) -> Result<Option<Row>> {
		let result = self.inner.fetch_optional(sql, params).await;
		self.observe(result)
	}
	async fn fetch_optional_with_context(
		&mut self,
		sql: &str,
		params: Vec<QueryValue>,
		context: Option<PgvectorOperationKind>,
	) -> Result<Option<Row>> {
		let result = self
			.inner
			.fetch_optional_with_context(sql, params, context)
			.await;
		self.observe(result)
	}
	async fn commit(mut self: Box<Self>) -> Result<()> {
		if let Some(cause) = self.aborted_by.take() {
			if let Err(error) = self.inner.rollback().await {
				tracing::warn!(%error, "rolling back an aborted transaction failed");
			}
			return Err(cause.into());
		}
		self.publish_and_commit().await
	}
	async fn rollback(self: Box<Self>) -> Result<()> {
		self.inner.rollback().await
	}
	async fn savepoint(&mut self, name: &str) -> Result<()> {
		let result = self.inner.savepoint(name).await;
		self.observe(result)
	}
	async fn release_savepoint(&mut self, name: &str) -> Result<()> {
		let result = self.inner.release_savepoint(name).await;
		self.observe(result)
	}
	async fn rollback_to_savepoint(&mut self, name: &str) -> Result<()> {
		let result = self.inner.rollback_to_savepoint(name).await;
		self.observe(result)
	}
}

#[cfg(test)]
#[path = "poison/tests.rs"]
mod tests;
