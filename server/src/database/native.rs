//! Typed projections executed exclusively by Reinhardt's native database executors.
//! SQL is compiled by Reinhardt Query at the owning repository. Projection columns
//! are explicit for tuples; database rows never acquire an invented field order.
use crate::{Error, Result};
use aidash_application::OutsideTx;
use aidash_application::tenancy::TenancyScope;
use async_trait::async_trait;
use reinhardt::db::backends::{DatabaseConnection, QueryValue, TransactionExecutor};
use reinhardt::db::orm::AtomicTransaction;
use reinhardt::db::orm::connection::{DatabaseConnectionLease, QueryRow};
use serde::de::{DeserializeOwned, IntoDeserializer};
use std::panic::Location;
use std::{future::Future, marker::PhantomData, sync::Arc};

/// PostgreSQL gives each writing savepoint its own xmin, including after
/// RELEASE. An older visible row is already committed. For other rows use
/// the signed XID age difference to recover the full xid8 across wraparound.
/// Reinhardt Query has no typed expression for these MVCC system functions.
pub(crate) fn committed_row(alias: Option<&'static str>) -> reinhardt::query::SimpleExpr {
	let xmin = alias.map_or_else(|| "xmin".to_owned(), |table| format!("{table}.xmin"));
	reinhardt::query::Expr::cust(format!(
		"CASE WHEN pg_current_xact_id_if_assigned() IS NULL THEN TRUE
 WHEN age({xmin}) > age(pg_current_xact_id_if_assigned()::xid) THEN TRUE
 ELSE pg_xact_status((pg_current_xact_id_if_assigned()::text::bigint
 + age(pg_current_xact_id_if_assigned()::xid) - age({xmin}))::text::xid8)
 IS NOT DISTINCT FROM 'committed' END"
	))
	.into()
}

/// A pool's connection counts at one moment, for metrics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PoolUsage {
	pub open: u32,
	pub idle: usize,
	pub max: u32,
}

/// A Reinhardt connection owns persistence; the SQLx driver is confined to pool
/// configuration and infrastructure fixtures, never repository execution.
#[derive(Clone)]
pub struct Pool {
	backend: Arc<super::limits::Bounded>,
	driver: sqlx::PgPool,
	fair: Option<Arc<super::fair_share::FairShare>>,
	// One permit per connection, shared by every clone. Only a Cross-Cell plan
	// takes them, so that it never waits for a connection it did not reserve.
	cross_cell: Arc<tokio::sync::Semaphore>,
	memory_recovery: Option<Arc<dyn aidash_application::ports::memory::MemoryRecovery>>,
	dashboard_policy: Option<aidash_application::ports::authorization::dashboard::AccountPolicy>,
	journal_cache: Arc<crate::cache::JournalCache>,
	in_flight: Arc<super::authority_change::InFlightLocks>,
	#[cfg(debug_assertions)]
	fixture_driver: Arc<std::sync::OnceLock<sqlx::PgPool>>,
}
impl From<sqlx::PgPool> for Pool {
	fn from(driver: sqlx::PgPool) -> Self {
		Self::new(driver, None, false)
	}
}
impl Pool {
	pub(super) fn new(driver: sqlx::PgPool, name: Option<&'static str>, fair: bool) -> Self {
		let size = driver.options().get_max_connections() as usize;
		let fair = fair.then(|| Arc::new(super::fair_share::FairShare::new(size)));
		let in_flight = super::authority_change::InFlightLocks::new(driver.clone());
		Self {
			cross_cell: Arc::new(tokio::sync::Semaphore::new(size)),
			backend: super::limits::pool_backend(
				driver.clone(),
				name,
				fair.clone(),
				crate::apps::execution::models::event_records::publication::Mode::Commit,
			),
			driver,
			fair,
			memory_recovery: None,
			dashboard_policy: None,
			journal_cache: Arc::new(crate::cache::JournalCache::in_memory_default()),
			in_flight,
			#[cfg(debug_assertions)]
			fixture_driver: Default::default(),
		}
	}
	/// Simulate the D1 writer on an isolated test pool without changing other
	/// pools, even clones using the same physical PostgreSQL sessions.
	#[cfg(test)]
	pub(crate) fn with_legacy_events(mut self) -> Self {
		self.backend = super::limits::pool_backend(
			self.driver.clone(),
			None,
			self.fair.clone(),
			crate::apps::execution::models::event_records::publication::Mode::Legacy,
		);
		self
	}
	#[cfg(test)]
	pub(super) fn with_deadline(mut self, deadline: std::time::Duration) -> Self {
		self.backend = super::limits::pool_backend_with_deadline(
			self.driver.clone(),
			None,
			self.fair.clone(),
			crate::apps::execution::models::event_records::publication::Mode::Commit,
			Some(deadline),
		);
		self
	}
	#[cfg(test)]
	pub(super) fn pause_next_begin(&self, pause: super::limits::TestBeginPause) {
		self.backend.pause_next_begin(pause);
	}
	pub(crate) fn with_dashboard_policy(
		mut self,
		policy: Option<aidash_application::ports::authorization::dashboard::AccountPolicy>,
	) -> Self {
		self.dashboard_policy = policy;
		self
	}
	pub(crate) fn dashboard_policy(
		&self,
	) -> Option<aidash_application::ports::authorization::dashboard::AccountPolicy> {
		self.dashboard_policy.clone()
	}

	pub(crate) fn with_journal_cache(mut self, cache: Arc<crate::cache::JournalCache>) -> Self {
		self.journal_cache = cache;
		self
	}

	pub(crate) fn journal_cache(&self) -> &Arc<crate::cache::JournalCache> {
		&self.journal_cache
	}

