//! Tracks unconfirmed `OutsideTx` database disposals until PostgreSQL's
//! `after_release` confirms rollback and session reset (ADR 0234).
use aidash_application::{outside_tx::DisposalFence, task_group::DisposalHold};
use sqlx::Connection as _;
use std::{
	collections::{HashMap, HashSet},
	future::Future,
	sync::{
		Arc, LazyLock, Mutex,
		atomic::{AtomicBool, AtomicU64, Ordering},
	},
	time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub(in crate::database) struct BackendKey {
	pub(in crate::database) system_id: i64,
	pub(in crate::database) backend_pid: i32,
}

/// Server-level attributes that uniquely attest the originating running
/// PostgreSQL postmaster instance (distinguishing it from a physical-replication
/// `pg_basebackup` standby, promoted replica, or restarted server sharing the
/// same `system_identifier`).
#[derive(Debug, Clone, Eq, PartialEq)]
pub(in crate::database) struct InstanceIdentity {
	pub(in crate::database) system_id: i64,
	pub(in crate::database) postmaster_start: String,
	pub(in crate::database) in_recovery: bool,
	pub(in crate::database) server_addr: Option<String>,
	pub(in crate::database) server_port: Option<i32>,
}

/// Exact backend generation plus originating PostgreSQL instance identity.
#[derive(Debug, Clone, Eq, PartialEq)]
pub(in crate::database) struct BackendIdentity {
	pub(in crate::database) key: BackendKey,
	pub(in crate::database) backend_start: String,
	pub(in crate::database) instance: InstanceIdentity,
}

impl BackendIdentity {
	pub(in crate::database) fn from_row(
		row: &reinhardt::db::backends::Row,
	) -> std::result::Result<Self, reinhardt::core::exception::Error> {
		let system_id = row.get::<i64>("system_id")?;
		let backend_pid = row.get::<i32>("backend_pid")?;
		let backend_start = row.get::<String>("backend_start")?;
		let postmaster_start = row.get::<String>("postmaster_start")?;
		let in_recovery = row.get::<bool>("in_recovery")?;
		let server_addr = get_optional::<String>(row, "server_addr")?;
		let server_port = get_optional::<i32>(row, "server_port")?;
		Ok(Self {
			key: BackendKey {
				system_id,
				backend_pid,
			},
			backend_start,
			instance: InstanceIdentity {
				system_id,
				postmaster_start,
				in_recovery,
				server_addr,
				server_port,
			},
		})
	}
}

fn get_optional<T>(
	row: &reinhardt::db::backends::Row,
	key: &str,
) -> std::result::Result<Option<T>, reinhardt::core::exception::DatabaseError>
where
	T: TryFrom<reinhardt::db::backends::QueryValue>,
	reinhardt::core::exception::DatabaseError:
		From<<T as TryFrom<reinhardt::db::backends::QueryValue>>::Error>,
{
	match row.data.get(key) {
		Some(reinhardt::db::backends::QueryValue::Null) => Ok(None),
		Some(value) => value.clone().try_into().map(Some).map_err(Into::into),
		None => Err(reinhardt::core::exception::DatabaseError::new(
			reinhardt::core::exception::DatabaseErrorKind::ColumnNotFound,
			key.to_string(),
		)),
	}
}

/// Named SQLx projection matching [`select_backend_identity`].
#[derive(Debug, sqlx::FromRow)]
pub(super) struct BackendIdentityRow {
	system_id: i64,
	backend_pid: i32,
	backend_start: String,
	postmaster_start: String,
	in_recovery: bool,
	server_addr: Option<String>,
	server_port: Option<i32>,
}

impl BackendIdentityRow {
	pub(super) fn into_identity(self) -> BackendIdentity {
		BackendIdentity {
			key: BackendKey {
				system_id: self.system_id,
				backend_pid: self.backend_pid,
			},
			backend_start: self.backend_start,
			instance: InstanceIdentity {
				system_id: self.system_id,
				postmaster_start: self.postmaster_start,
				in_recovery: self.in_recovery,
				server_addr: self.server_addr,
				server_port: self.server_port,
			},
		}
	}
}

#[derive(Debug, sqlx::FromRow)]
struct BatchProbeRow {
	system_id: i64,
	postmaster_start: String,
	in_recovery: bool,
	server_addr: Option<String>,
	server_port: Option<i32>,
	alive_identities: Vec<String>,
}

/// Why a pending backend termination proof cannot be accepted yet.
#[derive(Debug, Clone, Eq, PartialEq)]
pub(in crate::database) enum ProbeBlocker {
	/// The probe reached a different PostgreSQL instance (for example, a
	/// standby sharing the same `system_identifier` or a restarted postmaster).
	InstanceMismatch {
		expected: InstanceIdentity,
		observed: InstanceIdentity,
	},
	/// Connecting to or querying the observer endpoint failed or timed out.
	ProbeUnavailable(String),
	/// The process-wide dedicated observer connection budget is currently full.
	ObserverBudgetSaturated,
}

#[derive(Debug, Clone, Eq, PartialEq, Hash)]
struct EndpointKey {
	host: String,
	port: u16,
	database: Option<String>,
	username: String,
}

impl EndpointKey {
	fn from_options(options: &sqlx::postgres::PgConnectOptions) -> Self {
		Self {
			host: options.get_host().to_owned(),
			port: options.get_port(),
			database: options.get_database().map(str::to_owned),
			username: options.get_username().to_owned(),
		}
	}
}

struct ObserverHandle {
	id: u64,
	wake: Arc<tokio::sync::Notify>,
	alive_tx: tokio::sync::mpsc::Sender<()>,
}

#[cfg(test)]
#[derive(Default)]
struct EndpointStats {
	active_connections: std::sync::atomic::AtomicUsize,
	peak_connections: std::sync::atomic::AtomicUsize,
	batch_queries: std::sync::atomic::AtomicUsize,
}

type Slot = Arc<Mutex<Option<DisposalFence>>>;

tokio::task_local! {
	static ACTIVE_OWNER: u64;
	static ACTIVE_SLOT: Slot;
}

static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
static NEXT_OBSERVER_ID: AtomicU64 = AtomicU64::new(1);
static IN_FLIGHT: LazyLock<Mutex<HashMap<BackendKey, Entry>>> = LazyLock::new(Default::default);
static HAS_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static OBSERVERS: LazyLock<Mutex<HashMap<EndpointKey, ObserverHandle>>> =
	LazyLock::new(Default::default);
static OBSERVER_BUDGET: LazyLock<Arc<tokio::sync::Semaphore>> =
	LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(OBSERVER_MAX_TOTAL_CONNECTIONS)));
#[cfg(test)]
static ENDPOINT_STATS: LazyLock<Mutex<HashMap<EndpointKey, Arc<EndpointStats>>>> =
	LazyLock::new(Default::default);

struct Entry {
	generation: u64,
	owner_id: Option<u64>,
	fence: Option<DisposalFence>,
	hold: Option<DisposalHold>,
	backend_start: Option<String>,
	instance: Option<InstanceIdentity>,
	endpoint: Option<EndpointKey>,
	probe_options: Option<Arc<sqlx::postgres::PgConnectOptions>>,
	next_poll_at: Option<Instant>,
	backoff: Duration,
	blocker: Option<ProbeBlocker>,
}

/// Hard ceiling on dedicated cleanup-observer connections process-wide; each
/// endpoint uses at most 1 dedicated connection outside the shared work pool.
const OBSERVER_MAX_TOTAL_CONNECTIONS: usize = 4;
const WATCH_GRACE: Duration = Duration::from_millis(25);
const WATCH_POLL: Duration = Duration::from_millis(100);
const WATCH_MAX_BACKOFF: Duration = Duration::from_millis(500);
const WATCH_BATCH_LIMIT: usize = 64;

struct WatchTarget {
	key: BackendKey,
	generation: u64,
	backend_start: String,
	instance: InstanceIdentity,
	options: Arc<sqlx::postgres::PgConnectOptions>,
}

#[cfg(test)]
fn endpoint_stats(endpoint: &EndpointKey) -> Arc<EndpointStats> {
	ENDPOINT_STATS
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner)
		.entry(endpoint.clone())
		.or_default()
		.clone()
}

#[cfg(test)]
fn record_observer_connect(endpoint: &EndpointKey) -> ObserverConnStatGuard {
	let stats = endpoint_stats(endpoint);
	let active = stats.active_connections.fetch_add(1, Ordering::SeqCst) + 1;
	stats.peak_connections.fetch_max(active, Ordering::SeqCst);
	ObserverConnStatGuard(stats)
}

#[cfg(test)]
struct ObserverConnStatGuard(Arc<EndpointStats>);

#[cfg(test)]
impl Drop for ObserverConnStatGuard {
	fn drop(&mut self) {
		self.0.active_connections.fetch_sub(1, Ordering::SeqCst);
	}
}

#[cfg(test)]
fn record_observer_query(endpoint: &EndpointKey) {
	endpoint_stats(endpoint)
		.batch_queries
		.fetch_add(1, Ordering::SeqCst);
}

#[cfg(test)]
fn blocker_for(key: BackendKey) -> Option<ProbeBlocker> {
	lock_in_flight()
		.get(&key)
		.and_then(|entry| entry.blocker.clone())
}

