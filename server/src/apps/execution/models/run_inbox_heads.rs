//! A Run's inbox head, kept apart from the Run row (#1847).
//!
//! The Run's worker writes the Run row at every step. Senders that locked
//! that row to admit an input queued behind it, or failed at once where
//! waiting could deadlock. A sender now locks only this row while it inserts
//! the input, and nothing that holds it waits for a Run row.
//!
//! A transaction that accepts a model response, or that ends the Run, locks
//! the head before it checks for newer inputs. A sender either commits first,
//! so the check sees its input, or waits and then reads the Run's new state,
//! which refuses input once the Run is closing. The row holds no state: the
//! input sequence and whether the Run takes input stay where they were.
use crate::Result;
use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::model;
use reinhardt::query::{Alias, Expr, ExprTrait, OnConflict, Query};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[model(app_label = "execution", table_name = "run_inbox_heads")]
#[derive(Serialize, Deserialize)]
pub struct RunInbox {
	#[field(primary_key = true)]
	pub run_id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
}

impl RunInbox {
	/// Locks the inbox head of `run` until the transaction ends, creating it
	/// on first use. Waits for another sender, a response being accepted or
	/// the Run's end. `false` when the Run does not exist. A transaction that
	/// already holds a later lock is refused instead of waiting (ADR 0256 §1.8).
	pub(crate) async fn lock_ordered(tx: &mut dyn TransactionExecutor, run: Uuid) -> Result<bool> {
		let source = Query::select()
			.column(Alias::new("id"))
			.column(Alias::new("tenant"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.to_owned();
		// Rewriting `tenant` with itself only takes the row lock.
		let affected = lock_order::queries::execute_insert_late(
			tx,
			LockResource::RunInboxHeads,
			LockKey::Uuid(run),
			LockMode::NoKeyUpdate,
			|insert| {
				insert
					.columns(["run_id", "tenant"].map(Alias::new))
					.from_subquery(source)
					.on_conflict(
						OnConflict::column(Alias::new("run_id"))
							.update_columns([Alias::new("tenant")])
							.to_owned(),
					);
			},
		)
		.await?;
		Ok(affected == 1)
	}
}
