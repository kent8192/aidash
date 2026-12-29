//! Tracks unconfirmed `OutsideTx` database disposals until PostgreSQL's
//! `after_release` confirms rollback and session reset (ADR 0234).
use aidash_application::{
	outside_tx::DisposalFence,
	task_group::{DisposalHold, LeaseEnding, SharedLease},
};
use sqlx::Connection as _;
use std::{
	collections::{HashMap, HashSet, VecDeque},
	future::Future,
	sync::{
		Arc, LazyLock, Mutex,
		atomic::{AtomicBool, AtomicU64, Ordering},
	},
	time::{Duration, Instant},
};

#[cfg(test)]
use std::sync::atomic::AtomicUsize;

#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub(in crate::database) struct BackendKey {
	pub(in crate::database) system_id: i64,
	pub(in crate::database) backend_pid: i32,
}

/// Server-level attributes that uniquely attest the originating running
/// PostgreSQL postmaster instance (distinguishing it from a physical-replication
/// `pg_basebackup` standby, promoted replica, or restarted server sharing the
/// same `system_identifier`).
///
/// `in_recovery` is diagnostic metadata only and is excluded from `Eq`/`Hash`
/// because PostgreSQL's `pg_promote()` flips `pg_is_in_recovery()` from `true`
/// to `false` on the same running postmaster instance.
#[derive(Debug, Clone)]
pub(in crate::database) struct InstanceIdentity {
	pub(in crate::database) system_id: i64,
	pub(in crate::database) postmaster_start: String,
	pub(in crate::database) in_recovery: bool,
	pub(in crate::database) server_addr: Option<String>,
	pub(in crate::database) server_port: Option<i32>,
}

impl InstanceIdentity {
	fn stable_key(&self) -> (i64, &str, Option<&str>, Option<i32>) {
		(
			self.system_id,
			self.postmaster_start.as_str(),
			self.server_addr.as_deref(),
			self.server_port,
		)
	}
}

impl PartialEq for InstanceIdentity {
	fn eq(&self, other: &Self) -> bool {
		self.stable_key() == other.stable_key()
	}
}

impl Eq for InstanceIdentity {}

impl std::hash::Hash for InstanceIdentity {
	fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
		self.stable_key().hash(state);
	}
}

/// Exact backend generation plus originating PostgreSQL instance identity.
#[derive(Debug, Clone, Eq, PartialEq)]
pub(in crate::database) struct BackendIdentity {
	pub(in crate::database) key: BackendKey,
	pub(in crate::database) backend_start: String,
	pub(in crate::database) instance: InstanceIdentity,
}

/// Distinguishes pending disposals across replication members, restarted
/// postmasters, and reused PIDs even when `system_identifier` and
/// `backend_pid` collide.
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
enum DisposalKey {
	Identity {
		key: BackendKey,
		backend_start: String,
		instance: InstanceIdentity,
	},
	#[cfg(test)]
	BackendOnly(BackendKey),
}

impl DisposalKey {
	fn from_identity(identity: &BackendIdentity) -> Self {
		Self::Identity {
			key: identity.key,
			backend_start: identity.backend_start.clone(),
			instance: identity.instance.clone(),
		}
	}

	#[cfg(test)]
	fn backend_key(&self) -> BackendKey {
		match self {
			Self::Identity { key, .. } => *key,
			#[cfg(test)]
			Self::BackendOnly(key) => *key,
		}
	}
}

/// Full `IN_FLIGHT` map key ensuring neither a different PostgreSQL member nor
/// a newer checkout generation can overwrite and drop an unconfirmed hold.
#[derive(Debug, Clone, Eq, PartialEq, Hash)]
struct StorageKey {
	disposal: DisposalKey,
	generation: u64,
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

struct FairBudgetState {
	in_use: usize,
	queue: VecDeque<tokio::sync::oneshot::Sender<BudgetPermit>>,
}

/// Fair FIFO bounded connection budget for dedicated cleanup observers.
///
/// When no other endpoint is waiting, an active observer keeps its permit and
/// warm TLS connection across `WATCH_POLL` sleeps. As soon as another endpoint
/// queues for a permit, `has_waiters` flips to `true` and `yield_notify` wakes
/// sleeping observers so they close their connection and hand off permits in
/// strict FIFO order.
struct FairBudget {
	max: usize,
	has_waiters: AtomicBool,
	yield_notify: tokio::sync::Notify,
	state: Mutex<FairBudgetState>,
}

enum BudgetAttempt {
	Acquired(BudgetPermit),
	Queued(tokio::sync::oneshot::Receiver<BudgetPermit>),
}

struct BudgetPermit {
	budget: Option<Arc<FairBudget>>,
}

impl Drop for BudgetPermit {
	fn drop(&mut self) {
		let Some(budget) = self.budget.take() else {
			return;
		};
		let mut state = budget.lock();
		while let Some(tx) = state.queue.pop_front() {
			if tx.is_closed() {
				continue;
			}
			let next = BudgetPermit {
				budget: Some(Arc::clone(&budget)),
			};
			match tx.send(next) {
				Ok(()) => {
					budget
						.has_waiters
						.store(!state.queue.is_empty(), Ordering::Release);
					return;
				}
				Err(mut unsent) => {
					unsent.budget.take();
				}
			}
		}
		state.in_use -= 1;
		budget.has_waiters.store(false, Ordering::Release);
	}
}

impl FairBudget {
	fn new(max: usize) -> Self {
		Self {
			max,
			has_waiters: AtomicBool::new(false),
			yield_notify: tokio::sync::Notify::new(),
			state: Mutex::new(FairBudgetState {
				in_use: 0,
				queue: VecDeque::new(),
			}),
		}
	}

	fn lock(&self) -> std::sync::MutexGuard<'_, FairBudgetState> {
		self.state
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
	}

	fn has_waiters(&self) -> bool {
		self.has_waiters.load(Ordering::Acquire)
	}

	fn try_acquire_or_enqueue(self: &Arc<Self>) -> BudgetAttempt {
		let mut state = self.lock();
		if state.in_use < self.max && state.queue.is_empty() {
			state.in_use += 1;
			return BudgetAttempt::Acquired(BudgetPermit {
				budget: Some(Arc::clone(self)),
			});
		}
		let (tx, rx) = tokio::sync::oneshot::channel();
		state.queue.push_back(tx);
		self.has_waiters.store(true, Ordering::Release);
		drop(state);
		self.yield_notify.notify_waiters();
		BudgetAttempt::Queued(rx)
	}

