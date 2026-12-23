//! A transaction that remembers why it was aborted (#1450).
//!
//! After a statement fails, PostgreSQL refuses every later statement on that
//! transaction with `25P02`. A caller that swallowed the first error (a deadlock,
//! say) would otherwise see only `25P02`, which is not transient, and lose the
//! cause. This executor wraps the connection's own, so every statement on the
//! transaction passes through it, whichever API issued the statement.
//! A dropped statement future or unfinished stream leaves the outcome of
//! the statement unknown. Only a rollback may follow.
use crate::apps::execution::models::event_records::publication::{Mode, Publication, SETTING};
use crate::database::lock_order::{self, History, Tracker};
use futures_util::StreamExt;
use reinhardt::core::exception::{DatabaseErrorKind, Error as FrameworkError};
use reinhardt::db::backends::error::{DatabaseError, PgvectorOperationKind, Result};
use reinhardt::db::backends::types::{RowLockCapabilities, RowStream};
use reinhardt::db::backends::{DatabaseType, QueryResult, QueryValue, Row, TransactionExecutor};
use std::{
	collections::BTreeMap,
	sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	},
};

type Fences = BTreeMap<uuid::Uuid, aidash_domain::memory::Unit>;

/// A pending change made outside the executor can follow the lifetime of
/// its database savepoint, even through erased executor calls. Changes at
/// the top level need no allocation.
#[derive(Clone, Default)]
pub(crate) struct SavepointMark(Option<Arc<AtomicBool>>);

impl SavepointMark {
	pub(crate) fn valid(&self) -> bool {
		self.0
			.as_ref()
			.is_none_or(|flag| flag.load(Ordering::Acquire))
	}
}

struct Checkpoint {
	name: String,
	memory: Arc<Fences>,
	first_mark: usize,
	order: History,
}

#[derive(Default)]
pub(super) struct Locks {
	pub(super) distribution: super::distribution::Hold,
}

impl Drop for Locks {
	fn drop(&mut self) {
		// Inherited holds must stop authorizing peers even on cancellation.
		self.distribution.release();
	}
}

/// Records transaction lifetime once, emitting `"dropped"` on implicit rollback
/// when dropped before an explicit commit or rollback.
struct LifetimeGuard {
	operation: &'static str,
	opened: std::time::Instant,
	recorded: bool,
}

impl LifetimeGuard {
	fn start() -> Self {
		Self {
			operation: crate::database::contention::current(),
			opened: std::time::Instant::now(),
			recorded: false,
		}
	}

	fn finish(&mut self, outcome: &'static str) {
		if !self.recorded {
			self.recorded = true;
			crate::database::contention::finished(self.operation, self.opened, outcome);
		}
	}
}

impl Drop for LifetimeGuard {
	fn drop(&mut self) {
		self.finish("dropped");
	}
}

pub(in crate::database) struct Remembering {
	// Declared before `inner` so an unconfirmed disposal fence is registered
	// before dropping the connection spawns SQLx's `after_release` hook.
	disposal: Option<crate::database::disposal::PendingDisposal>,
	inner: Box<dyn TransactionExecutor>,
	publication_started: Option<std::time::Instant>,
	status: Status,
	pub(super) order: Tracker,
	pub(super) locks: Locks,
	pub(super) epoch: u64,
	pub(super) recovery: Option<Arc<dyn aidash_application::ports::memory::MemoryRecovery>>,
	pub(super) memory: Arc<Fences>,
	checkpoints: Vec<Checkpoint>,
	marks: Vec<Arc<AtomicBool>>,
	/// Tracks transaction lifetime and emits `"dropped"` on implicit rollback (#1847).
	lifetime: LifetimeGuard,
	/// Counts this transaction against the flow that opened it until it ends.
	_held: crate::database::held::Held,
}

#[derive(Default)]
struct Status {
	/// The transaction's `application_name`, reported with lock refusals.
	application_name: String,
	/// Where to sample the holder of a refused row: the pool and the scope
	/// the transaction was opened in.
	sampler: Option<(super::Pool, aidash_application::tenancy::TenancyScope)>,
	in_flight: bool,
	aborted_by: Option<DatabaseError>,
}

