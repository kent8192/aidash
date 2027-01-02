//! Time limits on PostgreSQL statements, set per connection (ADR 0113).
//!
//! The server stops a statement at `statement_timeout`. Reaching the deadline
//! here, later by [`MARGIN`], means the server did not answer at all: SQLx sets
//! no TCP keepalive, so a reply from a server that vanished would be awaited for
//! ever. The deadline is read from the pool's own connect options, so derived
//! pools inherit it and a pool without a limit has no deadline either.
use super::fair_share::{FairShare, Permit, pool_busy};
use super::native::poison::Remembering;
use crate::{Error, Result};
use async_trait::async_trait;
use futures_util::{StreamExt, TryStreamExt};
use reinhardt::core::exception::{DatabaseError, DatabaseErrorKind};
use reinhardt::db::backends::error::{PgvectorOperationKind, Result as DriverResult};
use reinhardt::db::backends::types::{RowLockCapabilities, RowStream};
use reinhardt::db::backends::{
	DatabaseBackend, DatabaseType, IsolationLevel, PostgresBackend, QueryResult, QueryValue, Row,
	TransactionExecutor,
};
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, Expr, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr, Values,
};
use sqlx::postgres::PgConnectOptions;
use std::{
	future::Future,
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	},
	time::Duration,
};

const SETTING: &str = "statement_timeout";
const LIMIT_ENV: &str = "AIDASH_DATABASE_STATEMENT_TIMEOUT_SECONDS";
const DEFAULT_LIMIT: Duration = Duration::from_secs(300);
const MARGIN: Duration = Duration::from_secs(30);
/// `after_release` runs with no time limit of its own in SQLx.
pub(super) const RELEASE_LIMIT: Duration = Duration::from_secs(5);

/// The configured limit; `0` turns it off.
pub(super) fn statement_limit() -> Result<Option<Duration>> {
	let Some(value) = std::env::var_os(LIMIT_ENV) else {
		return Ok(Some(DEFAULT_LIMIT));
	};
	let seconds = value
		.to_str()
		.and_then(|value| value.parse::<u64>().ok())
		.ok_or_else(|| Error::Invalid(format!("{LIMIT_ENV} must be a whole number of seconds")))?;
	Ok((seconds > 0).then(|| Duration::from_secs(seconds)))
}

/// Let the server notice a client that vanished, so its locks do not outlive it
/// by the operating system's default of hours.
pub(super) fn with_server_keepalive(options: PgConnectOptions) -> PgConnectOptions {
	options.options([
		("tcp_keepalives_idle", "15"),
		("tcp_keepalives_interval", "5"),
		("tcp_keepalives_count", "3"),
		("tcp_user_timeout", "30000"),
	])
}

pub(super) fn with_statement_limit(
	options: PgConnectOptions,
	limit: Option<Duration>,
) -> PgConnectOptions {
	match limit {
		Some(limit) => options.options([(
			"statement_timeout",
			format!("{}ms", limit.as_millis()).as_str(),
		)]),
		None => options,
	}
}

fn deadline(options: &PgConnectOptions) -> Option<Duration> {
	// Postgres applies the last of repeated settings, and this code appends its own
	// after any in `DATABASE_URL`.
	let (_, value) = options.get_options()?.rsplit_once("statement_timeout=")?;
	let digits = value.split_once("ms")?.0;
	let limit = digits.parse::<u64>().ok().filter(|limit| *limit > 0)?;
	Some(Duration::from_millis(limit) + MARGIN)
}

/// Compose the same Reinhardt backend with acquisition diagnostics and, for
/// Work, a process-wide gate covering transaction and statement borrows.
pub(super) fn pool_backend(
	pool: sqlx::PgPool,
	name: Option<&'static str>,
	fair: Option<Arc<FairShare>>,
) -> Arc<Bounded> {
	let deadline = deadline(pool.connect_options().as_ref());
	pool_backend_with_deadline(pool, name, fair, deadline)
}

pub(super) fn pool_backend_with_deadline(
	pool: sqlx::PgPool,
	name: Option<&'static str>,
	fair: Option<Arc<FairShare>>,
	deadline: Option<Duration>,
) -> Arc<Bounded> {
	let size = pool.options().get_max_connections() as usize;
	// Always wrapped, even with no deadline or name: transactions are tracked
	// until their disposal is confirmed (ADR 0234).
	Arc::new(Bounded {
		inner: PostgresBackend::new(pool.clone()),
		probe: Default::default(),
		pool,
		active: Arc::default(),
		deadline,
		name,
		size,
		fair,
		#[cfg(test)]
		begin_pause: std::sync::Mutex::default(),
	})
}

tokio::task_local! {
	static UNLIMITED: ();
}

/// Take the limit off the rest of `tx`, for one statement that is long by design,
/// such as a delete with no row limit (#744). Run the statement through
/// [`unlimited`], then [`restore`] with the value this returns.
pub async fn lift(tx: &mut dyn TransactionExecutor) -> DriverResult<String> {
	let current = SimpleExpr::FunctionCall(
		"current_setting".into_iden(),
		vec![Expr::value(SETTING.to_owned()).into()],
	);
	let (sql, values) = Query::select()
		.expr_as(current, Alias::new("previous"))
		.expr(super::scope::set_config(SETTING, "0".to_owned()))
		.build(PostgresQueryBuilder);
	tx.fetch_one(&sql, convert_values(values))
		.await?
		.get("previous")
		.map_err(reinhardt::core::exception::Error::from)
}

/// Run `statement` with no client deadline.
pub async fn unlimited<F: Future>(statement: F) -> F::Output {
	UNLIMITED.scope((), statement).await
}

