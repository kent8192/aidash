//! Transactional evidence gates for ADR 0243. A positive result does not
//! waive extraction, grace, Tenant retention or verified archive requirements.
use crate::{Error, Result, database::native, store::Store};
use aidash_domain::{
	RunControl, RunPhase,
	context::lifecycle::{ExtractionOutcome, JournalState},
	topology::work_queue::QueueItemStatus,
};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::query::{Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder};
use uuid::Uuid;

impl Store {
	/// Record that Dreaming does not extract this Run, because it is disabled. An
	/// extraction that already ran, or a cancellation, keeps its own outcome.
	pub(crate) async fn journal_not_extracted(
		tx: &mut dyn TransactionExecutor,
		run: Uuid,
	) -> Result<()> {
		let outcome = serde_json::to_value(ExtractionOutcome::NotApplicable)?;
		native::query(
			// orm-query-exception: one guarded UPDATE cannot overwrite a newer outcome
			&Query::update()
				.table("run_context_journals")
				.value(
					"extraction_outcome",
					outcome.as_str().expect("unit variant"),
				)
				.and_where(Expr::col("run_id").eq(Expr::value(run)))
				.and_where(Expr::col("journal_state").eq("Closed"))
				.and_where(Expr::col("extraction_outcome").eq("pending"))
				.to_string(PostgresQueryBuilder),
		)
		.execute(tx)
		.await?;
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
