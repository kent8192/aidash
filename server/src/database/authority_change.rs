//! Authority Changes and the new work that waits for them (ADR 0121).
//!
//! An Authority Change waits on the row locks of work using the old authority
//! and on any admitted external call or Runner write that released its
//! transaction around external I/O (ADR 0010, ADR 0234). A private PNG decode
//! can finish after a change. The attachment service ends its read lease first
//! and reauthorizes before using any result. A waiting `FOR UPDATE` does not
//! stop new `FOR SHARE` requests, so while work overlaps it would never get its
//! turn. So it raises a flag for its Tenant, an exclusive advisory lock its
//! transaction holds, and new work tests that flag at its entrance. New work
//! holds no advisory lock and no connection while it waits, and code inside an
//! open hold never tests, so nothing can wait on itself.
use crate::{Error, Result, database::native::Pool};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, Expr, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
};
use sqlx::Connection as _;
use std::{
	collections::HashMap,
	sync::{Arc, LazyLock, Mutex, OnceLock},
	time::{Duration, Instant},
};
use uuid::Uuid;

const SETTING: &str = "AIDASH_POLICY_WAIT_SECONDS";
const DEFAULT_LIMIT: Duration = Duration::from_secs(10);
/// How often waiting work tests the flag again.
const RECHECK: Duration = Duration::from_millis(200);
/// The refusal pause is this many limits, so at worst a Tenant's new work
/// waits one part in `1 + PAUSE_LIMITS` of the time.
const PAUSE_LIMITS: u32 = 3;
const FLAG_SEED: i64 = 71_003_768;
const IN_FLIGHT_SEED: i64 = 71_003_769;
const SUBNODE_IN_FLIGHT_SEED: i64 = 71_003_770;
const ARTIFACT_WRITER_SEED: i64 = 71_003_771;
/// Transaction-local, so it ends with the flag it records, savepoints included.
const RAISED: &str = "aidash.authority_change_raised";

/// The longest wait of an Authority Change, for startup to report a bad value.
fn configured_limit() -> Result<Duration> {
	let seconds = match std::env::var(SETTING) {
		Ok(raw) => raw
			.parse::<u64>()
			.map_err(|_| Error::Invalid(format!("invalid {SETTING}")))?,
		Err(std::env::VarError::NotPresent) => return Ok(DEFAULT_LIMIT),
		Err(_) => return Err(Error::Invalid(format!("invalid {SETTING}"))),
	};
	if !(1..=3600).contains(&seconds) {
		return Err(Error::Invalid(format!("{SETTING} must be 1..=3600")));
	}
	Ok(Duration::from_secs(seconds))
}

fn limit() -> Duration {
	static LIMIT: OnceLock<Duration> = OnceLock::new();
	*LIMIT.get_or_init(|| configured_limit().unwrap_or(DEFAULT_LIMIT))
}

/// Refuses a limit a change could not answer within the request limit. A
/// second change waits behind the first, so its answer can take twice the limit.
pub(crate) fn validate(request_limit: Duration) -> Result<()> {
	if configured_limit()?.saturating_mul(2) >= request_limit {
		return Err(Error::Invalid(format!(
			"{SETTING} must be under half of AIDASH_HTTP_TIMEOUT_SECONDS"
		)));
	}
	Ok(())
}

fn pause_length() -> Duration {
	limit().saturating_mul(PAUSE_LIMITS)
}

/// When each Tenant's pause after a refusal ends, per process like the HTTP
/// limits. The database is part of the key because one process can serve several.
fn pauses() -> &'static Mutex<HashMap<(String, String), Instant>> {
	static PAUSES: LazyLock<Mutex<HashMap<(String, String), Instant>>> =
		LazyLock::new(Default::default);
	&PAUSES
}

fn seconds_up(duration: Duration) -> u64 {
	duration.as_secs() + u64::from(duration.subsec_nanos() > 0)
}

fn paused(database: &str, tenant: &str) -> Option<u64> {
	let now = Instant::now();
	let mut pauses = pauses().lock().unwrap_or_else(|error| error.into_inner());
	let key = (database.to_owned(), tenant.to_owned());
	match pauses.get(&key) {
		Some(until) if *until > now => Some(seconds_up(*until - now)),
		Some(_) => {
			pauses.remove(&key);
			None
		}
		None => None,
	}
}

