//! Fenced execution completion on a caller-owned native transaction.
use super::Run;
use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
use crate::{Error, Result};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Model, QueryRow, execution::convert_values};
use reinhardt::query::{
	Alias, ColumnRef, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use uuid::Uuid;

impl Run {
	pub(crate) async fn lock_with_lease(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
	) -> Result<(Self, bool)> {
		let mut query = Query::select();
		query
			.column(ColumnRef::Asterisk)
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("id").eq(Expr::value(id)));
		let row = lock_order::query_optional(
			tx,
			LockResource::TaskExecutions,
			vec![LockKey::Uuid(id)],
			LockMode::Update,
			None,
			query,
			None,
		)
		.await?
		.ok_or_else(|| Error::Conflict("run unavailable".into()))?;
		let run: Self = serde_json::from_value(QueryRow::from_backend_row(row.into_inner()).data)?;
		let (sql, values) = Query::select()
			.expr_as(
				Expr::cust(super::RunLease::live_now_sql(Self::table_name())),
				Alias::new("leased"),
			)
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.build(PostgresQueryBuilder);
		let row = tx.fetch_one(&sql, convert_values(values)).await?;
		Ok((run, row.get("leased").map_err(FrameworkError::from)?))
	}

	/// Complete only after the caller has locked and validated the execution.
	pub(crate) async fn complete(tx: &mut dyn TransactionExecutor, id: Uuid) -> Result<()> {
		let pending = crate::domain::run_state::encode(
			&crate::domain::RunState::Completed(crate::domain::TerminalState {}),
			&crate::domain::RecoveryState::default(),
		)?;
		lock_order::execute_update_for_mode(
			tx,
			LockResource::TaskExecutions,
			vec![LockKey::Uuid(id)],
			LockMode::NoKeyUpdate,
			false,
			|update| {
				update
					.value_expr(Alias::new("phase"), Expr::value("COMPLETED"))
					.value_expr(Alias::new("pending"), Expr::value(pending))
					// A completed Run no longer waits; its end and last retry error stay.
					.value_expr(Alias::new("causes"), Expr::cust("causes - 'current_wait'"))
					.value_expr(
						Alias::new("revision"),
						Expr::col("revision").add(reinhardt::query::Expr::value(1_i64)),
					)
					.value_expr(Alias::new("lease_owner"), Expr::value(None::<Uuid>))
					.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
					.and_where(Expr::col("id").eq(Expr::value(id)));
			},
		)
		.await?;
		super::RunLease::clear(tx, id).await?;
		super::HumanRequest::close_for_run(tx, id).await?;
		let task_id: Option<Uuid> = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("task_id"))
				.from(Alias::new(Self::table_name()))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut *tx)
		.await?;
		if let Some(task_id) = task_id {
			crate::authorization::execution::conductor::journal::record_run_ended_in(
				tx,
				id,
				task_id,
				aidash_domain::RunPhase::Completed,
			)
			.await?;
		}
		Ok(())
	}
}
