//! Tracks unconfirmed `OutsideTx` database disposals until PostgreSQL's
//! `after_release` confirms rollback and session reset (ADR 0234).
use aidash_application::{outside_tx::DisposalFence, task_group::DisposalHold};
use std::{
	collections::HashMap,
	future::Future,
	sync::{
		Arc, LazyLock, Mutex,
		atomic::{AtomicBool, AtomicU64, Ordering},
	},
};

#[derive(Debug, Clone, Copy, Eq, PartialEq, Hash)]
pub(in crate::database) struct BackendKey {
	pub(in crate::database) system_id: i64,
	pub(in crate::database) backend_pid: i32,
}

type Slot = Arc<Mutex<Option<DisposalFence>>>;

use sqlx::Connection as _;

tokio::task_local! {
	static ACTIVE_OWNER: u64;
	static ACTIVE_SLOT: Slot;
}

static NEXT_OWNER: AtomicU64 = AtomicU64::new(1);
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
static IN_FLIGHT: LazyLock<Mutex<HashMap<BackendKey, Entry>>> = LazyLock::new(Default::default);
static HAS_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

struct Entry {
	generation: u64,
	owner_id: Option<u64>,
	fence: Option<DisposalFence>,
	hold: Option<DisposalHold>,
	backend_start: Option<String>,
	probe_options: Option<Arc<sqlx::postgres::PgConnectOptions>>,
	watching: bool,
	wake: Arc<tokio::sync::Notify>,
}

const WATCH_GRACE: std::time::Duration = std::time::Duration::from_millis(25);
const WATCH_POLL: std::time::Duration = std::time::Duration::from_millis(20);
const WATCH_MAX_BACKOFF: std::time::Duration = std::time::Duration::from_millis(250);

struct WatchSpec {
	key: BackendKey,
	generation: u64,
	backend_start: String,
	options: Arc<sqlx::postgres::PgConnectOptions>,
	wake: Arc<tokio::sync::Notify>,
	immediate: bool,
}

/// Append the physical backend identity columns to `select` through Reinhardt Query
/// so `stage_events` and `after_release` share the same projection and column names.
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
		);
}

fn backend_alive_sql() -> String {
	use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
	let mut select = Query::select();
	select
		.expr_as(
			Expr::cust("(SELECT system_identifier FROM pg_control_system())"),
			Alias::new("system_id"),
		)
		.expr_as(
			Expr::cust(
				"EXISTS (SELECT 1 FROM pg_stat_activity WHERE pid = $1 \
				 AND to_char(backend_start AT TIME ZONE 'UTC', \
				 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') = $2)",
			),
			Alias::new("alive"),
		);
	select.to_string(PostgresQueryBuilder)
}

async fn query_backend_alive(
	connection: &mut sqlx::PgConnection,
	backend_pid: i32,
	backend_start: &str,
) -> std::result::Result<(i64, bool), sqlx::Error> {
	sqlx::query_as(&backend_alive_sql())
		.bind(backend_pid)
		.bind(backend_start)
		.fetch_one(connection)
		.await
}

#[cfg(test)]
async fn backend_alive(
	options: &sqlx::postgres::PgConnectOptions,
	key: BackendKey,
	backend_start: &str,
) -> std::result::Result<bool, sqlx::Error> {
	let mut conn = sqlx::PgConnection::connect_with(options).await?;
	let (system_id, alive) = query_backend_alive(&mut conn, key.backend_pid, backend_start).await?;
	assert_eq!(system_id, key.system_id, "probe connected to wrong cluster");
	Ok(alive)
}

fn entry_matches(key: BackendKey, generation: u64) -> bool {
	lock_in_flight()
		.get(&key)
		.is_some_and(|entry| entry.generation == generation)
}

fn prepare_watch_spec(key: BackendKey, entry: &mut Entry, immediate: bool) -> Option<WatchSpec> {
	if entry.watching || entry.hold.is_none() {
		return None;
	}
	let backend_start = entry.backend_start.clone()?;
	let options = entry.probe_options.clone()?;
	entry.watching = true;
	Some(WatchSpec {
		key,
		generation: entry.generation,
		backend_start,
		options,
		wake: Arc::clone(&entry.wake),
		immediate,
	})
}