	pub(crate) fn with_memory_recovery(
		mut self,
		recovery: Option<Arc<dyn aidash_application::ports::memory::MemoryRecovery>>,
	) -> Self {
		self.memory_recovery = recovery;
		self
	}
	pub(crate) fn memory_recovery(
		&self,
	) -> Option<Arc<dyn aidash_application::ports::memory::MemoryRecovery>> {
		self.memory_recovery.clone()
	}
	pub(crate) async fn require_memory_serving(&self) -> Result<()> {
		match &self.memory_recovery {
			Some(recovery) => Ok(recovery.require_serving().await?),
			None => Err(Error::SemanticUnavailable),
		}
	}
	pub fn connection(&self) -> DatabaseConnection {
		DatabaseConnection::new(self.backend.clone())
	}
	pub fn driver(&self) -> &sqlx::PgPool {
		&self.driver
	}
	/// Session-level advisory locks for admitted external calls and Runner
	/// writes that run without an open database transaction (ADR 0010, ADR 0234).
	pub fn in_flight(&self) -> &Arc<super::authority_change::InFlightLocks> {
		&self.in_flight
	}
	/// How many connections the pool holds, how many of them are idle, and the
	/// most it may hold. It reaches no database.
	pub fn usage(&self) -> PoolUsage {
		PoolUsage {
			open: self.driver.size(),
			idle: self.driver.num_idle(),
			max: self.driver.options().get_max_connections(),
		}
	}
	/// What a Cross-Cell plan reserves this pool's connections with. Two clones
	/// of one pool return the same semaphore.
	pub(in crate::database) fn cross_cell_permits(&self) -> &Arc<tokio::sync::Semaphore> {
		&self.cross_cell
	}
	/// A transaction that a rival of the test holds. It counts for a task of its
	/// own, so the test may go on to call what needs its task free of transactions.
	#[cfg(debug_assertions)]
	pub async fn begin_elsewhere(
		&self,
		scope: &aidash_application::tenancy::TenancyScope,
	) -> Result<Transaction> {
		let (pool, scope) = (self.clone(), scope.clone());
		let site = Location::caller();
		tokio::spawn(async move { pool.open_unlent(&scope, false, site).await })
			.await
			.expect("the rival's task")
	}
	/// A second SQLx pool on the same database for test fixtures that seed or
	/// inspect rows of every Tenant directly. See
	/// [`super::scope::test_fixture_driver`].
	#[cfg(debug_assertions)]
	#[allow(clippy::disallowed_methods)] // The fixture pool itself is test-only.
	pub fn fixture_driver(&self) -> &sqlx::PgPool {
		self.fixture_driver.get_or_init(|| {
			super::scope::test_fixture_driver(
				self.driver.connect_options().as_ref().clone(),
				self.driver.options().get_max_connections(),
			)
		})
	}
	/// Admit the first Work borrow for a unit that may open several transactions.
	/// Construct the future on a separate frame before storing it on the heap.
	/// Its type can contain an entire worker step or several nested ORM calls.
	#[inline(never)]
	pub(crate) fn operation<F: Future, Make: FnOnce() -> F>(
		&self,
		scope: &TenancyScope,
		work: Make,
	) -> impl Future<Output = F::Output> + use<F, Make> {
		let fair = self.fair.clone();
		let tenant = fair.as_ref().and_then(|_| scope.tenant_name().cloned());
		let work = Box::pin(work());
		async move {
			match fair {
				Some(fair) => fair.operation(tenant, work).await,
				None => work.await,
			}
		}
	}

