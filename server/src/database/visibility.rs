//! Visibility Epochs (ADR 0153).
//!
//! An Atomic Transaction's changes become visible all at once, when the
//! `atomic_gate` row's `commit_epoch` moves forward. A unit of work remembers
//! the epoch it started at. Every transaction it opens then takes a shared
//! advisory lock on the gate, without waiting, and compares the epoch: a
//! pending commit refuses the transaction as `TransactionPending`, and a moved
//! epoch refuses it as Stale, so the unit starts again from fresh state.
//!
//! The unit itself holds no connection. A commit takes the advisory lock
//! exclusively, so it waits only for transactions in flight, never for a unit
//! that is idle between them (a model call, a handler waiting on I/O).
//!
//! The epoch is found through the current Tokio task, the way a task-local
//! would be, but without a scope at every task root: a unit registers itself
//! under its task's ID and leaves when dropped. Work that a unit moves to
//! another task is not covered, so debug builds stop when a unit is used from
//! a task other than the one that began it.
//!
//! A unit that suspends stops looking until it resumes, as the read lease did:
//! transactions in between, such as the progress a step records during a model
//! call, are not checked, and `resume` reports a commit that happened meanwhile.
//! Once a transaction is refused as Stale, every later one of the unit is too,
//! until the unit's holder acknowledges it through `resume`: a caller that
//! swallowed the refusal cannot go on as if nothing had committed.
use crate::{Error, Result};
use reinhardt::core::exception::{DatabaseError, DatabaseErrorKind, Error as FrameworkError};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::backends::error::Result as DriverResult;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, Expr, ExprTrait, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr,
};
use std::{
	collections::HashMap,
	sync::{
		LazyLock, Mutex,
		atomic::{AtomicU64, Ordering},
	},
	time::Duration,
};

/// The gate's advisory lock key, in the one-key space (the Authority Change
/// flags use the two-key space, which does not overlap).
pub(crate) const GATE_KEY: i64 = 71_153_001;
/// A transaction refused because an Atomic Transaction committed since its
/// unit began.
pub(crate) const VISIBILITY_CHANGED_CODE: &str = "visibility_changed";
/// The same SQLSTATE as a `NOWAIT` lock refusal, so existing retry paths treat
/// a pending commit as they did before.
const PENDING_CODE: &str = "55P03";

/// One holder of a Visibility Epoch in a task. Nested holders, such as a tool's
/// unit inside a step's, each remember their own epoch.
struct Holder {
	id: u64,
	epoch: i64,
	label: &'static str,
	/// Not looking until it resumes; its task's transactions are not checked
	/// against it meanwhile.
	suspended: bool,
	/// A transaction was refused as Stale; refused again until `resume`.
	stale: bool,
}

static UNITS: LazyLock<Mutex<HashMap<tokio::task::Id, Vec<Holder>>>> =
	LazyLock::new(Default::default);
static NEXT_HOLDER: AtomicU64 = AtomicU64::new(0);

fn units() -> std::sync::MutexGuard<'static, HashMap<tokio::task::Id, Vec<Holder>>> {
	UNITS
		.lock()
		.unwrap_or_else(|poisoned| poisoned.into_inner())
}

tokio::task_local! {
	static EXEMPT: ();
}

/// Run `work` with no visibility check, for the gate's own reads and for
/// probes whose result does not depend on what they see.
pub(crate) async fn exempt<F: Future>(work: F) -> F::Output {
	EXEMPT.scope((), work).await
}

/// This task and the label of a holder that is looking, if any: whether a
/// transaction opened now is checked.
pub(crate) fn current() -> Option<(tokio::task::Id, &'static str)> {
	if EXEMPT.try_with(|_| ()).is_ok() {
		return None;
	}
	let task = tokio::task::try_id()?;
	units()
		.get(&task)?
		.iter()
		.find(|holder| !holder.suspended)
		.map(|holder| (task, holder.label))
}

/// Whether a transaction this task opens now is checked: a unit of its own is
/// looking, or its parent's expected epoch was installed on it (ADR 0234).
pub(crate) fn required() -> bool {
	current().is_some()
		|| (EXEMPT.try_with(|_| ()).is_err()
			&& aidash_application::task_group::current_expected_epoch().is_some())
}