/// Append the physical backend and instance identity columns to `select`
/// through Reinhardt Query so `stage_events` and `after_release` share the
/// exact same projection and column names.
pub(super) fn select_backend_identity(select: &mut reinhardt::query::SelectStatement) {
	use reinhardt::query::{Alias, Expr};
	select
		.expr_as(
			Expr::cust("(SELECT system_identifier FROM pg_control_system())"),
			Alias::new("system_id"),
		)
		.expr_as(Expr::cust("pg_backend_pid()"), Alias::new("backend_pid"))
		.expr_as(
			Expr::cust(
				"(SELECT to_char(backend_start AT TIME ZONE 'UTC', \
				 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') \
				 FROM pg_stat_activity WHERE pid = pg_backend_pid())",
			),
			Alias::new("backend_start"),
		)
		.expr_as(
			Expr::cust(
				"to_char(pg_postmaster_start_time() AT TIME ZONE 'UTC', \
				 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"')",
			),
			Alias::new("postmaster_start"),
		)
		.expr_as(Expr::cust("pg_is_in_recovery()"), Alias::new("in_recovery"))
		.expr_as(
			Expr::cust("host(inet_server_addr())"),
			Alias::new("server_addr"),
		)
		.expr_as(Expr::cust("inet_server_port()"), Alias::new("server_port"));
}

fn batch_probe_sql() -> String {
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
	let mut select = Query::select();
	select
		.expr_as(
			Expr::cust("(SELECT system_identifier FROM pg_control_system())"),
			Alias::new("system_id"),
		)
		.expr_as(
			Expr::cust(
				"to_char(pg_postmaster_start_time() AT TIME ZONE 'UTC', \
				 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"')",
			),
			Alias::new("postmaster_start"),
		)
		.expr_as(Expr::cust("pg_is_in_recovery()"), Alias::new("in_recovery"))
		.expr_as(
			Expr::cust("host(inet_server_addr())"),
			Alias::new("server_addr"),
		)
		.expr_as(Expr::cust("inet_server_port()"), Alias::new("server_port"))
		.expr_as(
			Expr::cust(
				"ARRAY(SELECT a.pid::text || '|' || to_char(a.backend_start AT TIME ZONE 'UTC', \
				 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') \
				 FROM pg_stat_activity a \
				 WHERE (a.pid, to_char(a.backend_start AT TIME ZONE 'UTC', \
				 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"')) \
				 IN (SELECT p, s FROM unnest($1::int4[], $2::text[]) AS t(p, s)))",
			),
			Alias::new("alive_identities"),
		);
	select.to_string(PostgresQueryBuilder)
}

async fn query_batch_alive(
	connection: &mut sqlx::PgConnection,
	pids: &[i32],
	backend_starts: &[String],
) -> std::result::Result<(InstanceIdentity, HashSet<String>), sqlx::Error> {
	let row: BatchProbeRow = sqlx::query_as(&batch_probe_sql())
		.bind(pids)
		.bind(backend_starts)
		.fetch_one(connection)
		.await?;
	Ok((
		InstanceIdentity {
			system_id: row.system_id,
			postmaster_start: row.postmaster_start,
			in_recovery: row.in_recovery,
			server_addr: row.server_addr,
			server_port: row.server_port,
		},
		row.alive_identities.into_iter().collect(),
	))
}

#[cfg(test)]
async fn backend_alive(
	options: &sqlx::postgres::PgConnectOptions,
	identity: &BackendIdentity,
) -> std::result::Result<bool, sqlx::Error> {
	let mut conn = sqlx::PgConnection::connect_with(options).await?;
	let (observed, alive_set) = query_batch_alive(
		&mut conn,
		&[identity.key.backend_pid],
		&[identity.backend_start.clone()],
	)
	.await?;
	assert_eq!(
		observed, identity.instance,
		"probe connected to wrong PostgreSQL instance"
	);
	Ok(alive_set.contains(&format!(
		"{}|{}",
		identity.key.backend_pid, identity.backend_start
	)))
}

fn identity_matches(entry: &Entry, identity: &BackendIdentity) -> bool {
	entry
		.backend_start
		.as_deref()
		.is_none_or(|expected| expected == identity.backend_start)
		&& entry
			.instance
			.as_ref()
			.is_none_or(|expected| expected == &identity.instance)
}

fn lock_observers() -> std::sync::MutexGuard<'static, HashMap<EndpointKey, ObserverHandle>> {
	OBSERVERS
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner)
}

struct ObserverGuard {
	endpoint: EndpointKey,
	observer_id: u64,
	_alive_rx: tokio::sync::mpsc::Receiver<()>,
}

impl Drop for ObserverGuard {
	fn drop(&mut self) {
		let mut observers = lock_observers();
		if observers
			.get(&self.endpoint)
			.is_some_and(|handle| handle.id == self.observer_id)
		{
			observers.remove(&self.endpoint);
		}
	}
}

fn ensure_observer(endpoint: EndpointKey) {
	let wake = {
		let mut observers = lock_observers();
		if let Some(existing) = observers.get(&endpoint)
			&& !existing.alive_tx.is_closed()
		{
			existing.wake.clone()
		} else {
			let Ok(handle) = tokio::runtime::Handle::try_current() else {
				return;
			};
			let observer_id = NEXT_OBSERVER_ID.fetch_add(1, Ordering::Relaxed);
			let wake = Arc::new(tokio::sync::Notify::new());
			let (alive_tx, alive_rx) = tokio::sync::mpsc::channel(1);
			let wake_task = Arc::clone(&wake);
			let endpoint_task = endpoint.clone();
			observers.insert(
				endpoint.clone(),
				ObserverHandle {
					id: observer_id,
					wake: Arc::clone(&wake),
					alive_tx,
				},
			);
			drop(observers);
			handle.spawn(observe_endpoint(
				endpoint_task,
				observer_id,
				wake_task,
				alive_rx,
			));
			return;
		}
	};
	wake.notify_one();
}

fn collect_due_targets(
	endpoint: &EndpointKey,
	now: Instant,
) -> (Vec<WatchTarget>, Option<Instant>, bool) {
	let map = lock_in_flight();
	let mut due = Vec::new();
	let mut next_earliest: Option<Instant> = None;
	let mut any_for_endpoint = false;
	for (key, entry) in map.iter() {
		if entry.endpoint.as_ref() != Some(endpoint) || entry.hold.is_none() {
			continue;
		}
		let (Some(backend_start), Some(instance), Some(options)) =
			(&entry.backend_start, &entry.instance, &entry.probe_options)
		else {
			continue;
		};
		any_for_endpoint = true;
		let due_at = entry.next_poll_at.unwrap_or(now);
		if due_at <= now && due.len() < WATCH_BATCH_LIMIT {
			due.push(WatchTarget {
				key: *key,
				generation: entry.generation,
				backend_start: backend_start.clone(),
				instance: instance.clone(),
				options: Arc::clone(options),
			});
		} else {
			next_earliest = Some(match next_earliest {
				Some(existing) => existing.min(due_at),
				None => due_at,
			});
		}
	}
	(due, next_earliest, any_for_endpoint)
}

fn record_blocker(targets: &[WatchTarget], blocker: ProbeBlocker, next_poll_at: Instant) {
	let mut map = lock_in_flight();
	for target in targets {
		if let Some(entry) = map.get_mut(&target.key)
			&& entry.generation == target.generation
		{
			if entry.blocker.as_ref() != Some(&blocker) {
				match &blocker {
					ProbeBlocker::InstanceMismatch { expected, observed } => {
						tracing::warn!(
							backend_pid = target.key.backend_pid,
							expected_system_id = expected.system_id,
							observed_system_id = observed.system_id,
							expected_postmaster = %expected.postmaster_start,
							observed_postmaster = %observed.postmaster_start,
							expected_recovery = expected.in_recovery,
							observed_recovery = observed.in_recovery,
							expected_port = ?expected.server_port,
							observed_port = ?observed.server_port,
							"keeping drain hold: observer reached a different PostgreSQL instance"
						);
					}
					ProbeBlocker::ProbeUnavailable(reason) => {
						tracing::warn!(
							backend_pid = target.key.backend_pid,
							%reason,
							"keeping drain hold: observer probe unavailable"
						);
					}
					ProbeBlocker::ObserverBudgetSaturated => {
						tracing::warn!(
							backend_pid = target.key.backend_pid,
							"keeping drain hold: dedicated observer budget saturated"
						);
					}
				}
				entry.blocker = Some(blocker.clone());
			}
			entry.backoff = (entry.backoff * 2).min(WATCH_MAX_BACKOFF);
			entry.next_poll_at = Some(next_poll_at);
		}
	}
}

fn mark_alive(key: BackendKey, generation: u64, next_poll_at: Instant) {
	let mut map = lock_in_flight();
	if let Some(entry) = map.get_mut(&key)
		&& entry.generation == generation
	{
		entry.blocker = None;
		entry.backoff = WATCH_POLL;
		entry.next_poll_at = Some(next_poll_at);
	}
}

struct ObserverConn {
	connection: sqlx::PgConnection,
	_permit: tokio::sync::OwnedSemaphorePermit,
	#[cfg(test)]
	_stat: ObserverConnStatGuard,
}