fn refuse(database: &str, tenant: &str, waited: Duration, oldest: Option<f64>) -> Error {
	let length = pause_length();
	let until = Instant::now() + length;
	let mut pauses = pauses().lock().unwrap_or_else(|error| error.into_inner());
	pauses.retain(|_, end| *end > Instant::now());
	pauses.insert((database.to_owned(), tenant.to_owned()), until);
	metrics::counter!("aidash_authority_change_refusals_total").increment(1);
	tracing::warn!(
		%tenant,
		waited_ms = waited.as_millis() as u64,
		longest_running_seconds = oldest.map(|age| age + waited.as_secs_f64()),
		"authority change refused: running work did not finish within the limit"
	);
	Error::PolicyBusy {
		retry_after: seconds_up(length),
	}
}

fn flag(tenant: &str) -> SimpleExpr {
	SimpleExpr::FunctionCall(
		"hashtextextended".into_iden(),
		vec![
			Expr::value(tenant.to_owned()).into(),
			Expr::value(FLAG_SEED).into(),
		],
	)
}

fn in_flight_flag(tenant: &str) -> SimpleExpr {
	SimpleExpr::FunctionCall(
		"hashtextextended".into_iden(),
		vec![
			Expr::value(tenant.to_owned()).into(),
			Expr::value(IN_FLIGHT_SEED).into(),
		],
	)
}

pub(crate) fn subnode_in_flight_flag(subnode: Uuid) -> SimpleExpr {
	SimpleExpr::FunctionCall(
		"hashtextextended".into_iden(),
		vec![
			Expr::value(subnode.to_string()).into(),
			Expr::value(SUBNODE_IN_FLIGHT_SEED).into(),
		],
	)
}

pub(crate) async fn set_local(
	tx: &mut dyn TransactionExecutor,
	name: &str,
	value: String,
) -> Result<()> {
	let (sql, values) = Query::select()
		.expr(SimpleExpr::FunctionCall(
			"set_config".into_iden(),
			vec![
				Expr::value(name.to_owned()).into(),
				Expr::value(value).into(),
				Expr::value(true).into(),
			],
		))
		.build(PostgresQueryBuilder);
	tx.execute(&sql, convert_values(values)).await?;
	Ok(())
}

/// The current value of a run-time setting in this transaction.
pub(crate) async fn current_setting(
	tx: &mut dyn TransactionExecutor,
	name: &str,
) -> Result<String> {
	let sql = Query::select()
		.expr_as(
			SimpleExpr::FunctionCall(
				"current_setting".into_iden(),
				vec![Expr::value(name.to_owned()).into()],
			),
			Alias::new("value"),
		)
		.to_string(PostgresQueryBuilder);
	let value: String = crate::database::native::query_scalar(&sql)
		.scalar_one(tx)
		.await?;
	Ok(value)
}

/// Whether this transaction has raised the flag, and which database it is in.
async fn state(tx: &mut dyn TransactionExecutor) -> Result<(bool, String)> {
	let sql = Query::select()
		.expr_as(
			SimpleExpr::FunctionCall(
				"current_setting".into_iden(),
				vec![Expr::value(RAISED).into(), Expr::value(true).into()],
			),
			Alias::new("raised"),
		)
		.expr_as(
			Expr::cust("current_database()::text"),
			Alias::new("database"),
		)
		.to_string(PostgresQueryBuilder);
	let (raised, database): (Option<String>, String) = crate::database::native::query_as(&sql)
		.columns(&["raised", "database"])
		.fetch_one(tx)
		.await?;
	// A local setting leaves an empty placeholder on the session once it ends.
	Ok((raised.is_some_and(|value| !value.is_empty()), database))
}

fn remaining(started: Instant, limit: Duration) -> Duration {
	// Zero would turn the limit off.
	limit
		.saturating_sub(started.elapsed())
		.max(Duration::from_millis(1))
}

pub(crate) async fn limit_locks(tx: &mut dyn TransactionExecutor, limit: Duration) -> Result<()> {
	set_local(tx, "lock_timeout", format!("{}ms", limit.as_millis())).await
}