/// The Visibility Epoch a child doing part of this task's work must still
/// find. It is the oldest epoch this task is held to, because a child that
/// passes that one passes them all. `None` when nothing is looking.
pub(crate) fn inherited() -> Option<aidash_application::task_group::ExpectedVisibilityEpoch> {
	if EXEMPT.try_with(|_| ()).is_ok() {
		return None;
	}
	let held = tokio::task::try_id().and_then(|task| {
		units()
			.get(&task)?
			.iter()
			.filter(|holder| !holder.suspended)
			.map(|holder| holder.epoch)
			.min()
	});
	let expected = aidash_application::task_group::current_expected_epoch().map(|epoch| epoch.0);
	held.into_iter()
		.chain(expected)
		.min()
		.map(aidash_application::task_group::ExpectedVisibilityEpoch)
}

/// Record that a child holding [`inherited`]'s epoch was refused as Stale. As
/// after a refusal of its own, this task's later transactions are refused until
/// the unit resumes, even if the child or its caller swallowed the error.
pub(crate) fn adopt_stale_child() {
	aidash_application::task_group::mark_current_epoch_stale();
	if let Some(task) = tokio::task::try_id()
		&& let Some(holders) = units().get_mut(&task)
	{
		for holder in holders.iter_mut().filter(|holder| !holder.suspended) {
			holder.stale = true;
		}
	}
}

/// Mark every looking holder of `task` whose epoch is not `epoch` as stale,
/// and say whether any is (including ones already marked).
fn mark_stale(task: tokio::task::Id, epoch: Option<i64>) -> bool {
	let mut units = units();
	let Some(holders) = units.get_mut(&task) else {
		return false;
	};
	let mut stale = false;
	for holder in holders.iter_mut().filter(|holder| !holder.suspended) {
		if epoch.is_some_and(|epoch| holder.epoch != epoch) {
			holder.stale = true;
		}
		stale |= holder.stale;
	}
	stale
}

fn pending() -> FrameworkError {
	super::contention::refused_by_aidash("atomic_visibility");
	DatabaseError::new(
		DatabaseErrorKind::Transaction,
		"atomic transaction visibility pending; retry after recovery",
	)
	.with_code(PENDING_CODE)
	.into()
}

fn changed() -> FrameworkError {
	DatabaseError::new(
		DatabaseErrorKind::Transaction,
		"an atomic transaction committed while this work was in progress; retry from fresh state",
	)
	.with_code(VISIBILITY_CHANGED_CODE)
	.into()
}

fn gate_row() -> (String, reinhardt::query::Values) {
	Query::select()
		.expr_as(
			Expr::col(Alias::new("transaction_id")).is_not_null(),
			Alias::new("pending"),
		)
		.column(Alias::new("commit_epoch"))
		.from(Alias::new("atomic_gate"))
		.and_where(Expr::col(Alias::new("singleton")).eq(Expr::value(true)))
		.build(PostgresQueryBuilder)
}

fn gate_lock(function: &'static str) -> (String, reinhardt::query::Values) {
	Query::select()
		.expr_as(
			SimpleExpr::FunctionCall(function.into_iden(), vec![Expr::value(GATE_KEY).into()]),
			Alias::new("locked"),
		)
		.build(PostgresQueryBuilder)
}

/// Take the gate's shared lock in `tx` without waiting and read the epoch.
/// `None` means a commit is pending or holds the lock. The lock lasts until
/// `tx` ends, so no commit can become visible inside it.
pub(crate) async fn share_in(tx: &mut dyn TransactionExecutor) -> DriverResult<Option<i64>> {
	let (sql, values) = gate_lock("pg_try_advisory_xact_lock_shared");
	let locked = tx
		.fetch_one(&sql, convert_values(values))
		.await?
		.get::<bool>("locked")
		.map_err(FrameworkError::from)?;
	if !locked {
		return Ok(None);
	}
	// A second statement: a READ COMMITTED snapshot taken before the lock
	// could miss a commit that finished while the lock was being taken.
	read_gate(tx).await
}

/// The gate's epoch as `tx` sees it; `None` while a commit is pending.
async fn read_gate(tx: &mut dyn TransactionExecutor) -> DriverResult<Option<i64>> {
	let (sql, values) = gate_row();
	let row = tx.fetch_optional(&sql, convert_values(values)).await?;
	let Some(row) = row else {
		return Ok(None);
	};
	if row.get::<bool>("pending").map_err(FrameworkError::from)? {
		return Ok(None);
	}
	Ok(Some(
		row.get::<i64>("commit_epoch")
			.map_err(FrameworkError::from)?,
	))
}

/// How long a participant tries the exclusive lock without queueing for it.
const WRITER_TRIES: Duration = Duration::from_secs(5);
const WRITER_RETRY: Duration = Duration::from_millis(200);