async fn observe_endpoint(
	endpoint: EndpointKey,
	observer_id: u64,
	wake: Arc<tokio::sync::Notify>,
	alive_rx: tokio::sync::mpsc::Receiver<()>,
) {
	let _guard = ObserverGuard {
		endpoint: endpoint.clone(),
		observer_id,
		_alive_rx: alive_rx,
	};
	let mut conn: Option<ObserverConn> = None;
	let mut backoff = WATCH_POLL;
	loop {
		let now = Instant::now();
		let (due, next_earliest, any_for_endpoint) = collect_due_targets(&endpoint, now);
		if !any_for_endpoint {
			return;
		}
		if due.is_empty() {
			let wait = next_earliest
				.map(|at| at.saturating_duration_since(now))
				.unwrap_or(WATCH_POLL);
			let _ = tokio::time::timeout(wait, wake.notified()).await;
			continue;
		}
		if conn.is_none() {
			let Ok(permit) = Arc::clone(&*OBSERVER_BUDGET).try_acquire_owned() else {
				record_blocker(&due, ProbeBlocker::ObserverBudgetSaturated, now + backoff);
				let _ = tokio::time::timeout(backoff, wake.notified()).await;
				backoff = (backoff * 2).min(WATCH_MAX_BACKOFF);
				continue;
			};
			let connected = tokio::time::timeout(
				super::limits::RELEASE_LIMIT,
				sqlx::PgConnection::connect_with(due[0].options.as_ref()),
			)
			.await;
			match connected {
				Ok(Ok(connection)) => {
					backoff = WATCH_POLL;
					conn = Some(ObserverConn {
						connection,
						_permit: permit,
						#[cfg(test)]
						_stat: record_observer_connect(&endpoint),
					});
				}
				Ok(Err(error)) => {
					drop(permit);
					record_blocker(
						&due,
						ProbeBlocker::ProbeUnavailable(error.to_string()),
						now + backoff,
					);
					let _ = tokio::time::timeout(backoff, wake.notified()).await;
					backoff = (backoff * 2).min(WATCH_MAX_BACKOFF);
					continue;
				}
				Err(_) => {
					drop(permit);
					record_blocker(
						&due,
						ProbeBlocker::ProbeUnavailable("connect timed out".into()),
						now + backoff,
					);
					let _ = tokio::time::timeout(backoff, wake.notified()).await;
					backoff = (backoff * 2).min(WATCH_MAX_BACKOFF);
					continue;
				}
			}
		}
		let pids: Vec<i32> = due.iter().map(|target| target.key.backend_pid).collect();
		let starts: Vec<String> = due
			.iter()
			.map(|target| target.backend_start.clone())
			.collect();
		let probed = {
			let observer_conn = conn.as_mut().unwrap();
			#[cfg(test)]
			record_observer_query(&endpoint);
			tokio::time::timeout(
				super::limits::RELEASE_LIMIT,
				query_batch_alive(&mut observer_conn.connection, &pids, &starts),
			)
			.await
		};
		let completed_at = Instant::now();
		match probed {
			Ok(Ok((observed_instance, alive_set))) => {
				backoff = WATCH_POLL;
				let mut any_mismatch = false;
				for target in &due {
					if observed_instance != target.instance {
						any_mismatch = true;
						record_blocker(
							std::slice::from_ref(target),
							ProbeBlocker::InstanceMismatch {
								expected: target.instance.clone(),
								observed: observed_instance.clone(),
							},
							completed_at + WATCH_POLL,
						);
					} else if alive_set.contains(&format!(
						"{}|{}",
						target.key.backend_pid, target.backend_start
					)) {
						mark_alive(target.key, target.generation, completed_at + WATCH_POLL);
					} else {
						confirm_generation(target.key, target.generation);
					}
				}
				if any_mismatch {
					// Drop a connection pinned to a different PostgreSQL member
					// so the next poll can dial the originating instance again.
					conn = None;
				}
				// Enforce a hard per-endpoint query-rate ceiling across bursts.
				tokio::time::sleep(WATCH_POLL).await;
			}
			Ok(Err(error)) => {
				conn = None;
				record_blocker(
					&due,
					ProbeBlocker::ProbeUnavailable(error.to_string()),
					completed_at + backoff,
				);
				let _ = tokio::time::timeout(backoff, wake.notified()).await;
				backoff = (backoff * 2).min(WATCH_MAX_BACKOFF);
			}
			Err(_) => {
				conn = None;
				record_blocker(
					&due,
					ProbeBlocker::ProbeUnavailable("probe query timed out".into()),
					completed_at + backoff,
				);
				let _ = tokio::time::timeout(backoff, wake.notified()).await;
				backoff = (backoff * 2).min(WATCH_MAX_BACKOFF);
			}
		}
	}
}

fn lock_in_flight() -> std::sync::MutexGuard<'static, HashMap<BackendKey, Entry>> {
	IN_FLIGHT
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn update_flag(map: &HashMap<BackendKey, Entry>) {
	HAS_IN_FLIGHT.store(!map.is_empty(), Ordering::Release);
}

pub(super) async fn run_owner<T>(work: impl Future<Output = T>) -> T {
	if ACTIVE_OWNER.try_with(|_| ()).is_ok() {
		return work.await;
	}
	let owner_id = NEXT_OWNER.fetch_add(1, Ordering::Relaxed);
	let _guard = OwnerGuard(owner_id);
	ACTIVE_OWNER.scope(owner_id, work).await
}

struct OwnerGuard(u64);

impl Drop for OwnerGuard {
	fn drop(&mut self) {
		// Reclaim owner-scoped fences orphaned if `after_release` was skipped
		// (`pool.is_closed`, `max_lifetime`) or failed before reading backend
		// identity. Drop fences outside `IN_FLIGHT`'s lock to preserve lock
		// ordering. Keep entries that still hold a `DrainSupervisor`
		// `DisposalHold` until `after_release` confirms rollback or the
		// backend termination watcher proves that exact backend generation is
		// gone from `pg_stat_activity`.
		let mut removed = Vec::new();
		let mut endpoints = Vec::new();
		{
			let now = Instant::now();
			let mut map = lock_in_flight();
			let keys: Vec<BackendKey> = map
				.iter()
				.filter_map(|(key, entry)| (entry.owner_id == Some(self.0)).then_some(*key))
				.collect();
			for key in keys {
				if let Some(entry) = map.get_mut(&key) {
					if let Some(fence) = entry.fence.take() {
						removed.push(fence);
					}
					entry.owner_id = None;
					if entry.hold.is_none() {
						map.remove(&key);
					} else if let Some(endpoint) = entry.endpoint.clone() {
						entry.next_poll_at.get_or_insert(now + WATCH_GRACE);
						if !endpoints.contains(&endpoint) {
							endpoints.push(endpoint);
						}
					}
				}
			}
			update_flag(&map);
		}
		drop(removed);
		for endpoint in endpoints {
			ensure_observer(endpoint);
		}
	}
}

pub(super) async fn scope<T>(slot: Slot, work: impl AsyncFnOnce() -> T) -> T {
	ACTIVE_SLOT.scope(slot, work()).await
}

pub(super) fn has_slot() -> bool {
	ACTIVE_SLOT.try_with(|_| ()).is_ok()
}

pub(super) fn should_track() -> bool {
	has_slot() || aidash_application::task_group::has_disposal_hold()
}

#[cfg(test)]
pub(super) fn take_slot(key: BackendKey) -> Option<PendingDisposal> {
	take_slot_inner(key, None, None, None)
}

pub(super) fn take_slot_with_probe(
	identity: BackendIdentity,
	probe_options: Option<Arc<sqlx::postgres::PgConnectOptions>>,
) -> Option<PendingDisposal> {
	take_slot_inner(
		identity.key,
		Some(identity.backend_start),
		Some(identity.instance),
		probe_options,
	)
}

fn take_slot_inner(
	key: BackendKey,
	backend_start: Option<String>,
	instance: Option<InstanceIdentity>,
	probe_options: Option<Arc<sqlx::postgres::PgConnectOptions>>,
) -> Option<PendingDisposal> {
	let fence = ACTIVE_SLOT
		.try_with(|slot| {
			slot.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner)
				.take()
		})
		.ok()
		.flatten();
	let hold = aidash_application::task_group::current_disposal_hold();
	if fence.is_none() && hold.is_none() {
		return None;
	}
	let has_hold = hold.is_some();
	let endpoint = probe_options.as_deref().map(EndpointKey::from_options);
	let owner_id = ACTIVE_OWNER.try_with(|id| *id).ok();
	let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
	Some(PendingDisposal {
		key,
		generation,
		owner_id,
		has_hold,
		backend_start,
		instance,
		endpoint,
		probe_options,
		state: PendingState::Local { fence, hold },
	})
}

pub(super) fn has_in_flight() -> bool {
	HAS_IN_FLIGHT.load(Ordering::Acquire)
}

/// Confirm definitive physical disposal after `RESET ROLE` and `RESET ALL`.
#[cfg(test)]
pub(super) fn confirm(key: BackendKey) {
	confirm_matching(key, None);
}

/// Confirm definitive physical disposal only when both the PostgreSQL instance
/// identity and backend generation (`backend_start`) match, preventing a
/// standby or reused PID from clearing an older backend's entry.
pub(super) fn confirm_identity(identity: &BackendIdentity) {
	confirm_matching(identity.key, Some(identity));
}

fn confirm_matching(key: BackendKey, identity: Option<&BackendIdentity>) {
	let removed = {
		let mut map = lock_in_flight();
		let matches = map.get(&key).is_some_and(|entry| match identity {
			Some(actual) => identity_matches(entry, actual),
			None => true,
		});
		let removed = matches.then(|| map.remove(&key)).flatten();
		update_flag(&map);
		removed
	};
	if let Some(entry) = removed {
		if let Some(fence) = entry.fence {
			fence.confirm();
		}
		drop(entry.hold);
	}
}

/// Confirm only the specific checkout generation so a late confirmation from a
/// prior transaction cannot clear a newer fence registered on the same backend.
fn confirm_generation(key: BackendKey, generation: u64) {
	let removed = {
		let mut map = lock_in_flight();
		let matches = map
			.get(&key)
			.is_some_and(|entry| entry.generation == generation);
		let removed = matches.then(|| map.remove(&key)).flatten();
		update_flag(&map);
		removed
	};
	if let Some(entry) = removed {
		if let Some(fence) = entry.fence {
			fence.confirm();
		}
		drop(entry.hold);
	}
}