	/// Open a transaction in `scope`. The scope is fixed for the transaction's
	/// lifetime; savepoints inherit it. `opening` proves that the task lent its
	/// token for it.
	///
	/// The caller's location names the transaction in `pg_stat_activity`, so a
	/// lock refusal can be traced to the transaction that held the row (#1847).
	#[track_caller]
	pub(crate) fn open<'a>(
		&'a self,
		_opening: &'a Opening,
		scope: &'a TenancyScope,
	) -> impl Future<Output = Result<Transaction>> + use<'a> {
		self.open_unlent(scope, false, Location::caller())
	}
	/// Read in a PostgreSQL `READ ONLY` snapshot (ADR 0257). `work` gets a
	/// [`ReadOnlyTx`], which exposes neither writes, row locks, savepoints, nor
	/// advisory locks. It writes nothing, so it always ends with a rollback.
	#[track_caller]
	pub(crate) fn read_only_with<'a, T: 'a>(
		&'a self,
		outside: &'a mut OutsideTx,
		scope: &'a TenancyScope,
		work: impl for<'t> AsyncFnOnce(&'t mut ReadOnlyTx) -> Result<T> + 'a,
	) -> impl Future<Output = Result<T>> + 'a {
		let site = Location::caller();
		async move {
			with_disposal_fence(outside, "Pool::read_only_with", async |_opening| {
				let mut tx = match self.open_read_only_unlent(scope, site).await {
					Ok(tx) => tx,
					Err(error) => {
						let disposed = !is_unconfirmed_disposal(&error);
						return (Err(error), disposed);
					}
				};
				let value = borrowed(async { work(&mut tx).await }).await;
				let disposed = match tx.rollback().await {
					Ok(()) => true,
					Err(error) => {
						tracing::warn!(%error, "ending a read-only operation failed");
						false
					}
				};
				(value, disposed)
			})
			.await
		}
	}
	pub(super) async fn open_read_only_unlent(
		&self,
		scope: &TenancyScope,
		site: &'static Location<'static>,
	) -> Result<ReadOnlyTx> {
		super::held::before_open();
		let beside = ownership::is_beside();
		let admitted = self.operation(scope, || self.backend.open_read_only());
		let mut executor = if beside {
			match tokio::time::timeout(ownership::BESIDE_ADMISSION, admitted).await {
				Ok(opened) => opened?,
				Err(_) => return Err(beside_admission_refused()),
			}
		} else {
			admitted.await?
		};
		let name = super::contention::application_name(Some(site));
		if let Err(error) = super::scope::enter(executor.as_mut(), scope, Some(&name)).await {
			if let Err(rollback_error) = executor.rollback().await {
				tracing::warn!(%rollback_error, "rolling back a failed scope entry failed");
				return Err(super::limits::unconfirmed_rollback_with(error, rollback_error).into());
			}
			return Err(error);
		}
		executor.name(name, self.clone(), scope.clone());
		Ok(ReadOnlyTx { executor })
	}
	pub(super) async fn open_unlent(
		&self,
		scope: &TenancyScope,
		serializable: bool,
		site: &'static Location<'static>,
	) -> Result<Transaction> {
		super::held::before_open();
		let beside = ownership::is_beside();
		let admitted = self.operation(scope, || self.backend.open(serializable));
		let mut executor = if beside {
			match tokio::time::timeout(ownership::BESIDE_ADMISSION, admitted).await {
				Ok(opened) => opened?,
				Err(_) => return Err(beside_admission_refused()),
			}
		} else {
			admitted.await?
		};
		let name = super::contention::application_name(Some(site));
		let entered: Result<()> = async {
			super::scope::enter(executor.as_mut(), scope, Some(&name)).await?;
			if beside {
				crate::database::authority_change::limit_locks(
					executor.as_mut(),
					ownership::BESIDE_LOCK_LIMIT,
				)
				.await?;
			}
			Ok(())
		}
		.await;
		if let Err(error) = entered {
			if let Err(rollback_error) = executor.rollback().await {
				tracing::warn!(%rollback_error, "rolling back a failed scope entry failed");
				return Err(super::limits::unconfirmed_rollback_with(error, rollback_error).into());
			}
			return Err(error);
		}
		executor.name(name, self.clone(), scope.clone());
		Ok(Transaction::new(
			executor,
			self.clone(),
			Some(scope.clone()),
		))
	}
	/// [`Self::scoped_with`] for callers whose future
	/// must be `Send` across a higher-ranked callback borrowing outer state.
	pub fn scoped_boxed<'o, T: Send + 'o>(
		&'o self,
		outside: &'o mut OutsideTx,
		scope: &TenancyScope,
		work: impl for<'t> FnOnce(
			&'t mut Transaction,
			aidash_application::outside_tx::Within<'t, 'o>,
		) -> futures_util::future::BoxFuture<'t, Result<T>>
		+ Send
		+ 'o,
	) -> futures_util::future::BoxFuture<'o, Result<T>> {
		let scope = scope.clone();
		let operation =
			move |opening: Opening| -> futures_util::future::BoxFuture<'o, (Result<T>, bool)> {
				Box::pin(async move {
					self.operation(&scope, || async {
						let mut tx = match self.open(&opening, &scope).await {
							Ok(tx) => tx,
							Err(error) => {
								let disposed = !is_unconfirmed_disposal(&error);
								return (Err(error), disposed);
							}
						};
						let value = match borrowed(work(&mut tx, std::marker::PhantomData)).await {
							Ok(value) => value,
							Err(cause) => {
								let disposed = match tx.rollback().await {
									Ok(()) => true,
									Err(error) => {
										tracing::warn!(%error, "rolling back a failed operation failed");
										false
									}
								};
								return (Err(cause), disposed);
							}
						};
						match tx.commit().await {
							Ok(()) => (Ok(value), true),
							Err(error) => {
								let disposed = !is_unconfirmed_disposal(&error);
								(Err(error), disposed)
							}
						}
					})
					.await
				})
			};
		Box::pin(async move { with_disposal_fence(outside, "Pool::scoped_boxed", operation).await })
	}
	/// Run `work` in a transaction opened in `scope`, committing when it
	/// succeeds. An error rolls the transaction back.
	#[track_caller]
	pub fn scoped_with<'a, T: 'a>(
		&'a self,
		outside: &'a mut OutsideTx,
		scope: &'a TenancyScope,
		work: impl for<'t> AsyncFnOnce(&'t mut Transaction) -> Result<T> + 'a,
	) -> impl Future<Output = Result<T>> + 'a {
		let site = Location::caller();
		async move {
			with_disposal_fence(outside, "Pool::scoped_with", async |_opening| {
				self.scoped_disposing(scope, site, work).await
			})
			.await
		}
	}
	/// Run `work` in a Reinhardt ORM transaction opened in `scope`.
	pub async fn atomic_with<T>(
		&self,
		outside: &mut OutsideTx,
		scope: &TenancyScope,
		work: impl for<'t> AsyncFnOnce(&'t mut AtomicTransaction) -> Result<T>,
	) -> Result<T> {
		with_disposal_fence(outside, "Pool::atomic_with", async |_opening| {
			let result = self.run_atomic(scope, work).await;
			let disposed = result
				.as_ref()
				.err()
				.is_none_or(|error| !is_unconfirmed_disposal(error));
			(result, disposed)
		})
		.await
	}
	/// Like [`Self::atomic_with`], acquiring write intent before the first read.
	pub async fn atomic_write_with<T>(
		&self,
		outside: &mut OutsideTx,
		scope: &TenancyScope,
		work: impl for<'t> AsyncFnOnce(&'t mut AtomicTransaction) -> Result<T>,
	) -> Result<T> {
		with_disposal_fence(outside, "Pool::atomic_write_with", async |_opening| {
			let result = self.run_atomic_write(scope, work).await;
			let disposed = result
				.as_ref()
				.err()
				.is_none_or(|error| !is_unconfirmed_disposal(error));
			(result, disposed)
		})
		.await
	}
	/// [`Self::scoped_with`] for a function that its caller runs on the token.
	#[track_caller]
	pub(crate) fn open_scoped<'a, T: 'a>(
		&'a self,
		_opening: &'a Opening,
		scope: &'a TenancyScope,
		work: impl for<'t> AsyncFnOnce(&'t mut Transaction) -> Result<T> + 'a,
	) -> impl Future<Output = Result<T>> + 'a {
		let run = self.scoped_disposing(scope, Location::caller(), work);
		async move { run.await.0 }
	}
	/// [`Self::atomic_with`] for a function that its caller runs on the token.
	pub(crate) async fn open_atomic<T>(
		&self,
		_opening: &Opening,
		scope: &TenancyScope,
		work: impl for<'t> AsyncFnOnce(&'t mut AtomicTransaction) -> Result<T>,
	) -> Result<T> {
		self.run_atomic(scope, work).await
	}
	/// [`Self::scoped_with`] without the token, telling whether the transaction's
	/// connection was confirmed closed. `site` names the transaction.
	pub(super) fn scoped_disposing<'a, T: 'a>(
		&'a self,
		scope: &'a TenancyScope,
		site: &'static Location<'static>,
		work: impl for<'t> AsyncFnOnce(&'t mut Transaction) -> Result<T> + 'a,
	) -> impl Future<Output = (Result<T>, bool)> + 'a {
		self.operation(scope, move || async move {
			let mut tx = match self.open_unlent(scope, false, site).await {
				Ok(tx) => tx,
				Err(error) => {
					let disposed = !is_unconfirmed_disposal(&error);
					return (Err(error), disposed);
				}
			};
			// Invoke the higher-ranked callback inside the task-local scope.
			// Keeping its future inside the async block also preserves Send for
			// callbacks that capture short-lived request data.
			let value = match borrowed(async { work(&mut tx).await }).await {
				Ok(value) => value,
				Err(cause) => {
					let disposed = match tx.rollback().await {
						Ok(()) => true,
						Err(error) => {
							tracing::warn!(%error, "rolling back a failed operation failed");
							false
						}
					};
					return (Err(cause), disposed);
				}
			};
			match tx.commit().await {
				Ok(()) => (Ok(value), true),
				Err(error) => {
					let disposed = !is_unconfirmed_disposal(&error);
					(Err(error), disposed)
				}
			}
		})
	}
	/// [`Self::atomic_with`] without the token.
	#[allow(clippy::disallowed_methods)] // The scope is written before any other statement.
	pub(super) async fn run_atomic<T>(
		&self,
		scope: &TenancyScope,
		work: impl for<'t> AsyncFnOnce(&'t mut AtomicTransaction) -> Result<T>,
	) -> Result<T> {
		let ended = self
			.operation(scope, || async {
				let lease = DatabaseConnectionLease::register(self.connection())?;
				lease
					.handle()
					.atomic(async |tx| {
						borrowed(async {
							let name = super::contention::application_name(None);
							super::scope::enter(tx, scope, Some(&name)).await?;
							work(tx).await
						})
						.await
					})
					.await
			})
			.await;
		aidash_application::outside_tx::exchange_may_continue().await;
		ended
	}
	/// [`Self::atomic_write_with`] without the token.
	#[allow(clippy::disallowed_methods)] // The scope is written before any other statement.
	pub(super) async fn run_atomic_write<T>(
		&self,
		scope: &TenancyScope,
		work: impl for<'t> AsyncFnOnce(&'t mut AtomicTransaction) -> Result<T>,
	) -> Result<T> {
		let ended = self
			.operation(scope, || async {
				let lease = DatabaseConnectionLease::register(self.connection())?;
				lease
					.handle()
					.atomic_write(async |tx| {
						borrowed(async {
							let name = super::contention::application_name(None);
							super::scope::enter(tx, scope, Some(&name)).await?;
							work(tx).await
						})
						.await
					})
					.await
			})
			.await;
		aidash_application::outside_tx::exchange_may_continue().await;
		ended
	}
	/// An executor that runs a single statement in its own transaction opened in
	/// `scope`. It keeps the token until the statement finishes.
	pub fn in_scope_with<'a>(
		&'a self,
		outside: &'a mut OutsideTx,
		scope: &'a TenancyScope,
	) -> InScope<'a> {
		// A root with an unconfirmed disposal is refused when the statement
		// runs, where there is a result to carry the refusal.
		if outside.require_disposed("Pool::in_scope_with").is_ok() {
			outside.assert_current_task("Pool::in_scope_with");
		}
		InScope {
			pool: self,
			scope,
			outside: Some(outside),
		}
	}
	pub async fn close(&self) {
		self.in_flight.close().await;
		self.driver.close().await;
		#[cfg(debug_assertions)]
		if let Some(fixture) = self.fixture_driver.get() {
			fixture.close().await;
		}
	}
	pub fn options(&self) -> &sqlx::pool::PoolOptions<sqlx::Postgres> {
		self.driver.options()
	}
	pub fn connect_options(&self) -> Arc<sqlx::postgres::PgConnectOptions> {
		self.driver.connect_options()
	}
}