/// Take the gate's exclusive lock in `tx`. Only an Atomic Transaction's
/// participant takes it; it waits only for transactions in flight.
///
/// It first tries without queueing for up to five seconds, because a queued
/// exclusive request makes every new shared request fail: while it waits, new
/// transactions under a unit are refused. Only if the lock stays taken that
/// long does it queue, so that a steady stream of overlapping transactions
/// cannot keep a commit out for ever (ADR 0153).
///
/// A participant that already holds later locks, such as the caller's authority
/// while it reserves, must not queue behind work that may want those (ADR 0256).
/// It is refused after the five seconds, and its coordinator asks again.
pub(crate) async fn exclude_in(tx: &mut dyn TransactionExecutor) -> Result<()> {
	let started = std::time::Instant::now();
	while started.elapsed() < WRITER_TRIES {
		if super::lock_order::try_advisory_xact(
			tx,
			super::lock_order::LockResource::AdvisoryVisibility,
			super::lock_order::LockKey::Int(GATE_KEY),
			vec![Expr::value(GATE_KEY).into()],
		)
		.await?
		{
			return Ok(());
		}
		tokio::time::sleep(WRITER_RETRY).await;
	}
	metrics::counter!("aidash_visibility_writer_queued_total").increment(1);
	super::lock_order::advisory_xact_late(
		tx,
		super::lock_order::LockResource::AdvisoryVisibility,
		super::lock_order::LockKey::Int(GATE_KEY),
		vec![Expr::value(GATE_KEY).into()],
	)
	.await
}

/// The check a transaction opened under a unit runs first (ADR 0153).
pub(crate) async fn check_in(
	tx: &mut dyn TransactionExecutor,
	task: tokio::task::Id,
	label: &'static str,
) -> DriverResult<()> {
	metrics::counter!("aidash_visibility_checks_total", "unit" => label).increment(1);
	if mark_stale(task, None) {
		return Err(changed());
	}
	if aidash_application::task_group::visibility::current_epoch_is_stale() {
		return Err(changed());
	}
	let epoch = share_in(tx).await?;
	compare(Some(task), label, epoch)
}

/// The check a repeatable READ ONLY snapshot runs first (ADR 0257). It may take
/// no lock. Reading the gate first fixes the snapshot, so no commit can become
/// visible in it later.
pub(crate) async fn check_snapshot(tx: &mut dyn TransactionExecutor) -> DriverResult<()> {
	if !required() {
		return Ok(());
	}
	let unit = current();
	let label = unit.map_or("child", |(_, label)| label);
	metrics::counter!("aidash_visibility_checks_total", "unit" => label).increment(1);
	let task = unit.map(|(task, _)| task);
	if task.is_some_and(|task| mark_stale(task, None))
		|| aidash_application::task_group::visibility::current_epoch_is_stale()
	{
		return Err(changed());
	}
	let epoch = read_gate(tx).await?;
	compare(task, label, epoch)
}

/// Compare the epoch a transaction sees with the one its unit began at and with
/// the one a child task inherited. `None` means a commit is pending.
fn compare(
	task: Option<tokio::task::Id>,
	label: &'static str,
	epoch: Option<i64>,
) -> DriverResult<()> {
	match epoch {
		None => Err(pending()),
		Some(current) => {
			let child_stale =
				aidash_application::task_group::visibility::check_expected_epoch(current).is_err();
			if task.is_some_and(|task| mark_stale(task, Some(current))) || child_stale {
				metrics::counter!("aidash_visibility_changes_total", "unit" => label).increment(1);
				return Err(changed());
			}
			Ok(())
		}
	}
}

/// Check a transaction opened on a parent-correlated child task against the
/// task-local expected Visibility Epoch installed via `scope_expected_epoch`
/// (ADR 0153, ADR 0234).
pub(crate) async fn check_expected_in(tx: &mut dyn TransactionExecutor) -> DriverResult<()> {
	if EXEMPT.try_with(|_| ()).is_ok() {
		return Ok(());
	}
	if aidash_application::task_group::visibility::current_expected_epoch().is_none() {
		return Ok(());
	}
	if aidash_application::task_group::visibility::current_epoch_is_stale() {
		return Err(changed());
	}
	let epoch = share_in(tx).await?;
	compare(None, "child", epoch)
}

/// The unit of work's view of Atomic Transactions: the epoch it began at.
/// It holds no connection.
pub struct VisibilityEpoch {
	task: Option<tokio::task::Id>,
	id: u64,
	commit_epoch: i64,
}