/// An Authority Change waiting for its locks. Between [`raise`] and
/// [`Self::settle`], a lock of its transaction waits only for what is left of
/// the limit.
pub struct Waiting {
	/// `None` when an earlier wait of this transaction already raised the flag.
	first: Option<First>,
}

struct First {
	tenant: String,
	database: String,
	started: Instant,
	oldest: Option<f64>,
}

/// Starts waiting as an Authority Change of `tenant`: raises the Tenant's flag
/// unless this transaction already has. Answers [`Error::PolicyBusy`] when the
/// Tenant is pausing after a refusal or the flag takes longer than the limit.
pub async fn raise(tx: &mut dyn TransactionExecutor, tenant: &str) -> Result<Waiting> {
	let (raised, database) = state(&mut *tx).await?;
	if raised {
		return Ok(Waiting { first: None });
	}
	if let Some(retry_after) = paused(&database, tenant) {
		return Err(Error::PolicyBusy { retry_after });
	}
	let limit = limit();
	let started = Instant::now();
	limit_locks(&mut *tx, limit).await?;
	if let Err(error) = crate::database::lock_order::advisory_xact(
		&mut *tx,
		crate::database::lock_order::LockResource::AdvisoryAuthorityChange,
		crate::database::lock_order::LockKey::Text(tenant.to_owned()),
		vec![flag(tenant)],
	)
	.await
	{
		return Err(if error.has_database_code("55P03") {
			refuse(&database, tenant, started.elapsed(), None)
		} else {
			error
		});
	}
	set_local(&mut *tx, RAISED, "1".to_owned()).await?;
	let oldest = oldest_holder(&mut *tx).await;
	limit_locks(&mut *tx, remaining(started, limit)).await?;
	if let Err(error) = crate::database::lock_order::advisory_xact(
		&mut *tx,
		crate::database::lock_order::LockResource::AdvisoryAuthorityInFlight,
		crate::database::lock_order::LockKey::Text(tenant.to_owned()),
		vec![in_flight_flag(tenant)],
	)
	.await
	{
		return Err(if error.has_database_code("55P03") {
			refuse(&database, tenant, started.elapsed(), oldest)
		} else {
			error
		});
	}
	limit_locks(&mut *tx, remaining(started, limit)).await?;
	Ok(Waiting {
		first: Some(First {
			tenant: tenant.to_owned(),
			database,
			started,
			oldest,
		}),
	})
}

impl Waiting {
	/// Ends the wait with what its lock answered: a timeout is the refusal of
	/// the change. Once held, later locks of the transaction have no limit, since
	/// a general limit would turn a legitimate wait into errors.
	pub async fn settle<T>(self, tx: &mut dyn TransactionExecutor, held: Result<T>) -> Result<T> {
		let Some(first) = self.first else {
			return held;
		};
		match held {
			Err(error) if error.has_database_code("55P03") => Err(refuse(
				&first.database,
				&first.tenant,
				first.started.elapsed(),
				first.oldest,
			)),
			Err(error) => Err(error),
			Ok(value) => {
				set_local(tx, "lock_timeout", "0".to_owned()).await?;
				metrics::histogram!("aidash_authority_change_wait_seconds")
					.record(first.started.elapsed().as_secs_f64());
				Ok(value)
			}
		}
	}
}

/// How long the oldest transaction holding a lock on the policy table has run,
/// for the warning at a refusal. A running step's transaction holds one, so it
/// is the likeliest reason a change waits, though the lock does not say which
/// Tenant's row it is on. It must be read now: a refused transaction can run
/// nothing more.
async fn oldest_holder(tx: &mut dyn TransactionExecutor) -> Option<f64> {
	let sql = Query::select()
		.expr_as(
			Expr::cust(
				"(SELECT EXTRACT(EPOCH FROM clock_timestamp() - min(a.xact_start))::float8 \
				 FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid \
				 WHERE l.pid <> pg_backend_pid() AND l.granted AND l.mode = 'RowShareLock' \
				 AND l.relation = 'authorization_bundles'::regclass)",
			),
			Alias::new("age"),
		)
		.to_string(PostgresQueryBuilder);
	tx.fetch_one(&sql, vec![])
		.await
		.ok()
		.and_then(|row| row.get::<f64>("age").ok())
}