/// Only the original owner may terminate a local transaction. Authority
/// adapters temporarily move the same executor out and return it unchanged.
pub struct Transaction {
	pub(crate) origins: Option<Arc<crate::authorization::identity::OriginChecks>>,
	pub(crate) checked_actor: Option<uuid::Uuid>,
	executor: Option<Box<poison::Remembering>>,
	pool: Pool,
	scope: Option<Box<TenancyScope>>,
	borrowed: Option<Arc<()>>,
	outstanding: Option<Arc<()>>,
}

impl std::ops::Deref for Transaction {
	type Target = dyn TransactionExecutor;
	fn deref(&self) -> &Self::Target {
		self.active()
	}
}
impl std::ops::DerefMut for Transaction {
	fn deref_mut(&mut self) -> &mut Self::Target {
		self.active_mut()
	}
}

impl Transaction {
	fn new(executor: Box<poison::Remembering>, pool: Pool, scope: Option<TenancyScope>) -> Self {
		Self {
			origins: None,
			checked_actor: None,
			executor: Some(executor),
			pool,
			scope: scope.map(Box::new),
			borrowed: None,
			outstanding: None,
		}
	}
	fn active(&self) -> &poison::Remembering {
		self.executor
			.as_deref()
			.expect("transaction is lent to an authority scope")
	}
	fn active_mut(&mut self) -> &mut poison::Remembering {
		self.executor
			.as_deref_mut()
			.expect("transaction is lent to an authority scope")
	}
	fn into_owner(self) -> reinhardt::db::backends::error::Result<Box<poison::Remembering>> {
		if self.borrowed.is_none()
			&& let Some(owner) = self.executor
		{
			return Ok(owner);
		}
		Err(reinhardt::core::exception::DatabaseError::new(
			reinhardt::core::exception::DatabaseErrorKind::Transaction,
			"only the owner of a returned transaction may finish it",
		)
		.into())
	}
	pub(crate) fn lend(&mut self) -> Self {
		let token = Arc::new(());
		let executor = self.executor.take().expect("active transaction");
		self.outstanding = Some(token.clone());
		Self {
			origins: self.origins.clone(),
			checked_actor: self.checked_actor,
			executor: Some(executor),
			pool: self.pool.clone(),
			scope: self.scope.clone(),
			borrowed: Some(token),
			outstanding: None,
		}
	}
	pub(crate) fn restore(&mut self, lent: Self) {
		assert!(self.executor.is_none() && lent.executor.is_some());
		assert!(Arc::ptr_eq(
			&self.outstanding.take().expect("outstanding loan"),
			lent.borrowed.as_ref().expect("borrowed transaction")
		));
		self.executor = lent.executor;
	}
	pub(crate) fn scope(&self) -> Option<&TenancyScope> {
		self.scope.as_deref()
	}
	pub(super) fn lock_tracker(&mut self) -> &mut super::lock_order::Tracker {
		&mut self.active_mut().order
	}
	pub(crate) fn savepoint_mark(&mut self) -> SavepointMark {
		self.active_mut().mark()
	}
	pub(crate) fn cancel_borrow(&mut self) {
		self.active_mut().cancel();
	}
	pub(crate) fn ensure_usable(&self) -> Result<()> {
		self.active().ensure_usable()
	}
	pub(crate) async fn require_audit(
		&mut self,
		audit: impl Future<Output = Result<()>>,
	) -> Result<()> {
		self.active_mut().require_audit(audit).await
	}
	pub(crate) fn lock_epoch(&self) -> u64 {
		self.active().epoch
	}
	pub(crate) fn distribution(&self) -> &distribution::Hold {
		&self.active().locks.distribution
	}
	pub(crate) fn inherit_distribution(&mut self, parent: distribution::Hold) {
		self.active_mut().locks.distribution.inherit(parent);
	}
	pub async fn savepoint(&mut self, name: &str) -> reinhardt::db::backends::error::Result<()> {
		self.active_mut().savepoint(name).await
	}
	pub async fn release_savepoint(
		&mut self,
		name: &str,
	) -> reinhardt::db::backends::error::Result<()> {
		self.active_mut().release_savepoint(name).await
	}
	pub async fn rollback_to_savepoint(
		&mut self,
		name: &str,
	) -> reinhardt::db::backends::error::Result<()> {
		self.active_mut().rollback_to_savepoint(name).await
	}
	pub(crate) fn pool(&self) -> &Pool {
		&self.pool
	}
	pub async fn commit(self) -> Result<()> {
		let ended = self.into_owner()?.finish().await;
		aidash_application::outside_tx::exchange_may_continue().await;
		ended
	}
	pub async fn rollback(self) -> Result<()> {
		let ended = self.into_owner()?.rollback().await;
		aidash_application::outside_tx::exchange_may_continue().await;
		Ok(ended?)
	}
	/// Roll back after `cause` and wait for it, so that a transaction whose
	/// setup failed is disposed of before its caller goes on. The returned error
	/// says when the rollback could not be confirmed.
	pub(crate) async fn abandon(self, cause: Error) -> Error {
		match self.rollback().await {
			Ok(()) => cause,
			Err(rollback_error) => {
				tracing::warn!(%rollback_error, "rolling back a failed setup failed");
				super::limits::unconfirmed_rollback_with(cause, rollback_error).into()
			}
		}
	}
	/// Erasing the type transfers the entire owner.
	pub async fn into_executor(self) -> Result<Box<dyn TransactionExecutor>> {
		Ok(self.into_owner()?)
	}
}
#[cfg(test)]
impl Transaction {
	pub(crate) fn detached(pool: Pool) -> Self {
		probe::SavepointProbe::default().transaction(pool)
	}
}
impl AsMut<dyn TransactionExecutor> for Transaction {
	fn as_mut(&mut self) -> &mut (dyn TransactionExecutor + 'static) {
		self.active_mut()
	}
}