/// `after_release` failed or declined reuse, so SQLx will close the connection
/// *after* returning from the hook. Keep hold-bearing entries in `IN_FLIGHT`
/// until the bounded per-endpoint observer proves that the exact originating
/// PostgreSQL instance no longer has that backend generation in `pg_stat_activity`.
pub(super) fn await_backend_termination(identity: &BackendIdentity) {
	let mut removed = None;
	let mut endpoint = None;
	{
		let mut map = lock_in_flight();
		if map
			.get(&identity.key)
			.is_some_and(|entry| identity_matches(entry, identity))
		{
			let keep_for_watch = map.get(&identity.key).is_some_and(|entry| {
				entry.hold.is_some()
					&& entry.backend_start.is_some()
					&& entry.instance.is_some()
					&& entry.endpoint.is_some()
					&& entry.probe_options.is_some()
			});
			if keep_for_watch {
				if let Some(entry) = map.get_mut(&identity.key) {
					entry.next_poll_at = Some(Instant::now());
					endpoint = entry.endpoint.clone();
				}
			} else {
				removed = map.remove(&identity.key);
				update_flag(&map);
			}
		}
	}
	if let Some(entry) = removed {
		if let Some(fence) = entry.fence {
			fence.transfer_to_owner();
		}
		drop(entry.hold);
	}
	if let Some(endpoint) = endpoint {
		ensure_observer(endpoint);
	}
}

#[cfg(test)]
pub(crate) fn in_flight_count() -> usize {
	lock_in_flight().len()
}

#[cfg(test)]
fn has_entry(key: BackendKey) -> bool {
	lock_in_flight().contains_key(&key)
}

enum PendingState {
	Local {
		fence: Option<DisposalFence>,
		hold: Option<DisposalHold>,
	},
	Registered,
	Confirmed,
}

/// Owns a transaction's `DisposalFence` and/or `DrainSupervisor` `DisposalHold`
/// until `commit`/`rollback` confirms disposal or hands them to `IN_FLIGHT`
/// for `after_release` cleanup.
pub(in crate::database) struct PendingDisposal {
	key: BackendKey,
	generation: u64,
	owner_id: Option<u64>,
	has_hold: bool,
	backend_start: Option<String>,
	instance: Option<InstanceIdentity>,
	endpoint: Option<EndpointKey>,
	probe_options: Option<Arc<sqlx::postgres::PgConnectOptions>>,
	state: PendingState,
}

impl PendingDisposal {
	fn register(&mut self, next: PendingState) {
		if let PendingState::Local { mut fence, hold } = std::mem::replace(&mut self.state, next) {
			if let Some(fence) = fence.as_mut() {
				fence.activate();
			}
			let mut map = lock_in_flight();
			map.insert(
				self.key,
				Entry {
					generation: self.generation,
					owner_id: self.owner_id,
					fence,
					hold,
					backend_start: self.backend_start.take(),
					instance: self.instance.take(),
					endpoint: self.endpoint.take(),
					probe_options: self.probe_options.take(),
					next_poll_at: None,
					backoff: WATCH_POLL,
					blocker: None,
				},
			);
			update_flag(&map);
		}
	}

	/// Register the fence/hold before awaiting a terminal `commit`/`rollback`
	/// so a cancellation racing with `after_release` cannot drop the entry
	/// after `after_release` already ran.
	pub(super) fn register_before_terminal(&mut self) {
		self.register(PendingState::Registered);
	}

	pub(super) fn confirm(&mut self) {
		match std::mem::replace(&mut self.state, PendingState::Confirmed) {
			PendingState::Local { fence, hold } => {
				if let Some(fence) = fence {
					fence.confirm();
				}
				drop(hold);
			}
			PendingState::Registered => confirm_generation(self.key, self.generation),
			PendingState::Confirmed => {}
		}
	}
}

impl Drop for PendingDisposal {
	fn drop(&mut self) {
		let unconfirmed = !matches!(self.state, PendingState::Confirmed);
		self.register(PendingState::Confirmed);
		if unconfirmed && self.has_hold {
			let endpoint = {
				let mut map = lock_in_flight();
				map.get_mut(&self.key)
					.filter(|entry| entry.generation == self.generation)
					.and_then(|entry| {
						entry
							.next_poll_at
							.get_or_insert(Instant::now() + WATCH_GRACE);
						entry.endpoint.clone()
					})
			};
			if let Some(endpoint) = endpoint {
				ensure_observer(endpoint);
			}
		}
	}
}

/// Ensure a future carrying a `Slot` stays `Send` when awaited inside `Pool`.
#[allow(dead_code)]
fn _assert_scope_send<F: Future + Send>(future: F) -> impl Future<Output = F::Output> + Send {
	future
}

#[cfg(test)]
#[allow(dead_code)]
#[path = "../apps/execution/tests/support/workload_pki.rs"]
mod test_pki;

#[cfg(test)]
mod tests {
	use super::*;
	use crate::database::{dispatch_provider, run_owner, run_root};
	use futures_util::FutureExt;
	use std::panic::AssertUnwindSafe;

	#[tokio::test]
	async fn late_confirmation_from_prior_generation_keeps_reused_backend_fenced() {
		let backend = BackendKey {
			system_id: 900_001,
			backend_pid: 42,
		};

		// Owner A registers its disposal before terminal await; simulate SQLx's
		// spawned `after_release` clearing A and returning the backend before A
		// resumes `PendingDisposal::confirm`.
		let mut pending_a = run_owner(run_root(async |outside| {
			let fence = outside.disposal_fence("tx A");
			let slot = Arc::new(Mutex::new(Some(fence)));
			let mut pending = scope(slot, async || {
				take_slot(backend).expect("slot must hold A's fence")
			})
			.await;
			pending.register_before_terminal();
			assert!(has_entry(backend));

			confirm(backend);
			assert!(!has_entry(backend));
			let dispatched = dispatch_provider(outside, async || 1_u8).await;
			assert_eq!(dispatched, 1);
			pending
		}))
		.await;

		// Owner B reuses the same physical backend and holds an unconfirmed
		// rollback fence.
		let (b_registered_tx, b_registered_rx) = tokio::sync::oneshot::channel();
		let (a_confirmed_tx, a_confirmed_rx) = tokio::sync::oneshot::channel();
		let b_task = tokio::spawn(run_owner(async move {
			let _pending_b = run_root(async |outside| {
				let fence = outside.disposal_fence("held B rollback");
				let slot = Arc::new(Mutex::new(Some(fence)));
				let mut pending = scope(slot, async || {
					take_slot(backend).expect("slot must hold B's fence")
				})
				.await;
				pending.register_before_terminal();
				pending
			})
			.await;
			assert!(has_entry(backend));
			b_registered_tx.send(()).unwrap();
			a_confirmed_rx.await.unwrap();

			// A's late confirmation must leave B's fence intact.
			assert!(has_entry(backend));
			let started = Arc::new(AtomicBool::new(false));
			let flag = started.clone();
			let attempt = AssertUnwindSafe(run_root(async move |outside| {
				dispatch_provider(outside, async move || {
					flag.store(true, Ordering::SeqCst);
				})
				.await;
			}))
			.catch_unwind()
			.await;
			let panic = attempt.expect_err("B must stay fenced after A's late confirm");
			let message = panic
				.downcast_ref::<String>()
				.map(String::as_str)
				.or_else(|| panic.downcast_ref::<&str>().copied())
				.expect("string panic payload");
			assert!(
				message.contains("unconfirmed disposal of held B rollback"),
				"unexpected panic message: {message}"
			);
			assert!(!started.load(Ordering::SeqCst));

			// Once B's own physical disposal is acknowledged, B can proceed.
			confirm(backend);
			assert!(!has_entry(backend));
			let recovered =
				run_root(async |outside| dispatch_provider(outside, async || 2_u8).await).await;
			assert_eq!(recovered, 2);
		}));

		b_registered_rx.await.unwrap();
		pending_a.confirm();
		a_confirmed_tx.send(()).unwrap();
		b_task.await.unwrap();
		assert!(!has_entry(backend));
	}

	#[test]
	fn backend_identity_query_uses_reinhardt_query() {
		use reinhardt::query::{PostgresQueryBuilder, Query, QueryStatementBuilder};
		let mut select = Query::select();
		select_backend_identity(&mut select);
		let sql = select.to_string(PostgresQueryBuilder);
		assert!(sql.starts_with("SELECT "), "{sql}");
		for needle in [
			"pg_control_system()",
			"system_id",
			"pg_backend_pid()",
			"backend_pid",
			"pg_stat_activity",
			"backend_start",
			"pg_postmaster_start_time()",
			"postmaster_start",
			"pg_is_in_recovery()",
			"in_recovery",
			"inet_server_addr()",
			"server_addr",
			"inet_server_port()",
			"server_port",
		] {
			assert!(sql.contains(needle), "missing {needle} in {sql}");
		}
		let batch = batch_probe_sql();
		assert!(batch.starts_with("SELECT "), "{batch}");
		for needle in [
			"pg_control_system()",
			"pg_postmaster_start_time()",
			"pg_is_in_recovery()",
			"inet_server_addr()",
			"inet_server_port()",
			"pg_stat_activity",
			"unnest($1::int4[], $2::text[])",
			"alive_identities",
		] {
			assert!(batch.contains(needle), "missing {needle} in {batch}");
		}
	}

	use crate::apps::execution::test_database::{DatabaseFixture, database};

