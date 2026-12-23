//! Fenced execution completion on a caller-owned native transaction.
use super::Run;
use crate::apps::execution::repositories::settlement::terminal;
use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
use crate::{Error, Result};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Model, QueryRow};
use reinhardt::query::{Alias, ColumnRef, Expr, ExprTrait, Query};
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
		// Treat an in-flight renewal as leased. A successful quiescence
		// check holds the expired clock until FinishRun commits.
		let leased = !super::RunLease::lock_quiescent(tx, id).await?;
		Ok((run, leased))
	}

	/// Complete only after the caller has locked and validated the execution.
	pub(crate) async fn complete(tx: &mut dyn TransactionExecutor, id: Uuid) -> Result<()> {
		let end = terminal::run_end_in(&mut *tx, id, aidash_domain::RunPhase::Completed).await?;
		if end.phase() != aidash_domain::RunPhase::Completed {
			return Err(Error::Conflict("The Run's Task ended another way".into()));
		}
		let mut update = Query::update();
		update
			.value_expr(
				Alias::new("pending"),
				Expr::value(crate::domain::run_state::encode(
					&terminal::ended_state(end.phase())?,
					&crate::domain::RecoveryState::default(),
				)?),
			)
			// A completed Run no longer waits; its end and last retry error stay.
			.value_expr(Alias::new("causes"), Expr::cust("causes - 'current_wait'"))
			.value_expr(
				Alias::new("revision"),
				Expr::col("revision").add(reinhardt::query::Expr::value(1_i64)),
			)
			.value_expr(Alias::new("lease_owner"), Expr::value(None::<Uuid>))
			.value_expr(Alias::new("updated_at"), Expr::current_timestamp())
			.and_where(Expr::col("id").eq(Expr::value(id)));
		let ended = end
			.commit_in(&mut *tx, &terminal::Ending::default(), &mut update)
			.await?
			.ok_or_else(|| Error::Conflict("run unavailable".into()))?;
		super::RunLease::clear(tx, id).await?;
		super::HumanRequest::close_for_run(tx, id).await?;
		crate::authorization::execution::conductor::journal::record_run_ended_in(
			tx,
			id,
			ended.metadata.task_id,
			aidash_domain::RunPhase::Completed,
		)
		.await?;
		Ok(())
	}
}