impl VisibilityEpoch {
	/// Begin a unit labelled `unit` (for `aidash_visibility_checks_total`).
	/// Inside another unit of the same task that is looking, it fails as Stale
	/// if an Atomic Transaction committed since that unit last looked.
	pub async fn begin_for(
		outside: &mut aidash_application::OutsideTx,
		store: &crate::store::Store,
		unit: &'static str,
	) -> Result<Self> {
		Self::begin_on_pool(outside, &store.control_pool, unit).await
	}

	pub(crate) async fn begin_on_pool(
		outside: &mut aidash_application::OutsideTx,
		pool: &crate::database::native::Pool,
		unit: &'static str,
	) -> Result<Self> {
		let commit_epoch = exempt(read(outside, pool)).await?;
		Self::begin_at(commit_epoch, unit)
	}

	/// [`Self::begin_for`] for a caller that holds its step's authority lease, an
	/// open transaction the token cannot pass. The epoch is read on a task root of
	/// its own beside that lease; the unit belongs to the caller's task.
	pub(crate) async fn begin_beside(
		store: &crate::store::Store,
		unit: &'static str,
	) -> Result<Self> {
		let pool = store.control_pool.clone();
		let read = super::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move { exempt(read(outside, &pool)).await })
		})
		.await
		.map_err(|_| Error::Conflict("node is draining".into()))?;
		Self::begin_at(read.value?, unit)
	}

	/// Register a unit of the current task that began at `commit_epoch`.
	fn begin_at(commit_epoch: i64, unit: &'static str) -> Result<Self> {
		let task = tokio::task::try_id();
		let id = NEXT_HOLDER.fetch_add(1, Ordering::Relaxed);
		if let Some(task) = task {
			if mark_stale(task, Some(commit_epoch)) {
				return Err(Error::StaleInference);
			}
			units().entry(task).or_default().push(Holder {
				id,
				epoch: commit_epoch,
				label: unit,
				suspended: false,
				stale: false,
			});
		}
		Ok(Self {
			task,
			id,
			commit_epoch,
		})
	}

	pub fn commit_epoch(&self) -> i64 {
		self.commit_epoch
	}

	fn same_task(&self) {
		debug_assert!(
			self.task.is_none() || self.task == tokio::task::try_id(),
			"a Visibility Epoch was used outside the task that began it, so its checks would be skipped"
		);
	}

	/// Move this holder to the current Tokio task across an isolated keepalive
	/// handoff, preserving its epoch, suspension, and staleness state (ADR 0234).
	pub(crate) fn rebind_current_task(&mut self) {
		let next = tokio::task::try_id();
		if self.task == next {
			return;
		}
		let mut units = units();
		let holder = self.task.and_then(|old| {
			let list = units.get_mut(&old)?;
			let index = list.iter().position(|h| h.id == self.id)?;
			let holder = list.remove(index);
			if list.is_empty() {
				units.remove(&old);
			}
			Some(holder)
		});
		if let (Some(task), Some(holder)) = (next, holder) {
			units.entry(task).or_default().push(holder);
		}
		self.task = next;
	}

	fn update(&self, change: impl FnOnce(&mut Holder)) -> Option<bool> {
		let mut units = units();
		let holder = units
			.get_mut(&self.task?)?
			.iter_mut()
			.find(|holder| holder.id == self.id)?;
		let was_stale = holder.stale;
		change(holder);
		Some(was_stale)
	}

	/// Stop looking until [`Self::resume`]: transactions in between, such as a
	/// step's progress during a model call, are not checked against this unit.
	pub async fn suspend(&mut self) -> Result<()> {
		self.same_task();
		self.update(|holder| holder.suspended = true);
		Ok(())
	}

	/// Look again. Fails as Stale if an Atomic Transaction committed since the
	/// unit last looked, or if one of its transactions was refused as Stale;
	/// either way the unit then goes on from the fresh epoch. A pending commit
	/// is waited out.
	pub async fn resume(
		&mut self,
		outside: &mut aidash_application::OutsideTx,
		store: &crate::store::Store,
	) -> Result<()> {
		self.same_task();
		let mut waits = super::retry::Waits::begin("visibility_check");
		let epoch = loop {
			match exempt(read(outside, &store.control_pool)).await {
				Ok(epoch) => break epoch,
				Err(error)
					if matches!(error, Error::TransactionPending)
						|| error.is_transient_database() =>
				{
					// Stop retrying if an unconfirmed disposal poisoned the token.
					if !outside.is_usable() {
						return Err(error);
					}
					waits.refused(&error).await;
				}
				Err(error) => return Err(error),
			}
		};
		let remembered = self.commit_epoch;
		let was_stale = self
			.update(|holder| {
				holder.epoch = epoch;
				holder.suspended = false;
				holder.stale = false;
			})
			.unwrap_or(false);
		self.commit_epoch = epoch;
		if was_stale || epoch != remembered {
			return Err(Error::StaleInference);
		}
		Ok(())
	}
}