/// Whether no Authority Change of `tenant` is waiting or holding its locks.
/// A failed test lets the work through, to meet the failure itself.
#[allow(clippy::disallowed_methods)] // Reads no Tenant row; a scope would slow every recheck.
pub async fn is_clear(pool: &Pool, tenant: &str) -> bool {
	let (sql, values) = Query::select()
		.expr_as(
			SimpleExpr::FunctionCall(
				"pg_try_advisory_xact_lock_shared".into_iden(),
				vec![flag(tenant)],
			),
			Alias::new("clear"),
		)
		.build(PostgresQueryBuilder);
	// The flag says nothing about Atomic Transactions, so a unit of work does
	// not check its epoch for it (ADR 0153).
	match super::visibility::exempt(pool.connection().fetch_one(&sql, convert_values(values))).await
	{
		Ok(row) => row.get::<bool>("clear").unwrap_or(true),
		Err(error) => {
			tracing::debug!(%error, "authority change flag test failed");
			true
		}
	}
}

/// Waits, holding no connection, until no Authority Change of `tenant` is
/// waiting or holding its locks. Only new work calls this, and only with no
/// hold of its own on the Tenant's policy: a hold would make the change wait
/// for this wait until its limit.
pub async fn enter(pool: &Pool, tenant: &str) {
	if is_clear(pool, tenant).await {
		return;
	}
	let started = Instant::now();
	loop {
		tokio::time::sleep(RECHECK).await;
		if is_clear(pool, tenant).await {
			break;
		}
	}
	metrics::histogram!("aidash_authority_change_entrance_wait_seconds")
		.record(started.elapsed().as_secs_f64());
}

/// [`enter`] for work that pauses visibility checks while waiting and rechecks
/// its Visibility Epoch afterward.
pub(crate) async fn enter_releasing(
	outside: &mut aidash_application::OutsideTx,
	store: &crate::store::Store,
	tenant: &str,
	visibility: &mut crate::database::visibility::VisibilityEpoch,
) -> Result<()> {
	if is_clear(&store.pool, tenant).await {
		return Ok(());
	}
	visibility.suspend().await?;
	enter(&store.pool, tenant).await;
	visibility.resume(outside, store).await
}

/// Process-local sentinel holding PostgreSQL session-level advisory
/// locks for admitted external calls and Runner writes that run without an open
/// database transaction (ADR 0010, ADR 0121, ADR 0234).
///
/// One lazy dedicated connection outside the application pools holds every
/// active lock on this `Pool` with no open transaction (`idle`, no `xact_start`)
/// and closes immediately whenever the held count drops to zero.
pub struct InFlightLocks {
	options: Arc<sqlx::postgres::PgConnectOptions>,
	state: Mutex<SentinelState>,
}

enum SentinelState {
	Idle,
	Running {
		generation: u64,
		tx: tokio::sync::mpsc::UnboundedSender<SentinelCommand>,
	},
	Closed,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum InFlightKey {
	Authority(String),
	Subnode(Uuid),
	ArtifactWriter(Uuid),
}

enum SentinelCommand {
	Acquire {
		key: InFlightKey,
		reply: tokio::sync::oneshot::Sender<Result<Option<InFlightHoldGuard>>>,
	},
	Release {
		key: InFlightKey,
		done: Option<tokio::sync::oneshot::Sender<()>>,
	},
	Close {
		done: tokio::sync::oneshot::Sender<()>,
	},
}

/// Session advisory lock held across external I/O and settlement.
///
/// Call [`Self::release`] after reacquiring the step's transaction lease or
/// committing the final settlement. Dropping without calling `release` queues
/// an asynchronous unlock so cancellation never leaks a lock.
pub struct InFlightHoldGuard {
	locks: Option<Arc<InFlightLocks>>,
	key: InFlightKey,
}

impl InFlightHoldGuard {
	/// Disarm this guard when the sentinel releases the lock directly.
	fn disarm(&mut self) {
		self.locks = None;
	}