impl Status {
	fn interrupted(&self) -> Result<()> {
		if self.in_flight {
			if let Some(first) = &self.aborted_by {
				return Err(first.clone().into());
			}
			return Err(DatabaseError::new(
				DatabaseErrorKind::Transaction,
				"A database operation was cancelled before completion",
			)
			.into());
		}
		Ok(())
	}

	// Set this before polling the driver and clear it only on a reply.
	fn start(&mut self) -> Result<()> {
		self.interrupted()?;
		self.in_flight = true;
		Ok(())
	}

	fn observe<T>(&mut self, result: Result<T>) -> Result<T> {
		self.in_flight = false;
		if let Err(error) = &result
			&& let Some(database) = error.database_error()
		{
			if let Some(code @ ("55P03" | "40P01")) = database.code() {
				crate::database::contention::refused(
					code,
					&database.to_string(),
					&self.application_name,
				);
				if let (Some((table, row)), Some((pool, scope))) =
					(crate::database::contention::locking_row(), &self.sampler)
				{
					crate::database::contention::sample_holder(pool, scope, table, row);
				}
			}
			if database.code() == Some("25P02")
				&& let Some(first) = &self.aborted_by
			{
				return Err(first.clone().into());
			}
			if database.code().is_some()
				|| matches!(
					database.kind(),
					DatabaseErrorKind::Connection | DatabaseErrorKind::Timeout
				) {
				self.aborted_by.get_or_insert_with(|| database.clone());
			}
		}
		result
	}

	fn stream<'a>(&'a mut self, source: Result<RowStream<'a>>) -> Result<RowStream<'a>> {
		let stream = self.observe(source)?;
		Ok(Box::pin(futures_util::stream::unfold(
			(stream, self),
			|(mut stream, status)| async move {
				status.in_flight = true;
				match stream.next().await {
					Some(Ok(row)) => Some((Ok(row), (stream, status))),
					Some(Err(error)) => {
						let row = status.observe(Err(error));
						Some((row, (stream, status)))
					}
					None => {
						status.in_flight = false;
						None
					}
				}
			},
		)))
	}
}

fn framework(error: crate::Error) -> FrameworkError {
	match error {
		crate::Error::Framework(error) => error,
		// Keep the type across an ORM or erased commit; `Error::from` maps
		// the code back.
		crate::Error::LockOrderViolation => DatabaseError::new(
			DatabaseErrorKind::Transaction,
			"database lock order violation",
		)
		.with_code(lock_order::VIOLATION_CODE)
		.into(),
		other => DatabaseError::new(DatabaseErrorKind::Transaction, other.to_string()).into(),
	}
}

impl Remembering {
	#[cfg(test)]
	pub(in crate::database) fn new(inner: Box<dyn TransactionExecutor>) -> Self {
		Self::new_with_disposal(inner, None)
	}

	pub(in crate::database) fn new_with_disposal(
		inner: Box<dyn TransactionExecutor>,
		disposal: Option<crate::database::disposal::PendingDisposal>,
	) -> Self {
		Self {
			disposal,
			inner,
			publication_started: None,
			status: Default::default(),
			order: Default::default(),
			locks: Default::default(),
			epoch: 0,
			memory: Default::default(),
			checkpoints: Vec::new(),
			marks: Vec::new(),
			recovery: None,
			lifetime: LifetimeGuard::start(),
			_held: crate::database::held::Held::open(),
		}
	}

	/// Name the transaction for lock refusal reports (#1847).
	pub(in crate::database) fn name(
		&mut self,
		application_name: String,
		pool: super::Pool,
		scope: aidash_application::tenancy::TenancyScope,
	) {
		self.status.application_name = application_name;
		self.status.sampler = Some((pool, scope));
	}