impl Drop for VisibilityEpoch {
	fn drop(&mut self) {
		let Some(task) = self.task else { return };
		let mut units = units();
		if let Some(holders) = units.get_mut(&task) {
			holders.retain(|holder| holder.id != self.id);
			if holders.is_empty() {
				units.remove(&task);
			}
		}
	}
}

/// Read the epoch in a short transaction on `pool` that tries the gate's
/// shared lock, as every checked transaction does: a participant holding the
/// exclusive lock, mid-commit, reads as pending, so a unit beginning or
/// resuming waits for its commit rather than meeting it at its next
/// transaction. Nothing is held once this returns.
#[allow(clippy::disallowed_methods)] // The gate is Deployment-wide and reads no Tenant row.
async fn read(
	outside: &mut aidash_application::OutsideTx,
	pool: &crate::database::native::Pool,
) -> Result<i64> {
	crate::database::native::with_disposal_fence(outside, "a visibility check", async |_| {
		let mut tx = match pool.connection().begin().await {
			Ok(tx) => tx,
			Err(error) => {
				let error = Error::from(error);
				let disposed = !crate::database::native::is_unconfirmed_disposal(&error);
				return (Err(error), disposed);
			}
		};
		let epoch = share_in(tx.as_mut()).await;
		let disposed = tx.rollback().await.is_ok();
		let epoch = epoch
			.map_err(Error::from)
			.and_then(|epoch| epoch.ok_or(Error::TransactionPending));
		(epoch, disposed)
	})
	.await
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::apps::execution::test_database::{DatabaseFixture, database};
	use crate::database::fixture::PoolFixture as _;
	use crate::database::{run_owner, run_root};
	use aidash_application::{
		task_group::{ExpectedVisibilityEpoch, spawn_isolated_with_epoch},
		tenancy::TEST_FIXTURE,
	};
	use rstest::rstest;

	/// A correlated child compares its transactions and its autocommit
	/// statements with the epoch its parent passed on. Swallowing the refusal
	/// does not make its outcome adoptable.
	#[rstest]
	#[tokio::test]
	#[allow(clippy::disallowed_methods)] // An autocommit statement needs the plain connection.
	async fn a_child_refuses_database_work_after_its_parents_epoch_moved(
		#[future] database: DatabaseFixture,
	) {
		let db = database.await;
		let _serial = crate::database::disposal::test_lock().await;
		let pool = db.pool().await;
		let expected = crate::database::test_root(async |outside| read(outside, &pool).await)
			.await
			.unwrap();
		let child = |expected: i64| {
			let pool = pool.clone();
			run_owner(run_root(async move |outside| {
				spawn_isolated_with_epoch(outside, ExpectedVisibilityEpoch(expected), async move {
					let statement = Query::select()
						.expr(Expr::value(1_i32))
						.to_string(PostgresQueryBuilder);
					let begun = match pool.begin(&TEST_FIXTURE).await {
						Ok(tx) => tx.rollback().await,
						Err(error) => Err(error),
					};
					let autocommit = pool
						.connection()
						.fetch_one(&statement, vec![])
						.await
						.map(|_| ());
					(begun, autocommit)
				})
				.join()
				.await
			}))
		};

		let fresh = child(expected).await;
		fresh.value.0.as_ref().unwrap();
		fresh.value.1.as_ref().unwrap();
		assert!(!fresh.visibility_stale);

		let advance = Query::update()
			.table(Alias::new("atomic_gate"))
			.value_expr(
				Alias::new("commit_epoch"),
				Expr::col("commit_epoch").add(Expr::value(1_i64)),
			)
			.and_where(Expr::col("singleton").eq(true))
			.to_string(PostgresQueryBuilder);
		db.owner_connection.execute(&advance, vec![]).await.unwrap();

		let stale = child(expected).await;
		let begun = stale.value.0.as_ref().unwrap_err();
		assert!(begun.has_database_code(VISIBILITY_CHANGED_CODE), "{begun}");
		assert!(
			stale.value.1.is_err(),
			"an autocommit statement is refused as well"
		);
		assert!(stale.into_fresh().is_err());
	}
}
