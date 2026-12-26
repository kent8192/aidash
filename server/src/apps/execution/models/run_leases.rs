//! A worker's lease clock on a Run, kept apart from the Run row (#1847).
//!
//! Renewing the clock every few seconds used to lock the Run row that every
//! other writer of the Run needs. `task_executions.lease_owner` stays the
//! authoritative owner: a takeover rewrites it under the Run row lock, so a
//! guarded Run write that checks `lease_owner` still fails after a takeover.
//! `owner` here is its copy, so a renewal needs only this row.
//!
//! Claim and renewal both lock this row. A claim replaces it only while it
//! is expired ([`RunLease::take`]); a renewal extends it only while it still
//! names the worker ([`RunLease::renew`]). Whichever commits first wins and
//! the other matches no row.
use crate::database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking};
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Model as _, execution::convert_values};
use reinhardt::model;
use reinhardt::query::{
	Alias, Expr, ExprTrait, IntoIden, OnConflict, PostgresQueryBuilder, Query,
	QueryStatementBuilder, SimpleExpr,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[model(app_label = "execution", table_name = "run_leases")]
#[derive(Serialize, Deserialize)]
pub struct RunLease {
	#[field(primary_key = true)]
	pub run_id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	/// Copy of `task_executions.lease_owner` while the lease is held.
	#[field]
	pub owner: Uuid,
	#[field]
	pub until: DateTime<Utc>,
}

impl RunLease {
	fn live_at(run: &str, clock: SimpleExpr) -> SimpleExpr {
		Expr::exists(
			Query::select()
				.expr(Expr::value(1_i32))
				.from(Alias::new(Self::table_name()))
				.and_where(
					Expr::col(("run_leases", "run_id")).equals((Alias::new(run), Alias::new("id"))),
				)
				.and_where(Expr::col(("run_leases", "until")).gt(clock))
				.to_owned(),
		)
		.into()
	}

	pub(crate) fn live_now(run: &str) -> SimpleExpr {
		Self::live_at(
			run,
			SimpleExpr::FunctionCall("clock_timestamp".into_iden(), vec![]),
		)
	}

	pub(crate) fn live(run: &str) -> SimpleExpr {
		Self::live_at(run, Expr::current_timestamp().into())
	}

	pub(crate) fn open(run: &str) -> SimpleExpr {
		Self::live(run).not()
	}

	/// The caller holds the Run, excluding new claims. A renewal can still
	/// reclaim an expired lease, so skip its locked row and recheck expiry
	/// while holding the clock through orphan closure or atomic completion.
	pub(crate) async fn lock_quiescent(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
	) -> Result<bool> {
		let expired: Option<bool> = lock_order::scalar_optional(
			tx,
			LockResource::RunLeases,
			vec![LockKey::Uuid(run)],
			LockMode::NoKeyUpdate,
			Some(NonBlocking::SkipLocked),
			Query::select()
				.expr_as(
					Expr::col("until").lte(Expr::current_timestamp()),
					Alias::new("expired"),
				)
				.from(Alias::new(Self::table_name()))
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.to_owned(),
		)
		.await?;
		if let Some(expired) = expired {
			return Ok(expired);
		}
		// SKIP LOCKED and an absent lease both produce an empty result.
		Ok(Self::deadline(tx, run).await?.is_none())
	}

	/// Takes the lease for `owner` unless another live lease holds the Run.
	/// Call before writing `lease_owner` on the Run row; `false` means a
	/// renewal or another claim won, and nothing was written.
	pub(crate) async fn take(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		owner: Uuid,
		seconds: i32,
	) -> Result<bool> {
		let table = Alias::new(Self::table_name());
		let source = Query::select()
			.column(Alias::new("id"))
			.column(Alias::new("tenant"))
			.expr(Expr::value(owner))
			.expr(crate::database::lease_deadline(seconds))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.to_owned();
		let (sql, values) = Query::insert()
			.into_table(table.clone())
			.columns(["run_id", "tenant", "owner", "until"].map(Alias::new))
			.from_subquery(source)
			.on_conflict(
				OnConflict::column(Alias::new("run_id"))
					.update_columns(["owner", "until"].map(Alias::new))
					.action_and_where(
						Expr::col((table, Alias::new("until"))).lte(Expr::current_timestamp()),
					)
					.to_owned(),
			)
			.build(PostgresQueryBuilder);
		Ok(tx
			.execute(&sql, convert_values(values))
			.await?
			.rows_affected
			== 1)
	}

	/// Extends the lease for as long as it still names `owner`, even after it
	/// expired: a worker that kept running through a database outage gets its
	/// own lease back, since nobody took the Run over (#786).
	pub(crate) async fn renew(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		owner: Uuid,
		seconds: i32,
	) -> Result<bool> {
		let lease = Alias::new(Self::table_name());
		let runs = Alias::new("task_executions");
		let live_node = Query::select()
			.expr(Expr::value(1_i32))
			.from(runs.clone())
			.and_where(
				Expr::col((runs.clone(), Alias::new("id")))
					.equals((lease.clone(), Alias::new("run_id"))),
			)
			.and_where(
				crate::apps::identity::repositories::nodes::live_node_condition(
					Expr::col((runs.clone(), Alias::new("tenant"))).into(),
					Expr::col((runs, Alias::new("node"))).into(),
				),
			)
			.to_owned();
		let (sql, values) = Query::update()
			.table(lease.clone())
			.value_expr(
				Alias::new("until"),
				crate::database::lease_deadline(seconds),
			)
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("owner").eq(Expr::value(owner)))
			.and_where(
				crate::apps::execution::repositories::node_cancellations::run_open_condition(
					Expr::col((lease.clone(), Alias::new("run_id"))).into(),
					Expr::col((lease, Alias::new("tenant"))).into(),
				),
			)
			.and_where(Expr::exists(live_node))
			.build(PostgresQueryBuilder);
		Ok(tx
			.execute(&sql, convert_values(values))
			.await?
			.rows_affected
			== 1)
	}

	/// How long ago `owner`'s lease on `run` expired, if it has expired and
	/// still names `owner`. Read before a renewal, only to report a reclaim.
	pub(crate) async fn expired(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		owner: Uuid,
	) -> Result<Option<chrono::Duration>> {
		let (sql, values) = Query::select()
			.column(Alias::new("until"))
			.expr_as(Expr::current_timestamp(), Alias::new("now"))
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("owner").eq(Expr::value(owner)))
			.and_where(Expr::col("until").lte(Expr::current_timestamp()))
			.build(PostgresQueryBuilder);
		let Some(row) = tx.fetch_optional(&sql, convert_values(values)).await? else {
			return Ok(None);
		};
		let until: DateTime<Utc> = row.get("until").map_err(FrameworkError::from)?;
		let now: DateTime<Utc> = row.get("now").map_err(FrameworkError::from)?;
		Ok(Some(now - until))
	}

	/// When the lease on `run` expires, if one holds it.
	pub(crate) async fn deadline(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
	) -> Result<Option<DateTime<Utc>>> {
		let (sql, values) = Query::select()
			.column(Alias::new("until"))
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.build(PostgresQueryBuilder);
		tx.fetch_optional(&sql, convert_values(values))
			.await?
			.map(|row| {
				row.get("until")
					.map_err(|error| Error::from(FrameworkError::from(error)))
			})
			.transpose()
	}

	/// Ends `owner`'s lease on `run`. Pair with clearing `lease_owner` on the
	/// Run row in the same transaction.
	pub(crate) async fn release(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		owner: Uuid,
	) -> Result<()> {
		let (sql, values) = Query::delete()
			.from_table(Alias::new(Self::table_name()))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("owner").eq(Expr::value(owner)))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		Ok(())
	}

	/// Ends any lease on `run`, whoever holds it, for writers that clear
	/// `lease_owner` without naming a worker (cancellation, stops).
	pub(crate) async fn clear(tx: &mut dyn TransactionExecutor, run: Uuid) -> Result<()> {
		let (sql, values) = Query::delete()
			.from_table(Alias::new(Self::table_name()))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		Ok(())
	}
}