	struct RoutingProxy {
		url: String,
		upstream: Arc<Mutex<String>>,
		gates: Arc<Mutex<Vec<Arc<tokio::sync::Mutex<()>>>>>,
		tasks: Arc<Mutex<Vec<tokio::task::AbortHandle>>>,
	}

	impl RoutingProxy {
		async fn start(initial_upstream_url: &str) -> Self {
			use tokio::io::{AsyncReadExt, AsyncWriteExt};

			let mut parsed = reqwest::Url::parse(initial_upstream_url).unwrap();
			let host = parsed.host_str().unwrap().to_owned();
			let port = parsed.port().unwrap();
			let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
			let proxy_port = listener.local_addr().unwrap().port();
			parsed.set_port(Some(proxy_port)).unwrap();

			let upstream = Arc::new(Mutex::new(format!("{host}:{port}")));
			let gates = Arc::new(Mutex::new(Vec::new()));
			let tasks = Arc::new(Mutex::new(Vec::new()));
			let accept_upstream = Arc::clone(&upstream);
			let accept_gates = Arc::clone(&gates);
			let accept_tasks = Arc::clone(&tasks);
			let accept = tokio::spawn(async move {
				loop {
					let Ok((client, _)) = listener.accept().await else {
						break;
					};
					let target = accept_upstream
						.lock()
						.unwrap_or_else(std::sync::PoisonError::into_inner)
						.clone();
					let Ok(server) = tokio::net::TcpStream::connect(&target).await else {
						break;
					};
					let conn_gate = Arc::new(tokio::sync::Mutex::new(()));
					accept_gates
						.lock()
						.unwrap_or_else(std::sync::PoisonError::into_inner)
						.push(Arc::clone(&conn_gate));
					let (mut client_read, mut client_write) = client.into_split();
					let (mut server_read, mut server_write) = server.into_split();
					let c2s = tokio::spawn(async move {
						let mut buf = [0u8; 8192];
						loop {
							match client_read.read(&mut buf).await {
								Ok(0) => {
									let _guard = conn_gate.lock().await;
									let _ = server_write.shutdown().await;
									break;
								}
								Ok(read) => {
									let _guard = conn_gate.lock().await;
									if server_write.write_all(&buf[..read]).await.is_err() {
										break;
									}
								}
								Err(_) => break,
							}
						}
					});
					let s2c = tokio::spawn(async move {
						let _ = tokio::io::copy(&mut server_read, &mut client_write).await;
					});
					let mut handles = accept_tasks
						.lock()
						.unwrap_or_else(std::sync::PoisonError::into_inner);
					handles.push(c2s.abort_handle());
					handles.push(s2c.abort_handle());
				}
			});
			tasks
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner)
				.push(accept.abort_handle());

			Self {
				url: parsed.to_string(),
				upstream,
				gates,
				tasks,
			}
		}