	/// Bind the writer policy to this PostgreSQL transaction before lending
	/// the executor. PostgreSQL restores the marker and buffered rows together
	/// on ROLLBACK TO, including nested ORM and erased executor savepoints.
	pub(in crate::database) async fn stage_events(
		&mut self,
		mode: Mode,
		probe_options: &Arc<sqlx::postgres::PgConnectOptions>,
		already_identified: bool,
	) -> Result<()> {
		use reinhardt::db::orm::execution::convert_values;
		use reinhardt::query::{PostgresQueryBuilder, Query, QueryStatementBuilder};
		if !already_identified && crate::database::disposal::should_track() {
			// Identify the physical backend instead of a session GUC because
			// PostgreSQL reverts `set_config(..., false)` on ROLLBACK.
			let mut select = Query::select();
			select.expr(crate::database::scope::set_config(
				SETTING,
				mode.marker().into(),
			));
			crate::database::disposal::select_backend_identity(&mut select);
			let (sql, values) = select.build(PostgresQueryBuilder);
			let row = self.inner.fetch_one(&sql, convert_values(values)).await?;
			let identity = crate::database::disposal::BackendIdentity::from_row(&row)?;
			self.disposal = crate::database::disposal::take_slot_with_probe(
				identity,
				Some(Arc::clone(probe_options)),
			);
		} else {
			let (sql, values) = Query::select()
				.expr(crate::database::scope::set_config(
					SETTING,
					mode.marker().into(),
				))
				.build(PostgresQueryBuilder);
			self.inner.execute(&sql, convert_values(values)).await?;
		}
		self.publication_started = Some(std::time::Instant::now());
		Ok(())
	}

	/// The only remaining owner action after successful preparation. Keep the
	/// same borrowed connection through publication and the terminal reply.
	async fn publish_and_commit(mut self: Box<Self>) -> Result<()> {
		let mut publication = Publication::default();
		let staged = match self.publication_started {
			Some(started) => publication.flush(self.as_mut(), started).await,
			// Connectionless savepoint probes have no PostgreSQL session.
			None => Ok(()),
		};
		if let Err(cause) = staged.and_then(|()| crate::database::limits::time_to_commit()) {
			let mut disposal = self.disposal.take();
			if let Some(d) = disposal.as_mut() {
				d.register_before_terminal();
			}
			let rollback = self.inner.rollback().await;
			publication.aborted(&cause, rollback.is_ok());
			if let Err(error) = rollback {
				tracing::warn!(%error, "could not roll back event publication");
				// Do not expose a confirmed-yield marker when cleanup itself
				// failed. Keep the original cause for diagnostics.
				return Err(DatabaseError::new(
					DatabaseErrorKind::Transaction,
					"event rollback unconfirmed",
				)
				.with_code("event_rollback_unconfirmed")
				.with_source(cause)
				.into());
			}
			if let Some(d) = disposal.as_mut() {
				d.confirm();
			}
			return Err(cause);
		}
		let mut disposal = self.disposal.take();
		if let Some(d) = disposal.as_mut() {
			d.register_before_terminal();
		}
		let result = self.inner.commit().await;
		match &result {
			Ok(()) => {
				if let Some(d) = disposal.as_mut() {
					d.confirm();
				}
			}
			Err(error) => {
				if !crate::database::native::is_unconfirmed_disposal_framework(error)
					&& let Some(d) = disposal.as_mut()
				{
					d.confirm();
				}
			}
		}
		publication.committed(result)
	}

	pub(super) fn mark(&mut self) -> SavepointMark {
		let Some(checkpoint) = self.checkpoints.last() else {
			return SavepointMark::default();
		};
		if self.marks.len() == checkpoint.first_mark {
			self.marks.push(Arc::new(AtomicBool::new(true)));
		}
		SavepointMark(self.marks.last().cloned())
	}

	pub(super) fn cancel(&mut self) {
		self.status.in_flight = true;
	}

	// Native, erased and both ORM entry points terminate here. No durable
	// pre-commit work is safe once a statement has failed or been cancelled.
	pub(super) async fn finish(mut self: Box<Self>) -> crate::Result<()> {
		let prepared = self.prepare().await;
		if let Err(cause) = prepared {
			let mut disposal = self.disposal.take();
			if let Some(d) = disposal.as_mut() {
				d.register_before_terminal();
			}
			let rolled_back = self.inner.rollback().await;
			self.lifetime.finish("rollback");
			if let Err(error) = rolled_back {
				tracing::warn!(%error, "rolling back an aborted transaction failed");
				return Err(
					crate::database::limits::unconfirmed_rollback_with(cause, error).into(),
				);
			}
			if let Some(d) = disposal.as_mut() {
				d.confirm();
			}
			return Err(cause);
		}
		let mut lifetime = std::mem::replace(
			&mut self.lifetime,
			LifetimeGuard {
				operation: "",
				opened: std::time::Instant::now(),
				recorded: true,
			},
		);
		let committed = self.publish_and_commit().await;
		let outcome = if committed.is_ok() {
			"commit"
		} else {
			"rollback"
		};
		lifetime.finish(outcome);
		Ok(committed?)
	}