	/// Release the session advisory lock and wait until PostgreSQL confirms it.
	pub async fn release(mut self) {
		let Some(locks) = self.locks.take() else {
			return;
		};
		locks.release_confirmed(self.key.clone()).await;
	}
}

impl Drop for InFlightHoldGuard {
	fn drop(&mut self) {
		let Some(locks) = self.locks.take() else {
			return;
		};
		locks.release_on_drop(self.key.clone());
	}
}

impl InFlightLocks {
	pub(crate) fn new(options: Arc<sqlx::postgres::PgConnectOptions>) -> Arc<Self> {
		Arc::new(Self {
			options,
			state: Mutex::new(SentinelState::Idle),
		})
	}

	/// Atomically test the Tenant's Authority Change flag and acquire its shared
	/// in-flight session advisory lock. Returns `Ok(None)` when an Authority
	/// Change is already raised so unsent calls freeze behind it (ADR 0121).
	pub async fn try_acquire_authority(
		self: &Arc<Self>,
		tenant: &str,
	) -> Result<Option<InFlightHoldGuard>> {
		self.request(InFlightKey::Authority(tenant.to_owned()))
			.await
	}

	/// Only one reconciler may stream a completed job's output into the Run.
	pub(crate) async fn try_acquire_artifact_writer(
		self: &Arc<Self>,
		job: Uuid,
	) -> Result<Option<InFlightHoldGuard>> {
		self.request(InFlightKey::ArtifactWriter(job)).await
	}

	/// Acquire the shared Subnode in-flight session advisory lock while the
	/// caller holds `Subnodes` `FOR SHARE`, so a concurrent Subnode end waits
	/// for the Runner write and its settlement before dissolving the Subnode.
	pub async fn acquire_subnode(self: &Arc<Self>, subnode: Uuid) -> Result<InFlightHoldGuard> {
		self.request(InFlightKey::Subnode(subnode))
			.await?
			.ok_or(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::AuthorityChanged,
			))
	}

	/// Close any open sentinel connection when the owning `Pool` closes.
	pub(crate) async fn close(&self) {
		let tx = {
			let mut guard = self
				.state
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner);
			match std::mem::replace(&mut *guard, SentinelState::Closed) {
				SentinelState::Running { tx, .. } => Some(tx),
				SentinelState::Idle | SentinelState::Closed => None,
			}
		};
		if let Some(tx) = tx {
			let (done_tx, done_rx) = tokio::sync::oneshot::channel();
			if tx.send(SentinelCommand::Close { done: done_tx }).is_ok() {
				let _ = done_rx.await;
			}
		}
	}

	async fn request(self: &Arc<Self>, key: InFlightKey) -> Result<Option<InFlightHoldGuard>> {
		for _ in 0..2 {
			let tx = self.ensure_sentinel()?;
			let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
			let command = SentinelCommand::Acquire {
				key: key.clone(),
				reply: reply_tx,
			};
			if tx.send(command).is_err() {
				continue;
			}
			match reply_rx.await {
				Ok(result) => return result,
				Err(_) => continue,
			}
		}
		Err(Error::Conflict(
			"in-flight authority sentinel is unavailable".into(),
		))
	}

	fn ensure_sentinel(
		self: &Arc<Self>,
	) -> Result<tokio::sync::mpsc::UnboundedSender<SentinelCommand>> {
		let mut guard = self
			.state
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner);
		match &*guard {
			SentinelState::Running { tx, .. } => Ok(tx.clone()),
			SentinelState::Closed => Err(Error::Conflict(
				"in-flight authority sentinel is closed".into(),
			)),
			SentinelState::Idle => {
				static NEXT_GEN: std::sync::atomic::AtomicU64 =
					std::sync::atomic::AtomicU64::new(1);
				let generation = NEXT_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
				let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
				*guard = SentinelState::Running {
					generation,
					tx: tx.clone(),
				};
				drop(guard);
				let locks = Arc::clone(self);
				tokio::spawn(run_in_flight_sentinel(locks, generation, rx));
				Ok(tx)
			}
		}
	}

	async fn release_confirmed(&self, key: InFlightKey) {
		let tx = {
			let guard = self
				.state
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner);
			match &*guard {
				SentinelState::Running { tx, .. } => Some(tx.clone()),
				SentinelState::Idle | SentinelState::Closed => None,
			}
		};
		if let Some(tx) = tx {
			let (done_tx, done_rx) = tokio::sync::oneshot::channel();
			if tx
				.send(SentinelCommand::Release {
					key,
					done: Some(done_tx),
				})
				.is_ok()
			{
				let _ = done_rx.await;
			}
		}
	}

	fn release_on_drop(&self, key: InFlightKey) {
		let tx = {
			let guard = self
				.state
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner);
			match &*guard {
				SentinelState::Running { tx, .. } => Some(tx.clone()),
				SentinelState::Idle | SentinelState::Closed => None,
			}
		};
		if let Some(tx) = tx {
			let _ = tx.send(SentinelCommand::Release { key, done: None });
		}
	}
}