		fn set_upstream(&self, upstream_url: &str) {
			let parsed = reqwest::Url::parse(upstream_url).unwrap();
			let host = parsed.host_str().unwrap();
			let port = parsed.port().unwrap();
			*self
				.upstream
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner) = format!("{host}:{port}");
		}

		async fn pause_existing(&self) -> Vec<tokio::sync::OwnedMutexGuard<()>> {
			let snapshot: Vec<_> = self
				.gates
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner)
				.clone();
			let mut guards = Vec::with_capacity(snapshot.len());
			for gate in snapshot {
				guards.push(gate.lock_owned().await);
			}
			guards
		}
	}

	impl Drop for RoutingProxy {
		fn drop(&mut self) {
			for handle in self
				.tasks
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner)
				.drain(..)
			{
				handle.abort();
			}
		}
	}

	fn cert_url_for(port: u16, cert_dir: &std::path::Path, login: &str) -> String {
		let role = match login {
			"aidash" => "fixture-admin",
			"aidash_server" => "server",
			other => other,
		};
		let dir = cert_dir.join(role);
		let mut url = reqwest::Url::parse(&format!("postgres://127.0.0.1:{port}/aidash")).unwrap();
		url.set_username(login).unwrap();
		url.query_pairs_mut()
			.append_pair("sslmode", "verify-full")
			.append_pair("sslrootcert", &dir.join("ca.pem").to_string_lossy())
			.append_pair("sslcert", &dir.join("tls.crt").to_string_lossy())
			.append_pair("sslkey", &dir.join("tls.key").to_string_lossy());
		url.to_string()
	}

	async fn start_primary_and_standby() -> (
		reinhardt::test::testcontainers::ContainerAsync<
			reinhardt::test::testcontainers::GenericImage,
		>,
		tempfile::TempDir,
		String,
		String,
		String,
	) {
		use super::test_pki as pki;
		use reinhardt::test::testcontainers::{
			GenericImage, ImageExt,
			core::{ExecCommand, IntoContainerPort, WaitFor},
			runners::AsyncRunner,
		};

		let certificates = pki::provision();
		let files = certificates.path().join("postgres");
		let hba = "local all all trust\nlocal replication all trust\nhostssl all all all cert clientname=DN map=workloads\nhost all all all reject\n";
		let ident = concat!(
			"workloads \"CN=fixture-admin\" aidash\n",
			"workloads \"CN=migration\" aidash_owner\n",
			"workloads \"CN=server\" aidash_server\n",
			"workloads \"CN=worker,OU=default\" aidash_worker\n",
			"workloads \"CN=egress-gateway,OU=default\" aidash_egress\n",
			"workloads \"CN=preview-gateway,OU=default\" aidash_preview\n",
			"workloads \"CN=memory-recovery,OU=default\" aidash_memory_recovery\n",
			"workloads \"CN=activity,OU=default\" aidash_observer\n",
		);
		let mut image = GenericImage::new("aidash-orm-test-postgres", "17-pg-jsonschema-0.3.4")
			.with_exposed_port(5432.tcp())
			.with_exposed_port(5433.tcp())
			.with_wait_for(WaitFor::message_on_stderr(
				"listening on IPv4 address \"0.0.0.0\", port 5432",
			))
			.with_entrypoint("/bin/sh")
			.with_cmd([
				"-ec",
				"chown postgres /tmp/ca.pem /tmp/tls.crt /tmp/tls.key /tmp/hba /tmp/ident && \
				 chmod 644 /tmp/ca.pem /tmp/tls.crt /tmp/hba /tmp/ident && chmod 600 /tmp/tls.key && \
				 exec aidash-postgres-entrypoint postgres -c wal_level=replica -c max_wal_senders=4 \
				 -c max_connections=400 -c max_worker_processes=256 -c ssl=on \
				 -c ssl_ca_file=/tmp/ca.pem -c ssl_cert_file=/tmp/tls.crt -c ssl_key_file=/tmp/tls.key \
				 -c hba_file=/tmp/hba -c ident_file=/tmp/ident",
			])
			.with_env_var("POSTGRES_USER", "aidash")
			.with_env_var("POSTGRES_DB", "aidash")
			.with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
			.with_copy_to("/tmp/hba", hba.as_bytes().to_vec())
			.with_copy_to("/tmp/ident", ident.as_bytes().to_vec())
			.with_startup_timeout(Duration::from_secs(120));
		for name in ["ca.pem", "tls.key", "tls.crt"] {
			image = image.with_copy_to(format!("/tmp/{name}"), files.join(name));
		}
		let container = image.start().await.unwrap();
		let primary_port = container.get_host_port_ipv4(5432).await.unwrap();
		let standby_port = container.get_host_port_ipv4(5433).await.unwrap();
		let primary_admin_url = cert_url_for(primary_port, certificates.path(), "aidash");
		let primary_server_url = cert_url_for(primary_port, certificates.path(), "aidash_server");
		let standby_server_url = cert_url_for(standby_port, certificates.path(), "aidash_server");

		let admin_pool = tokio::time::timeout(Duration::from_secs(30), async {
			loop {
				if let Ok(pool) = sqlx::PgPool::connect(&primary_admin_url).await {
					break pool;
				}
				tokio::time::sleep(Duration::from_millis(100)).await;
			}
		})
		.await
		.expect("primary PostgreSQL readiness");
		sqlx::raw_sql(include_str!("../../../deploy/postgres/workload-roles.sql"))
			.execute(&admin_pool)
			.await
			.unwrap();
		sqlx::raw_sql(
			"CREATE TABLE public.disposal_lock (id integer PRIMARY KEY, label text NOT NULL); \
			 INSERT INTO public.disposal_lock (id, label) VALUES (1, 'Default'); \
			 GRANT SELECT, UPDATE ON public.disposal_lock TO aidash_server;",
		)
		.execute(&admin_pool)
		.await
		.unwrap();

		let mut start_standby = container
			.exec(ExecCommand::new([
				"su",
				"-",
				"postgres",
				"-c",
				"rm -rf /tmp/standby && \
				 pg_basebackup -h /var/run/postgresql -p 5432 -D /tmp/standby -R -Fp -Xs -U aidash && \
				 chmod 700 /tmp/standby && \
				 /usr/lib/postgresql/17/bin/pg_ctl -D /tmp/standby -o '-p 5433 -c hot_standby=on -c listen_addresses=0.0.0.0 \
				 -c max_connections=400 -c max_worker_processes=256 -c ssl=on \
				 -c ssl_ca_file=/tmp/ca.pem -c ssl_cert_file=/tmp/tls.crt -c ssl_key_file=/tmp/tls.key \
				 -c hba_file=/tmp/hba -c ident_file=/tmp/ident' -l /tmp/standby.log start || { cat /tmp/standby.log >&2; exit 1; }",
			]))
			.await
			.unwrap();
		let stdout =
			String::from_utf8_lossy(&start_standby.stdout_to_vec().await.unwrap()).into_owned();
		let stderr =
			String::from_utf8_lossy(&start_standby.stderr_to_vec().await.unwrap()).into_owned();
		let exit_code = tokio::time::timeout(Duration::from_secs(10), async {
			loop {
				if let Some(code) = start_standby.exit_code().await.unwrap() {
					return code;
				}
				tokio::time::sleep(Duration::from_millis(50)).await;
			}
		})
		.await
		.expect("standby exec exit code");
		assert_eq!(
			exit_code, 0,
			"pg_basebackup standby start failed: stdout={stdout} stderr={stderr}"
		);

		let standby_opts = crate::database::workload::options(&standby_server_url).unwrap();
		tokio::time::timeout(Duration::from_secs(30), async {
			loop {
				if let Ok(mut conn) = sqlx::PgConnection::connect_with(&standby_opts).await
					&& sqlx::query_scalar::<_, i32>(
						"SELECT id FROM public.disposal_lock WHERE id = 1",
					)
					.fetch_optional(&mut conn)
					.await
					.ok()
					.flatten() == Some(1)
				{
					break;
				}
				tokio::time::sleep(Duration::from_millis(100)).await;
			}
		})
		.await
		.expect("standby PostgreSQL replication readiness");
		admin_pool.close().await;

		(
			container,
			certificates,
			primary_admin_url,
			primary_server_url,
			standby_server_url,
		)
	}

	fn nowait_label_sql() -> String {
		use reinhardt::query::{
			Alias, Expr, ExprTrait, LockBehavior, LockType, PostgresQueryBuilder, Query,
			QueryStatementBuilder,
		};
		Query::select()
			.column(Alias::new("label"))
			.from(Alias::new("nodes"))
			.and_where(Expr::col("tenant").eq("acme"))
			.and_where(Expr::col("is_default").eq(true))
			.lock(LockType::Update)
			.lock_behavior(LockBehavior::Nowait)
			.to_string(PostgresQueryBuilder)
	}

	async fn assert_nowait_locked(
		db: &DatabaseFixture,
		scope: &aidash_application::tenancy::TenancyScope,
		sql: &str,
	) {
		let mut observer = db.begin_in(scope).await;
		let err = crate::database::native::query_scalar::<String>(sql)
			.scalar_one(&mut *observer)
			.await
			.expect_err("row lock must remain held until physical backend disposal");
		observer.rollback().await.unwrap();
		assert!(
			err.has_database_code("55P03"),
			"expected lock_not_available (55P03), got {err:?}"
		);
	}

	async fn assert_nowait_unlocked(
		db: &DatabaseFixture,
		scope: &aidash_application::tenancy::TenancyScope,
		sql: &str,
	) {
		let mut observer = db.begin_in(scope).await;
		let label = tokio::time::timeout(
			Duration::from_secs(1),
			crate::database::native::query_scalar::<String>(sql).scalar_one(&mut *observer),
		)
		.await
		.expect("NOWAIT lock must succeed immediately after backend termination")
		.unwrap();
		assert_eq!(label, "Default");
		observer.rollback().await.unwrap();
	}

	fn lock_row_and_report_identity(
		pool: crate::database::native::Pool,
		scope: aidash_application::tenancy::TenancyScope,
		identity_tx: tokio::sync::oneshot::Sender<BackendIdentity>,
		started: Arc<tokio::sync::Notify>,
		hold_before_ready: Option<Duration>,
		advisory_lock_key: Option<i64>,
	) -> std::pin::Pin<Box<dyn Future<Output = crate::Result<()>> + Send + 'static>> {
		Box::pin(async move {
			use reinhardt::query::{
				Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
			};
			let mut tx = pool.begin(&scope).await?;
			let update = Query::update()
				.table(Alias::new("nodes"))
				.value_expr(Alias::new("label"), Expr::value("Uncommitted"))
				.and_where(Expr::col("tenant").eq("acme"))
				.and_where(Expr::col("is_default").eq(true))
				.to_string(PostgresQueryBuilder);
			assert_eq!(
				crate::database::native::query(&update)
					.execute(&mut *tx)
					.await?
					.rows_affected(),
				1
			);
			if let Some(lock_key) = advisory_lock_key {
				// Session-level advisory locks survive SQLx's pre-hook ROLLBACK
				// and stay held until PostgreSQL terminates the backend.
				let sql = Query::select()
					.expr(Expr::cust(format!("pg_advisory_lock({lock_key})")))
					.to_string(PostgresQueryBuilder);
				tx.execute(&sql, vec![]).await?;
			}
			let mut select = Query::select();
			select_backend_identity(&mut select);
			let sql = select.to_string(PostgresQueryBuilder);
			let row = tx.fetch_one(&sql, vec![]).await?;
			let identity =
				BackendIdentity::from_row(&row).map_err(reinhardt::core::exception::Error::from)?;
			if let Some(wait) = hold_before_ready {
				tokio::time::sleep(wait).await;
			}
			let _ = identity_tx.send(identity);
			started.notify_one();
			std::future::pending::<()>().await;
			drop(tx);
			Ok(())
		})
	}

	async fn try_advisory_lock(
		options: &sqlx::postgres::PgConnectOptions,
		lock_key: i64,
		unlock_if_acquired: bool,
	) -> bool {
		let mut conn = sqlx::PgConnection::connect_with(options).await.unwrap();
		let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
			.bind(lock_key)
			.fetch_one(&mut conn)
			.await
			.unwrap();
		if acquired && unlock_if_acquired {
			let _: bool = sqlx::query_scalar("SELECT pg_advisory_unlock($1)")
				.bind(lock_key)
				.fetch_one(&mut conn)
				.await
				.unwrap();
		}
		acquired
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn cancelled_child_drains_when_max_lifetime_skips_after_release(
		#[future] database: DatabaseFixture,
	) {
		let db = database.await;
		let scope = db.tenant("acme").await;
		let observer_scope = db.tenant("acme").await;
		let direct_options = crate::database::workload::options(&db.url).unwrap();
		let proxy = crate::database::native::tests::DelayProxy::start(&db.url).await;
		let hook = crate::database::runtime::TestReleaseHook::default();
		let pool = crate::database::runtime::open_for_test(
			&proxy.url,
			2,
			Duration::from_millis(120),
			hook.clone(),
		)
		.await
		.unwrap();
		let supervisor = aidash_application::task_group::DrainSupervisor::new(1);
		let started = Arc::new(tokio::sync::Notify::new());
		let (identity_tx, identity_rx) = tokio::sync::oneshot::channel();
		let baseline = in_flight_count();
		let nowait_sql = nowait_label_sql();

		let mut parent = Box::pin(crate::database::provider_io::join_isolated_under(
			&supervisor,
			[lock_row_and_report_identity(
				pool,
				scope,
				identity_tx,
				Arc::clone(&started),
				Some(Duration::from_millis(180)),
				None,
			)],
		));
		assert!(futures_util::poll!(&mut parent).is_pending());
		let identity = identity_rx.await.unwrap();
		started.notified().await;

		let pause = proxy.pause().await;
		drop(parent);

		tokio::time::timeout(Duration::from_secs(2), async {
			while in_flight_count() == baseline {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("cancelled child must register IN_FLIGHT hold");
		assert_nowait_locked(&db, &observer_scope, &nowait_sql).await;
		assert!(backend_alive(&direct_options, &identity).await.unwrap());

		let mut drain = Box::pin(supervisor.abort_and_drain());
		assert!(
			tokio::time::timeout(Duration::from_millis(200), &mut drain)
				.await
				.is_err(),
			"drain must stay pending while max-lifetime backend still holds row lock"
		);
		assert_eq!(supervisor.active_count(), 1);
		assert_eq!(in_flight_count(), baseline + 1);
		assert_eq!(hook.calls.load(Ordering::SeqCst), 0);

		drop(pause);
		let drained = tokio::time::timeout(Duration::from_secs(5), drain)
			.await
			.expect("observer must confirm max-lifetime backend termination");
		assert_eq!(supervisor.next_generation(drained).unwrap().generation(), 2);
		assert_eq!(supervisor.active_count(), 0);
		assert_eq!(in_flight_count(), baseline);
		assert_eq!(hook.calls.load(Ordering::SeqCst), 0);
		assert!(!backend_alive(&direct_options, &identity).await.unwrap());
		assert_nowait_unlocked(&db, &observer_scope, &nowait_sql).await;
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn cancelled_child_drains_when_pool_close_skips_after_release(
		#[future] database: DatabaseFixture,
	) {
		let db = database.await;
		let scope = db.tenant("acme").await;
		let observer_scope = db.tenant("acme").await;
		let direct_options = crate::database::workload::options(&db.url).unwrap();
		let proxy = crate::database::native::tests::DelayProxy::start(&db.url).await;
		let hook = crate::database::runtime::TestReleaseHook::default();
		let pool = crate::database::runtime::open_for_test(
			&proxy.url,
			2,
			Duration::from_secs(60),
			hook.clone(),
		)
		.await
		.unwrap();
		#[allow(clippy::disallowed_methods)] // Test drives SQLx pool shutdown directly.
		let driver = pool.driver().clone();
		let supervisor = aidash_application::task_group::DrainSupervisor::new(1);
		let started = Arc::new(tokio::sync::Notify::new());
		let (identity_tx, identity_rx) = tokio::sync::oneshot::channel();
		let baseline = in_flight_count();
		let nowait_sql = nowait_label_sql();

		let mut parent = Box::pin(crate::database::provider_io::join_isolated_under(
			&supervisor,
			[lock_row_and_report_identity(
				pool,
				scope,
				identity_tx,
				Arc::clone(&started),
				None,
				None,
			)],
		));
		assert!(futures_util::poll!(&mut parent).is_pending());
		let identity = identity_rx.await.unwrap();
		started.notified().await;

		let close_driver = driver.clone();
		let close_task = tokio::spawn(async move {
			close_driver.close().await;
		});
		tokio::time::timeout(Duration::from_secs(2), async {
			while !driver.is_closed() {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("pool must enter closed state");

		let pause = proxy.pause().await;
		drop(parent);

		tokio::time::timeout(Duration::from_secs(2), async {
			while in_flight_count() == baseline {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("cancelled child must register IN_FLIGHT hold");
		assert_nowait_locked(&db, &observer_scope, &nowait_sql).await;
		assert!(backend_alive(&direct_options, &identity).await.unwrap());

		let mut drain = Box::pin(supervisor.abort_and_drain());
		assert!(
			tokio::time::timeout(Duration::from_millis(200), &mut drain)
				.await
				.is_err(),
			"drain must stay pending while closed-pool backend still holds row lock"
		);
		assert_eq!(supervisor.active_count(), 1);
		assert_eq!(in_flight_count(), baseline + 1);
		assert_eq!(hook.calls.load(Ordering::SeqCst), 0);

		drop(pause);
		let drained = tokio::time::timeout(Duration::from_secs(5), drain)
			.await
			.expect("observer must confirm closed-pool backend termination");
		close_task.await.unwrap();
		assert_eq!(supervisor.next_generation(drained).unwrap().generation(), 2);
		assert_eq!(supervisor.active_count(), 0);
		assert_eq!(in_flight_count(), baseline);
		assert_eq!(hook.calls.load(Ordering::SeqCst), 0);
		assert!(!backend_alive(&direct_options, &identity).await.unwrap());
		assert_nowait_unlocked(&db, &observer_scope, &nowait_sql).await;
	}

	#[rstest::rstest]
	#[case::after_identity_lookup(true)]
	#[case::before_identity_lookup(false)]
	#[tokio::test]
	async fn cancelled_child_fences_until_termination_after_injected_release_failure(
		#[case] after_identity: bool,
		#[future] database: DatabaseFixture,
	) {
		let db = database.await;
		let scope = db.tenant("acme").await;
		let observer_scope = db.tenant("acme").await;
		let direct_options = crate::database::workload::options(&db.url).unwrap();
		let proxy = crate::database::native::tests::DelayProxy::start(&db.url).await;
		let fault = crate::database::runtime::ReleaseFault::default();
		let hook = crate::database::runtime::TestReleaseHook {
			after_identity: after_identity.then(|| fault.clone()),
			before_identity: (!after_identity).then(|| fault.clone()),
			..Default::default()
		};
		let pool = crate::database::runtime::open_for_test(
			&proxy.url,
			2,
			Duration::from_secs(60),
			hook.clone(),
		)
		.await
		.unwrap();
		let supervisor = aidash_application::task_group::DrainSupervisor::new(1);
		let started = Arc::new(tokio::sync::Notify::new());
		let (identity_tx, identity_rx) = tokio::sync::oneshot::channel();
		let baseline = in_flight_count();
		let nowait_sql = nowait_label_sql();

		let advisory_lock_key = after_identity.then_some(2015_0234_i64);
		let mut parent = Box::pin(crate::database::provider_io::join_isolated_under(
			&supervisor,
			[lock_row_and_report_identity(
				pool,
				scope,
				identity_tx,
				Arc::clone(&started),
				None,
				advisory_lock_key,
			)],
		));
		assert!(futures_util::poll!(&mut parent).is_pending());
		let identity = identity_rx.await.unwrap();
		started.notified().await;

		let pause = if after_identity {
			drop(parent);
			tokio::time::timeout(Duration::from_secs(2), fault.key_ready.notified())
				.await
				.expect("after_release must reach identity lookup fault");
			let pause = proxy.pause().await;
			fault.proceed.notify_one();
			pause
		} else {
			let pause = proxy.pause().await;
			drop(parent);
			tokio::time::timeout(Duration::from_secs(2), fault.key_ready.notified())
				.await
				.expect("after_release must reach pre-identity fault");
			fault.proceed.notify_one();
			pause
		};

		tokio::time::timeout(Duration::from_secs(2), hook.finished.notified())
			.await
			.expect("after_release must finish returning its injected error");
		assert_eq!(hook.calls.load(Ordering::SeqCst), 1);
		assert_eq!(in_flight_count(), baseline + 1);
		if let Some(lock_key) = advisory_lock_key {
			// SQLx rolled back the transaction before calling after_release, so
			// the session advisory lock proves the backend itself still lives.
			assert!(
				!try_advisory_lock(&direct_options, lock_key, true).await,
				"session advisory lock must remain held until backend terminates"
			);
		} else {
			assert_nowait_locked(&db, &observer_scope, &nowait_sql).await;
		}
		assert!(backend_alive(&direct_options, &identity).await.unwrap());

		// Even though after_release already failed and requested close,
		// drain must remain fenced until PostgreSQL terminates this exact backend.
		let mut drain = Box::pin(supervisor.abort_and_drain());
		assert!(
			tokio::time::timeout(Duration::from_millis(200), &mut drain)
				.await
				.is_err(),
			"drain must stay pending until failed connection physically terminates"
		);
		assert_eq!(supervisor.active_count(), 1);
		assert_eq!(in_flight_count(), baseline + 1);

		drop(pause);
		let drained = tokio::time::timeout(Duration::from_secs(5), drain)
			.await
			.expect("observer must confirm backend termination after injected failure");
		assert_eq!(supervisor.next_generation(drained).unwrap().generation(), 2);
		assert_eq!(supervisor.active_count(), 0);
		assert_eq!(in_flight_count(), baseline);
		assert!(!backend_alive(&direct_options, &identity).await.unwrap());
		if let Some(lock_key) = advisory_lock_key {
			assert!(
				try_advisory_lock(&direct_options, lock_key, true).await,
				"session advisory lock must release once backend terminates"
			);
		}
		assert_nowait_unlocked(&db, &observer_scope, &nowait_sql).await;
	}

	#[tokio::test]
	async fn failover_probe_to_standby_with_same_cluster_id_keeps_hold_until_original_terminates() {
		let (_container, _certs, _primary_admin_url, primary_server_url, standby_server_url) =
			start_primary_and_standby().await;
		let primary_opts = crate::database::workload::options(&primary_server_url).unwrap();
		let standby_opts = crate::database::workload::options(&standby_server_url).unwrap();
		let proxy = RoutingProxy::start(&primary_server_url).await;
		let fault = crate::database::runtime::ReleaseFault::default();
		let hook = crate::database::runtime::TestReleaseHook {
			before_identity: Some(fault.clone()),
			..Default::default()
		};
		let pool = crate::database::runtime::open_for_test(
			&proxy.url,
			2,
			Duration::from_secs(60),
			hook.clone(),
		)
		.await
		.unwrap();
		let supervisor = aidash_application::task_group::DrainSupervisor::new(1);
		let started = Arc::new(tokio::sync::Notify::new());
		let child_started = Arc::clone(&started);
		let (identity_tx, identity_rx) = tokio::sync::oneshot::channel();
		let baseline = in_flight_count();
		let child_pool = pool.clone();

		let child: std::pin::Pin<Box<dyn Future<Output = crate::Result<()>> + Send + 'static>> =
			Box::pin(async move {
				use reinhardt::query::{
					Alias, Expr, ExprTrait, LockBehavior, LockType, PostgresQueryBuilder, Query,
					QueryStatementBuilder,
				};
				let mut tx = child_pool
					.begin(&aidash_application::tenancy::TEST_FIXTURE)
					.await?;
				let lock_sql = Query::select()
					.column(Alias::new("label"))
					.from(Alias::new("disposal_lock"))
					.and_where(Expr::col("id").eq(1))
					.lock(LockType::Update)
					.lock_behavior(LockBehavior::Nowait)
					.to_string(PostgresQueryBuilder);
				let label: String = crate::database::native::query_scalar(&lock_sql)
					.scalar_one(&mut *tx)
					.await?;
				assert_eq!(label, "Default");
				let mut select = Query::select();
				select_backend_identity(&mut select);
				let sql = select.to_string(PostgresQueryBuilder);
				let row = tx.fetch_one(&sql, vec![]).await?;
				let identity = BackendIdentity::from_row(&row)
					.map_err(reinhardt::core::exception::Error::from)?;
				let _ = identity_tx.send(identity);
				child_started.notify_one();
				std::future::pending::<()>().await;
				drop(tx);
				Ok(())
			});
		let mut parent = Box::pin(crate::database::provider_io::join_isolated_under(
			&supervisor,
			[child],
		));
		assert!(futures_util::poll!(&mut parent).is_pending());
		let identity = identity_rx.await.unwrap();
		started.notified().await;

		// Confirm the standby is a real physical replica sharing the exact same
		// cluster system_identifier, yet reports the primary backend as absent.
		let mut standby_conn = sqlx::PgConnection::connect_with(&standby_opts)
			.await
			.unwrap();
		let (standby_instance, standby_alive) = query_batch_alive(
			&mut standby_conn,
			&[identity.key.backend_pid],
			&[identity.backend_start.clone()],
		)
		.await
		.unwrap();
		assert_eq!(standby_instance.system_id, identity.instance.system_id);
		assert!(!identity.instance.in_recovery);
		assert!(standby_instance.in_recovery);
		assert_ne!(
			standby_instance.postmaster_start,
			identity.instance.postmaster_start
		);
		assert!(
			standby_alive.is_empty(),
			"standby pg_stat_activity must not contain primary backend"
		);
		drop(standby_conn);

		// Pause the existing primary socket and redirect new observer dials to
		// the standby sharing the same system_identifier.
		let held_primary = proxy.pause_existing().await;
		proxy.set_upstream(&standby_server_url);
		drop(parent);
		tokio::time::timeout(Duration::from_secs(2), fault.key_ready.notified())
			.await
			.expect("after_release must reach pre-identity fault");
		fault.proceed.notify_one();
		tokio::time::timeout(Duration::from_secs(2), hook.finished.notified())
			.await
			.expect("after_release must finish");

		tokio::time::timeout(Duration::from_secs(3), async {
			while !matches!(
				blocker_for(identity.key),
				Some(ProbeBlocker::InstanceMismatch { .. })
			) {
				tokio::time::sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("observer probing standby must record InstanceMismatch blocker");

		let mut drain = Box::pin(supervisor.abort_and_drain());
		assert!(
			tokio::time::timeout(Duration::from_millis(250), &mut drain)
				.await
				.is_err(),
			"standby probe with matching system_identifier must never release the drain fence"
		);
		assert_eq!(supervisor.active_count(), 1);
		assert_eq!(in_flight_count(), baseline + 1);
		assert!(matches!(
			blocker_for(identity.key),
			Some(ProbeBlocker::InstanceMismatch { ref expected, ref observed })
				if expected == &identity.instance && observed == &standby_instance
		));

		let mut primary_obs = sqlx::PgConnection::connect_with(&primary_opts)
			.await
			.unwrap();
		let lock_err = sqlx::query_scalar::<_, String>(
			"SELECT label FROM public.disposal_lock WHERE id = 1 FOR UPDATE NOWAIT",
		)
		.fetch_one(&mut primary_obs)
		.await
		.expect_err("primary row lock must still be held");
		assert_eq!(
			lock_err.as_database_error().unwrap().code().as_deref(),
			Some("55P03")
		);
		drop(primary_obs);

		// Redirect observer back to the original primary while its backend is
		// still alive: InstanceMismatch clears, yet hold stays fenced.
		proxy.set_upstream(&primary_server_url);
		tokio::time::timeout(Duration::from_secs(3), async {
			while blocker_for(identity.key).is_some() {
				tokio::time::sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("observer returning to original primary must clear InstanceMismatch");
		assert!(
			tokio::time::timeout(Duration::from_millis(200), &mut drain)
				.await
				.is_err(),
			"drain must stay pending while original primary backend still lives"
		);
		assert_eq!(in_flight_count(), baseline + 1);

		// Allow Terminate to reach the original primary backend.
		drop(held_primary);
		let drained = tokio::time::timeout(Duration::from_secs(5), drain)
			.await
			.expect("original primary termination must release the drain fence");
		assert_eq!(supervisor.next_generation(drained).unwrap().generation(), 2);
		assert_eq!(supervisor.active_count(), 0);
		assert_eq!(in_flight_count(), baseline);
		let mut primary_obs = sqlx::PgConnection::connect_with(&primary_opts)
			.await
			.unwrap();
		let label: String = sqlx::query_scalar(
			"SELECT label FROM public.disposal_lock WHERE id = 1 FOR UPDATE NOWAIT",
		)
		.fetch_one(&mut primary_obs)
		.await
		.expect("primary row lock must be immediately acquirable after drain");
		assert_eq!(label, "Default");
		pool.close().await;
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn bounded_observer_batches_many_held_disposals_without_exceeding_budget(
		#[future] database: DatabaseFixture,
	) {
		const CHILDREN: usize = 12;

		let db = database.await;
		let proxy = RoutingProxy::start(&db.url).await;
		let proxy_opts = crate::database::workload::options(&proxy.url).unwrap();
		let endpoint = EndpointKey::from_options(&proxy_opts);
		let stats = endpoint_stats(&endpoint);
		stats.active_connections.store(0, Ordering::SeqCst);
		stats.peak_connections.store(0, Ordering::SeqCst);
		stats.batch_queries.store(0, Ordering::SeqCst);

		let hook = crate::database::runtime::TestReleaseHook::default();
		let pool = crate::database::runtime::open_for_test(
			&proxy.url,
			CHILDREN as u32,
			Duration::from_secs(60),
			hook,
		)
		.await
		.unwrap();
		let supervisor = aidash_application::task_group::DrainSupervisor::new(1);
		let baseline = in_flight_count();
		let mut identities = Vec::with_capacity(CHILDREN);
		let mut ready_signals = Vec::with_capacity(CHILDREN);
		let mut loops = Vec::with_capacity(CHILDREN);

		for index in 0..CHILDREN {
			let scope = db.tenant("acme").await;
			let child_pool = pool.clone();
			let started = Arc::new(tokio::sync::Notify::new());
			let child_started = Arc::clone(&started);
			let (identity_tx, identity_rx) = tokio::sync::oneshot::channel();
			let lock_key = 2015_0300_i64 + index as i64;
			let child: std::pin::Pin<Box<dyn Future<Output = crate::Result<()>> + Send + 'static>> =
				Box::pin(async move {
					use reinhardt::query::{
						Expr, PostgresQueryBuilder, Query, QueryStatementBuilder,
					};
					let mut tx = child_pool.begin(&scope).await?;
					let lock_sql = Query::select()
						.expr(Expr::cust(format!("pg_advisory_lock({lock_key})")))
						.to_string(PostgresQueryBuilder);
					tx.execute(&lock_sql, vec![]).await?;
					let mut select = Query::select();
					select_backend_identity(&mut select);
					let sql = select.to_string(PostgresQueryBuilder);
					let row = tx.fetch_one(&sql, vec![]).await?;
					let identity = BackendIdentity::from_row(&row)
						.map_err(reinhardt::core::exception::Error::from)?;
					let _ = identity_tx.send(identity);
					child_started.notify_one();
					std::future::pending::<()>().await;
					drop(tx);
					Ok(())
				});
			ready_signals.push(started);
			identities.push(identity_rx);
			loops.push(child);
		}

		let mut parent = Box::pin(crate::database::provider_io::join_isolated_under(
			&supervisor,
			loops,
		));
		assert!(futures_util::poll!(&mut parent).is_pending());
		let mut collected = Vec::with_capacity(CHILDREN);
		for (rx, started) in identities.into_iter().zip(ready_signals) {
			collected.push(rx.await.unwrap());
			started.notified().await;
		}
		assert_eq!(pool.usage().open, CHILDREN as u32);

		// Saturate the global observer budget first: saturation must report a
		// blocker and keep all 12 holds intact, never releasing early.
		let saturated = Arc::clone(&*OBSERVER_BUDGET)
			.acquire_many_owned(OBSERVER_MAX_TOTAL_CONNECTIONS as u32)
			.await
			.unwrap();
		let held_children = proxy.pause_existing().await;
		drop(parent);

		tokio::time::timeout(Duration::from_secs(3), async {
			while in_flight_count() < baseline + CHILDREN {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("all 12 cancelled children must register IN_FLIGHT holds");
		tokio::time::timeout(Duration::from_secs(2), async {
			while !matches!(
				blocker_for(collected[0].key),
				Some(ProbeBlocker::ObserverBudgetSaturated)
			) {
				tokio::time::sleep(Duration::from_millis(15)).await;
			}
		})
		.await
		.expect("saturated observer budget must record ObserverBudgetSaturated");
		assert_eq!(in_flight_count(), baseline + CHILDREN);
		assert_eq!(supervisor.active_count(), CHILDREN);
		assert_eq!(stats.peak_connections.load(Ordering::SeqCst), 0);

		// Release the observer budget while all 12 child sockets stay paused:
		// a single dedicated observer connection batches all 12 identities at a
		// bounded query rate without borrowing from the saturated work pool.
		drop(saturated);
		tokio::time::timeout(Duration::from_secs(2), async {
			while stats.batch_queries.load(Ordering::SeqCst) == 0 {
				tokio::time::sleep(Duration::from_millis(15)).await;
			}
		})
		.await
		.expect("observer must begin batch probing once budget frees");
		let queries_start = stats.batch_queries.load(Ordering::SeqCst);
		tokio::time::sleep(Duration::from_millis(450)).await;
		let queries_delta = stats.batch_queries.load(Ordering::SeqCst) - queries_start;
		assert_eq!(
			stats.peak_connections.load(Ordering::SeqCst),
			1,
			"all 12 held disposals must share one dedicated observer connection"
		);
		assert_eq!(stats.active_connections.load(Ordering::SeqCst), 1);
		assert!(
			(1..=6).contains(&queries_delta),
			"expected bounded batched query rate (~4-5 queries in 450ms), observed {queries_delta}"
		);
		assert_eq!(in_flight_count(), baseline + CHILDREN);
		assert_eq!(supervisor.active_count(), CHILDREN);

		// Unblock all 12 child sockets: the single batched observer confirms
		// every backend and releases all 12 holds.
		drop(held_children);
		let drained = tokio::time::timeout(Duration::from_secs(5), supervisor.abort_and_drain())
			.await
			.expect("single batched observer must confirm all 12 terminated backends");
		assert_eq!(supervisor.next_generation(drained).unwrap().generation(), 2);
		assert_eq!(supervisor.active_count(), 0);
		assert_eq!(in_flight_count(), baseline);
		tokio::time::timeout(Duration::from_secs(2), async {
			while stats.active_connections.load(Ordering::SeqCst) != 0 {
				tokio::time::sleep(Duration::from_millis(15)).await;
			}
		})
		.await
		.expect("observer must drop its dedicated connection once idle");
		pool.close().await;
	}
}