	pub(super) fn ensure_usable(&self) -> crate::Result<()> {
		self.order.usable()?;
		if let Some(first) = &self.status.aborted_by {
			return Err(crate::Error::from(FrameworkError::from(first.clone())));
		}
		self.status.interrupted()?;
		Ok(())
	}

	// Independent evidence is a prerequisite of the parent's effect. A
	// savepoint on the parent cannot undo or retry that separate commit.
	pub(super) async fn require_audit(
		&mut self,
		audit: impl Future<Output = crate::Result<()>>,
	) -> crate::Result<()> {
		self.ensure_usable()?;
		self.status.start()?;
		let result = audit.await;
		if result.is_ok() {
			self.status.in_flight = false;
		} else if let Err(crate::Error::Framework(error)) = &result
			&& let Some(database) = error.database_error()
		{
			self.status.aborted_by = Some(database.clone());
		}
		result
	}

	async fn prepare(&self) -> crate::Result<()> {
		self.ensure_usable()?;
		if !self.memory.is_empty()
			&& let Some(recovery) = &self.recovery
		{
			recovery
				.observe_many(&self.memory.values().cloned().collect::<Vec<_>>())
				.await?;
		}
		Ok(())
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
		self.status.start()?;
		self.status.stream(
			self.inner
				.fetch_stream_generated(built, chunk_size, context),
		)
	}
	async fn execute_generated(
		&mut self,
		built: (String, reinhardt::query::Values),
		context: Option<PgvectorOperationKind>,
	) -> Result<QueryResult> {
		self.status.start()?;
		let result = self.inner.execute_generated(built, context).await;
		self.status.observe(result)
	}
	async fn fetch_one_generated(
		&mut self,
		built: (String, reinhardt::query::Values),
		context: Option<PgvectorOperationKind>,
	) -> Result<Row> {
		self.status.start()?;
		let result = self.inner.fetch_one_generated(built, context).await;
		self.status.observe(result)
	}
	async fn fetch_all_generated(
		&mut self,
		built: (String, reinhardt::query::Values),
		context: Option<PgvectorOperationKind>,
	) -> Result<Vec<Row>> {
		let request = lock_order::pending();
		if let Some(request) = &request {
			self.ensure_usable().map_err(framework)?;
			self.order.check(request).map_err(framework)?;
		}
		self.status.start()?;
		let result = self.inner.fetch_all_generated(built, context).await;
		let rows = self.status.observe(result)?;
		if let Some(request) = request {
			let mark = self.mark();
			self.order.record(request, &rows, mark).map_err(framework)?;
		}
		Ok(rows)
	}
	async fn fetch_optional_generated(
		&mut self,
		built: (String, reinhardt::query::Values),
		context: Option<PgvectorOperationKind>,
	) -> Result<Option<Row>> {
		self.status.start()?;
		let result = self.inner.fetch_optional_generated(built, context).await;
		self.status.observe(result)
	}
	async fn __fetch_one_generated(
		&mut self,
		sql: &str,
		values: reinhardt::query::Values,
		backend: DatabaseType,
		context: Option<PgvectorOperationKind>,
	) -> Result<Row> {
		self.status.start()?;
		let result = self
			.inner
			.__fetch_one_generated(sql, values, backend, context)
			.await;
		self.status.observe(result)
	}
	async fn __fetch_all_generated(
		&mut self,
		sql: &str,
		values: reinhardt::query::Values,
		backend: DatabaseType,
		context: Option<PgvectorOperationKind>,
	) -> Result<Vec<Row>> {
		self.status.start()?;
		let result = self
			.inner
			.__fetch_all_generated(sql, values, backend, context)
			.await;
		self.status.observe(result)
	}
	async fn execute_generated_with_context(
		&mut self,
		sql: &str,
		values: reinhardt::query::Values,
		context: Option<PgvectorOperationKind>,
	) -> Result<QueryResult> {
		self.status.start()?;
		let result = self
			.inner
			.execute_generated_with_context(sql, values, context)
			.await;
		self.status.observe(result)
	}
	async fn fetch_one_generated_with_context(
		&mut self,
		sql: &str,
		values: reinhardt::query::Values,
		context: Option<PgvectorOperationKind>,
	) -> Result<Row> {
		self.status.start()?;
		let result = self
			.inner
			.fetch_one_generated_with_context(sql, values, context)
			.await;
		self.status.observe(result)
	}
	async fn fetch_all_generated_with_context(
		&mut self,
		sql: &str,
		values: reinhardt::query::Values,
		context: Option<PgvectorOperationKind>,
	) -> Result<Vec<Row>> {
		self.status.start()?;
		let result = self
			.inner
			.fetch_all_generated_with_context(sql, values, context)
			.await;
		self.status.observe(result)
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
		self.status.start()?;
		let result = self
			.inner
			.__execute_generated(sql, values, backend, context)
			.await;
		self.status.observe(result)
	}
	async fn execute(&mut self, sql: &str, params: Vec<QueryValue>) -> Result<QueryResult> {
		let request = lock_order::pending();
		if let Some(request) = &request {
			self.ensure_usable().map_err(framework)?;
			self.order.check(request).map_err(framework)?;
		}
		self.status.start()?;
		let result = self.inner.execute(sql, params).await;
		let executed = self.status.observe(result)?;
		if let Some(request) = request {
			let mark = self.mark();
			self.order
				.record_affected(request, executed.rows_affected, mark)
				.map_err(framework)?;
		}
		Ok(executed)
	}
	async fn execute_with_context(
		&mut self,
		sql: &str,
		params: Vec<QueryValue>,
		context: Option<PgvectorOperationKind>,
	) -> Result<QueryResult> {
		self.status.start()?;
		let result = self.inner.execute_with_context(sql, params, context).await;
		self.status.observe(result)
	}
	async fn fetch_one(&mut self, sql: &str, params: Vec<QueryValue>) -> Result<Row> {
		let request = lock_order::pending();
		if let Some(request) = &request {
			self.ensure_usable().map_err(framework)?;
			self.order.check(request).map_err(framework)?;
		}
		self.status.start()?;
		let result = self.inner.fetch_one(sql, params).await;
		let row = self.status.observe(result)?;
		if let Some(request) = request {
			let mark = self.mark();
			self.order
				.record(request, std::slice::from_ref(&row), mark)
				.map_err(framework)?;
		}
		Ok(row)
	}
	async fn fetch_one_with_context(
		&mut self,
		sql: &str,
		params: Vec<QueryValue>,
		context: Option<PgvectorOperationKind>,
	) -> Result<Row> {
		self.status.start()?;
		let result = self
			.inner
			.fetch_one_with_context(sql, params, context)
			.await;
		self.status.observe(result)
	}
	async fn fetch_all(&mut self, sql: &str, params: Vec<QueryValue>) -> Result<Vec<Row>> {
		let request = lock_order::pending();
		if let Some(request) = &request {
			self.ensure_usable().map_err(framework)?;
			self.order.check(request).map_err(framework)?;
		}
		self.status.start()?;
		let result = self.inner.fetch_all(sql, params).await;
		let rows = self.status.observe(result)?;
		if let Some(request) = request {
			let mark = self.mark();
			self.order.record(request, &rows, mark).map_err(framework)?;
		}
		Ok(rows)
	}
	async fn fetch_all_with_context(
		&mut self,
		sql: &str,
		params: Vec<QueryValue>,
		context: Option<PgvectorOperationKind>,
	) -> Result<Vec<Row>> {
		self.status.start()?;
		let result = self
			.inner
			.fetch_all_with_context(sql, params, context)
			.await;
		self.status.observe(result)
	}
	fn fetch_stream<'a>(
		&'a mut self,
		sql: String,
		params: Vec<QueryValue>,
		chunk_size: usize,
	) -> Result<RowStream<'a>> {
		self.status.start()?;
		self.status
			.stream(self.inner.fetch_stream(sql, params, chunk_size))
	}
	fn fetch_stream_with_context<'a>(
		&'a mut self,
		sql: String,
		params: Vec<QueryValue>,
		chunk_size: usize,
		context: Option<PgvectorOperationKind>,
	) -> Result<RowStream<'a>> {
		self.status.start()?;
		self.status.stream(
			self.inner
				.fetch_stream_with_context(sql, params, chunk_size, context),
		)
	}
	async fn fetch_optional(&mut self, sql: &str, params: Vec<QueryValue>) -> Result<Option<Row>> {
		if let Some(question) = lock_order::question() {
			self.ensure_usable().map_err(framework)?;
			question.answer(&self.order.history);
			return Ok(None);
		}
		let request = lock_order::pending();
		if let Some(request) = &request {
			self.ensure_usable().map_err(framework)?;
			self.order.check(request).map_err(framework)?;
		}
		self.status.start()?;
		let result = self.inner.fetch_optional(sql, params).await;
		let row = self.status.observe(result)?;
		if let Some(request) = request {
			let mark = self.mark();
			match &row {
				Some(found) => self
					.order
					.record(request, std::slice::from_ref(found), mark)
					.map_err(framework)?,
				None => self.order.record_none(request, mark),
			}
		}
		Ok(row)
	}
	async fn fetch_optional_with_context(
		&mut self,
		sql: &str,
		params: Vec<QueryValue>,
		context: Option<PgvectorOperationKind>,
	) -> Result<Option<Row>> {
		self.status.start()?;
		let result = self
			.inner
			.fetch_optional_with_context(sql, params, context)
			.await;
		self.status.observe(result)
	}
	async fn commit(self: Box<Self>) -> Result<()> {
		self.finish().await.map_err(framework)
	}
	async fn rollback(mut self: Box<Self>) -> Result<()> {
		self.lifetime.finish("rollback");
		let mut disposal = self.disposal.take();
		if let Some(d) = disposal.as_mut() {
			d.register_before_terminal();
		}
		match self.inner.rollback().await {
			Ok(()) => {
				if let Some(d) = disposal.as_mut() {
					d.confirm();
				}
				Ok(())
			}
			Err(error) => Err(crate::database::limits::unconfirmed_rollback(error)),
		}
	}
	async fn savepoint(&mut self, name: &str) -> Result<()> {
		self.status.start()?;
		let result = self.inner.savepoint(name).await;
		self.status.observe(result)?;
		self.checkpoints.push(Checkpoint {
			name: name.into(),
			memory: self.memory.clone(),
			first_mark: self.marks.len(),
			order: self.order.history.clone(),
		});
		Ok(())
	}
	async fn release_savepoint(&mut self, name: &str) -> Result<()> {
		self.status.start()?;
		let result = self.inner.release_savepoint(name).await;
		self.status.observe(result)?;
		// PostgreSQL resolves the newest matching name and drops its children.
		if let Some(index) = self
			.checkpoints
			.iter()
			.rposition(|checkpoint| checkpoint.name == name)
		{
			self.checkpoints.truncate(index);
			// Released children remain subject to a rollback of the parent.
			if self.checkpoints.is_empty() {
				self.marks.clear();
			}
		}
		Ok(())
	}
	async fn rollback_to_savepoint(&mut self, name: &str) -> Result<()> {
		self.epoch += 1;
		self.locks.distribution.release();
		self.status.start()?;
		let result = self.inner.rollback_to_savepoint(name).await;
		self.status.observe(result)?;
		self.status.aborted_by = None;
		if let Some(index) = self
			.checkpoints
			.iter()
			.rposition(|checkpoint| checkpoint.name == name)
		{
			let checkpoint = &self.checkpoints[index];
			self.memory = checkpoint.memory.clone();
			self.order.history = checkpoint.order.clone();
			for flag in self.marks.drain(checkpoint.first_mark..) {
				flag.store(false, Ordering::Release);
			}
			self.checkpoints.truncate(index + 1);
		}
		Ok(())
	}
}

#[cfg(test)]
#[path = "poison/tests.rs"]
mod tests;
