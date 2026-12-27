//! Worker-fenced progress writes on caller-owned native transactions.
use super::{Run, RunInput, RunLease};
use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
use crate::{Error, Result};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Model, OrmExecutor, execution::convert_values};
use reinhardt::query::{
	Alias, Condition, Expr, ExprTrait, IntoIden, PostgresQueryBuilder, Query,
	QueryStatementBuilder, SimpleExpr,
};
use uuid::Uuid;

/// The Run row of `id` while `worker` holds a live lease on it. A takeover
/// rewrites `lease_owner` under the Run row lock, so the owner check is what
/// fences a write; the clock in `run_leases` only adds expiry (#1847).
fn worker_lease(id: Uuid, worker: Uuid) -> Condition {
	Condition::all()
		.add(Expr::col("id").eq(Expr::value(id)))
		.add(Expr::col("lease_owner").eq(Expr::value(worker)))
		.add(RunLease::live(Run::table_name()))
}

impl RunInput {
	fn newer_query(run: Uuid, sequence: i64) -> (String, reinhardt::query::Values) {
		let newer = Query::select()
			.expr(Expr::value(1_i64))
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("run_id").eq(Expr::value(run)))
			.and_where(Expr::col("seq").gt(Expr::value(sequence)))
			.to_owned();
		Query::select()
			.expr_as(Expr::exists(newer), Alias::new("stale"))
			.build(PostgresQueryBuilder)
	}

	pub(crate) async fn newer_than(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
		sequence: i64,
	) -> Result<bool> {
		let (sql, values) = Self::newer_query(run, sequence);
		Ok(tx
			.fetch_one(&sql, convert_values(values))
			.await?
			.get("stale")
			.map_err(FrameworkError::from)?)
	}

	/// Read committed inputs in one autocommit statement, so polling during
	/// inference never holds a transaction open.
	pub(crate) async fn newer_committed<E: OrmExecutor>(
		db: &mut E,
		run: Uuid,
		sequence: i64,
	) -> Result<bool> {
		let (sql, values) = Self::newer_query(run, sequence);
		Ok(db
			.fetch_one(&sql, convert_values(values))
			.await?
			.get("stale")
			.map_err(FrameworkError::from)?)
	}
}

/// The Run and its Tenant, obtained together under the worker lease for dispatch.
pub(crate) struct UsageRun {
	pub(super) id: Uuid,
	pub(super) tenant: String,
}