/// PostgreSQL `READ ONLY` snapshot transaction (ADR 0257).
/// Intentionally exposes only read fetches and transaction termination:
/// no writes, no row-locking helpers, no savepoints, and no advisory locks.
pub struct ReadOnlyTx {
	executor: Box<poison::Remembering>,
}

impl ReadOnlyTx {
	pub(crate) async fn fetch_one(
		&mut self,
		sql: &str,
		params: Vec<QueryValue>,
	) -> Result<reinhardt::db::backends::Row> {
		Ok(TransactionExecutor::fetch_one(self.executor.as_mut(), sql, params).await?)
	}

	pub(crate) async fn fetch_optional(
		&mut self,
		sql: &str,
		params: Vec<QueryValue>,
	) -> Result<Option<reinhardt::db::backends::Row>> {
		Ok(TransactionExecutor::fetch_optional(self.executor.as_mut(), sql, params).await?)
	}

	pub(crate) async fn fetch_all(
		&mut self,
		sql: &str,
		params: Vec<QueryValue>,
	) -> Result<Vec<reinhardt::db::backends::Row>> {
		Ok(TransactionExecutor::fetch_all(self.executor.as_mut(), sql, params).await?)
	}

	pub async fn rollback(self) -> Result<()> {
		Ok(self.executor.rollback().await?)
	}
}