fn sentinel_error(error: sqlx::Error) -> Error {
	Error::Conflict(format!("in-flight advisory lock failed: {error}"))
}

async fn connect_sentinel(
	options: &sqlx::postgres::PgConnectOptions,
) -> std::result::Result<sqlx::PgConnection, sqlx::Error> {
	let options = options
		.clone()
		.application_name("aidash-in-flight-sentinel");
	sqlx::PgConnection::connect_with(&options).await
}

async fn sentinel_try_acquire_authority(
	conn: &mut sqlx::PgConnection,
	tenant: &str,
) -> std::result::Result<bool, sqlx::Error> {
	// Autocommit single statement: `pg_try_advisory_xact_lock_shared` tests the
	// Authority Change flag and releases it when the statement finishes, while
	// `CASE WHEN` guarantees `pg_try_advisory_lock_shared` runs only if clear.
	sqlx::query_scalar(
		"SELECT CASE \
		 WHEN pg_try_advisory_xact_lock_shared(hashtextextended($1, $2)) \
		 THEN pg_try_advisory_lock_shared(hashtextextended($1, $3)) \
		 ELSE false END",
	)
	.bind(tenant)
	.bind(FLAG_SEED)
	.bind(IN_FLIGHT_SEED)
	.fetch_one(conn)
	.await
}

async fn sentinel_acquire_subnode(
	conn: &mut sqlx::PgConnection,
	subnode: Uuid,
) -> std::result::Result<bool, sqlx::Error> {
	sqlx::query_scalar("SELECT pg_try_advisory_lock_shared(hashtextextended($1, $2))")
		.bind(subnode.to_string())
		.bind(SUBNODE_IN_FLIGHT_SEED)
		.fetch_one(conn)
		.await
}

async fn sentinel_artifact_writer(
	conn: &mut sqlx::PgConnection,
	job: Uuid,
	function: &'static str,
) -> std::result::Result<bool, sqlx::Error> {
	let key = SimpleExpr::FunctionCall(
		"hashtextextended".into_iden(),
		vec![
			Expr::value(job.to_string()).into(),
			Expr::value(ARTIFACT_WRITER_SEED).into(),
		],
	);
	let sql = Query::select()
		.expr(SimpleExpr::FunctionCall(function.into_iden(), vec![key]))
		.to_string(PostgresQueryBuilder);
	sqlx::query_scalar(&sql)
		.persistent(false)
		.fetch_one(conn)
		.await
}

async fn sentinel_acquire(
	conn: &mut sqlx::PgConnection,
	key: &InFlightKey,
) -> std::result::Result<bool, sqlx::Error> {
	match key {
		InFlightKey::Authority(tenant) => sentinel_try_acquire_authority(conn, tenant).await,
		InFlightKey::Subnode(subnode) => sentinel_acquire_subnode(conn, *subnode).await,
		InFlightKey::ArtifactWriter(job) => {
			sentinel_artifact_writer(conn, *job, "pg_try_advisory_lock").await
		}
	}
}

async fn sentinel_unlock(
	conn: &mut sqlx::PgConnection,
	key: &InFlightKey,
) -> std::result::Result<bool, sqlx::Error> {
	let (value, seed) = match key {
		InFlightKey::Authority(tenant) => (tenant.clone(), IN_FLIGHT_SEED),
		InFlightKey::Subnode(subnode) => (subnode.to_string(), SUBNODE_IN_FLIGHT_SEED),
		InFlightKey::ArtifactWriter(job) => {
			return sentinel_artifact_writer(conn, *job, "pg_advisory_unlock").await;
		}
	};
	sqlx::query_scalar("SELECT pg_advisory_unlock_shared(hashtextextended($1, $2))")
		.bind(value)
		.bind(seed)
		.fetch_one(conn)
		.await
}