	#[cfg(test)]
	async fn wait_acquire_all_for_test(self: &Arc<Self>) -> Vec<BudgetPermit> {
		tokio::time::timeout(Duration::from_secs(2), async {
			loop {
				{
					let mut state = self.lock();
					if state.in_use == 0 && state.queue.is_empty() {
						state.in_use = self.max;
						return (0..self.max)
							.map(|_| BudgetPermit {
								budget: Some(Arc::clone(self)),
							})
							.collect();
					}
				}
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("observer budget must become idle before test")
	}
}

#[cfg(test)]
static TEST_SERIAL: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(Default::default);

/// Serializes tests that inspect or mutate process-global disposal tracking,
/// observer budget, or observer metrics so CI's `--test-threads=2` runner stays
/// deterministic.
#[cfg(test)]
pub(crate) async fn test_lock() -> tokio::sync::MutexGuard<'static, ()> {
	TEST_SERIAL.lock().await
}

#[cfg(test)]
struct RetirementBarrier {
	entered: Arc<tokio::sync::Notify>,
	proceed: Arc<tokio::sync::Notify>,
}

#[cfg(test)]
#[derive(Default)]
struct EndpointStats {
	active_connections: AtomicUsize,
	peak_connections: AtomicUsize,
	batch_queries: AtomicUsize,
}

type Slot = Arc<Mutex<Option<DisposalFence>>>;

tokio::task_local! {
	static ACTIVE_OWNER: u64;
	static ACTIVE_SLOT: Slot;
}

static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
static NEXT_OBSERVER_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_PROBE_SEQ: AtomicU64 = AtomicU64::new(1);
static IN_FLIGHT: LazyLock<Mutex<HashMap<StorageKey, Entry>>> = LazyLock::new(Default::default);
static HAS_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
static OBSERVERS: LazyLock<Mutex<HashMap<EndpointKey, ObserverHandle>>> =
	LazyLock::new(Default::default);
static OBSERVER_BUDGET: LazyLock<Arc<FairBudget>> =
	LazyLock::new(|| Arc::new(FairBudget::new(OBSERVER_MAX_TOTAL_CONNECTIONS)));
#[cfg(test)]
static ENDPOINT_STATS: LazyLock<Mutex<HashMap<EndpointKey, Arc<EndpointStats>>>> =
	LazyLock::new(Default::default);
#[cfg(test)]
static GLOBAL_ACTIVE_CONNS: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
static GLOBAL_PEAK_CONNS: AtomicUsize = AtomicUsize::new(0);
#[cfg(test)]
static RETIRE_BARRIERS: LazyLock<Mutex<HashMap<EndpointKey, RetirementBarrier>>> =
	LazyLock::new(Default::default);

struct Entry {
	owner_id: Option<u64>,
	fence: Option<DisposalFence>,
	hold: Option<Keep>,
	endpoint: Option<EndpointKey>,
	probe_options: Option<Arc<sqlx::postgres::PgConnectOptions>>,
	next_poll_at: Option<Instant>,
	last_probed_seq: u64,
	begin_pending: bool,
	blocker: Option<ProbeBlocker>,
	/// The runtime of the test that registered it.
	#[cfg(test)]
	runtime: Option<tokio::runtime::Id>,
}

/// Hard ceiling on dedicated cleanup-observer connections process-wide; each
/// endpoint uses at most 1 dedicated connection outside the shared pools, which
/// `runtime::budget` takes out of the process's connection budget.
const OBSERVER_MAX_TOTAL_CONNECTIONS: usize = 4;
const WATCH_GRACE: Duration = Duration::from_millis(25);
const WATCH_POLL: Duration = Duration::from_millis(100);
const WATCH_MAX_BACKOFF: Duration = Duration::from_millis(500);
const WATCH_CLOSE_TIMEOUT: Duration = Duration::from_millis(200);
const WATCH_BATCH_LIMIT: usize = 64;

struct WatchTarget {
	storage_key: StorageKey,
	backend_pid: i32,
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
	let global_active = GLOBAL_ACTIVE_CONNS.fetch_add(1, Ordering::SeqCst) + 1;
	GLOBAL_PEAK_CONNS.fetch_max(global_active, Ordering::SeqCst);
	ObserverConnStatGuard(stats)
}

#[cfg(test)]
struct ObserverConnStatGuard(Arc<EndpointStats>);

#[cfg(test)]
impl Drop for ObserverConnStatGuard {
	fn drop(&mut self) {
		self.0.active_connections.fetch_sub(1, Ordering::SeqCst);
		GLOBAL_ACTIVE_CONNS.fetch_sub(1, Ordering::SeqCst);
	}
}

#[cfg(test)]
fn record_observer_query(endpoint: &EndpointKey) {
	endpoint_stats(endpoint)
		.batch_queries
		.fetch_add(1, Ordering::SeqCst);
}

#[cfg(test)]
fn blocker_for(identity: &BackendIdentity) -> Option<ProbeBlocker> {
	let target = DisposalKey::from_identity(identity);
	lock_in_flight()
		.iter()
		.find(|(storage_key, _)| storage_key.disposal == target)
		.and_then(|(_, entry)| entry.blocker.clone())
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
		std::slice::from_ref(&identity.backend_start),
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

fn lock_observers() -> std::sync::MutexGuard<'static, HashMap<EndpointKey, ObserverHandle>> {
	OBSERVERS
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn is_watchable_entry(storage_key: &StorageKey, entry: &Entry, endpoint: &EndpointKey) -> bool {
	entry.endpoint.as_ref() == Some(endpoint)
		&& (entry.hold.is_some() || entry.begin_pending)
		&& entry.next_poll_at.is_some()
		&& entry.probe_options.is_some()
		&& matches!(storage_key.disposal, DisposalKey::Identity { .. })
}

fn has_watchable_for_endpoint(endpoint: &EndpointKey) -> bool {
	let map = lock_in_flight();
	map.iter()
		.any(|(storage_key, entry)| is_watchable_entry(storage_key, entry, endpoint))
}

/// Atomically check whether any watchable disposal remains and retire this
/// observer handle under the strict `OBSERVERS -> IN_FLIGHT` lock order so a
/// concurrent `register + ensure_observer` cannot lose its wake notification.
fn try_retire_observer(endpoint: &EndpointKey, observer_id: u64) -> bool {
	let mut observers = lock_observers();
	let has_remaining = has_watchable_for_endpoint(endpoint);
	if has_remaining {
		return false;
	}
	if observers
		.get(endpoint)
		.is_some_and(|handle| handle.id == observer_id)
	{
		observers.remove(endpoint);
	}
	true
}

struct ObserverGuard {
	endpoint: EndpointKey,
	observer_id: u64,
	retired: bool,
	_alive_rx: tokio::sync::mpsc::Receiver<()>,
}

impl Drop for ObserverGuard {
	fn drop(&mut self) {
		if self.retired {
			return;
		}
		{
			let mut observers = lock_observers();
			if observers
				.get(&self.endpoint)
				.is_some_and(|handle| handle.id == self.observer_id)
			{
				observers.remove(&self.endpoint);
			}
		}
		// Unwind fallback: restart observation if any watchable entry remains.
		if has_watchable_for_endpoint(&self.endpoint) {
			ensure_observer(self.endpoint.clone());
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
	let mut candidates = Vec::new();
	let mut next_earliest: Option<Instant> = None;
	let mut any_for_endpoint = false;
	for (storage_key, entry) in map.iter() {
		if !is_watchable_entry(storage_key, entry, endpoint) {
			continue;
		}
		let (
			DisposalKey::Identity {
				key,
				backend_start,
				instance,
			},
			Some(due_at),
			Some(options),
		) = (
			&storage_key.disposal,
			entry.next_poll_at,
			&entry.probe_options,
		)
		else {
			continue;
		};
		any_for_endpoint = true;
		if due_at <= now {
			candidates.push((
				due_at,
				entry.last_probed_seq,
				storage_key.generation,
				WatchTarget {
					storage_key: storage_key.clone(),
					backend_pid: key.backend_pid,
					backend_start: backend_start.clone(),
					instance: instance.clone(),
					options: Arc::clone(options),
				},
			));
		} else {
			next_earliest = Some(match next_earliest {
				Some(existing) => existing.min(due_at),
				None => due_at,
			});
		}
	}
	// Prioritize oldest-due, then least-recently-probed entries so >64 pending
	// disposals rotate fairly across batches regardless of HashMap order.
	candidates.sort_by_key(|(due_at, last_probed_seq, generation, _)| {
		(*due_at, *last_probed_seq, *generation)
	});
	let due = candidates
		.into_iter()
		.take(WATCH_BATCH_LIMIT)
		.map(|(_, _, _, target)| target)
		.collect();
	(due, next_earliest, any_for_endpoint)
}

fn record_blocker(targets: &[WatchTarget], blocker: ProbeBlocker, next_poll_at: Instant) {
	let mut map = lock_in_flight();
	for target in targets {
		if let Some(entry) = map.get_mut(&target.storage_key) {
			if entry.blocker.as_ref() != Some(&blocker) {
				match &blocker {
					ProbeBlocker::InstanceMismatch { expected, observed } => {
						tracing::warn!(
							backend_pid = target.backend_pid,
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
							backend_pid = target.backend_pid,
							%reason,
							"keeping drain hold: observer probe unavailable"
						);
					}
					ProbeBlocker::ObserverBudgetSaturated => {
						tracing::warn!(
							backend_pid = target.backend_pid,
							"keeping drain hold: dedicated observer budget saturated"
						);
					}
				}
				entry.blocker = Some(blocker.clone());
			}
			entry.last_probed_seq = NEXT_PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
			entry.next_poll_at = Some(next_poll_at);
		}
	}
}

fn mark_alive(storage_key: &StorageKey, next_poll_at: Instant) {
	let mut map = lock_in_flight();
	if let Some(entry) = map.get_mut(storage_key) {
		entry.blocker = None;
		entry.last_probed_seq = NEXT_PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
		entry.next_poll_at = Some(next_poll_at);
	}
}

struct ObserverConn {
	connection: sqlx::PgConnection,
	#[cfg(test)]
	_stat: ObserverConnStatGuard,
	_permit: BudgetPermit,
}

async fn close_observer_conn(conn: ObserverConn) {
	let ObserverConn {
		connection,
		#[cfg(test)]
		_stat,
		_permit,
	} = conn;
	// Close the PostgreSQL session before releasing `_stat` and `_permit` so
	// concurrent connection count never exceeds the budget even momentarily.
	let _ = tokio::time::timeout(WATCH_CLOSE_TIMEOUT, connection.close()).await;
	#[cfg(test)]
	drop(_stat);
	drop(_permit);
}

async fn observe_endpoint(
	endpoint: EndpointKey,
	observer_id: u64,
	wake: Arc<tokio::sync::Notify>,
	alive_rx: tokio::sync::mpsc::Receiver<()>,
) {
	let mut guard = ObserverGuard {
		endpoint: endpoint.clone(),
		observer_id,
		retired: false,
		_alive_rx: alive_rx,
	};
	let mut conn: Option<ObserverConn> = None;
	let mut backoff = WATCH_POLL;
	loop {
		let now = Instant::now();
		let (due, next_earliest, any_for_endpoint) = collect_due_targets(&endpoint, now);
		if !any_for_endpoint {
			if let Some(old_conn) = conn.take() {
				close_observer_conn(old_conn).await;
			}
			#[cfg(test)]
			let barrier = RETIRE_BARRIERS
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner)
				.remove(&endpoint);
			#[cfg(test)]
			if let Some(barrier) = barrier {
				barrier.entered.notify_one();
				barrier.proceed.notified().await;
			}
			if try_retire_observer(&endpoint, observer_id) {
				guard.retired = true;
				return;
			}
			continue;
		}
		if due.is_empty() {
			if conn.is_some()
				&& OBSERVER_BUDGET.has_waiters()
				&& let Some(old_conn) = conn.take()
			{
				close_observer_conn(old_conn).await;
			}
			let wait = next_earliest
				.map(|at| at.saturating_duration_since(now))
				.unwrap_or(WATCH_POLL);
			let notified = wake.notified();
			tokio::pin!(notified);
			notified.as_mut().enable();
			let _ = tokio::time::timeout(wait, notified).await;
			continue;
		}
		if conn.is_none() {
			let permit = match OBSERVER_BUDGET.try_acquire_or_enqueue() {
				BudgetAttempt::Acquired(permit) => permit,
				BudgetAttempt::Queued(mut rx) => {
					// Stay subscribed to `rx` across backoff ticks so a
					// handed-off permit is claimed immediately without losing
					// FIFO queue position or stalling behind `due.is_empty()`.
					record_blocker(&due, ProbeBlocker::ObserverBudgetSaturated, now);
					let mut wait_backoff = backoff;
					let received = loop {
						match tokio::time::timeout(wait_backoff, &mut rx).await {
							Ok(Ok(permit)) => break Some(permit),
							Ok(Err(_)) => break None,
							Err(_) => {
								if !has_watchable_for_endpoint(&endpoint) {
									break None;
								}
								record_blocker(
									&due,
									ProbeBlocker::ObserverBudgetSaturated,
									Instant::now(),
								);
								wait_backoff = (wait_backoff * 2).min(WATCH_MAX_BACKOFF);
							}
						}
					};
					let Some(permit) = received else {
						continue;
					};
					if !has_watchable_for_endpoint(&endpoint) {
						drop(permit);
						continue;
					}
					permit
				}
			};
			// The same session check as every pooled connection (ADR 0200): an
			// unauthenticated session proves nothing about a disposal.
			let connected = tokio::time::timeout(super::limits::RELEASE_LIMIT, async {
				let options = super::workload::refresh_options_credentials(due[0].options.as_ref())
					.await
					.map_err(|error| sqlx::Error::Protocol(error.to_string()))?;
				let mut connection = sqlx::PgConnection::connect_with(&options).await?;
				match super::workload::check_for_options(&mut connection, &options).await {
					Ok(()) => Ok(connection),
					Err(error) => {
						let _ = connection.close().await;
						Err(error)
					}
				}
			})
			.await;
			match connected {
				Ok(Ok(connection)) => {
					backoff = WATCH_POLL;
					conn = Some(ObserverConn {
						connection,
						#[cfg(test)]
						_stat: record_observer_connect(&endpoint),
						_permit: permit,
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
		let pids: Vec<i32> = due.iter().map(|target| target.backend_pid).collect();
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
					} else if alive_set
						.contains(&format!("{}|{}", target.backend_pid, target.backend_start))
					{
						mark_alive(&target.storage_key, completed_at + WATCH_POLL);
					} else {
						confirm_storage_key(&target.storage_key);
					}
				}
				if any_mismatch || OBSERVER_BUDGET.has_waiters() {
					// Close a connection pinned to another member or yield the
					// permit immediately when another endpoint is waiting.
					if let Some(old_conn) = conn.take() {
						close_observer_conn(old_conn).await;
					}
				}
				if !has_watchable_for_endpoint(&endpoint) {
					continue;
				}
				if conn.is_some() && !OBSERVER_BUDGET.has_waiters() {
					let notified = OBSERVER_BUDGET.yield_notify.notified();
					tokio::pin!(notified);
					notified.as_mut().enable();
					if !OBSERVER_BUDGET.has_waiters() {
						let remaining =
							(completed_at + WATCH_POLL).saturating_duration_since(Instant::now());
						if !remaining.is_zero() {
							let _ = tokio::time::timeout(remaining, notified).await;
						}
					}
				}
				if conn.is_some()
					&& OBSERVER_BUDGET.has_waiters()
					&& let Some(old_conn) = conn.take()
				{
					close_observer_conn(old_conn).await;
				}
				// Enforce a hard per-endpoint query-rate ceiling across bursts
				// without holding a permit if we already yielded above.
				let remaining =
					(completed_at + WATCH_POLL).saturating_duration_since(Instant::now());
				if !remaining.is_zero() {
					tokio::time::sleep(remaining).await;
				}
			}
			Ok(Err(error)) => {
				if let Some(old_conn) = conn.take() {
					close_observer_conn(old_conn).await;
				}
				record_blocker(
					&due,
					ProbeBlocker::ProbeUnavailable(error.to_string()),
					completed_at + backoff,
				);
				let _ = tokio::time::timeout(backoff, wake.notified()).await;
				backoff = (backoff * 2).min(WATCH_MAX_BACKOFF);
			}
			Err(_) => {
				if let Some(old_conn) = conn.take() {
					close_observer_conn(old_conn).await;
				}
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

fn lock_in_flight() -> std::sync::MutexGuard<'static, HashMap<StorageKey, Entry>> {
	IN_FLIGHT
		.lock()
		.unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn update_flag(map: &HashMap<StorageKey, Entry>) {
	HAS_IN_FLIGHT.store(!map.is_empty(), Ordering::Release);
}

pub(crate) async fn run_owner<T>(work: impl Future<Output = T>) -> T {
	let (owner_id, _guard) = match ACTIVE_OWNER.try_with(|&id| id) {
		Ok(existing) => (existing, None),
		Err(_) => {
			let owner_id = NEXT_OWNER.fetch_add(1, Ordering::Relaxed);
			(owner_id, Some(OwnerGuard(owner_id)))
		}
	};
	ACTIVE_OWNER.scope(owner_id, work).await
}

struct OwnerGuard(u64);

impl Drop for OwnerGuard {
	fn drop(&mut self) {
		// Reclaim owner-scoped fences orphaned if `after_release` was skipped
		// (`pool.is_closed`, `max_lifetime`) or failed before reading backend
		// identity. Drop fences outside `IN_FLIGHT`'s lock to preserve lock
		// ordering. Keep entries that still hold a `DrainSupervisor`
		// `DisposalHold`, and entries of an unanswered `BEGIN`, until
		// `after_release` confirms rollback or the backend termination watcher
		// proves that exact backend generation is gone from `pg_stat_activity`:
		// only the entry tells `after_release` that this connection needs a
		// `ROLLBACK` before another borrower gets it.
		let mut removed = Vec::new();
		let mut endpoints = Vec::new();
		{
			let now = Instant::now();
			let mut map = lock_in_flight();
			let keys: Vec<StorageKey> = map
				.iter()
				.filter(|(_, entry)| entry.owner_id == Some(self.0))
				.map(|(key, _)| key.clone())
				.collect();
			for key in keys {
				if let Some(entry) = map.get_mut(&key) {
					if let Some(fence) = entry.fence.take() {
						removed.push(fence);
					}
					entry.owner_id = None;
					if entry.hold.is_none() && !entry.begin_pending {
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

pub(super) async fn scope<T>(slot: Slot, work: impl Future<Output = T>) -> T {
	ACTIVE_SLOT.scope(slot, work).await
}

pub(super) fn has_slot() -> bool {
	ACTIVE_SLOT.try_with(|_| ()).is_ok()
}

pub(super) fn should_track() -> bool {
	has_slot() || Keep::current().is_some()
}

#[cfg(test)]
pub(super) fn take_slot(key: BackendKey) -> Option<PendingDisposal> {
	take_slot_inner(DisposalKey::BackendOnly(key), None)
}

pub(super) fn take_slot_with_probe(
	identity: BackendIdentity,
	probe_options: Option<Arc<sqlx::postgres::PgConnectOptions>>,
) -> Option<PendingDisposal> {
	take_slot_inner(DisposalKey::from_identity(&identity), probe_options)
}

fn take_slot_inner(
	disposal: DisposalKey,
	probe_options: Option<Arc<sqlx::postgres::PgConnectOptions>>,
) -> Option<PendingDisposal> {
	let fence = ACTIVE_SLOT
		.try_with(|slot| {
			let fence = slot
				.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner)
				.take()?;
			Some((slot.clone(), fence))
		})
		.ok()
		.flatten();
	let (next, fence) = match fence {
		Some((slot, fence)) => (Some((slot, fence.sibling())), Some(fence)),
		None => (None, None),
	};
	let hold = Keep::current();
	if fence.is_none() && hold.is_none() {
		return None;
	}
	let has_hold = hold.is_some();
	let endpoint = probe_options.as_deref().map(EndpointKey::from_options);
	let owner_id = ACTIVE_OWNER.try_with(|id| *id).ok();
	let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
	Some(PendingDisposal {
		storage_key: StorageKey {
			disposal,
			generation,
		},
		owner_id,
		has_hold,
		endpoint,
		probe_options,
		begin_pending: false,
		next,
		state: PendingState::Local { fence, hold },
	})
}

pub(super) fn has_in_flight() -> bool {
	HAS_IN_FLIGHT.load(Ordering::Acquire)
}

/// Confirm definitive physical disposal after `RESET ROLE` and `RESET ALL`.
#[cfg(test)]
pub(super) fn confirm(key: BackendKey) {
	confirm_oldest_for_backend(key);
}

/// Whether the oldest pending disposal for `identity` was interrupted during
/// `BEGIN` before SQLx incremented `transaction_depth`, so `after_release`
/// must send `ROLLBACK` before resetting and reusing the connection.
pub(super) fn needs_rollback(identity: &BackendIdentity) -> bool {
	let target = DisposalKey::from_identity(identity);
	let map = lock_in_flight();
	map.iter()
		.filter(|(storage_key, _)| storage_key.disposal == target)
		.min_by_key(|(storage_key, _)| storage_key.generation)
		.is_some_and(|(_, entry)| entry.begin_pending)
}

/// Confirm definitive physical disposal only for the exact PostgreSQL instance
/// identity and backend generation (`backend_start`), preventing a standby,
/// restarted postmaster, or reused PID from clearing another entry.
pub(super) fn confirm_identity(identity: &BackendIdentity) {
	let target = DisposalKey::from_identity(identity);
	let removed = {
		let mut map = lock_in_flight();
		let key = map
			.keys()
			.filter(|storage_key| storage_key.disposal == target)
			.min_by_key(|storage_key| storage_key.generation)
			.cloned();
		let removed = key.and_then(|storage_key| map.remove(&storage_key));
		update_flag(&map);
		removed
	};
	release_removed_entry(removed);
}

#[cfg(test)]
fn confirm_oldest_for_backend(key: BackendKey) {
	let removed = {
		let mut map = lock_in_flight();
		let storage_key = map
			.keys()
			.filter(|storage_key| storage_key.disposal.backend_key() == key)
			.min_by_key(|storage_key| storage_key.generation)
			.cloned();
		let removed = storage_key.and_then(|sk| map.remove(&sk));
		update_flag(&map);
		removed
	};
	release_removed_entry(removed);
}

/// Confirm only the specific checkout generation so a late confirmation from a
/// prior transaction cannot clear a newer fence registered on the same backend.
fn confirm_storage_key(storage_key: &StorageKey) {
	let removed = {
		let mut map = lock_in_flight();
		let removed = map.remove(storage_key);
		update_flag(&map);
		removed
	};
	release_removed_entry(removed);
}

fn release_removed_entry(removed: Option<Entry>) {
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
	let target = DisposalKey::from_identity(identity);
	let mut removed = Vec::new();
	let mut endpoints = Vec::new();
	{
		let now = Instant::now();
		let mut map = lock_in_flight();
		let matching: Vec<StorageKey> = map
			.keys()
			.filter(|storage_key| storage_key.disposal == target)
			.cloned()
			.collect();
		for storage_key in matching {
			let keep_for_watch = map.get(&storage_key).is_some_and(|entry| {
				entry.hold.is_some() && entry.endpoint.is_some() && entry.probe_options.is_some()
			});
			if keep_for_watch {
				if let Some(entry) = map.get_mut(&storage_key) {
					entry.next_poll_at = Some(now);
					if let Some(endpoint) = entry.endpoint.clone()
						&& !endpoints.contains(&endpoint)
					{
						endpoints.push(endpoint);
					}
				}
			} else if let Some(entry) = map.remove(&storage_key) {
				removed.push(entry);
			}
		}
		if !removed.is_empty() {
			update_flag(&map);
		}
	}
	for entry in removed {
		if let Some(fence) = entry.fence {
			fence.transfer_to_owner();
		}
		drop(entry.hold);
	}
	for endpoint in endpoints {
		ensure_observer(endpoint);
	}
}

#[cfg(test)]
fn test_runtime() -> Option<tokio::runtime::Id> {
	tokio::runtime::Handle::try_current()
		.ok()
		.map(|handle| handle.id())
}

/// The disposals the calling test still waits for. Each test has a runtime of
/// its own, so one that runs beside it does not change the count.
#[cfg(test)]
pub(crate) fn in_flight_count() -> usize {
	let runtime = test_runtime();
	lock_in_flight()
		.values()
		.filter(|entry| entry.runtime == runtime)
		.count()
}

#[cfg(test)]
fn has_entry(key: BackendKey) -> bool {
	lock_in_flight()
		.keys()
		.any(|storage_key| storage_key.disposal.backend_key() == key)
}

#[cfg(test)]
fn has_identity_entry(identity: &BackendIdentity) -> bool {
	let target = DisposalKey::from_identity(identity);
	lock_in_flight()
		.keys()
		.any(|storage_key| storage_key.disposal == target)
}

/// What the end of a transaction keeps held until the backend confirms it.
pub(super) struct Keep {
	/// The authority lease the transaction worked under (ADR 0234).
	lease: Option<SharedLease>,
	ending: Option<LeaseEnding>,
	/// The drain barrier. It goes last, so the end of the lease is registered
	/// before the barrier opens.
	drain: Option<DisposalHold>,
}

impl Keep {
	fn current() -> Option<Self> {
		Self::new(
			aidash_application::task_group::current_shared_lease(),
			aidash_application::task_group::current_disposal_hold(),
		)
	}

	fn new(lease: Option<SharedLease>, drain: Option<DisposalHold>) -> Option<Self> {
		(lease.is_some() || drain.is_some()).then_some(Self {
			lease,
			ending: None,
			drain,
		})
	}

	/// From here on the owner of the lease waits for this transaction.
	fn end(&mut self) {
		if let Some(lease) = self.lease.take() {
			self.ending = Some(lease.ending());
		}
	}
}

impl Drop for Keep {
	fn drop(&mut self) {
		// Drop them in this order whatever the field order is.
		drop(self.ending.take());
		drop(self.lease.take());
		drop(self.drain.take());
	}
}

enum PendingState {
	Local {
		fence: Option<DisposalFence>,
		hold: Option<Keep>,
	},
	Registered,
	Confirmed,
}

/// Owns a transaction's `DisposalFence` and/or `DrainSupervisor` `DisposalHold`
/// until `commit`/`rollback` confirms disposal or hands them to `IN_FLIGHT`
/// for `after_release` cleanup.
pub(in crate::database) struct PendingDisposal {
	storage_key: StorageKey,
	owner_id: Option<u64>,
	has_hold: bool,
	endpoint: Option<EndpointKey>,
	probe_options: Option<Arc<sqlx::postgres::PgConnectOptions>>,
	begin_pending: bool,
	/// One loan can open several transactions in turn, such as a preflight before
	/// the main one. Confirming this one leaves a fence for the next.
	next: Option<(Slot, DisposalFence)>,
	state: PendingState,
}

impl PendingDisposal {
	pub(super) fn mark_begin_pending(&mut self) {
		self.begin_pending = true;
	}

	pub(super) fn clear_begin_pending(&mut self) {
		self.begin_pending = false;
	}

	fn register(&mut self, next: PendingState) {
		if let PendingState::Local {
			mut fence,
			mut hold,
		} = std::mem::replace(&mut self.state, next)
		{
			if let Some(hold) = hold.as_mut() {
				hold.end();
			}
			if let Some(fence) = fence.as_mut() {
				fence.activate();
			}
			let mut map = lock_in_flight();
			map.insert(
				self.storage_key.clone(),
				Entry {
					owner_id: self.owner_id,
					fence,
					hold,
					endpoint: self.endpoint.take(),
					probe_options: self.probe_options.take(),
					next_poll_at: None,
					last_probed_seq: 0,
					begin_pending: self.begin_pending,
					blocker: None,
					#[cfg(test)]
					runtime: test_runtime(),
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
			PendingState::Registered => confirm_storage_key(&self.storage_key),
			PendingState::Confirmed => {}
		}
		if let Some((slot, fence)) = self.next.take() {
			slot.lock()
				.unwrap_or_else(std::sync::PoisonError::into_inner)
				.get_or_insert(fence);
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
				map.get_mut(&self.storage_key).and_then(|entry| {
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

#[cfg(test)]
#[allow(dead_code)]
use aidash_test_infra::workload_pki as test_pki;

#[cfg(test)]
mod tests {
	use super::*;
	use crate::database::fixture::PoolFixture as _;
	use crate::database::{dispatch_provider, run_owner, run_root};
	use futures_util::FutureExt;
	use std::panic::AssertUnwindSafe;

	#[tokio::test]
	async fn late_confirmation_from_prior_generation_keeps_reused_backend_fenced() {
		let _serial = test_lock().await;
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
			let mut pending = scope(slot, async {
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
				let mut pending = scope(slot, async {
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

	#[tokio::test]
	async fn a_later_transaction_of_the_same_loan_is_fenced_too() {
		let _serial = test_lock().await;
		let first = BackendKey {
			system_id: 900_002,
			backend_pid: 43,
		};
		let second = BackendKey {
			system_id: 900_002,
			backend_pid: 44,
		};
		run_owner(async {
			run_root(async |outside| {
				let slot = Arc::new(Mutex::new(Some(
					outside.disposal_fence("preflight and main"),
				)));
				scope(slot, async {
					let mut preflight = take_slot(first).expect("the first takes the fence");
					preflight.register_before_terminal();
					preflight.confirm();
					// Cancelled before its rollback is confirmed.
					drop(take_slot(second).expect("the second has a fence of its own"));
				})
				.await;
			})
			.await;
			assert!(!has_entry(first));
			assert!(has_entry(second));
			AssertUnwindSafe(run_root(async |_| {}))
				.catch_unwind()
				.await
				.expect_err("no root is issued while the second is unconfirmed");
			confirm(second);
			run_root(async |_| {}).await;
		})
		.await;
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
			"workloads \"CN=runner,OU=default\" aidash_runner\n",
			"workloads \"CN=memory-recovery,OU=default\" aidash_memory_recovery\n",
			"workloads \"CN=activity,OU=default\" aidash_observer\n",
		);
		let mut image = GenericImage::new("aidash-orm-test-postgres", "17-pgvector-0.8.7")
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
		let container = aidash_test_infra::container_owner::owned_image(image)
			.start()
			.await
			.unwrap();
		let primary_port = container.get_host_port_ipv4(5432).await.unwrap();
		let standby_port = container.get_host_port_ipv4(5433).await.unwrap();
		let primary_admin_url = cert_url_for(primary_port, certificates.path(), "aidash");
		let primary_server_url = cert_url_for(primary_port, certificates.path(), "aidash_server");
		let standby_admin_url = cert_url_for(standby_port, certificates.path(), "aidash");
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
			standby_admin_url,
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
			let identity = BackendIdentity::from_row(&row)?;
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
		let _serial = test_lock().await;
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

		let mut parent = Box::pin(crate::capabilities::reclamation::join_isolated_under(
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
		let _serial = test_lock().await;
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

		let mut parent = Box::pin(crate::capabilities::reclamation::join_isolated_under(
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
		let _serial = test_lock().await;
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
		let mut parent = Box::pin(crate::capabilities::reclamation::join_isolated_under(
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
		let _serial = test_lock().await;
		let (
			_container,
			_certs,
			_primary_admin_url,
			primary_server_url,
			_standby_admin_url,
			standby_server_url,
		) = start_primary_and_standby().await;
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
				let identity = BackendIdentity::from_row(&row)?;
				let _ = identity_tx.send(identity);
				child_started.notify_one();
				std::future::pending::<()>().await;
				drop(tx);
				Ok(())
			});
		let mut parent = Box::pin(crate::capabilities::reclamation::join_isolated_under(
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
			std::slice::from_ref(&identity.backend_start),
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
				blocker_for(&identity),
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
			blocker_for(&identity),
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
			while blocker_for(&identity).is_some() {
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

	#[tokio::test]
	async fn instance_identity_ignores_in_recovery_across_promotion() {
		let _serial = test_lock().await;
		let shared_key = BackendKey {
			system_id: 900_088,
			backend_pid: 5678,
		};
		let standby = BackendIdentity {
			key: shared_key,
			backend_start: "2026-12-21T00:00:00.000001Z".into(),
			instance: InstanceIdentity {
				system_id: shared_key.system_id,
				postmaster_start: "2026-12-21T00:00:00.000000Z".into(),
				in_recovery: true,
				server_addr: Some("10.0.0.2".into()),
				server_port: Some(5433),
			},
		};
		let promoted = BackendIdentity {
			instance: InstanceIdentity {
				in_recovery: false,
				..standby.instance.clone()
			},
			..standby.clone()
		};
		let restarted = BackendIdentity {
			instance: InstanceIdentity {
				postmaster_start: "2026-12-21T00:00:05.000000Z".into(),
				in_recovery: false,
				..standby.instance.clone()
			},
			..standby.clone()
		};
		assert_eq!(standby.instance, promoted.instance);
		assert_eq!(
			DisposalKey::from_identity(&standby),
			DisposalKey::from_identity(&promoted)
		);
		assert_ne!(standby.instance, restarted.instance);
		assert_ne!(
			DisposalKey::from_identity(&standby),
			DisposalKey::from_identity(&restarted)
		);

		let baseline = in_flight_count();
		let supervisor = aidash_application::task_group::DrainSupervisor::new(1);
		let standby_child = standby.clone();
		let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
		let mut parent = Box::pin(crate::database::provider_io::isolated_task_under(
			&supervisor,
			async move {
				let mut pending = take_slot_with_probe(standby_child, None).expect("hold");
				pending.register_before_terminal();
				let _ = ready_tx.send(());
				std::future::pending::<()>().await;
			},
		));
		assert!(futures_util::poll!(&mut parent).is_pending());
		ready_rx.await.unwrap();
		assert!(has_identity_entry(&standby));
		assert!(has_identity_entry(&promoted));

		// Restarted postmaster must not clear the original standby hold.
		confirm_identity(&restarted);
		assert!(has_identity_entry(&standby));

		// Promotion of the same postmaster clears it immediately.
		confirm_identity(&promoted);
		assert!(!has_identity_entry(&standby));
		assert_eq!(in_flight_count(), baseline);

		drop(parent);
		let drained = tokio::time::timeout(Duration::from_secs(1), supervisor.abort_and_drain())
			.await
			.expect("drain must succeed after promoted-role confirmation");
		assert_eq!(supervisor.next_generation(drained).unwrap().generation(), 2);
	}

	#[tokio::test]
	async fn standby_hold_survives_in_place_promotion_and_releases_on_backend_exit() {
		let _serial = test_lock().await;
		let (
			_container,
			_certs,
			_primary_admin_url,
			_primary_server_url,
			standby_admin_url,
			standby_server_url,
		) = start_primary_and_standby().await;
		let standby_opts = crate::database::workload::options(&standby_server_url).unwrap();
		let proxy = RoutingProxy::start(&standby_server_url).await;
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
		let child_started = Arc::clone(&started);
		let (identity_tx, identity_rx) = tokio::sync::oneshot::channel();
		let baseline = in_flight_count();
		let child_pool = pool.clone();

		let child: std::pin::Pin<Box<dyn Future<Output = crate::Result<()>> + Send + 'static>> =
			Box::pin(async move {
				use reinhardt::query::{
					Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
				};
				let mut tx = child_pool
					.begin(&aidash_application::tenancy::TEST_FIXTURE)
					.await?;
				let read_sql = Query::select()
					.column(Alias::new("label"))
					.from(Alias::new("disposal_lock"))
					.and_where(Expr::col("id").eq(1))
					.to_string(PostgresQueryBuilder);
				let label: String = crate::database::native::query_scalar(&read_sql)
					.scalar_one(&mut *tx)
					.await?;
				assert_eq!(label, "Default");
				let mut select = Query::select();
				select_backend_identity(&mut select);
				let sql = select.to_string(PostgresQueryBuilder);
				let row = tx.fetch_one(&sql, vec![]).await?;
				let identity = BackendIdentity::from_row(&row)?;
				assert!(
					identity.instance.in_recovery,
					"child must start on the hot standby before promotion"
				);
				// Exceed pool max_lifetime so cancellation skips after_release
				// and relies entirely on the observer across promotion.
				tokio::time::sleep(Duration::from_millis(180)).await;
				let _ = identity_tx.send(identity);
				child_started.notify_one();
				std::future::pending::<()>().await;
				drop(tx);
				Ok(())
			});
		let mut parent = Box::pin(crate::capabilities::reclamation::join_isolated_under(
			&supervisor,
			[child],
		));
		assert!(futures_util::poll!(&mut parent).is_pending());
		let identity = identity_rx.await.unwrap();
		started.notified().await;

		let held_standby = proxy.pause_existing().await;
		drop(parent);
		tokio::time::timeout(Duration::from_secs(2), async {
			while !has_identity_entry(&identity) {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("cancelled standby child must register IN_FLIGHT hold");
		assert!(backend_alive(&standby_opts, &identity).await.unwrap());

		// Promote the exact same running standby postmaster in place.
		let mut standby_admin = sqlx::PgConnection::connect(&standby_admin_url)
			.await
			.unwrap();
		let promoted: bool = sqlx::query_scalar("SELECT pg_promote(true, 60)")
			.fetch_one(&mut standby_admin)
			.await
			.unwrap();
		assert!(promoted, "standby promotion must succeed");
		let (promoted_instance, alive_set) = query_batch_alive(
			&mut standby_admin,
			&[identity.key.backend_pid],
			std::slice::from_ref(&identity.backend_start),
		)
		.await
		.unwrap();
		drop(standby_admin);
		assert_eq!(promoted_instance.system_id, identity.instance.system_id);
		assert_eq!(
			promoted_instance.postmaster_start,
			identity.instance.postmaster_start
		);
		assert!(!promoted_instance.in_recovery);
		assert_eq!(promoted_instance, identity.instance);
		assert!(alive_set.contains(&format!(
			"{}|{}",
			identity.key.backend_pid, identity.backend_start
		)));

		// While the original backend remains alive on the promoted postmaster,
		// drain stays fenced without falsely reporting InstanceMismatch.
		let mut drain = Box::pin(supervisor.abort_and_drain());
		assert!(
			tokio::time::timeout(Duration::from_millis(250), &mut drain)
				.await
				.is_err(),
			"drain must stay pending while the promoted standby backend still lives"
		);
		assert_eq!(supervisor.active_count(), 1);
		assert_eq!(in_flight_count(), baseline + 1);
		assert_eq!(blocker_for(&identity), None);
		assert_eq!(hook.calls.load(Ordering::SeqCst), 0);

		// Allow Terminate to reach the original backend: observer recognizes
		// the promoted postmaster as the same origin and releases the drain.
		drop(held_standby);
		let drained = tokio::time::timeout(Duration::from_secs(5), drain)
			.await
			.expect("physical exit on promoted standby must release the drain fence");
		assert_eq!(supervisor.next_generation(drained).unwrap().generation(), 2);
		assert_eq!(supervisor.active_count(), 0);
		assert_eq!(in_flight_count(), baseline);
		assert_eq!(hook.calls.load(Ordering::SeqCst), 0);
		let promoted_identity = BackendIdentity {
			instance: promoted_instance,
			..identity
		};
		assert!(
			!backend_alive(&standby_opts, &promoted_identity)
				.await
				.unwrap()
		);
		pool.close().await;
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn bounded_observer_batches_many_held_disposals_without_exceeding_budget(
		#[future] database: DatabaseFixture,
	) {
		const CHILDREN: usize = 12;

		let db = database.await;
		let _serial = test_lock().await;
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
					let identity = BackendIdentity::from_row(&row)?;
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

		let mut parent = Box::pin(crate::capabilities::reclamation::join_isolated_under(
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
		let saturated = OBSERVER_BUDGET.wait_acquire_all_for_test().await;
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
				blocker_for(&collected[0]),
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

	#[tokio::test]
	async fn equal_cluster_and_pid_on_different_instances_keep_independent_holds() {
		let _serial = test_lock().await;
		let shared_key = BackendKey {
			system_id: 900_077,
			backend_pid: 1234,
		};
		let identity_a = BackendIdentity {
			key: shared_key,
			backend_start: "2026-12-21T00:00:00.000001Z".into(),
			instance: InstanceIdentity {
				system_id: shared_key.system_id,
				postmaster_start: "2026-12-21T00:00:00.000000Z".into(),
				in_recovery: false,
				server_addr: Some("10.0.0.1".into()),
				server_port: Some(5432),
			},
		};
		let identity_b = BackendIdentity {
			key: shared_key,
			backend_start: "2026-12-21T00:00:00.000001Z".into(),
			instance: InstanceIdentity {
				system_id: shared_key.system_id,
				postmaster_start: "2026-12-21T00:00:01.000000Z".into(),
				in_recovery: true,
				server_addr: Some("10.0.0.2".into()),
				server_port: Some(5433),
			},
		};

		let supervisor_a = aidash_application::task_group::DrainSupervisor::new(1);
		let supervisor_b = aidash_application::task_group::DrainSupervisor::new(1);
		let baseline = in_flight_count();

		let id_a = identity_a.clone();
		let (a_tx, a_rx) = tokio::sync::oneshot::channel();
		let mut parent_a = Box::pin(crate::database::provider_io::isolated_task_under(
			&supervisor_a,
			async move {
				let mut pending = take_slot_with_probe(id_a, None).expect("hold A");
				pending.register_before_terminal();
				let _ = a_tx.send(());
				std::future::pending::<()>().await;
			},
		));
		assert!(futures_util::poll!(&mut parent_a).is_pending());
		a_rx.await.unwrap();

		let id_b = identity_b.clone();
		let (b_tx, b_rx) = tokio::sync::oneshot::channel();
		let mut parent_b = Box::pin(crate::database::provider_io::isolated_task_under(
			&supervisor_b,
			async move {
				let mut pending = take_slot_with_probe(id_b, None).expect("hold B");
				pending.register_before_terminal();
				let _ = b_tx.send(());
				std::future::pending::<()>().await;
			},
		));
		assert!(futures_util::poll!(&mut parent_b).is_pending());
		b_rx.await.unwrap();

		assert_eq!(in_flight_count(), baseline + 2);
		assert!(has_identity_entry(&identity_a));
		assert!(has_identity_entry(&identity_b));

		// Confirming member B must release only B's hold and drain; member A
		// stays registered and fenced despite matching system_id, pid, and
		// backend_start.
		confirm_identity(&identity_b);
		assert!(!has_identity_entry(&identity_b));
		assert!(has_identity_entry(&identity_a));
		assert_eq!(in_flight_count(), baseline + 1);

		drop(parent_b);
		let drained_b =
			tokio::time::timeout(Duration::from_secs(1), supervisor_b.abort_and_drain())
				.await
				.expect("member B drain must complete immediately after B's confirmation");
		assert_eq!(
			supervisor_b
				.next_generation(drained_b)
				.unwrap()
				.generation(),
			2
		);

		drop(parent_a);
		let mut drain_a = Box::pin(supervisor_a.abort_and_drain());
		assert!(
			tokio::time::timeout(Duration::from_millis(150), &mut drain_a)
				.await
				.is_err(),
			"member A drain must stay fenced while A's hold remains unconfirmed"
		);
		assert!(has_identity_entry(&identity_a));

		confirm_identity(&identity_a);
		let drained_a = tokio::time::timeout(Duration::from_secs(1), drain_a)
			.await
			.expect("member A drain must release once A itself is confirmed");
		assert_eq!(
			supervisor_a
				.next_generation(drained_a)
				.unwrap()
				.generation(),
			2
		);
		assert_eq!(in_flight_count(), baseline);
	}

	fn advisory_lock_and_report_identity(
		pool: crate::database::native::Pool,
		scope: aidash_application::tenancy::TenancyScope,
		identity_tx: tokio::sync::oneshot::Sender<BackendIdentity>,
		started: Arc<tokio::sync::Notify>,
		hold_before_ready: Option<Duration>,
		advisory_lock_key: i64,
	) -> std::pin::Pin<Box<dyn Future<Output = crate::Result<()>> + Send + 'static>> {
		Box::pin(async move {
			use reinhardt::query::{Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
			let mut tx = pool.begin(&scope).await?;
			let lock_sql = Query::select()
				.expr(Expr::cust(format!("pg_advisory_lock({advisory_lock_key})")))
				.to_string(PostgresQueryBuilder);
			tx.execute(&lock_sql, vec![]).await?;
			let mut select = Query::select();
			select_backend_identity(&mut select);
			let sql = select.to_string(PostgresQueryBuilder);
			let row = tx.fetch_one(&sql, vec![]).await?;
			let identity = BackendIdentity::from_row(&row)?;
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

	#[rstest::rstest]
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn observer_retirement_does_not_lose_skipped_hook_disposal(
		#[future] database: DatabaseFixture,
	) {
		let db = database.await;
		let _serial = test_lock().await;
		let proxy = RoutingProxy::start(&db.url).await;
		let proxy_opts = crate::database::workload::options(&proxy.url).unwrap();
		let endpoint = EndpointKey::from_options(&proxy_opts);
		let hook = crate::database::runtime::TestReleaseHook::default();
		let pool = crate::database::runtime::open_for_test(
			&proxy.url,
			2,
			Duration::from_millis(120),
			hook.clone(),
		)
		.await
		.unwrap();
		let baseline = in_flight_count();
		let barrier_entered = Arc::new(tokio::sync::Notify::new());
		let barrier_proceed = Arc::new(tokio::sync::Notify::new());
		RETIRE_BARRIERS
			.lock()
			.unwrap_or_else(std::sync::PoisonError::into_inner)
			.insert(
				endpoint.clone(),
				RetirementBarrier {
					entered: Arc::clone(&barrier_entered),
					proceed: Arc::clone(&barrier_proceed),
				},
			);

		// Child 1 skips after_release due to max_lifetime, drains via the
		// observer, and pauses the observer right between the empty scan and
		// atomic retirement.
		let sup1 = aidash_application::task_group::DrainSupervisor::new(1);
		let s1 = Arc::new(tokio::sync::Notify::new());
		let (id1_tx, id1_rx) = tokio::sync::oneshot::channel();
		let mut p1 = Box::pin(crate::capabilities::reclamation::join_isolated_under(
			&sup1,
			[lock_row_and_report_identity(
				pool.clone(),
				db.tenant("acme").await,
				id1_tx,
				Arc::clone(&s1),
				Some(Duration::from_millis(180)),
				None,
			)],
		));
		assert!(futures_util::poll!(&mut p1).is_pending());
		let _id1 = id1_rx.await.unwrap();
		s1.notified().await;
		drop(p1);
		let drained1 = tokio::time::timeout(Duration::from_secs(5), sup1.abort_and_drain())
			.await
			.expect("child 1 must drain");
		assert_eq!(sup1.next_generation(drained1).unwrap().generation(), 2);
		tokio::time::timeout(Duration::from_secs(2), barrier_entered.notified())
			.await
			.expect("observer 1 must pause between empty scan and retirement");

		// While observer 1 is paused before retiring, child 2 cancels with a
		// skipped after_release hook and calls ensure_observer on the live
		// retiring handle. No third disposal occurs.
		let sup2 = aidash_application::task_group::DrainSupervisor::new(1);
		let s2 = Arc::new(tokio::sync::Notify::new());
		let (id2_tx, id2_rx) = tokio::sync::oneshot::channel();
		let mut p2 = Box::pin(crate::capabilities::reclamation::join_isolated_under(
			&sup2,
			[lock_row_and_report_identity(
				pool.clone(),
				db.tenant("acme").await,
				id2_tx,
				Arc::clone(&s2),
				Some(Duration::from_millis(180)),
				None,
			)],
		));
		assert!(futures_util::poll!(&mut p2).is_pending());
		let id2 = id2_rx.await.unwrap();
		s2.notified().await;
		let pause2 = proxy.pause_existing().await;
		drop(p2);
		tokio::time::timeout(Duration::from_secs(2), async {
			while !has_identity_entry(&id2) {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("child 2 must register hold before observer 1 retires");

		// Let observer 1 attempt retirement and unblock child 2's backend exit.
		barrier_proceed.notify_one();
		tokio::time::sleep(Duration::from_millis(50)).await;
		drop(pause2);
		let drained2 = tokio::time::timeout(Duration::from_secs(5), sup2.abort_and_drain())
			.await
			.expect("skipped-hook child 2 must drain without any third disposal");
		assert_eq!(sup2.next_generation(drained2).unwrap().generation(), 2);
		assert_eq!(in_flight_count(), baseline);
		assert_eq!(hook.calls.load(Ordering::SeqCst), 0);
		pool.close().await;
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn five_endpoints_with_four_long_lived_disposals_do_not_starve_fifth(
		#[future] database: DatabaseFixture,
	) {
		const LONG_LIVED: usize = 4;

		let db = database.await;
		let _serial = test_lock().await;
		let mut proxies = Vec::with_capacity(LONG_LIVED + 1);
		let mut pools = Vec::with_capacity(LONG_LIVED + 1);
		for _ in 0..=LONG_LIVED {
			let proxy = RoutingProxy::start(&db.url).await;
			let hook = crate::database::runtime::TestReleaseHook::default();
			let pool = crate::database::runtime::open_for_test(
				&proxy.url,
				2,
				Duration::from_millis(120),
				hook,
			)
			.await
			.unwrap();
			proxies.push(proxy);
			pools.push(pool);
		}
		tokio::time::timeout(Duration::from_secs(2), async {
			while GLOBAL_ACTIVE_CONNS.load(Ordering::SeqCst) != 0 {
				tokio::time::sleep(Duration::from_millis(15)).await;
			}
		})
		.await
		.expect("prior observers must be idle before measuring peak");
		GLOBAL_PEAK_CONNS.store(0, Ordering::SeqCst);

		let baseline = in_flight_count();
		let mut supervisors = Vec::with_capacity(LONG_LIVED);
		let mut pauses = Vec::with_capacity(LONG_LIVED);
		let mut long_ids = Vec::with_capacity(LONG_LIVED);
		for index in 0..LONG_LIVED {
			let sup = aidash_application::task_group::DrainSupervisor::new(1);
			let started = Arc::new(tokio::sync::Notify::new());
			let (id_tx, id_rx) = tokio::sync::oneshot::channel();
			let mut parent = Box::pin(crate::capabilities::reclamation::join_isolated_under(
				&sup,
				[advisory_lock_and_report_identity(
					pools[index].clone(),
					db.tenant("acme").await,
					id_tx,
					Arc::clone(&started),
					Some(Duration::from_millis(180)),
					2015_0500_i64 + index as i64,
				)],
			));
			assert!(futures_util::poll!(&mut parent).is_pending());
			let identity = id_rx.await.unwrap();
			started.notified().await;
			pauses.push(proxies[index].pause_existing().await);
			drop(parent);
			long_ids.push(identity);
			supervisors.push(sup);
		}

		// Wait until all 4 long-lived endpoints hold active observer connections.
		let endpoint_keys: Vec<EndpointKey> = proxies
			.iter()
			.map(|proxy| {
				let opts = crate::database::workload::options(&proxy.url).unwrap();
				EndpointKey::from_options(&opts)
			})
			.collect();
		tokio::time::timeout(Duration::from_secs(3), async {
			while endpoint_keys[..LONG_LIVED]
				.iter()
				.any(|ep| endpoint_stats(ep).batch_queries.load(Ordering::SeqCst) == 0)
			{
				tokio::time::sleep(Duration::from_millis(20)).await;
			}
		})
		.await
		.expect("all 4 long-lived endpoints must actively probe");
		assert_eq!(GLOBAL_ACTIVE_CONNS.load(Ordering::SeqCst), LONG_LIVED);

		// Start and immediately cancel the 5th endpoint's child while the first
		// 4 remain stuck indefinitely. The 5th must confirm in bounded time
		// without global concurrent connections ever exceeding 4.
		let sup5 = aidash_application::task_group::DrainSupervisor::new(1);
		let s5 = Arc::new(tokio::sync::Notify::new());
		let (id5_tx, id5_rx) = tokio::sync::oneshot::channel();
		let mut p5 = Box::pin(crate::capabilities::reclamation::join_isolated_under(
			&sup5,
			[advisory_lock_and_report_identity(
				pools[LONG_LIVED].clone(),
				db.tenant("acme").await,
				id5_tx,
				Arc::clone(&s5),
				Some(Duration::from_millis(180)),
				2015_0500_i64 + LONG_LIVED as i64,
			)],
		));
		assert!(futures_util::poll!(&mut p5).is_pending());
		let _id5 = id5_rx.await.unwrap();
		s5.notified().await;
		drop(p5);

		let drained5 = tokio::time::timeout(Duration::from_secs(5), sup5.abort_and_drain())
			.await
			.expect("5th endpoint must not starve behind 4 long-lived disposals");
		assert_eq!(sup5.next_generation(drained5).unwrap().generation(), 2);
		assert!(
			GLOBAL_PEAK_CONNS.load(Ordering::SeqCst) <= OBSERVER_MAX_TOTAL_CONNECTIONS,
			"peak observer connections exceeded hard cap {OBSERVER_MAX_TOTAL_CONNECTIONS}"
		);
		assert_eq!(in_flight_count(), baseline + LONG_LIVED);
		for identity in &long_ids {
			assert!(has_identity_entry(identity));
		}

		// Unblock and drain the 4 long-lived endpoints cleanly.
		drop(pauses);
		for sup in supervisors {
			let drained = tokio::time::timeout(Duration::from_secs(5), sup.abort_and_drain())
				.await
				.expect("long-lived endpoint must drain after unblock");
			assert_eq!(sup.next_generation(drained).unwrap().generation(), 2);
		}
		assert_eq!(in_flight_count(), baseline);
		tokio::time::timeout(Duration::from_secs(2), async {
			while GLOBAL_ACTIVE_CONNS.load(Ordering::SeqCst) != 0 {
				tokio::time::sleep(Duration::from_millis(15)).await;
			}
		})
		.await
		.expect("all observer connections must drop once idle");
		for pool in pools {
			pool.close().await;
		}
	}

	#[test]
	fn collect_due_targets_rotates_all_entries_past_batch_limit() {
		const TOTAL: usize = WATCH_BATCH_LIMIT + 6;
		let endpoint = EndpointKey {
			host: "rotation.test.local".into(),
			port: 5432,
			database: Some("aidash".into()),
			username: "aidash_server".into(),
		};
		let options = Arc::new(
			sqlx::postgres::PgConnectOptions::new()
				.host(&endpoint.host)
				.port(endpoint.port)
				.database("aidash")
				.username(&endpoint.username),
		);
		let instance = InstanceIdentity {
			system_id: 900_999,
			postmaster_start: "2026-12-21T00:00:00.000000Z".into(),
			in_recovery: false,
			server_addr: Some("127.0.0.1".into()),
			server_port: Some(5432),
		};
		let base_time = Instant::now();
		let mut supervisors = Vec::with_capacity(TOTAL);
		let mut keys = Vec::with_capacity(TOTAL);

		let rt = tokio::runtime::Builder::new_current_thread()
			.build()
			.unwrap();
		rt.block_on(async {
			let _serial = test_lock().await;
			for index in 0..TOTAL {
				let sup = aidash_application::task_group::DrainSupervisor::new(1);
				let key = BackendKey {
					system_id: instance.system_id,
					backend_pid: 10_000 + index as i32,
				};
				let identity = BackendIdentity {
					key,
					backend_start: format!("2026-12-21T00:00:{:02}.000000Z", index % 60),
					instance: instance.clone(),
				};
				let disposal = DisposalKey::from_identity(&identity);
				let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
				let storage_key = StorageKey {
					disposal,
					generation,
				};
				let task_hold = crate::database::provider_io::isolated_task_under(&sup, async {
					aidash_application::task_group::current_disposal_hold()
				})
				.await
				.unwrap()
				.value;
				assert!(task_hold.is_some());
				let mut map = lock_in_flight();
				map.insert(
					storage_key.clone(),
					Entry {
						owner_id: None,
						fence: None,
						hold: Keep::new(None, task_hold),
						endpoint: Some(endpoint.clone()),
						probe_options: Some(Arc::clone(&options)),
						next_poll_at: Some(base_time),
						last_probed_seq: 0,
						begin_pending: false,
						blocker: None,
						runtime: test_runtime(),
					},
				);
				update_flag(&map);
				supervisors.push(sup);
				keys.push(storage_key);
			}

			let mut seen = HashSet::new();
			let mut now = base_time;
			for batch_index in 0..5 {
				let (due, _, any_for_endpoint) = collect_due_targets(&endpoint, now);
				assert!(any_for_endpoint);
				assert_eq!(due.len(), WATCH_BATCH_LIMIT);
				for target in &due {
					seen.insert(target.storage_key.clone());
					mark_alive(&target.storage_key, now + WATCH_POLL);
				}
				if batch_index == 1 {
					assert_eq!(
						seen.len(),
						TOTAL,
						"all {TOTAL} due entries must be probed within 2 batches"
					);
				}
				now += WATCH_POLL;
			}

			for storage_key in &keys {
				confirm_storage_key(storage_key);
			}
		});
		drop(supervisors);
	}

	async fn try_exclusive_gate_lock(owner_url: &str) -> bool {
		let mut conn = sqlx::PgConnection::connect(owner_url).await.unwrap();
		sqlx::query("BEGIN").execute(&mut conn).await.unwrap();
		let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
			.bind(crate::database::visibility::GATE_KEY)
			.fetch_one(&mut conn)
			.await
			.unwrap();
		sqlx::query("ROLLBACK").execute(&mut conn).await.unwrap();
		acquired
	}

	#[rstest::rstest]
	#[tokio::test]
	async fn cancelled_child_during_visibility_check_in_retains_hold_until_rollback(
		#[future] database: DatabaseFixture,
	) {
		let db = database.await;
		let _serial = test_lock().await;
		let scope = db.tenant("acme").await;
		let raw_pool = db.pool().await;
		let proxy = crate::database::native::tests::DelayProxy::start(&db.url).await;
		let proxied_pool = crate::database::native::Pool::from(
			crate::database::runtime::connect(&proxy.url, 4)
				.await
				.unwrap()
				.into_postgres()
				.unwrap(),
		);
		let supervisor = aidash_application::task_group::DrainSupervisor::new(1);
		let baseline = in_flight_count();
		let epoch_ready = Arc::new(tokio::sync::Notify::new());
		let child_epoch_ready = Arc::clone(&epoch_ready);
		let proceed = Arc::new(tokio::sync::Notify::new());
		let child_proceed = Arc::clone(&proceed);
		let begin_entered = Arc::new(tokio::sync::Notify::new());
		let child_begin_entered = Arc::clone(&begin_entered);

		let child_raw_pool = raw_pool.clone();
		let child: std::pin::Pin<Box<dyn Future<Output = crate::Result<()>> + Send + 'static>> =
			Box::pin(async move {
				let _epoch = crate::database::test_root(async |outside| {
					crate::database::visibility::VisibilityEpoch::begin_on_pool(
						outside,
						&child_raw_pool,
						"wave8_cancel_open",
					)
					.await
				})
				.await?;
				child_epoch_ready.notify_one();
				child_proceed.notified().await;
				child_begin_entered.notify_one();
				// Blocks inside `Bounded::start -> visibility::check_in -> gate_row()`
				// after acquiring the shared GATE_KEY advisory lock, before `stage_events`
				// or `begin()` returns.
				let _tx = proxied_pool.begin(&scope).await?;
				Ok(())
			});

		let mut parent = Box::pin(crate::capabilities::reclamation::join_isolated_under(
			&supervisor,
			[child],
		));
		assert!(futures_util::poll!(&mut parent).is_pending());
		tokio::time::timeout(Duration::from_secs(5), epoch_ready.notified())
			.await
			.expect("child must open VisibilityEpoch before gate block");

		// Hold ACCESS EXCLUSIVE on public.atomic_gate so `visibility::check_in`
		// acquires the shared GATE_KEY advisory lock and then blocks reading the row.
		let mut blocker = db.owner_connection.begin().await.unwrap();
		blocker
			.execute(
				"LOCK TABLE public.atomic_gate IN ACCESS EXCLUSIVE MODE",
				vec![],
			)
			.await
			.unwrap();
		proceed.notify_one();
		tokio::time::timeout(Duration::from_secs(5), begin_entered.notified())
			.await
			.expect("child must enter proxied_pool.begin()");

		tokio::time::timeout(Duration::from_secs(5), async {
			while try_exclusive_gate_lock(&db.owner_url).await {
				tokio::time::sleep(Duration::from_millis(15)).await;
			}
		})
		.await
		.expect("visibility::check_in must acquire the shared GATE_KEY lock while blocked");

		// Pause physical rollback bytes on the wire and cancel the child right
		// inside `visibility::check_in`, before `begin()` ever returns.
		let pause = proxy.pause().await;
		drop(parent);
		blocker.rollback().await.unwrap();

		tokio::time::timeout(Duration::from_secs(2), async {
			while in_flight_count() == baseline {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("cancelling during visibility::check_in must register IN_FLIGHT hold");
		assert_eq!(in_flight_count(), baseline + 1);
		assert!(
			!try_exclusive_gate_lock(&db.owner_url).await,
			"shared visibility-gate lock must stay held while rollback is paused on the wire"
		);

		let mut drain = Box::pin(supervisor.abort_and_drain());
		assert!(
			tokio::time::timeout(Duration::from_millis(250), &mut drain)
				.await
				.is_err(),
			"abort_and_drain must stay pending until visibility::check_in rollback finishes"
		);
		assert_eq!(supervisor.active_count(), 1);

		drop(pause);
		let drained = tokio::time::timeout(Duration::from_secs(5), drain)
			.await
			.expect("drain must complete once physical rollback finishes");
		assert_eq!(supervisor.next_generation(drained).unwrap().generation(), 2);
		assert_eq!(supervisor.active_count(), 0);
		assert_eq!(in_flight_count(), baseline);
		assert!(
			try_exclusive_gate_lock(&db.owner_url).await,
			"shared visibility-gate lock must release immediately after drain"
		);
		raw_pool.close().await;
	}

	async fn read_tx_identity(tx: &mut crate::database::native::Transaction) -> BackendIdentity {
		use reinhardt::query::{PostgresQueryBuilder, Query, QueryStatementBuilder};
		let mut select = Query::select();
		select_backend_identity(&mut select);
		let sql = select.to_string(PostgresQueryBuilder);
		let row = tx.fetch_one(&sql, vec![]).await.unwrap();
		BackendIdentity::from_row(&row).unwrap()
	}

	async fn backend_state(
		options: &sqlx::postgres::PgConnectOptions,
		identity: &BackendIdentity,
	) -> Option<String> {
		let mut conn = sqlx::PgConnection::connect_with(options).await.unwrap();
		sqlx::query_scalar::<_, Option<String>>(
			"SELECT state FROM pg_stat_activity \
			 WHERE pid = $1 \
			   AND to_char(backend_start AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') = $2",
		)
		.bind(identity.key.backend_pid)
		.bind(&identity.backend_start)
		.fetch_optional(&mut conn)
		.await
		.unwrap()
		.flatten()
	}

	#[rstest::rstest]
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn timed_out_begin_registers_before_pool_return_and_completes_on_live_backend(
		#[future] database: DatabaseFixture,
	) {
		let db = database.await;
		let _serial = test_lock().await;
		let scope = db.tenant("acme").await;
		let direct_options = crate::database::workload::options(&db.url).unwrap();
		let proxy = crate::database::native::tests::DelayProxy::start(&db.url).await;
		let hook = crate::database::runtime::TestReleaseHook::default();
		let proxied_pool = crate::database::runtime::open_for_test(
			&proxy.url,
			1,
			Duration::from_secs(60),
			hook.clone(),
		)
		.await
		.unwrap()
		.with_deadline(Duration::from_millis(150));

		// Warm the single-connection pool and capture the live backend identity.
		let mut warm_tx = proxied_pool.begin(&scope).await.unwrap();
		let warm_identity = read_tx_identity(&mut warm_tx).await;
		warm_tx.rollback().await.unwrap();
		tokio::time::timeout(Duration::from_secs(5), async {
			while hook.calls.load(Ordering::SeqCst) < 1 {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("warm connection must finish after_release before test");
		let calls_before = hook.calls.load(Ordering::SeqCst);

		let begin_entered = Arc::new(tokio::sync::Notify::new());
		let begin_proceed = Arc::new(tokio::sync::Notify::new());
		proxied_pool.pause_next_begin(crate::database::limits::TestBeginPause {
			entered: Arc::clone(&begin_entered),
			proceed: Arc::clone(&begin_proceed),
		});

		let supervisor = aidash_application::task_group::DrainSupervisor::new(1);
		let child_pool = proxied_pool.clone();
		let child_scope = scope.clone();
		let child: std::pin::Pin<Box<dyn Future<Output = crate::Result<()>> + Send + 'static>> =
			Box::pin(async move {
				let _tx = child_pool.begin(&child_scope).await?;
				Ok(())
			});

		let mut parent = Box::pin(crate::capabilities::reclamation::join_isolated_under(
			&supervisor,
			[child],
		));
		assert!(futures_util::poll!(&mut parent).is_pending());
		tokio::time::timeout(Duration::from_secs(5), begin_entered.notified())
			.await
			.expect("start_tracked must reach BEGIN pause after capturing backend identity");

		// Pause client->server bytes so `BEGIN` hits the real 150ms deadline
		// and SQLx's background `run_after_release` waits until we release the
		// wire pause.
		let pause = proxy.pause().await;
		begin_proceed.notify_one();

		let outcome = tokio::time::timeout(Duration::from_secs(5), &mut parent)
			.await
			.expect("child BEGIN must time out at the 150ms deadline");
		assert!(outcome.is_err(), "timed-out BEGIN must return an error");
		assert!(has_identity_entry(&warm_identity));
		assert_eq!(supervisor.active_count(), 1);

		let mut drain = Box::pin(supervisor.abort_and_drain());
		assert!(
			tokio::time::timeout(Duration::from_millis(250), &mut drain)
				.await
				.is_err(),
			"abort_and_drain must stay pending until timed-out BEGIN reset finishes"
		);

		drop(pause);
		let drained = tokio::time::timeout(Duration::from_secs(5), drain)
			.await
			.expect("drain must complete once after_release rolls back and resets");
		assert_eq!(supervisor.next_generation(drained).unwrap().generation(), 2);
		assert_eq!(supervisor.active_count(), 0);
		assert!(!has_identity_entry(&warm_identity));
		assert_eq!(
			hook.calls.load(Ordering::SeqCst),
			calls_before + 1,
			"timed-out BEGIN must pass through run_after_release"
		);
		assert!(
			backend_alive(&direct_options, &warm_identity)
				.await
				.unwrap(),
			"reusable backend must stay alive after timed-out BEGIN recovery"
		);
		tokio::time::timeout(Duration::from_secs(2), async {
			while backend_state(&direct_options, &warm_identity)
				.await
				.as_deref() != Some("idle")
			{
				tokio::time::sleep(Duration::from_millis(15)).await;
			}
		})
		.await
		.expect("reusable backend must return to idle state (not idle in transaction)");

		// Re-acquiring from the size-1 pool must reuse the exact same live
		// backend generation without killing it.
		let mut reused_tx = proxied_pool.begin(&scope).await.unwrap();
		let reused_identity = read_tx_identity(&mut reused_tx).await;
		reused_tx.rollback().await.unwrap();
		assert_eq!(reused_identity.key, warm_identity.key);
		assert_eq!(reused_identity.backend_start, warm_identity.backend_start);
	}

	/// An unanswered `BEGIN` outlives its owner's scope when nothing supervises
	/// it: the owner's fence goes, but the rollback the connection still needs
	/// stays known until the pool has it back.
	#[rstest::rstest]
	#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
	async fn timed_out_begin_of_an_ended_owner_still_rolls_back_before_reuse(
		#[future] database: DatabaseFixture,
	) {
		let db = database.await;
		let _serial = test_lock().await;
		let scope = db.tenant("acme").await;
		let proxy = crate::database::native::tests::DelayProxy::start(&db.url).await;
		let pool = crate::database::runtime::open_for_test(
			&proxy.url,
			1,
			Duration::from_secs(60),
			crate::database::runtime::TestReleaseHook::default(),
		)
		.await
		.unwrap()
		.with_deadline(Duration::from_millis(150));
		let mut warm = pool.begin(&scope).await.unwrap();
		let identity = read_tx_identity(&mut warm).await;
		warm.rollback().await.unwrap();

		let entered = Arc::new(tokio::sync::Notify::new());
		let proceed = Arc::new(tokio::sync::Notify::new());
		pool.pause_next_begin(crate::database::limits::TestBeginPause {
			entered: Arc::clone(&entered),
			proceed: Arc::clone(&proceed),
		});
		let (child_pool, child_scope) = (pool.clone(), scope.clone());
		let owner = tokio::spawn(run_owner(run_root(async move |outside| {
			child_pool
				.scoped_with(outside, &child_scope, async |_| Ok(()))
				.await
		})));
		tokio::time::timeout(Duration::from_secs(5), entered.notified())
			.await
			.expect("the owner must reach BEGIN");
		let pause = proxy.pause().await;
		proceed.notify_one();
		assert!(owner.await.unwrap().is_err(), "BEGIN was not answered");
		// Tests outside this module register disposals in the same map, so only
		// this backend's own entry says anything.
		assert!(
			has_identity_entry(&identity),
			"the ended owner must leave the rollback obligation behind"
		);

		drop(pause);
		// Without the rollback, resetting the session leaves it "idle in
		// transaction" for the next borrower.
		let direct = crate::database::workload::options(&db.url).unwrap();
		tokio::time::timeout(Duration::from_secs(5), async {
			while backend_state(&direct, &identity).await.as_deref() != Some("idle")
				|| has_identity_entry(&identity)
			{
				tokio::time::sleep(Duration::from_millis(15)).await;
			}
		})
		.await
		.expect("the abandoned BEGIN must be rolled back before reuse");
		let mut reused = pool.begin(&scope).await.unwrap();
		assert_eq!(read_tx_identity(&mut reused).await.key, identity.key);
		reused.rollback().await.unwrap();
		assert!(!has_identity_entry(&identity));
	}
}