pub struct Row(reinhardt::db::backends::Row);
impl Row {
	pub(crate) fn from_backend(row: reinhardt::db::backends::Row) -> Self {
		Self(row)
	}
	pub(crate) fn into_inner(self) -> reinhardt::db::backends::Row {
		self.0
	}
	pub fn try_get<T: DeserializeOwned>(&self, name: &str) -> Result<T> {
		let native = self
			.0
			.data
			.get(name)
			.ok_or_else(|| Error::Invalid(format!("missing projected column {name}")))?;
		let sql_null = matches!(native, QueryValue::Null | QueryValue::Json(None));
		// Adapting the whole row here copies a Run's growing Context for every
		// metadata field, even when no Context was requested.
		let mut projected = reinhardt::db::backends::Row::new();
		projected.insert(name.to_owned(), native.clone());
		let json = QueryRow::from_backend_row(projected).data;
		let mut json = json;
		if let QueryValue::Bytes(bytes) = native {
			json[name] = serde_json::to_value(bytes)?;
		}
		if let QueryValue::NaiveTimestamp(timestamp) = native {
			json[name] = serde_json::Value::String(timestamp.to_string());
		}
		let value = json
			.get(name)
			.ok_or_else(|| Error::Invalid(format!("unsupported projected column {name}")))?;
		T::deserialize(Cell {
			value: value.clone(),
			sql_null,
		})
		.map_err(Error::from)
	}
	/// Decode the whole row as an ORM model. `QueryRow` turns bytes into base64
	/// text, which a model's `Vec<u8>` does not read, so give it the bytes.
	pub(crate) fn into_model<T: DeserializeOwned>(self) -> Result<T> {
		let bytes: Vec<_> = self
			.0
			.data
			.iter()
			.filter_map(|(name, value)| match value {
				QueryValue::Bytes(bytes) => Some((name.clone(), serde_json::json!(bytes))),
				_ => None,
			})
			.collect();
		let mut data = QueryRow::from_backend_row(self.0).data;
		for (name, value) in bytes {
			data[name] = value;
		}
		Ok(serde_json::from_value(data)?)
	}
	fn only_column(&self) -> Result<&str> {
		if self.0.data.len() != 1 {
			return Err(Error::Invalid(
				"scalar projection requires one column".into(),
			));
		}
		Ok(self.0.data.keys().next().expect("one projected column"))
	}
}
struct Cell {
	value: serde_json::Value,
	sql_null: bool,
}
impl<'de> serde::Deserializer<'de> for Cell {
	type Error = serde_json::Error;
	fn deserialize_any<V: serde::de::Visitor<'de>>(
		self,
		visitor: V,
	) -> std::result::Result<V::Value, Self::Error> {
		self.value.into_deserializer().deserialize_any(visitor)
	}
	fn deserialize_option<V: serde::de::Visitor<'de>>(
		self,
		visitor: V,
	) -> std::result::Result<V::Value, Self::Error> {
		if self.sql_null {
			visitor.visit_none()
		} else {
			visitor.visit_some(self.value.into_deserializer())
		}
	}
	fn deserialize_enum<V: serde::de::Visitor<'de>>(
		self,
		name: &'static str,
		variants: &'static [&'static str],
		visitor: V,
	) -> std::result::Result<V::Value, Self::Error> {
		self.value
			.into_deserializer()
			.deserialize_enum(name, variants, visitor)
	}
	fn deserialize_newtype_struct<V: serde::de::Visitor<'de>>(
		self,
		_: &'static str,
		visitor: V,
	) -> std::result::Result<V::Value, Self::Error> {
		visitor.visit_newtype_struct(self)
	}
	serde::forward_to_deserialize_any! { bool i8 i16 i32 i64 u8 u16 u32 u64 f32 f64 char str string bytes byte_buf unit unit_struct seq tuple tuple_struct map struct identifier ignored_any }
}

pub trait Parameter {
	fn value(self) -> QueryValue;
}
macro_rules! parameter {
	($($ty:ty),*) => { $(impl Parameter for $ty { fn value(self) -> QueryValue { self.into() } })* };
}
parameter!(
	String,
	i64,
	i32,
	f64,
	bool,
	uuid::Uuid,
	chrono::DateTime<chrono::Utc>,
	chrono::NaiveDateTime
);
impl<T: Parameter + Clone> Parameter for &T {
	fn value(self) -> QueryValue {
		self.clone().value()
	}
}
impl Parameter for &str {
	fn value(self) -> QueryValue {
		self.into()
	}
}
impl<T: Parameter> Parameter for Option<T> {
	fn value(self) -> QueryValue {
		self.map_or(QueryValue::Null, Parameter::value)
	}
}
impl Parameter for serde_json::Value {
	fn value(self) -> QueryValue {
		QueryValue::Json(Some(Box::new(self)))
	}
}
impl Parameter for Vec<String> {
	fn value(self) -> QueryValue {
		QueryValue::StringArray(self)
	}
}
impl Parameter for Vec<uuid::Uuid> {
	fn value(self) -> QueryValue {
		QueryValue::UuidArray(self)
	}
}
impl Parameter for Vec<u8> {
	fn value(self) -> QueryValue {
		QueryValue::Bytes(self)
	}
}
impl Parameter for &[u8] {
	fn value(self) -> QueryValue {
		QueryValue::Bytes(self.to_vec())
	}
}
impl Parameter for &[String] {
	fn value(self) -> QueryValue {
		QueryValue::StringArray(self.to_vec())
	}
}
impl Parameter for &[uuid::Uuid] {
	fn value(self) -> QueryValue {
		QueryValue::UuidArray(self.to_vec())
	}
}

#[async_trait]
pub trait Executor: Send {
	async fn rows(self, sql: &str, params: Vec<QueryValue>) -> Result<Vec<Row>>;
	async fn optional(self, sql: &str, params: Vec<QueryValue>) -> Result<Option<Row>>;
	async fn execute(self, sql: &str, params: Vec<QueryValue>) -> Result<Execution>;
}
#[async_trait]
impl<T: TransactionExecutor + ?Sized> Executor for &mut T {
	async fn rows(self, sql: &str, params: Vec<QueryValue>) -> Result<Vec<Row>> {
		Ok(TransactionExecutor::fetch_all(self, sql, params)
			.await?
			.into_iter()
			.map(Row)
			.collect())
	}
	async fn optional(self, sql: &str, params: Vec<QueryValue>) -> Result<Option<Row>> {
		Ok(TransactionExecutor::fetch_optional(self, sql, params)
			.await?
			.map(Row))
	}
	async fn execute(self, sql: &str, params: Vec<QueryValue>) -> Result<Execution> {
		Ok(Execution(
			TransactionExecutor::execute(self, sql, params)
				.await?
				.rows_affected,
		))
	}
}