fn spawn_watcher_if_needed(spec: WatchSpec) {
	if let Ok(handle) = tokio::runtime::Handle::try_current() {
		handle.spawn(watch_backend_termination(spec));
	} else {
		let mut map = lock_in_flight();
		if let Some(entry) = map.get_mut(&spec.key)
			&& entry.generation == spec.generation
		{
			entry.watching = false;
		}
	}
}

async fn watch_backend_termination(spec: WatchSpec) {
	if !spec.immediate {
		let _ = tokio::time::timeout(WATCH_GRACE, spec.wake.notified()).await;
	}
	let mut backoff = WATCH_GRACE;
	loop {
		if !entry_matches(spec.key, spec.generation) {
			return;
		}
		let connected = tokio::time::timeout(
			super::limits::RELEASE_LIMIT,
			sqlx::PgConnection::connect_with(spec.options.as_ref()),
		)
		.await;
		match connected {
			Ok(Ok(mut conn)) => {
				backoff = WATCH_GRACE;
				while entry_matches(spec.key, spec.generation) {
					let probed = tokio::time::timeout(
						super::limits::RELEASE_LIMIT,
						query_backend_alive(&mut conn, spec.key.backend_pid, &spec.backend_start),
					)
					.await;
					match probed {
						Ok(Ok((system_id, false))) if system_id == spec.key.system_id => {
							confirm_generation(spec.key, spec.generation);
							return;
						}
						Ok(Ok((_system_id, true))) => {
							let _ = tokio::time::timeout(WATCH_POLL, spec.wake.notified()).await;
						}
						Ok(Ok((other_system_id, false))) => {
							tracing::warn!(
								expected_system_id = spec.key.system_id,
								other_system_id,
								backend_pid = spec.key.backend_pid,
								"backend termination probe saw a different PostgreSQL system_id"
							);
							break;
						}
						Ok(Err(_)) | Err(_) => break,
					}
				}
			}
			Ok(Err(_)) | Err(_) => {}
		}
		if !entry_matches(spec.key, spec.generation) {
			return;
		}
		let _ = tokio::time::timeout(backoff, spec.wake.notified()).await;
		backoff = (backoff * 2).min(WATCH_MAX_BACKOFF);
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

pub(crate) async fn run_owner<T>(work: impl Future<Output = T>) -> T {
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
		let mut watchers = Vec::new();
		{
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
					} else if let Some(spec) = prepare_watch_spec(key, entry, false) {
						watchers.push(spec);
					}
				}
			}
			update_flag(&map);
		}
		drop(removed);
		for spec in watchers {
			spawn_watcher_if_needed(spec);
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
	take_slot_with_probe(key, None, None)
}