async fn run_in_flight_sentinel(
	locks: Arc<InFlightLocks>,
	generation: u64,
	mut rx: tokio::sync::mpsc::UnboundedReceiver<SentinelCommand>,
) {
	let mut conn: Option<sqlx::PgConnection> = None;
	let mut held = HashMap::new();

	while let Some(command) = rx.recv().await {
		let mut close_reply: Option<tokio::sync::oneshot::Sender<()>> = None;
		let mut release_reply: Option<tokio::sync::oneshot::Sender<()>> = None;
		let mut force_close = false;

		match command {
			SentinelCommand::Acquire { key, reply } => {
				if !reply.is_closed() {
					// PostgreSQL grants even exclusive locks recursively on the
					// same session. Only the shared keys may be held repeatedly.
					let acquired = if matches!(key, InFlightKey::ArtifactWriter(_))
						&& held.contains_key(&key)
					{
						Ok(false)
					} else {
						execute_acquire(&locks.options, &mut conn, held.is_empty(), &key).await
					};
					finish_acquire(&locks, &mut conn, &mut held, key, acquired, reply).await;
				}
			}
			SentinelCommand::Release { key, done } => {
				release_reply = done;
				release_held(&mut conn, &mut held, &key).await;
			}
			SentinelCommand::Close { done } => {
				close_reply = Some(done);
				force_close = true;
			}
		}

		if force_close {
			if let Some(active) = conn.take() {
				let _ = active.close().await;
			}
			if let Some(done) = close_reply {
				let _ = done.send(());
			}
			return;
		}

		if held.is_empty() {
			let should_exit = {
				let mut guard = locks
					.state
					.lock()
					.unwrap_or_else(std::sync::PoisonError::into_inner);
				if rx.is_empty() {
					if matches!(
						&*guard,
						SentinelState::Running {
							generation: current,
							..
						} if *current == generation
					) {
						*guard = SentinelState::Idle;
					}
					true
				} else {
					false
				}
			};
			if should_exit {
				drop(rx);
				if let Some(active) = conn.take() {
					let _ = active.close().await;
				}
				if let Some(done) = release_reply {
					let _ = done.send(());
				}
				return;
			}
		}

		if let Some(done) = release_reply {
			let _ = done.send(());
		}
	}

	if let Some(active) = conn.take() {
		let _ = active.close().await;
	}
	let mut guard = locks
		.state
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner);
	if matches!(
		&*guard,
		SentinelState::Running {
			generation: current,
			..
		} if *current == generation
	) {
		*guard = SentinelState::Idle;
	}
}

/// Transfer an owned [`InFlightHoldGuard`] through `reply` so cancellation
/// after send drops the guard and queues an unlock. If the receiver is already
/// gone when sending, disarm the guard and unlock synchronously on `conn`.
async fn finish_acquire(
	locks: &Arc<InFlightLocks>,
	conn: &mut Option<sqlx::PgConnection>,
	held: &mut HashMap<InFlightKey, usize>,
	key: InFlightKey,
	acquired: Result<bool>,
	reply: tokio::sync::oneshot::Sender<Result<Option<InFlightHoldGuard>>>,
) {
	let response = match acquired {
		Ok(true) => {
			*held.entry(key.clone()).or_default() += 1;
			Ok(Some(InFlightHoldGuard {
				locks: Some(Arc::clone(locks)),
				key: key.clone(),
			}))
		}
		Ok(false) => Ok(None),
		Err(error) => Err(error),
	};
	if let Err(Ok(Some(mut guard))) = reply.send(response) {
		guard.disarm();
		release_held(conn, held, &key).await;
	}
}

async fn release_held(
	conn: &mut Option<sqlx::PgConnection>,
	held: &mut HashMap<InFlightKey, usize>,
	key: &InFlightKey,
) {
	if let Some(count) = held.get_mut(key) {
		*count -= 1;
		if *count == 0 {
			held.remove(key);
		}
		if let Some(active) = conn.as_mut()
			&& let Err(error) = sentinel_unlock(active, key).await
		{
			tracing::warn!(%error, ?key, "in-flight sentinel unlock failed; dropping connection");
			*conn = None;
			held.clear();
		}
	}
}