pub(crate) async fn with_disposal_fence<T>(
	outside: &mut OutsideTx,
	operation: &'static str,
	work: impl AsyncFnOnce(Opening) -> (Result<T>, bool),
) -> Result<T> {
	outside
		.settle()
		.await
		.map_err(super::limits::refused_after_unconfirmed)?;
	let fence = outside.disposal_fence(operation);
	let slot = Arc::new(std::sync::Mutex::new(Some(fence)));
	let remaining = slot.clone();
	outside
		.exclusive_disposing_checked(
			operation,
			move || {
				remaining
					.lock()
					.unwrap_or_else(std::sync::PoisonError::into_inner)
					.as_ref()
					.is_some_and(|fence| !fence.is_sibling())
			},
			async || super::disposal::scope(slot, work(Opening::lent())).await,
		)
		.await
}

pub(super) fn is_unconfirmed_disposal_framework(
	framework: &reinhardt::core::exception::Error,
) -> bool {
	framework.database_error().is_some_and(|db| {
		if matches!(
			db.code(),
			Some("event_rollback_unconfirmed" | super::limits::UNCONFIRMED_ROLLBACK_CODE)
		) {
			return true;
		}
		if matches!(
			db.code(),
			Some(
				super::fair_share::POOL_BUSY_CODE
					| super::limits::CONNECTIONS_EXHAUSTED_CODE
					| super::limits::NOT_OPENED_CODE
			)
		) || super::limits::never_opened(db)
		{
			return false;
		}
		matches!(
			db.kind(),
			reinhardt::core::exception::DatabaseErrorKind::Connection
				| reinhardt::core::exception::DatabaseErrorKind::Timeout
		)
	})
}

pub(crate) fn is_unconfirmed_disposal(error: &Error) -> bool {
	if error.has_database_code("event_rollback_unconfirmed")
		|| error.has_database_code(super::limits::UNCONFIRMED_ROLLBACK_CODE)
	{
		return true;
	}
	match error {
		Error::Framework(framework) => is_unconfirmed_disposal_framework(framework),
		_ => false,
	}
}

/// One statement in its own transaction opened in a tenancy scope.
pub struct InScope<'a> {
	pool: &'a Pool,
	scope: &'a TenancyScope,
	outside: Option<&'a mut OutsideTx>,
}
#[cfg(debug_assertions)]
impl<'a> InScope<'a> {
	pub(super) fn without_token(pool: &'a Pool, scope: &'a TenancyScope) -> Self {
		Self {
			pool,
			scope,
			outside: None,
		}
	}
}
impl InScope<'_> {
	pub(crate) fn reborrow(&mut self) -> InScope<'_> {
		InScope {
			pool: self.pool,
			scope: self.scope,
			outside: self.outside.as_deref_mut(),
		}
	}
	async fn run_one<T>(
		mut self,
		op: impl for<'t> AsyncFnOnce(&'t mut Transaction) -> Result<T>,
	) -> Result<T> {
		let pool = self.pool;
		let scope = self.scope;
		let exec = async |opening: Opening| -> (Result<T>, bool) {
			let mut tx = match pool.open(&opening, scope).await {
				Ok(tx) => tx,
				Err(error) => {
					let disposed = !is_unconfirmed_disposal(&error);
					return (Err(error), disposed);
				}
			};
			let value = match op(&mut tx).await {
				Ok(value) => value,
				Err(cause) => {
					let disposed = match tx.rollback().await {
						Ok(()) => true,
						Err(error) => {
							tracing::warn!(%error, "rolling back a failed single statement failed");
							false
						}
					};
					return (Err(cause), disposed);
				}
			};
			match tx.commit().await {
				Ok(()) => (Ok(value), true),
				Err(error) => {
					let disposed = !is_unconfirmed_disposal(&error);
					(Err(error), disposed)
				}
			}
		};
		match self.outside.take() {
			Some(outside) => with_disposal_fence(outside, "Pool::in_scope_with", exec).await,
			// Only [`super::fixture`] leaves the token out.
			None => exec(Opening::lent()).await.0,
		}
	}
}
#[async_trait]
impl Executor for InScope<'_> {
	async fn rows(self, sql: &str, params: Vec<QueryValue>) -> Result<Vec<Row>> {
		self.run_one(async move |tx| Executor::rows(tx, sql, params).await)
			.await
	}
	async fn optional(self, sql: &str, params: Vec<QueryValue>) -> Result<Option<Row>> {
		self.run_one(async move |tx| Executor::optional(tx, sql, params).await)
			.await
	}
	async fn execute(self, sql: &str, params: Vec<QueryValue>) -> Result<Execution> {
		self.run_one(async move |tx| Executor::execute(tx, sql, params).await)
			.await
	}
}

#[derive(Debug)]
pub struct Execution(u64);
impl Execution {
	pub fn rows_affected(&self) -> u64 {
		self.0
	}
}
pub trait Decode: Sized {
	fn decode(row: &Row, columns: &[&str]) -> Result<Self>;
}
/// A row type that finds its columns by their names. A tuple does not, so it
/// can only be read with explicit columns.
pub trait Named: Decode {}
impl Decode for Row {
	fn decode(row: &Row, _: &[&str]) -> Result<Self> {
		Ok(Row(row.0.clone()))
	}
}
macro_rules! tuple {
	($($ty:ident:$index:tt),+) => {
		impl<$($ty: DeserializeOwned),+> Decode for ($($ty,)+) {
			fn decode(row: &Row, columns: &[&str]) -> Result<Self> {
				if columns.len() != [$(stringify!($ty)),+].len() {
					return Err(Error::Invalid("tuple projection requires explicit columns".into()));
				}
				Ok(($(row.try_get(columns.get($index).ok_or_else(|| Error::Invalid("tuple projection requires explicit columns".into()))?)?,)+))
			}
		}
	};
}
tuple!(A:0);
tuple!(A:0,B:1);
tuple!(A:0,B:1,C:2);
tuple!(A:0,B:1,C:2,D:3);
tuple!(A:0,B:1,C:2,D:3,E:4);
tuple!(A:0,B:1,C:2,D:3,E:4,F:5);
tuple!(A:0,B:1,C:2,D:3,E:4,F:5,G:6);