impl Run {
	/// Heartbeats identify the committed owner without copying the execution context.
	pub(crate) async fn leased_id<E: OrmExecutor>(
		db: &mut E,
		worker: Uuid,
	) -> Result<Option<Uuid>> {
		let (sql, values) = Query::select()
			.column(Alias::new("id"))
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("lease_owner").eq(Expr::value(worker)))
			.build(PostgresQueryBuilder);
		db.fetch_optional(&sql, convert_values(values))
			.await?
			.map(|row| {
				row.get("id")
					.map_err(|error| Error::from(FrameworkError::from(error)))
			})
			.transpose()
	}

	/// Read committed control outside the worker's retained authority transaction.
	pub(crate) async fn committed_control<E: TransactionExecutor>(
		db: &mut E,
		id: Uuid,
	) -> Result<aidash_domain::RunControl> {
		let (sql, values) = Query::select()
			.column(Alias::new("control"))
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.build(PostgresQueryBuilder);
		let row = db.fetch_one(&sql, convert_values(values)).await?;
		let control: String = row.get("control").map_err(FrameworkError::from)?;
		Ok(serde_json::from_value(serde_json::Value::String(control))?)
	}

	/// Fence the worker lease against concurrent Run updates and deletion.
	/// `FOR KEY SHARE` readers can coexist, including memory evidence checks
	/// and foreign key checks in the worker's retained authority transaction.
	pub(crate) async fn hold_worker_lease(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		worker: Uuid,
	) -> Result<bool> {
		Ok(Self::lock_worker_lease(tx, id, worker, Alias::new("id"))
			.await?
			.is_some())
	}

	pub(crate) async fn hold_usage_run(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		worker: Uuid,
	) -> Result<Option<UsageRun>> {
		let Some(row) = Self::lock_worker_lease(tx, id, worker, Alias::new("tenant")).await? else {
			return Ok(None);
		};
		let tenant = row
			.into_inner()
			.get::<String>("tenant")
			.map_err(FrameworkError::from)?;
		Ok(Some(UsageRun { id, tenant }))
	}

	async fn lock_worker_lease(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		worker: Uuid,
		column: Alias,
	) -> Result<Option<crate::database::native::Row>> {
		// orm-query-exception: Lock the live worker's Run in the tracked NO KEY UPDATE order.
		let mut query = Query::select();
		query
			.column(column)
			.from(Alias::new(Self::table_name()))
			.and_where(worker_lease(id, worker));
		// An operation that checked its Subnode first reaches the Run late.
		let keys = vec![LockKey::Uuid(id)];
		let behavior = lock_order::late_in(tx, LockResource::TaskExecutions, &keys).await?;
		lock_order::query_optional(
			tx,
			LockResource::TaskExecutions,
			keys,
			LockMode::NoKeyUpdate,
			behavior,
			query,
			None,
		)
		.await
	}

	pub(crate) async fn ensure_response_current(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		worker: Uuid,
		sequence: i64,
	) -> Result<()> {
		if !Self::hold_worker_lease(tx, id, worker).await? {
			return Err(Error::Conflict(
				"worker lease lost before response effect".into(),
			));
		}
		// Admission locks the inbox head, not the Run row (#1847): wait for a
		// sender that is admitting, so the check below sees its input.
		super::RunInbox::lock_ordered(tx, id).await?;
		if RunInput::newer_than(tx, id, sequence).await? {
			return Err(Error::StaleInference);
		}
		Ok(())
	}

	pub(crate) async fn worker_context(tx: &mut dyn TransactionExecutor) -> Result<()> {
		let (sql, values) = Query::select()
			.expr(SimpleExpr::FunctionCall(
				"set_config".into_iden(),
				vec![
					Expr::value("aidash.input_ledger_worker").into(),
					Expr::value("true").into(),
					Expr::value(true).into(),
				],
			))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		Ok(())
	}

	/// How long ago this worker's lease on the Run expired, if it has expired and
	/// still names the worker. Read before a renewal, only to report a reclaim.
	pub(crate) async fn expired_lease(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		worker: Uuid,
	) -> Result<Option<chrono::Duration>> {
		RunLease::expired(tx, id, worker).await
	}

	/// Extends the lease for as long as it still names this worker, even after
	/// it expired (#786). Only the lease row is written, so a renewal never
	/// waits for, or holds up, a writer of the Run (#1847).
	pub(crate) async fn renew(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		worker: Uuid,
		seconds: i32,
	) -> Result<bool> {
		RunLease::renew(tx, id, worker, seconds).await
	}

	/// Durably sets the Lease Recovery count while the worker still holds the
	/// lease. Like a renewal, it is not a scheduling transition (#604).
	pub(crate) async fn charge_lease_recovery(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		worker: Uuid,
		lease_recoveries: u32,
	) -> Result<bool> {
		Self::worker_context(tx).await?;
		let affected = lock_order::execute_update_for_mode(
			tx,
			LockResource::TaskExecutions,
			vec![LockKey::Uuid(id)],
			LockMode::NoKeyUpdate,
			false,
			|update| {
				update
					.value_expr(
						Alias::new("pending"),
						SimpleExpr::CustomWithExpr(
							"jsonb_set(pending, '{recovery,lease_recoveries}', to_jsonb(?::integer))"
								.to_owned(),
							vec![Expr::value(i64::from(lease_recoveries)).into()],
						),
					)
					.and_where(worker_lease(id, worker));
			},
		)
		.await?;
		Ok(affected == 1)
	}

	pub(crate) async fn release_worker(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
		worker: Uuid,
	) -> Result<()> {
		lock_order::execute_update_for_mode(
			tx,
			LockResource::TaskExecutions,
			vec![LockKey::Uuid(id)],
			LockMode::NoKeyUpdate,
			false,
			|update| {
				update
					.value_expr(Alias::new("lease_owner"), Expr::null())
					.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
					.and_where(Expr::col("id").eq(Expr::value(id)))
					.and_where(Expr::col("lease_owner").eq(Expr::value(worker)));
			},
		)
		.await?;
		RunLease::release(tx, id, worker).await
	}
}