pub async fn restore(tx: &mut dyn TransactionExecutor, previous: String) -> DriverResult<()> {
	let (sql, values) = Query::select()
		.expr(super::scope::set_config(SETTING, previous))
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

/// Write one setting for the rest of `tx`.
pub(crate) async fn set_local(
	tx: &mut dyn TransactionExecutor,
	name: &str,
	value: String,
) -> Result<()> {
	let (sql, values) = Query::select()
		.expr(super::scope::set_config(name, value))
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

/// Read the setting `name` as `tx` sees it.
pub(crate) async fn current_setting(
	tx: &mut dyn TransactionExecutor,
	name: &str,
) -> Result<String> {
	let current = SimpleExpr::FunctionCall(
		"current_setting".into_iden(),
		vec![Expr::value(name.to_owned()).into()],
	);
	let (sql, values) = Query::select()
		.expr_as(current, Alias::new("value"))
		.build(PostgresQueryBuilder);
	Ok(tx
		.fetch_one(&sql, convert_values(values))
		.await?
		.get("value")
		.map_err(reinhardt::core::exception::Error::from)?)
}

/// Refuse a lock of `tx` that waits longer than `limit`.
pub(crate) async fn limit_locks(tx: &mut dyn TransactionExecutor, limit: Duration) -> Result<()> {
	set_local(tx, "lock_timeout", format!("{}ms", limit.as_millis())).await
}

/// Run one statement with neither limit, in `tx`.
pub async fn execute_unlimited(
	tx: &mut dyn TransactionExecutor,
	sql: &str,
	params: Vec<QueryValue>,
) -> DriverResult<QueryResult> {
	let previous = lift(&mut *tx).await?;
	let result = unlimited(tx.execute(sql, params)).await?;
	restore(tx, previous).await?;
	Ok(result)
}

fn unanswered() -> reinhardt::core::exception::Error {
	DatabaseError::new(
		DatabaseErrorKind::Timeout,
		"The database did not answer before the statement deadline",
	)
	.into()
}

pub(crate) const UNCONFIRMED_ROLLBACK_CODE: &str = "transaction_rollback_unconfirmed";

fn classify_code(code: &str) -> Option<DatabaseErrorKind> {
	if code.len() == 5 && (code.starts_with("08") || code.starts_with("57P0")) {
		Some(DatabaseErrorKind::Connection)
	} else if code == "57014" {
		Some(DatabaseErrorKind::Timeout)
	} else {
		None
	}
}

fn database_error_kind(source: &(dyn std::error::Error + 'static)) -> DatabaseErrorKind {
	let mut current = Some(source);
	while let Some(error) = current {
		if let Some(framework) = error.downcast_ref::<reinhardt::core::exception::Error>()
			&& let Some(db) = framework.database_error()
		{
			if matches!(
				db.kind(),
				DatabaseErrorKind::Connection | DatabaseErrorKind::Timeout
			) {
				return db.kind();
			}
			if let Some(kind) = db.code().and_then(classify_code) {
				return kind;
			}
		}
		if let Some(db) = error.downcast_ref::<DatabaseError>() {
			if matches!(
				db.kind(),
				DatabaseErrorKind::Connection | DatabaseErrorKind::Timeout
			) {
				return db.kind();
			}
			if let Some(kind) = db.code().and_then(classify_code) {
				return kind;
			}
		}
		if let Some(crate_error) = error.downcast_ref::<crate::Error>() {
			match crate_error {
				crate::Error::Framework(framework) => {
					if let Some(db) = framework.database_error() {
						if matches!(
							db.kind(),
							DatabaseErrorKind::Connection | DatabaseErrorKind::Timeout
						) {
							return db.kind();
						}
						if let Some(kind) = db.code().and_then(classify_code) {
							return kind;
						}
					}
				}
				crate::Error::Database(sqlx_error) => match sqlx_error {
					sqlx::Error::Io(_) | sqlx::Error::Tls(_) | sqlx::Error::Protocol(_) => {
						return DatabaseErrorKind::Connection;
					}
					sqlx::Error::PoolTimedOut => return DatabaseErrorKind::Timeout,
					sqlx::Error::Database(db) => {
						if let Some(kind) = db.code().as_deref().and_then(classify_code) {
							return kind;
						}
					}
					_ => {}
				},
				_ => {}
			}
		}
		if let Some(sqlx_error) = error.downcast_ref::<sqlx::Error>() {
			match sqlx_error {
				sqlx::Error::Io(_) | sqlx::Error::Tls(_) | sqlx::Error::Protocol(_) => {
					return DatabaseErrorKind::Connection;
				}
				sqlx::Error::PoolTimedOut => return DatabaseErrorKind::Timeout,
				sqlx::Error::Database(db) => {
					if let Some(kind) = db.code().as_deref().and_then(classify_code) {
						return kind;
					}
				}
				_ => {}
			}
		}
		current = error.source();
	}
	DatabaseErrorKind::Transaction
}

fn strongest_kind(left: DatabaseErrorKind, right: DatabaseErrorKind) -> DatabaseErrorKind {
	match (left, right) {
		(DatabaseErrorKind::Connection, _) | (_, DatabaseErrorKind::Connection) => {
			DatabaseErrorKind::Connection
		}
		(DatabaseErrorKind::Timeout, _) | (_, DatabaseErrorKind::Timeout) => {
			DatabaseErrorKind::Timeout
		}
		_ => DatabaseErrorKind::Transaction,
	}
}

pub(super) fn unconfirmed_rollback(
	cause: reinhardt::core::exception::Error,
) -> reinhardt::core::exception::Error {
	if cause
		.database_error()
		.is_some_and(|db| db.code() == Some(UNCONFIRMED_ROLLBACK_CODE))
	{
		return cause;
	}
	let kind = database_error_kind(&cause);
	DatabaseError::new(kind, "transaction rollback unconfirmed")
		.with_code(UNCONFIRMED_ROLLBACK_CODE)
		.with_source(cause)
		.into()
}

pub(super) fn unconfirmed_rollback_with(
	cause: impl std::error::Error + Send + Sync + 'static,
	rollback_error: impl std::error::Error + Send + Sync + 'static,
) -> reinhardt::core::exception::Error {
	let kind = strongest_kind(
		database_error_kind(&cause),
		database_error_kind(&rollback_error),
	);
	DatabaseError::new(kind, "transaction rollback unconfirmed")
		.with_code(UNCONFIRMED_ROLLBACK_CODE)
		.with_source(cause)
		.into()
}

/// An operation refused on a root whose earlier transaction was not proven
/// closed. Nothing was opened, and a fresh root may retry it.
pub(crate) fn refused_after_unconfirmed(
	refusal: aidash_application::outside_tx::UnconfirmedDisposal,
) -> reinhardt::core::exception::Error {
	DatabaseError::new(DatabaseErrorKind::Connection, refusal.to_string())
		.with_code(UNCONFIRMED_ROLLBACK_CODE)
		.with_source(refusal)
		.into()
}

async fn timed<T>(
	deadline: impl Into<Option<Duration>>,
	work: impl Future<Output = T>,
) -> std::result::Result<T, tokio::time::error::Elapsed> {
	match deadline.into() {
		Some(deadline) if UNLIMITED.try_with(|_| ()).is_err() => {
			tokio::time::timeout(deadline, work).await
		}
		_ => Ok(work.await),
	}
}

async fn bounded<T>(
	deadline: impl Into<Option<Duration>>,
	work: impl Future<Output = DriverResult<T>>,
) -> DriverResult<T> {
	timed(deadline, work)
		.await
		.unwrap_or_else(|_| Err(unanswered()))
}

/// The time left for the next database step: the pool's own limit, or less inside
/// a settlement attempt, whose absolute deadline covers all of its steps (#2016).
fn within(limit: Option<Duration>) -> Option<Duration> {
	let settlement = super::leased_settlement::active().map(|deadline| deadline.remaining());
	match (limit, settlement) {
		(Some(limit), Some(settlement)) => Some(limit.min(settlement)),
		(limit, settlement) => limit.or(settlement),
	}
}

/// How long the answer to a COMMIT or ROLLBACK is waited for at least, also when a
/// settlement has less time left. A settlement's budget (200 ms by default) bounds
/// waits that can be tried again. The end of a transaction cannot: once it is sent,
/// giving up only turns a slow answer into an unknown outcome or into locks that
/// may still be held, and its owner has to look that up. An answer later than this
/// is no longer a busy disk but a lost connection.
const END_ANSWER: Duration = Duration::from_secs(5);

/// The time to wait for the answer to a COMMIT or ROLLBACK.
fn within_end(limit: Option<Duration>) -> Option<Duration> {
	match (limit, within(limit)) {
		(Some(limit), Some(left)) => Some(left.max(END_ANSWER).min(limit)),
		(None, left) => left.map(|left| left.max(END_ANSWER)),
		(limit, None) => limit,
	}
}

/// Refuse a COMMIT that a settlement attempt has no time left to wait for. The
/// caller rolls back, so the attempt is known not to have been committed.
pub(super) fn time_to_commit() -> DriverResult<()> {
	match super::leased_settlement::active() {
		Some(deadline) if deadline.remaining().as_millis() == 0 => Err(unanswered()),
		_ => Ok(()),
	}
}

fn bounded_stream<'a>(deadline: Option<Duration>, stream: RowStream<'a>) -> RowStream<'a> {
	Box::pin(futures_util::stream::unfold(
		Some(stream),
		move |state| async move {
			let mut stream = state?;
			match bounded(within(deadline), async { Ok(stream.next().await) }).await {
				Ok(Some(row)) => Some((row, Some(stream))),
				Ok(None) => None,
				Err(error) => Some((Err(error), None)),
			}
		},
	))
}

pub(super) struct Bounded {
	inner: PostgresBackend,
	probe: tokio::sync::Mutex<Option<Probe>>,
	pool: sqlx::PgPool,
	active: Arc<AtomicUsize>,
	deadline: Option<Duration>,
	name: Option<&'static str>,
	size: usize,
	fair: Option<Arc<FairShare>>,
	/// Holds the next tracked `BEGIN` of this pool only, so that a parallel test
	/// cannot consume it.
	#[cfg(test)]
	begin_pause: std::sync::Mutex<Option<TestBeginPause>>,
}

/// SQLx retries refused connections, 53300 and 57P03 until the original error is lost.
/// A single short handshake, without a pool or a statement, recovers the cause.
/// Concurrent waiters on this pool share the answer for one second.
struct Probe {
	finished: tokio::time::Instant,
	failure: Option<Arc<sqlx::Error>>,
}

impl Probe {
	async fn connect(options: &PgConnectOptions) -> Self {
		use sqlx::Connection;
		let failure = match tokio::time::timeout(
			Duration::from_millis(500),
			sqlx::PgConnection::connect_with(options),
		)
		.await
		{
			Ok(Ok(_)) => None,
			Ok(Err(error)) => Some(error),
			Err(_) => Some(sqlx::Error::Io(std::io::ErrorKind::TimedOut.into())),
		};
		Self {
			finished: tokio::time::Instant::now(),
			failure: failure.map(Arc::new),
		}
	}
	fn error(&self) -> Option<reinhardt::core::exception::Error> {
		let cause = self.failure.as_ref()?;
		let code = cause.as_database_error().and_then(|error| error.code());
		if code.as_deref() == Some("53300") {
			return Some(connections_exhausted());
		}
		let mut error = DatabaseError::new(DatabaseErrorKind::Connection, cause.to_string())
			.with_source(cause.clone());
		if let Some(code) = code {
			error = error.with_code(code.into_owned());
		}
		Some(error.into())
	}
}

/// Startup has no borrowers. A successful subsequent handshake still cannot
/// explain the original failure as contention for a pool slot.
pub(super) async fn startup_error(options: &PgConnectOptions, error: sqlx::Error) -> Error {
	match error {
		sqlx::Error::PoolTimedOut => Probe::connect(options)
			.await
			.error()
			.map(Error::from)
			.unwrap_or_else(|| Error::from(error)),
		sqlx::Error::Database(ref db) if db.code().as_deref() == Some("53300") => {
			Error::from(connections_exhausted())
		}
		error => Error::from(error),
	}
}

pub(super) fn pool_timeout() -> reinhardt::core::exception::Error {
	map_sqlx_error(sqlx::Error::PoolTimedOut)
}

fn acquisition_cause(error: &reinhardt::core::exception::Error) -> Option<&sqlx::Error> {
	use std::error::Error as _;
	let mut source = error.database_error()?.source();
	while let Some(cause) = source {
		if let Some(driver) = cause.downcast_ref::<sqlx::Error>() {
			return Some(driver);
		}
		source = cause.source();
	}
	None
}

/// Name what ran out (ADR 0152, ADR 0153): a pool that could not hand out a
/// connection, wherever SQLx's timeout sits in the source chain, or Postgres
/// refusing a new backend at `max_connections`.
fn named_acquire_error(
	name: Option<&str>,
	size: usize,
	error: reinhardt::core::exception::Error,
) -> reinhardt::core::exception::Error {
	match acquisition_cause(&error) {
		Some(sqlx::Error::PoolTimedOut) => pool_busy(name.unwrap_or("unnamed"), size),
		Some(sqlx::Error::Database(db)) if db.code().as_deref() == Some("53300") => {
			connections_exhausted()
		}
		_ => error,
	}
}

pub(crate) const CONNECTIONS_EXHAUSTED_CODE: &str = "database_connections_exhausted";

fn connections_exhausted() -> reinhardt::core::exception::Error {
	metrics::counter!("aidash_database_connections_exhausted_total").increment(1);
	DatabaseError::new(
		DatabaseErrorKind::Connection,
		"PostgreSQL refused a new connection at max_connections. Retry.",
	)
	.with_code(CONNECTIONS_EXHAUSTED_CODE)
	.into()
}

// Control and fixture pools have no fair-share gate. Track their owners
// too, so an independent child never queues behind a saturated parent.
struct Admission {
	active: Arc<AtomicUsize>,
	_permit: Option<Permit>,
}

impl Drop for Admission {
	fn drop(&mut self) {
		self.active.fetch_sub(1, Ordering::Relaxed);
	}
}

/// Keep SQLx's error as the source: [`named_acquire_error`] looks for it, and a
/// log must name the cause.
fn map_sqlx_error(error: sqlx::Error) -> reinhardt::core::exception::Error {
	let code = match &error {
		sqlx::Error::Database(db) => db.code().map(|code| code.into_owned()),
		_ => None,
	};
	let kind = match &error {
		sqlx::Error::Io(_)
		| sqlx::Error::Tls(_)
		| sqlx::Error::Protocol(_)
		| sqlx::Error::PoolClosed => DatabaseErrorKind::Connection,
		sqlx::Error::PoolTimedOut => DatabaseErrorKind::Timeout,
		_ => code
			.as_deref()
			.and_then(classify_code)
			.unwrap_or(DatabaseErrorKind::Transaction),
	};
	let message = match &error {
		sqlx::Error::Database(db) => db.message().to_owned(),
		other => other.to_string(),
	};
	let mut mapped = DatabaseError::new(kind, message);
	if let Some(code) = code {
		mapped = mapped.with_code(code);
	}
	mapped.with_source(error).into()
}

/// No connection was handed out, so no transaction can be open.
pub(crate) const NOT_OPENED_CODE: &str = "database_connection_not_opened";

/// Marks an error as raised before `BEGIN` was sent, whatever SQLSTATE it
/// carries. A connection or timeout kind otherwise means that a disposal is
/// unconfirmed.
#[derive(Debug, thiserror::Error)]
#[error("no transaction was opened")]
struct NeverOpened(#[source] reinhardt::core::exception::Error);

/// Whether `error` was raised before `BEGIN` was sent.
pub(super) fn never_opened(error: &DatabaseError) -> bool {
	std::error::Error::source(error).is_some_and(|source| source.is::<NeverOpened>())
}

/// Name an acquisition failure and mark that nothing was opened. A SQLSTATE,
/// such as 57P03 while PostgreSQL starts, stays the error's code.
fn not_opened(
	name: Option<&str>,
	size: usize,
	error: reinhardt::core::exception::Error,
) -> reinhardt::core::exception::Error {
	if error.database_error().is_some_and(never_opened) {
		return error;
	}
	let error = named_acquire_error(name, size, error);
	let Some((kind, message, code)) = error.database_error().map(|error| {
		(
			error.kind(),
			error.message().to_owned(),
			error.code().unwrap_or(NOT_OPENED_CODE).to_owned(),
		)
	}) else {
		return error;
	};
	DatabaseError::new(kind, message)
		.with_code(code)
		.with_source(NeverOpened(error))
		.into()
}

#[cfg(test)]
pub(super) struct TestBeginPause {
	pub(super) entered: Arc<tokio::sync::Notify>,
	pub(super) proceed: Arc<tokio::sync::Notify>,
}

struct Guarded<F> {
	// Declared before `future` so cancellation inserts `disposal` into
	// `IN_FLIGHT` before dropping `conn` triggers SQLx's rollback/after_release.
	disposal: Option<super::disposal::PendingDisposal>,
	future: F,
}

struct Opening {
	// Declared before `tx` so cancellation during the first statement inserts
	// `disposal` into `IN_FLIGHT` before dropping `tx`.
	disposal: Option<super::disposal::PendingDisposal>,
	tx: BoundedTransaction,
}

impl Opening {
	/// Roll back a transaction whose first statement failed with `error`, and
	/// return the error its caller gets.
	async fn abandon(
		self,
		error: reinhardt::core::exception::Error,
	) -> reinhardt::core::exception::Error {
		let Self { mut disposal, tx } = self;
		if let Some(d) = disposal.as_mut() {
			d.register_before_terminal();
		}
		if let Err(rollback_error) = Box::new(tx).rollback().await {
			tracing::warn!(%rollback_error, "rolling back after the first statement failed");
			return unconfirmed_rollback_with(error, rollback_error);
		}
		if let Some(d) = disposal.as_mut() {
			d.confirm();
		}
		error
	}

	/// Hand the open transaction to its owner.
	fn remember(self) -> Box<Remembering> {
		Box::new(Remembering::new_with_disposal(
			Box::new(self.tx),
			self.disposal,
		))
	}
}

/// Makes a transaction read one snapshot and write nothing (ADR 0257). PostgreSQL requires it before
/// any other statement.
pub(super) const READ_ONLY_SNAPSHOT: &str =
	"SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY";

impl Bounded {
	#[cfg(test)]
	pub(super) fn pause_next_begin(&self, pause: TestBeginPause) {
		*self
			.begin_pause
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner) = Some(pause);
	}

	async fn diagnose<T>(&self, result: DriverResult<T>) -> DriverResult<T> {
		let error = match result {
			Ok(value) => return Ok(value),
			Err(error) => error,
		};
		if matches!(acquisition_cause(&error), Some(sqlx::Error::PoolTimedOut))
			|| error
				.database_error()
				.is_some_and(|db| db.code() == Some(super::fair_share::FAIR_SHARE_CODE))
		{
			let mut last = self.probe.lock().await;
			if last
				.as_ref()
				.is_none_or(|probe| probe.finished.elapsed() >= Duration::from_secs(1))
			{
				*last = Some(Probe::connect(&self.pool.connect_options()).await);
			}
			if let Some(error) = last.as_ref().and_then(Probe::error) {
				// Neither a gate refusal nor a failed acquisition sent BEGIN.
				return Err(not_opened(self.name, self.size, error));
			}
		}
		Err(named_acquire_error(self.name, self.size, error))
	}

	async fn admit(&self) -> DriverResult<Admission> {
		let independent = super::native::ownership::independent()?;
		let permit = match &self.fair {
			Some(fair) if independent => Some(fair.continuation()?),
			Some(fair) => Some(self.diagnose(fair.borrow().await).await?),
			None => None,
		};
		let previous = self.active.fetch_add(1, Ordering::Relaxed);
		let admission = Admission {
			active: self.active.clone(),
			_permit: permit,
		};
		if independent && previous >= self.size {
			return Err(pool_busy(self.name.unwrap_or("unnamed"), self.size));
		}
		Ok(admission)
	}

	async fn run<T>(&self, work: impl Future<Output = DriverResult<T>>) -> DriverResult<T> {
		let _permit = bounded(within(None), self.admit()).await?;
		self.diagnose(bounded(within(self.deadline), work).await)
			.await
	}

	/// Keep the concrete owner for native callers. ORM entry points erase it
	/// only after the same cancellation guard is installed.
	pub(super) async fn open(&self, serializable: bool) -> DriverResult<Box<Remembering>> {
		let isolation = serializable.then_some(IsolationLevel::Serializable);
		self.start(isolation).await
	}

	/// Open a PostgreSQL READ ONLY transaction, which reads one repeatable
	/// snapshot (ADR 0257).
	pub(super) async fn open_read_only(&self) -> DriverResult<Box<Remembering>> {
		let mut opening = self.begin_physical(None).await?;
		if let Err(error) = opening.tx.execute(READ_ONLY_SNAPSHOT, vec![]).await {
			return Err(opening.abandon(error).await);
		}
		Ok(opening.remember())
	}

	async fn start(&self, isolation: Option<IsolationLevel>) -> DriverResult<Box<Remembering>> {
		Ok(self.begin_physical(isolation).await?.remember())
	}

	/// Send `BEGIN`, with the backend identified before it on a supervised root.
	async fn begin_physical(&self, isolation: Option<IsolationLevel>) -> DriverResult<Opening> {
		let permit = bounded(within(None), self.admit()).await?;
		if super::disposal::should_track() {
			return self.begin_tracked(permit, isolation).await;
		}
		let _beginning = aidash_application::outside_tx::OpenTransaction::enter();
		let limit = within(self.deadline);
		let inner = self
			.diagnose(match isolation {
				Some(level) => bounded(limit, self.inner.begin_with_isolation(level)).await,
				None => bounded(limit, self.inner.begin()).await,
			})
			.await?;
		Ok(Opening {
			disposal: None,
			tx: BoundedTransaction {
				_held: super::provider_io::Held::enter(),
				inner,
				deadline: self.deadline,
				unanswered: false,
				_permit: permit,
			},
		})
	}

	/// Acquire the connection and capture exact backend identity *before*
	/// sending `BEGIN` so cancellation anywhere in `BEGIN` or `scope::enter`
	/// retains the exact `DisposalKey` and supervisor `DisposalHold` until
	/// physical rollback completes (ADR 0234).
	async fn begin_tracked(
		&self,
		permit: Admission,
		isolation: Option<IsolationLevel>,
	) -> DriverResult<Opening> {
		let mut conn = self
			.diagnose(
				bounded(within(self.deadline), async {
					self.inner.pool().acquire().await.map_err(map_sqlx_error)
				})
				.await,
			)
			.await
			.map_err(|error| not_opened(self.name, self.size, error))?;

		let mut select = Query::select();
		super::disposal::select_backend_identity(&mut select);
		let lookup = select.to_string(PostgresQueryBuilder);
		let row: super::disposal::BackendIdentityRow = bounded(within(self.deadline), async {
			sqlx::query_as(&lookup)
				.fetch_one(&mut *conn)
				.await
				.map_err(map_sqlx_error)
		})
		.await
		.map_err(|error| not_opened(self.name, self.size, error))?;
		let identity = row.into_identity();
		let mut disposal =
			super::disposal::take_slot_with_probe(identity, Some(self.pool.connect_options()));

		#[cfg(test)]
		{
			let pause = self
				.begin_pause
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner)
				.take();
			if let Some(pause) = pause {
				pause.entered.notify_one();
				pause.proceed.notified().await;
			}
		}

		// From here on the caller's deadline waits (ADR 0234).
		let _beginning = aidash_application::outside_tx::OpenTransaction::enter();

		// Mark `begin_pending` before issuing `BEGIN` so either a deadline
		// timeout or outer cancellation (where SQLx's `transaction_depth` is
		// still 0 and `Rollback::drop` queues nothing) causes `after_release`
		// to roll back any orphaned `BEGIN` before returning the connection.
		if let Some(d) = disposal.as_mut() {
			d.mark_begin_pending();
		}

		let statement = isolation.map(|level| {
			std::borrow::Cow::Owned(format!(
				"BEGIN ISOLATION LEVEL {}",
				level.to_sql(DatabaseType::Postgres)
			))
		});
		// Own the connection-bearing future *outside* `tokio::time::timeout` so
		// `Elapsed` lets us call `register_before_terminal()` before dropping
		// `conn` can trigger SQLx's background `run_after_release` hook.
		let mut guarded = Guarded {
			disposal,
			future: Box::pin(sqlx::Transaction::begin(conn, statement)),
		};
		let tx = match timed(within(self.deadline), &mut guarded.future).await {
			Ok(Ok(tx)) => {
				if let Some(d) = guarded.disposal.as_mut() {
					d.clear_begin_pending();
				}
				tx
			}
			Ok(Err(sqlx_error)) => {
				let error = map_sqlx_error(sqlx_error);
				if !super::native::is_unconfirmed_disposal_framework(&error)
					&& let Some(mut disposal) = guarded.disposal.take()
				{
					disposal.confirm();
				} else if let Some(d) = guarded.disposal.as_mut() {
					d.register_before_terminal();
				}
				return Err(named_acquire_error(self.name, self.size, error));
			}
			Err(_elapsed) => {
				if let Some(d) = guarded.disposal.as_mut() {
					d.register_before_terminal();
				}
				return Err(named_acquire_error(self.name, self.size, unanswered()));
			}
		};
		let inner: Box<dyn TransactionExecutor> =
			Box::new(reinhardt::db::backends::dialect::postgres::PgTransactionExecutor::new(tx));
		Ok(Opening {
			disposal: guarded.disposal.take(),
			tx: BoundedTransaction {
				_held: super::provider_io::Held::enter(),
				inner,
				deadline: self.deadline,
				unanswered: false,
				_permit: permit,
			},
		})
	}

	fn stream<'a>(&'a self, stream: RowStream<'a>) -> RowStream<'a> {
		Box::pin(
			futures_util::stream::once(async move {
				let permit = self.admit().await?;
				Ok::<_, reinhardt::core::exception::Error>(
					bounded_stream(self.deadline, stream).then(move |result| {
						// The stream owns admission until terminated or dropped.
						let _permit = &permit;
						self.diagnose(result)
					}),
				)
			})
			.try_flatten(),
		)
	}
}