async fn execute_acquire(
	options: &sqlx::postgres::PgConnectOptions,
	conn: &mut Option<sqlx::PgConnection>,
	idle: bool,
	key: &InFlightKey,
) -> Result<bool> {
	if conn.is_none() {
		*conn = Some(connect_sentinel(options).await.map_err(sentinel_error)?);
	}
	let result = sentinel_acquire(conn.as_mut().expect("sentinel connection opened"), key).await;
	match result {
		Ok(acquired) => Ok(acquired),
		Err(_) if idle => {
			*conn = None;
			let mut fresh = connect_sentinel(options).await.map_err(sentinel_error)?;
			let retry = sentinel_acquire(&mut fresh, key)
				.await
				.map_err(sentinel_error)?;
			*conn = Some(fresh);
			Ok(retry)
		}
		Err(error) => Err(sentinel_error(error)),
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::apps::execution::test_database::{DatabaseFixture, database};
	use rstest::rstest;

	#[rstest]
	#[tokio::test]
	async fn artifact_writers_exclude_local_and_remote_peers_until_release(
		#[future] database: DatabaseFixture,
	) {
		let database = database.await;
		let server = database.pool().await;
		let worker = database.pool().await;
		let job = Uuid::now_v7();
		let first = server
			.in_flight()
			.try_acquire_artifact_writer(job)
			.await
			.unwrap()
			.unwrap();
		// Keep the second session open across release and cancellation.
		let other = worker
			.in_flight()
			.try_acquire_artifact_writer(Uuid::now_v7())
			.await
			.unwrap()
			.unwrap();
		for pool in [&server, &worker] {
			assert!(
				pool.in_flight()
					.try_acquire_artifact_writer(job)
					.await
					.unwrap()
					.is_none()
			);
		}
		first.release().await;
		let second = worker
			.in_flight()
			.try_acquire_artifact_writer(job)
			.await
			.unwrap()
			.unwrap();
		drop(second);
		// The next request on this sentinel is ordered after the queued drop.
		let retry = worker
			.in_flight()
			.try_acquire_artifact_writer(job)
			.await
			.unwrap()
			.unwrap();
		retry.release().await;
		let recovered = server
			.in_flight()
			.try_acquire_artifact_writer(job)
			.await
			.unwrap()
			.unwrap();
		// Disconnecting an owner must also release its session lock.
		server.close().await;
		// PostgreSQL can process Terminate just after the client closes.
		let replacement = tokio::time::timeout(Duration::from_secs(5), async {
			loop {
				if let Some(guard) = worker
					.in_flight()
					.try_acquire_artifact_writer(job)
					.await
					.unwrap()
				{
					break guard;
				}
			}
		})
		.await
		.expect("the disconnected session must release its writer");
		drop(recovered);
		replacement.release().await;
		other.release().await;
		worker.close().await;
	}

	#[rstest]
	#[case(30, true)]
	#[case(21, true)]
	#[case(20, false)]
	#[case(5, false)]
	fn the_default_limit_must_fit_twice_in_the_request_limit(
		#[case] request_seconds: u64,
		#[case] accepted: bool,
	) {
		assert_eq!(
			validate(Duration::from_secs(request_seconds)).is_ok(),
			accepted
		);
	}

	#[rstest]
	#[case(Duration::from_secs(30), 30)]
	#[case(Duration::from_millis(29_001), 30)]
	#[case(Duration::from_millis(1), 1)]
	fn retry_after_rounds_up(#[case] left: Duration, #[case] seconds: u64) {
		assert_eq!(seconds_up(left), seconds);
	}

	#[test]
	fn a_pause_answers_only_for_its_own_tenant_and_database() {
		refuse("database", "paused-tenant", Duration::ZERO, None);
		assert!(paused("database", "paused-tenant").is_some());
		assert!(paused("database", "other-tenant").is_none());
		assert!(paused("other-database", "paused-tenant").is_none());
	}
}
