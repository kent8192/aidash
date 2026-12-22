//! Shared PostgreSQL contention test harness for `LeasedSettlement` (ADR 0233, #2016).
//!
//! All row locks go through `crate::database::lock_order` so tests stay
//! compliant with strict lock-order enforcement without allowlist entries.
use super::SettlementDeadline;
use crate::{
	Error, Result,
	apps::execution::test_database::DatabaseFixture,
	database::{
		lock_order::{self, LockKey, LockMode, LockResource},
		native::{self, Pool, Transaction},
	},
};
use aidash_application::tenancy::TenancyScope;
use reinhardt::{
	db::{backends::TransactionExecutor, orm::execution::convert_values},
	query::{Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder},
};
use std::time::Duration;
use uuid::Uuid;

fn validate_identifier(name: &str) {
	assert!(
		!name.is_empty()
			&& name
				.bytes()
				.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'),
		"invalid probe table identifier: {name}"
	);
}

/// Snapshot of one row in [`ProbeTable`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProbeRow {
	pub id: Uuid,
	pub generation: i64,
	pub dispatch_state: String,
	pub released: bool,
}

/// Disposable owner-created PostgreSQL table for testing row-lock contention,
/// recomputed `lock_timeout` deadlines, and generation-fenced lease release.
pub(crate) struct ProbeTable {
	table: &'static str,
}

impl ProbeTable {
	pub(crate) async fn create(db: &DatabaseFixture, table: &'static str, rows: &[Uuid]) -> Self {
		validate_identifier(table);
		for ddl in [
			format!(
				"CREATE TABLE {table} (\
				 id uuid PRIMARY KEY, \
				 generation bigint NOT NULL DEFAULT 1, \
				 dispatch_state text NOT NULL DEFAULT 'reserved_never_dispatched', \
				 released boolean NOT NULL DEFAULT false\
				 )"
			),
			format!("GRANT SELECT, INSERT, UPDATE, DELETE ON {table} TO PUBLIC"),
		] {
			db.owner_connection
				.execute(ddl.as_str(), vec![])
				.await
				.unwrap();
		}
		if !rows.is_empty() {
			let mut insert = Query::insert();
			insert
				.into_table(Alias::new(table))
				.columns([Alias::new("id")]);
			for id in rows {
				insert.values_panic([*id]);
			}
			db.owner_connection
				.execute(&insert.to_string(PostgresQueryBuilder), vec![])
				.await
				.unwrap();
		}
		Self { table }
	}

	pub(crate) fn name(&self) -> &'static str {
		self.table
	}

	pub(crate) async fn read_row(&self, pool: &Pool, scope: &TenancyScope, id: Uuid) -> ProbeRow {
		let mut tx = pool.begin(scope).await.unwrap();
		let row = self.read_row_in(&mut *tx, id).await.unwrap();
		tx.rollback().await.unwrap();
		row
	}

	pub(crate) async fn read_row_in(
		&self,
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
	) -> Result<ProbeRow> {
		let sql = Query::select()
			.columns(["id", "generation", "dispatch_state", "released"].map(Alias::new))
			.from(Alias::new(self.table))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder);
		let row = native::query(&sql).fetch_one(tx).await?;
		Ok(ProbeRow {
			id: row.try_get("id")?,
			generation: row.try_get("generation")?,
			dispatch_state: row.try_get("dispatch_state")?,
			released: row.try_get("released")?,
		})
	}

	pub(crate) async fn update_row(
		&self,
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		generation: i64,
		dispatch_state: &str,
		released: bool,
	) -> Result<()> {
		let (sql, values) = Query::update()
			.table(Alias::new(self.table))
			.value(Alias::new("generation"), generation)
			.value(Alias::new("dispatch_state"), dispatch_state.to_owned())
			.value(Alias::new("released"), released)
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		Ok(())
	}
}

/// Separate PostgreSQL transaction holding a row lock through `lock_order`.
pub(crate) struct RowLockHolder {
	tx: Option<Transaction>,
}

impl RowLockHolder {
	pub(crate) async fn hold_row(
		pool: &Pool,
		scope: &TenancyScope,
		resource: LockResource,
		table: &'static str,
		key_column: &'static str,
		id: Uuid,
		mode: LockMode,
	) -> Self {
		let mut tx = pool.begin(scope).await.unwrap();
		let query = Query::select()
			.column(Alias::new(key_column))
			.from(Alias::new(table))
			.and_where(Expr::col(Alias::new(key_column)).eq(Expr::value(id)))
			.to_owned();
		lock_order::query_optional(
			&mut *tx,
			resource,
			vec![LockKey::Uuid(id)],
			mode,
			None,
			query,
			None,
		)
		.await
		.unwrap()
		.expect("target row must exist to hold its lock");
		Self { tx: Some(tx) }
	}

