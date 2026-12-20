//! Fenced execution completion on a caller-owned native transaction.
use super::Run;
use crate::{Error, Result};
use chrono::{DateTime, Utc};
use reinhardt::core::exception::Error as FrameworkError;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::Model;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, Expr, ExprTrait, Func, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr,
};
use uuid::Uuid;

impl Run {
	pub(crate) async fn lock_with_lease(
		tx: &mut dyn TransactionExecutor,
		id: Uuid,
	) -> Result<(Self, bool)> {
		let run = Self::objects()
			.filter(Self::field_id().eq(id))
			.select_for_update()
			.all_with_executor(tx)
			.await
			.map_err(FrameworkError::from)?
			.pop()
			.ok_or_else(|| Error::Conflict("run unavailable".into()))?;
		let (sql, values) = Query::select()
			.expr_as(
				Func::coalesce(vec![
					Expr::col("lease_until").gt(SimpleExpr::FunctionCall(
						"clock_timestamp".into_iden(),
						vec![],
					)),
					Expr::value(false).into(),
				]),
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
		let (sql, values) = Query::update()
			.table(Alias::new(Self::table_name()))
			.value_expr(Alias::new("phase"), Expr::value("COMPLETED"))
			.value_expr(
				Alias::new("pending"),
				Expr::value(crate::domain::run_state::encode(
					&crate::domain::RunState::Completed(crate::domain::TerminalState {}),
					&crate::domain::RecoveryState::default(),
				)?),
			)
			.value_expr(Alias::new("error"), Expr::value(None::<String>))
			.value_expr(
				Alias::new("revision"),
				Expr::col("revision").add(reinhardt::query::Expr::value(1_i64)),
			)
			.value_expr(Alias::new("lease_owner"), Expr::value(None::<Uuid>))
			.value_expr(
				Alias::new("lease_until"),
				Expr::value(None::<DateTime<Utc>>),
			)
			.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		super::HumanRequest::close_for_run(tx, id).await?;
		let (_, unrecorded_calls) =
			super::Invocation::close_unrecorded_records(tx, id, false).await?;
		let row = crate::database::native::query(
			&Query::select()
				.columns([
					Alias::new("tenant"),
					Alias::new("task_id"),
					Alias::new("context"),
				])
				.from(Alias::new(Self::table_name()))
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut *tx)
		.await?;
		if let Some(row) = row {
			let tenant: String = row.try_get("tenant")?;
			let task_id: Uuid = row.try_get("task_id")?;
			let context: serde_json::Value = row.try_get("context")?;
			let completion_attempt = context
				.get("completion_attempt")
				.and_then(|v| v.as_u64())
				.and_then(|v| u32::try_from(v).ok())
				.unwrap_or(0);
			let completion_message_id = context
				.get("final_completion")
				.and_then(|v| v.get("message_id"))
				.and_then(|v| v.as_str())
				.and_then(|s| Uuid::parse_str(s).ok());
			crate::authorization::execution::conductor::journal::record_run_ended_in(
				tx,
				id,
				task_id,
				aidash_domain::RunPhase::Completed,
			)
			.await?;
			crate::apps::execution::repositories::settlement::record_run_attempt_in(
				tx,
				&tenant,
				task_id,
				id,
				completion_attempt,
				aidash_domain::settlement::RunDisposition::Completed {
					verdict_ref: completion_message_id,
				},
				Vec::new(),
				unrecorded_calls,
				completion_message_id,
			)
			.await?;
		}
		Ok(())
	}
}