// Every method is forwarded, including those with default implementations: the
// defaults take a slower path than the ones `PostgresBackend` overrides.
#[async_trait]
impl DatabaseBackend for Bounded {
	fn fetch_stream_generated<'a>(
		&'a self,
		built: (String, Values),
		chunk_size: usize,
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<RowStream<'a>> {
		let stream = self
			.inner
			.fetch_stream_generated(built, chunk_size, context)?;
		Ok(self.stream(stream))
	}
	fn database_type(&self) -> DatabaseType {
		self.inner.database_type()
	}
	fn supports_pgvector_error_hints(&self) -> bool {
		self.inner.supports_pgvector_error_hints()
	}
	fn supports_row_streaming(&self) -> bool {
		self.inner.supports_row_streaming()
	}
	fn placeholder(&self, index: usize) -> String {
		self.inner.placeholder(index)
	}
	fn supports_returning(&self) -> bool {
		self.inner.supports_returning()
	}
	fn supports_on_conflict(&self) -> bool {
		self.inner.supports_on_conflict()
	}
	fn supports_transactional_ddl(&self) -> bool {
		self.inner.supports_transactional_ddl()
	}
	async fn execute_generated(
		&self,
		built: (String, Values),
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<QueryResult> {
		self.run(self.inner.execute_generated(built, context)).await
	}
	async fn fetch_one_generated(
		&self,
		built: (String, Values),
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<Row> {
		self.run(self.inner.fetch_one_generated(built, context))
			.await
	}
	async fn fetch_all_generated(
		&self,
		built: (String, Values),
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<Vec<Row>> {
		self.run(self.inner.fetch_all_generated(built, context))
			.await
	}
	async fn fetch_optional_generated(
		&self,
		built: (String, Values),
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<Option<Row>> {
		self.run(self.inner.fetch_optional_generated(built, context))
			.await
	}
	async fn execute(&self, sql: &str, params: Vec<QueryValue>) -> DriverResult<QueryResult> {
		self.run(self.inner.execute(sql, params)).await
	}
	async fn execute_with_context(
		&self,
		sql: &str,
		params: Vec<QueryValue>,
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<QueryResult> {
		self.run(self.inner.execute_with_context(sql, params, context))
			.await
	}
	async fn fetch_one(&self, sql: &str, params: Vec<QueryValue>) -> DriverResult<Row> {
		self.run(self.inner.fetch_one(sql, params)).await
	}
	async fn fetch_one_with_context(
		&self,
		sql: &str,
		params: Vec<QueryValue>,
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<Row> {
		self.run(self.inner.fetch_one_with_context(sql, params, context))
			.await
	}
	async fn fetch_all(&self, sql: &str, params: Vec<QueryValue>) -> DriverResult<Vec<Row>> {
		self.run(self.inner.fetch_all(sql, params)).await
	}
	async fn fetch_all_with_context(
		&self,
		sql: &str,
		params: Vec<QueryValue>,
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<Vec<Row>> {
		self.run(self.inner.fetch_all_with_context(sql, params, context))
			.await
	}
	fn fetch_stream<'a>(
		&'a self,
		sql: String,
		params: Vec<QueryValue>,
		chunk_size: usize,
	) -> DriverResult<RowStream<'a>> {
		let stream = self.inner.fetch_stream(sql, params, chunk_size)?;
		Ok(self.stream(stream))
	}
	fn fetch_stream_with_context<'a>(
		&'a self,
		sql: String,
		params: Vec<QueryValue>,
		chunk_size: usize,
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<RowStream<'a>> {
		let stream = self
			.inner
			.fetch_stream_with_context(sql, params, chunk_size, context)?;
		Ok(self.stream(stream))
	}
	async fn fetch_optional(
		&self,
		sql: &str,
		params: Vec<QueryValue>,
	) -> DriverResult<Option<Row>> {
		self.run(self.inner.fetch_optional(sql, params)).await
	}
	async fn fetch_optional_with_context(
		&self,
		sql: &str,
		params: Vec<QueryValue>,
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<Option<Row>> {
		self.run(self.inner.fetch_optional_with_context(sql, params, context))
			.await
	}
	async fn __execute_generated(&self, sql: &str, values: Values) -> DriverResult<QueryResult> {
		self.run(self.inner.__execute_generated(sql, values)).await
	}
	async fn __fetch_one_generated(&self, sql: &str, values: Values) -> DriverResult<Row> {
		self.run(self.inner.__fetch_one_generated(sql, values))
			.await
	}
	async fn __fetch_all_generated(&self, sql: &str, values: Values) -> DriverResult<Vec<Row>> {
		self.run(self.inner.__fetch_all_generated(sql, values))
			.await
	}
	async fn begin(&self) -> DriverResult<Box<dyn TransactionExecutor>> {
		Ok(self.start(None).await?)
	}
	async fn begin_write(&self) -> DriverResult<Box<dyn TransactionExecutor>> {
		Ok(self.start(Some(IsolationLevel::ReadCommitted)).await?)
	}
	async fn begin_with_isolation(
		&self,
		isolation_level: IsolationLevel,
	) -> DriverResult<Box<dyn TransactionExecutor>> {
		Ok(self.start(Some(isolation_level)).await?)
	}
	/// `DatabaseConnection::into_postgres` finds the pool through this.
	fn as_any(&self) -> &dyn std::any::Any {
		self.inner.as_any()
	}
}

struct BoundedTransaction {
	inner: Box<dyn TransactionExecutor>,
	deadline: Option<Duration>,
	/// Once the deadline passed, the connection is gone in all but name: nothing
	/// more is sent on it, and dropping it returns its pool slot.
	unanswered: bool,
	_permit: Admission,
	// Count the physical transaction through commit, rollback or cancellation.
	_held: super::provider_io::Held,
}

impl BoundedTransaction {
	async fn call<T>(
		deadline: Option<Duration>,
		gone: &mut bool,
		work: impl Future<Output = DriverResult<T>>,
	) -> DriverResult<T> {
		if *gone {
			return Err(unanswered());
		}
		let limit = within(deadline);
		// Nothing was sent, so the connection can still roll back in order.
		if limit.is_some_and(|limit| limit.is_zero()) {
			return Err(unanswered());
		}
		match timed(limit, work).await {
			Ok(result) => result,
			Err(_) => {
				*gone = true;
				Err(unanswered())
			}
		}
	}
}

#[async_trait]
impl TransactionExecutor for BoundedTransaction {
	fn execution_context_id(&self) -> Option<reinhardt::db::backends::types::ExecutionContextId> {
		self.inner.execution_context_id()
	}
	fn event_hooks(
		&self,
	) -> Option<std::sync::Arc<dyn reinhardt::db::backends::ConnectionEventHooks>> {
		self.inner.event_hooks()
	}
	fn __cancellation_poison(&self) -> Option<std::sync::Arc<std::sync::atomic::AtomicBool>> {
		self.inner.__cancellation_poison()
	}
	fn fetch_stream_generated<'a>(
		&'a mut self,
		built: (String, Values),
		chunk_size: usize,
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<RowStream<'a>> {
		let stream = self
			.inner
			.fetch_stream_generated(built, chunk_size, context)?;
		Ok(bounded_stream(self.deadline, stream))
	}
	async fn execute_generated(
		&mut self,
		built: (String, Values),
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<QueryResult> {
		Self::call(
			self.deadline,
			&mut self.unanswered,
			self.inner.execute_generated(built, context),
		)
		.await
	}
	async fn fetch_one_generated(
		&mut self,
		built: (String, Values),
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<Row> {
		Self::call(
			self.deadline,
			&mut self.unanswered,
			self.inner.fetch_one_generated(built, context),
		)
		.await
	}
	async fn fetch_all_generated(
		&mut self,
		built: (String, Values),
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<Vec<Row>> {
		Self::call(
			self.deadline,
			&mut self.unanswered,
			self.inner.fetch_all_generated(built, context),
		)
		.await
	}
	async fn fetch_optional_generated(
		&mut self,
		built: (String, Values),
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<Option<Row>> {
		Self::call(
			self.deadline,
			&mut self.unanswered,
			self.inner.fetch_optional_generated(built, context),
		)
		.await
	}
	async fn __fetch_one_generated(
		&mut self,
		sql: &str,
		values: Values,
		backend: DatabaseType,
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<Row> {
		Self::call(
			self.deadline,
			&mut self.unanswered,
			self.inner
				.__fetch_one_generated(sql, values, backend, context),
		)
		.await
	}
	async fn __fetch_all_generated(
		&mut self,
		sql: &str,
		values: Values,
		backend: DatabaseType,
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<Vec<Row>> {
		Self::call(
			self.deadline,
			&mut self.unanswered,
			self.inner
				.__fetch_all_generated(sql, values, backend, context),
		)
		.await
	}
	async fn execute_generated_with_context(
		&mut self,
		sql: &str,
		values: Values,
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<QueryResult> {
		Self::call(
			self.deadline,
			&mut self.unanswered,
			self.inner
				.execute_generated_with_context(sql, values, context),
		)
		.await
	}
	async fn fetch_one_generated_with_context(
		&mut self,
		sql: &str,
		values: Values,
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<Row> {
		Self::call(
			self.deadline,
			&mut self.unanswered,
			self.inner
				.fetch_one_generated_with_context(sql, values, context),
		)
		.await
	}
	async fn fetch_all_generated_with_context(
		&mut self,
		sql: &str,
		values: Values,
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<Vec<Row>> {
		Self::call(
			self.deadline,
			&mut self.unanswered,
			self.inner
				.fetch_all_generated_with_context(sql, values, context),
		)
		.await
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
		values: Values,
		backend: DatabaseType,
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<QueryResult> {
		Self::call(
			self.deadline,
			&mut self.unanswered,
			self.inner
				.__execute_generated(sql, values, backend, context),
		)
		.await
	}
	async fn execute(&mut self, sql: &str, params: Vec<QueryValue>) -> DriverResult<QueryResult> {
		Self::call(
			self.deadline,
			&mut self.unanswered,
			self.inner.execute(sql, params),
		)
		.await
	}
	async fn execute_with_context(
		&mut self,
		sql: &str,
		params: Vec<QueryValue>,
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<QueryResult> {
		Self::call(
			self.deadline,
			&mut self.unanswered,
			self.inner.execute_with_context(sql, params, context),
		)
		.await
	}
	async fn fetch_one(&mut self, sql: &str, params: Vec<QueryValue>) -> DriverResult<Row> {
		Self::call(
			self.deadline,
			&mut self.unanswered,
			self.inner.fetch_one(sql, params),
		)
		.await
	}
	async fn fetch_one_with_context(
		&mut self,
		sql: &str,
		params: Vec<QueryValue>,
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<Row> {
		Self::call(
			self.deadline,
			&mut self.unanswered,
			self.inner.fetch_one_with_context(sql, params, context),
		)
		.await
	}
	async fn fetch_all(&mut self, sql: &str, params: Vec<QueryValue>) -> DriverResult<Vec<Row>> {
		Self::call(
			self.deadline,
			&mut self.unanswered,
			self.inner.fetch_all(sql, params),
		)
		.await
	}
	async fn fetch_all_with_context(
		&mut self,
		sql: &str,
		params: Vec<QueryValue>,
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<Vec<Row>> {
		Self::call(
			self.deadline,
			&mut self.unanswered,
			self.inner.fetch_all_with_context(sql, params, context),
		)
		.await
	}
	fn fetch_stream<'a>(
		&'a mut self,
		sql: String,
		params: Vec<QueryValue>,
		chunk_size: usize,
	) -> DriverResult<RowStream<'a>> {
		let stream = self.inner.fetch_stream(sql, params, chunk_size)?;
		Ok(bounded_stream(self.deadline, stream))
	}
	fn fetch_stream_with_context<'a>(
		&'a mut self,
		sql: String,
		params: Vec<QueryValue>,
		chunk_size: usize,
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<RowStream<'a>> {
		let stream = self
			.inner
			.fetch_stream_with_context(sql, params, chunk_size, context)?;
		Ok(bounded_stream(self.deadline, stream))
	}
	async fn fetch_optional(
		&mut self,
		sql: &str,
		params: Vec<QueryValue>,
	) -> DriverResult<Option<Row>> {
		Self::call(
			self.deadline,
			&mut self.unanswered,
			self.inner.fetch_optional(sql, params),
		)
		.await
	}
	async fn fetch_optional_with_context(
		&mut self,
		sql: &str,
		params: Vec<QueryValue>,
		context: Option<PgvectorOperationKind>,
	) -> DriverResult<Option<Row>> {
		Self::call(
			self.deadline,
			&mut self.unanswered,
			self.inner.fetch_optional_with_context(sql, params, context),
		)
		.await
	}
	async fn commit(self: Box<Self>) -> DriverResult<()> {
		if self.unanswered {
			return Err(unanswered());
		}
		// Once sent, a COMMIT without an answer may have taken effect.
		// `Remembering::commit` reports it as unknown, never as retryable.
		bounded(within_end(self.deadline), self.inner.commit()).await
	}
	async fn rollback(self: Box<Self>) -> DriverResult<()> {
		// The server rolls back on its own once the connection is gone, but
		// disposal has not been confirmed before returning here.
		if self.unanswered {
			return Err(unconfirmed_rollback(unanswered()));
		}
		// Only an answered ROLLBACK proves that the locks are gone, so it gets the
		// time a COMMIT gets, also when a settlement has none left.
		bounded(within_end(self.deadline), self.inner.rollback()).await
	}
	async fn savepoint(&mut self, name: &str) -> DriverResult<()> {
		Self::call(
			self.deadline,
			&mut self.unanswered,
			self.inner.savepoint(name),
		)
		.await
	}
	async fn release_savepoint(&mut self, name: &str) -> DriverResult<()> {
		Self::call(
			self.deadline,
			&mut self.unanswered,
			self.inner.release_savepoint(name),
		)
		.await
	}
	async fn rollback_to_savepoint(&mut self, name: &str) -> DriverResult<()> {
		Self::call(
			self.deadline,
			&mut self.unanswered,
			self.inner.rollback_to_savepoint(name),
		)
		.await
	}
}

#[cfg(test)]
mod tests;