	pub(crate) async fn hold_probe(
		pool: &Pool,
		scope: &TenancyScope,
		table: &ProbeTable,
		resource: LockResource,
		id: Uuid,
		mode: LockMode,
	) -> Self {
		Self::hold_row(pool, scope, resource, table.name(), "id", id, mode).await
	}

	/// Spawn a task that holds the lock for `duration`, then rolls back.
	pub(crate) fn spawn_release_after(self, duration: Duration) -> tokio::task::JoinHandle<()> {
		tokio::spawn(async move {
			tokio::time::sleep(duration).await;
			self.release().await;
		})
	}

	pub(crate) async fn release(mut self) {
		if let Some(tx) = self.tx.take() {
			tx.rollback().await.unwrap();
		}
	}
}

/// Acquire one row lock under `deadline`, restoring the prior `lock_timeout` on
/// success and returning the exact positive timeout applied to this lock.
pub(crate) async fn lock_row_with_deadline(
	tx: &mut dyn TransactionExecutor,
	deadline: &SettlementDeadline,
	stage: &'static str,
	resource: LockResource,
	table: &'static str,
	key_column: &'static str,
	id: Uuid,
	mode: LockMode,
) -> Result<(Option<native::Row>, Duration)> {
	let guard = deadline.begin_lock(stage, &mut *tx).await?;
	let applied = guard.applied();
	let query = Query::select()
		.column(Alias::new(key_column))
		.from(Alias::new(table))
		.and_where(Expr::col(Alias::new(key_column)).eq(Expr::value(id)))
		.to_owned();
	let held = lock_order::query_optional(
		&mut *tx,
		resource,
		vec![LockKey::Uuid(id)],
		mode,
		None,
		query,
		None,
	)
	.await;
	let row = guard.settle(&mut *tx, held).await?;
	Ok((row, applied))
}

/// Target descriptor for one lock step in [`acquire_two_with_deadline`].
#[derive(Clone, Copy)]
pub(crate) struct LockTarget {
	pub resource: LockResource,
	pub table: &'static str,
	pub key_column: &'static str,
	pub id: Uuid,
	pub mode: LockMode,
}

/// Observed `lock_timeout` durations and outcome of a staged two-lock acquisition.
pub(crate) struct StagedContentionResult {
	pub first_timeout: Option<Duration>,
	pub second_timeout: Option<Duration>,
	pub outcome: Result<()>,
}

/// Acquire `first`, run `between` (e.g. to simulate time spent waiting on the
/// first lock), then recompute `lock_timeout` and acquire `second` inside the
/// same transaction under one shared [`SettlementDeadline`].
pub(crate) async fn acquire_two_with_deadline<Between, BetweenFut>(
	pool: &Pool,
	scope: &TenancyScope,
	deadline: SettlementDeadline,
	stage: &'static str,
	first: LockTarget,
	between: Between,
	second: LockTarget,
) -> StagedContentionResult
where
	Between: FnOnce() -> BetweenFut,
	BetweenFut: Future<Output = ()>,
{
	let mut tx = match pool.begin(scope).await {
		Ok(tx) => tx,
		Err(error) => {
			return StagedContentionResult {
				first_timeout: None,
				second_timeout: None,
				outcome: Err(error),
			};
		}
	};
	let mut first_timeout = None;
	let mut second_timeout = None;
	let outcome: Result<()> = async {
		let (_, applied_first) = lock_row_with_deadline(
			&mut *tx,
			&deadline,
			stage,
			first.resource,
			first.table,
			first.key_column,
			first.id,
			first.mode,
		)
		.await?;
		first_timeout = Some(applied_first);
		between().await;
		let (_, applied_second) = lock_row_with_deadline(
			&mut *tx,
			&deadline,
			stage,
			second.resource,
			second.table,
			second.key_column,
			second.id,
			second.mode,
		)
		.await?;
		second_timeout = Some(applied_second);
		Ok(())
	}
	.await;
	match outcome {
		Ok(()) => {
			let commit = tx.commit().await;
			StagedContentionResult {
				first_timeout,
				second_timeout,
				outcome: commit,
			}
		}
		Err(error) => {
			let _ = tx.rollback().await;
			StagedContentionResult {
				first_timeout,
				second_timeout,
				outcome: Err(error),
			}
		}
	}
}

pub(crate) fn is_lock_timeout(error: &Error) -> bool {
	error.has_database_code("55P03")
}

pub(crate) fn assert_55p03_transient(error: &Error) {
	assert!(
		is_lock_timeout(error) && crate::database::retry::is_transient(error),
		"expected transient 55P03 lock timeout, got {error:?}"
	);
}