pub(super) fn take_slot_with_probe(
	key: BackendKey,
	backend_start: Option<String>,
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
	let owner_id = ACTIVE_OWNER.try_with(|id| *id).ok();
	let generation = NEXT_GENERATION.fetch_add(1, Ordering::Relaxed);
	Some(PendingDisposal {
		key,
		generation,
		owner_id,
		has_hold,
		backend_start,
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

/// Confirm definitive physical disposal only when the backend generation
/// (`backend_start`) matches, preventing a reused PID from clearing an older
/// backend's entry.
pub(super) fn confirm_identity(key: BackendKey, backend_start: &str) {
	confirm_matching(key, Some(backend_start));
}

fn confirm_matching(key: BackendKey, backend_start: Option<&str>) {
	let removed = {
		let mut map = lock_in_flight();
		let matches = map.get(&key).is_some_and(|entry| match backend_start {
			Some(actual) => entry
				.backend_start
				.as_deref()
				.is_none_or(|expected| expected == actual),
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
/// until the backend termination watcher proves that exact backend generation
/// is gone from `pg_stat_activity`.
pub(super) fn await_backend_termination(key: BackendKey, backend_start: &str) {
	let mut removed = None;
	let mut wake = None;
	let mut spec = None;
	{
		let mut map = lock_in_flight();
		let matches = map.get(&key).is_some_and(|entry| {
			entry
				.backend_start
				.as_deref()
				.is_none_or(|expected| expected == backend_start)
		});
		if matches {
			let keep_for_watch = map.get(&key).is_some_and(|entry| {
				entry.hold.is_some()
					&& entry.backend_start.is_some()
					&& entry.probe_options.is_some()
			});
			if keep_for_watch {
				if let Some(entry) = map.get_mut(&key) {
					wake = Some(Arc::clone(&entry.wake));
					spec = prepare_watch_spec(key, entry, true);
				}
			} else {
				removed = map.remove(&key);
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
	if let Some(wake) = wake {
		wake.notify_one();
	}
	if let Some(spec) = spec {
		spawn_watcher_if_needed(spec);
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
					probe_options: self.probe_options.take(),
					watching: false,
					wake: Arc::new(tokio::sync::Notify::new()),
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
			let spec = {
				let mut map = lock_in_flight();
				map.get_mut(&self.key)
					.filter(|entry| entry.generation == self.generation)
					.and_then(|entry| prepare_watch_spec(self.key, entry, false))
			};
			if let Some(spec) = spec {
				spawn_watcher_if_needed(spec);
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
		assert!(sql.contains("pg_control_system()"), "{sql}");
		assert!(sql.contains("system_id"), "{sql}");
		assert!(sql.contains("pg_backend_pid()"), "{sql}");
		assert!(sql.contains("backend_pid"), "{sql}");
		assert!(sql.contains("pg_stat_activity"), "{sql}");
		assert!(sql.contains("backend_start"), "{sql}");
		let alive = backend_alive_sql();
		assert!(alive.starts_with("SELECT "), "{alive}");
		assert!(alive.contains("pg_control_system()"), "{alive}");
		assert!(alive.contains("pg_stat_activity"), "{alive}");
		assert!(alive.contains("backend_start"), "{alive}");
	}

	use crate::apps::execution::test_database::{DatabaseFixture, database};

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
			std::time::Duration::from_secs(1),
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
		identity_tx: tokio::sync::oneshot::Sender<(BackendKey, String)>,
		started: Arc<tokio::sync::Notify>,
		hold_before_ready: Option<std::time::Duration>,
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
			let system_id = row
				.get::<i64>("system_id")
				.map_err(reinhardt::core::exception::Error::from)?;
			let backend_pid = row
				.get::<i32>("backend_pid")
				.map_err(reinhardt::core::exception::Error::from)?;
			let backend_start = row
				.get::<String>("backend_start")
				.map_err(reinhardt::core::exception::Error::from)?;
			if let Some(wait) = hold_before_ready {
				tokio::time::sleep(wait).await;
			}
			let _ = identity_tx.send((
				BackendKey {
					system_id,
					backend_pid,
				},
				backend_start,
			));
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
			std::time::Duration::from_millis(120),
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
				Some(std::time::Duration::from_millis(180)),
				None,
			)],
		));
		assert!(futures_util::poll!(&mut parent).is_pending());
		let (key, backend_start) = identity_rx.await.unwrap();
		started.notified().await;

		let pause = proxy.pause().await;
		drop(parent);

		tokio::time::timeout(std::time::Duration::from_secs(2), async {
			while in_flight_count() == baseline {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("cancelled child must register IN_FLIGHT hold");
		assert_nowait_locked(&db, &observer_scope, &nowait_sql).await;
		assert!(
			backend_alive(&direct_options, key, &backend_start)
				.await
				.unwrap()
		);

		let mut drain = Box::pin(supervisor.abort_and_drain());
		assert!(
			tokio::time::timeout(std::time::Duration::from_millis(200), &mut drain)
				.await
				.is_err(),
			"drain must stay pending while max-lifetime backend still holds row lock"
		);
		assert_eq!(supervisor.active_count(), 1);
		assert_eq!(in_flight_count(), baseline + 1);
		assert_eq!(hook.calls.load(Ordering::SeqCst), 0);

		drop(pause);
		let drained = tokio::time::timeout(std::time::Duration::from_secs(5), drain)
			.await
			.expect("watcher must confirm max-lifetime backend termination");
		assert_eq!(supervisor.next_generation(drained).unwrap().generation(), 2);
		assert_eq!(supervisor.active_count(), 0);
		assert_eq!(in_flight_count(), baseline);
		assert_eq!(hook.calls.load(Ordering::SeqCst), 0);
		assert!(
			!backend_alive(&direct_options, key, &backend_start)
				.await
				.unwrap()
		);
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
			std::time::Duration::from_secs(60),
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
		let (key, backend_start) = identity_rx.await.unwrap();
		started.notified().await;

		let close_driver = driver.clone();
		let close_task = tokio::spawn(async move {
			close_driver.close().await;
		});
		tokio::time::timeout(std::time::Duration::from_secs(2), async {
			while !driver.is_closed() {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("pool must enter closed state");

		let pause = proxy.pause().await;
		drop(parent);

		tokio::time::timeout(std::time::Duration::from_secs(2), async {
			while in_flight_count() == baseline {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("cancelled child must register IN_FLIGHT hold");
		assert_nowait_locked(&db, &observer_scope, &nowait_sql).await;
		assert!(
			backend_alive(&direct_options, key, &backend_start)
				.await
				.unwrap()
		);

		let mut drain = Box::pin(supervisor.abort_and_drain());
		assert!(
			tokio::time::timeout(std::time::Duration::from_millis(200), &mut drain)
				.await
				.is_err(),
			"drain must stay pending while closed-pool backend still holds row lock"
		);
		assert_eq!(supervisor.active_count(), 1);
		assert_eq!(in_flight_count(), baseline + 1);
		assert_eq!(hook.calls.load(Ordering::SeqCst), 0);

		drop(pause);
		let drained = tokio::time::timeout(std::time::Duration::from_secs(5), drain)
			.await
			.expect("watcher must confirm closed-pool backend termination");
		close_task.await.unwrap();
		assert_eq!(supervisor.next_generation(drained).unwrap().generation(), 2);
		assert_eq!(supervisor.active_count(), 0);
		assert_eq!(in_flight_count(), baseline);
		assert_eq!(hook.calls.load(Ordering::SeqCst), 0);
		assert!(
			!backend_alive(&direct_options, key, &backend_start)
				.await
				.unwrap()
		);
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
			std::time::Duration::from_secs(60),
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
		let (key, backend_start) = identity_rx.await.unwrap();
		started.notified().await;

		let pause = if after_identity {
			drop(parent);
			tokio::time::timeout(
				std::time::Duration::from_secs(2),
				fault.key_ready.notified(),
			)
			.await
			.expect("after_release must reach identity lookup fault");
			let pause = proxy.pause().await;
			fault.proceed.notify_one();
			pause
		} else {
			let pause = proxy.pause().await;
			drop(parent);
			tokio::time::timeout(
				std::time::Duration::from_secs(2),
				fault.key_ready.notified(),
			)
			.await
			.expect("after_release must reach pre-identity fault");
			fault.proceed.notify_one();
			pause
		};

		tokio::time::timeout(std::time::Duration::from_secs(2), hook.finished.notified())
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
		assert!(
			backend_alive(&direct_options, key, &backend_start)
				.await
				.unwrap()
		);

		// Even though after_release already returned Err and requested close,
		// drain must remain fenced until PostgreSQL terminates this exact backend.
		let mut drain = Box::pin(supervisor.abort_and_drain());
		assert!(
			tokio::time::timeout(std::time::Duration::from_millis(200), &mut drain)
				.await
				.is_err(),
			"drain must stay pending until failed connection physically terminates"
		);
		assert_eq!(supervisor.active_count(), 1);
		assert_eq!(in_flight_count(), baseline + 1);

		drop(pause);
		let drained = tokio::time::timeout(std::time::Duration::from_secs(5), drain)
			.await
			.expect("watcher must confirm backend termination after injected failure");
		assert_eq!(supervisor.next_generation(drained).unwrap().generation(), 2);
		assert_eq!(supervisor.active_count(), 0);
		assert_eq!(in_flight_count(), baseline);
		assert!(
			!backend_alive(&direct_options, key, &backend_start)
				.await
				.unwrap()
		);
		if let Some(lock_key) = advisory_lock_key {
			assert!(
				try_advisory_lock(&direct_options, lock_key, true).await,
				"session advisory lock must release once backend terminates"
			);
		}
		assert_nowait_unlocked(&db, &observer_scope, &nowait_sql).await;
	}
}