pub struct Query<'q, T> {
	sql: &'q str,
	params: Vec<QueryValue>,
	columns: Vec<&'static str>,
	_type: PhantomData<T>,
}
pub fn query_as<T: Decode>(sql: &str) -> Query<'_, T> {
	Query {
		sql,
		params: Vec::new(),
		columns: Vec::new(),
		_type: PhantomData,
	}
}
pub fn query(sql: &str) -> Query<'_, Row> {
	query_as(sql)
}
pub struct Scalar<T>(T);
impl<T: DeserializeOwned> Decode for Scalar<T> {
	fn decode(row: &Row, _: &[&str]) -> Result<Self> {
		row.try_get(row.only_column()?).map(Self)
	}
}
pub fn query_scalar<T: DeserializeOwned>(sql: &str) -> Query<'_, Scalar<T>> {
	query_as(sql)
}
impl<'q, T> Query<'q, T> {
	pub fn bind(mut self, value: impl Parameter) -> Self {
		self.params.push(value.value());
		self
	}
	pub fn columns(mut self, columns: &[&'static str]) -> Self {
		self.columns = columns.to_vec();
		self
	}
	pub async fn execute(self, executor: impl Executor) -> Result<Execution> {
		Executor::execute(executor, self.sql, self.params).await
	}
}
impl<T: Decode> Query<'_, T> {
	pub async fn fetch_all(self, executor: impl Executor) -> Result<Vec<T>> {
		executor
			.rows(self.sql, self.params)
			.await?
			.into_iter()
			.map(|row| T::decode(&row, &self.columns))
			.collect()
	}
	pub async fn fetch_one(self, executor: impl Executor) -> Result<T> {
		self.fetch_optional(executor)
			.await?
			.ok_or_else(|| Error::NotFound("database row".into()))
	}
	pub async fn fetch_optional(self, executor: impl Executor) -> Result<Option<T>> {
		executor
			.optional(self.sql, self.params)
			.await?
			.as_ref()
			.map(|row| T::decode(row, &self.columns))
			.transpose()
	}
}
// Scalar requests expose the projected value rather than a transport wrapper.
impl<T: DeserializeOwned> Query<'_, Scalar<T>> {
	pub async fn scalar_all(self, executor: impl Executor) -> Result<Vec<T>> {
		Ok(self
			.fetch_all(executor)
			.await?
			.into_iter()
			.map(|v| v.0)
			.collect())
	}
	pub async fn scalar_one(self, executor: impl Executor) -> Result<T> {
		Ok(self.fetch_one(executor).await?.0)
	}
	pub async fn scalar_optional(self, executor: impl Executor) -> Result<Option<T>> {
		Ok(self.fetch_optional(executor).await?.map(|v| v.0))
	}
}

#[macro_export]
macro_rules! native_record {
	($name:ident { $($field:ident),* $(,)? } $(relations { $($relation:ident),* $(,)? })?) => {
		impl $crate::database::native::Decode for $name {
			fn decode(row: &$crate::database::native::Row, _: &[&str]) -> $crate::Result<Self> {
				Ok(Self {
					$($field: row.try_get(stringify!($field))?,)*
					$($($relation: ::reinhardt::db::associations::ForeignKeyField::new(),)*)?
				})
			}
		}
		impl $crate::database::native::Named for $name {}
	};
}

#[async_trait]
impl TransactionExecutor for Transaction {
	async fn execute(
		&mut self,
		sql: &str,
		params: Vec<QueryValue>,
	) -> reinhardt::db::backends::error::Result<reinhardt::db::backends::QueryResult> {
		TransactionExecutor::execute(self.active_mut(), sql, params).await
	}
	async fn fetch_one(
		&mut self,
		sql: &str,
		params: Vec<QueryValue>,
	) -> reinhardt::db::backends::error::Result<reinhardt::db::backends::Row> {
		self.active_mut().fetch_one(sql, params).await
	}
	async fn fetch_all(
		&mut self,
		sql: &str,
		params: Vec<QueryValue>,
	) -> reinhardt::db::backends::error::Result<Vec<reinhardt::db::backends::Row>> {
		self.active_mut().fetch_all(sql, params).await
	}
	async fn fetch_optional(
		&mut self,
		sql: &str,
		params: Vec<QueryValue>,
	) -> reinhardt::db::backends::error::Result<Option<reinhardt::db::backends::Row>> {
		self.active_mut().fetch_optional(sql, params).await
	}
	async fn commit(self: Box<Self>) -> reinhardt::db::backends::error::Result<()> {
		self.into_owner()?.commit().await
	}
	async fn rollback(self: Box<Self>) -> reinhardt::db::backends::error::Result<()> {
		self.into_owner()?.rollback().await
	}
	// `Transaction::…` paths resolve to the inherent methods above, not to these.
	async fn savepoint(&mut self, name: &str) -> reinhardt::db::backends::error::Result<()> {
		Transaction::savepoint(self, name).await
	}
	async fn release_savepoint(
		&mut self,
		name: &str,
	) -> reinhardt::db::backends::error::Result<()> {
		Transaction::release_savepoint(self, name).await
	}
	async fn rollback_to_savepoint(
		&mut self,
		name: &str,
	) -> reinhardt::db::backends::error::Result<()> {
		Transaction::rollback_to_savepoint(self, name).await
	}
}

pub(crate) mod distribution;
mod open;
pub use open::Open;
pub(crate) use open::{Opening, ended};
/// A transaction [`beside`] a held one found no connection in time. The
/// caller ends its own transaction before it tries again (ADR 0220).
fn beside_admission_refused() -> Error {
	use reinhardt::core::exception::{DatabaseError, DatabaseErrorKind};
	metrics::counter!("aidash_beside_admissions_refused_total").increment(1);
	let error: reinhardt::core::exception::Error = DatabaseError::new(
		DatabaseErrorKind::Timeout,
		"No database connection was free beside the held transaction. Retry.",
	)
	.with_code(super::fair_share::POOL_BUSY_CODE)
	.into();
	error.into()
}

pub(super) mod ownership;
pub(crate) use ownership::{beside, borrowed, in_other_cell};
pub(super) mod poison;
pub(crate) use poison::SavepointMark;
#[cfg(test)]
pub(crate) mod probe;
#[cfg(test)]
pub(crate) mod tests;
