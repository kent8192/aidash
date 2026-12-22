//! Transactional evidence gates for ADR 0243. A positive result does not
//! waive extraction, grace, Tenant retention or verified archive requirements.
use crate::{Error, Result, database::native, store::Store};
use aidash_domain::{
	RunControl, RunPhase,
	context::lifecycle::{ExtractionOutcome, JournalState},
	topology::work_queue::QueueItemStatus,
};
use reinhardt::query::{
	Expr, ExprTrait, LockType, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use uuid::Uuid;

impl Store {
	/// Pin the Run's Dreaming opt-out before closing. Cancellation always wins.
	pub async fn set_journal_dreaming(
		tx: &mut native::Transaction,
		run: Uuid,
		enabled: bool,
	) -> Result<()> {
		let outcome = ExtractionOutcome::initial(RunPhase::Ready, enabled);
		let result = native::query(
			&Query::update()
				.table("run_context_journals")
				.value(
					"extraction_outcome",
					serde_json::to_value(outcome)?
						.as_str()
						.expect("unit variant"),
				)
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.and_where(Expr::col("journal_state").eq("Active"))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
		if result.rows_affected() != 1 {
			return Err(Error::Conflict("Context Journal is not active".into()));
		}
		Ok(())
	}

	/// Recheck in the transaction that would remove PostgreSQL events. Keep
	/// the same Run -> journal lock order as save. Range admission takes a
	/// shared journal lock before it checks endpoints and publishes the grant.
	pub async fn journal_evidence_released(
		tx: &mut native::Transaction,
		run: Uuid,
	) -> Result<bool> {
		let execution = crate::database::lock_order::late::query_one(
			&mut **tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(run)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			Query::select()
				.columns(["phase", "control", "task_id"])
				.from("task_executions")
				.and_where(Expr::col("id").eq(Expr::value(run)))
				.to_owned(),
		)
		.await?;
		if !execution.try_get::<RunPhase>("phase")?.is_terminal()
			|| execution.try_get::<RunControl>("control")? == RunControl::Paused
		{
			return Ok(false);
		}
		let journal = crate::database::lock_order::late::query_one(
			&mut **tx,
			crate::database::lock_order::LockResource::RunContextJournals,
			vec![crate::database::lock_order::LockKey::Uuid(run)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			Query::select()
				.column("journal_state")
				.from("run_context_journals")
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.to_owned(),
		)
		.await?;
		if journal.try_get::<JournalState>("journal_state")? != JournalState::Closed {
			return Ok(false);
		}
		let range = native::query(
			&Query::select()
				.column(("tasks", "id"))
				.from("subnodes")
				.inner_join(
					"tasks",
					Expr::col(("tasks", "thread_id")).equals(("subnodes", "thread_id")),
				)
				.and_where(Expr::col(("subnodes", "creator_run_id")).eq(Expr::value(run)))
				.and_where(Expr::col(("subnodes", "state")).eq("active"))
				.and_where(Expr::col(("tasks", "journal_range")).is_not_null())
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut **tx)
		.await?;
		if range.is_some() {
			return Ok(false);
		}
		let task = execution.try_get("task_id")?;
		let Some(root) = super::super::work_queue_signals::queue_item_root(tx, task).await? else {
			return Ok(true);
		};
		// A Participant can finish before the judge. Only the independently
		// persisted item settlement releases its full-byte readback evidence.
		// Missing projections and outstanding delivery checks fail closed.
		let items = crate::database::lock_order::late::query_all(
			&mut **tx,
			crate::database::lock_order::LockResource::SubnodeJournalItems,
			vec![crate::database::lock_order::LockKey::All],
			crate::database::lock_order::LockMode::Share,
			Query::select()
				.column("status")
				.from("subnode_journal_items")
				.and_where(Expr::col("child_task").eq(Expr::value(root)))
				.to_owned(),
			None,
		)
		.await?;
		for item in &items {
			if item.try_get::<String>("status")? == "delivery_check"
				|| !item.try_get::<QueueItemStatus>("status")?.is_terminal()
			{
				return Ok(false);
			}
		}
		Ok(!items.is_empty())
	}
}
