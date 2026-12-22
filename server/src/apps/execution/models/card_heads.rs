//! The right to change a Card's team state (#1847, ADR 0222).
//!
//! Card writers used to lock the Card's Thread row without waiting and fail
//! when another writer held it, so the chance of success fell as the team
//! grew. A writer now locks the Card's head row first and waits its turn.
//! The head comes before any Task or Run of the Card, as the Card did.
use crate::Result;
use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::model;
use reinhardt::query::{Alias, Expr, ExprTrait, OnConflict, Query};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[model(app_label = "execution", table_name = "card_heads")]
#[derive(Serialize, Deserialize)]
pub struct CardHead {
	#[field(primary_key = true)]
	pub card_id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
}

impl CardHead {
	/// Waits for and takes the right to write the team state of `card` until
	/// the transaction ends, creating the head on first use. `false` when the
	/// Card's Thread does not exist or was deleted. A transaction that already
	/// holds a later lock is refused instead of waiting (ADR 0231 §1.8), so a
	/// writer names its Cards before anything else.
	pub(crate) async fn lock_ordered(tx: &mut dyn TransactionExecutor, card: Uuid) -> Result<bool> {
		let source = Query::select()
			.column(Alias::new("id"))
			.column(Alias::new("tenant"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(card)))
			.and_where(Expr::col("deleted_at").is_null())
			.to_owned();
		// Rewriting `tenant` with itself only takes the row lock.
		let affected = lock_order::queries::execute_insert_late(
			tx,
			LockResource::CardHeads,
			LockKey::Uuid(card),
			LockMode::NoKeyUpdate,
			|insert| {
				insert
					.columns(["card_id", "tenant"].map(Alias::new))
					.from_subquery(source)
					.on_conflict(
						OnConflict::column(Alias::new("card_id"))
							.update_columns([Alias::new("tenant")])
							.to_owned(),
					);
			},
		)
		.await?;
		Ok(affected == 1)
	}

	/// Like [`Self::lock`], but refuses (55P03) instead of waiting. Tests
	/// use it to show a Card is busy; every writer waits its turn (ADR
	/// 0222). `false` when the Card's Thread does not exist or was deleted.
	#[cfg(test)]
	pub(crate) async fn lock_nowait(tx: &mut dyn TransactionExecutor, card: Uuid) -> Result<bool> {
		let source = Query::select()
			.column(Alias::new("id"))
			.column(Alias::new("tenant"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(card)))
			.and_where(Expr::col("deleted_at").is_null())
			.to_owned();
		// NOWAIT below covers a head that exists. Creating one can still
		// wait for another writer's uncommitted first insert of the same
		// head, so that insert may wait only 1 ms (55P03 otherwise).
		let previous =
			crate::database::authority_change::current_setting(&mut *tx, "lock_timeout").await?;
		crate::database::authority_change::set_local(&mut *tx, "lock_timeout", "1ms".into())
			.await?;
		lock_order::execute_checked_insert_for(
			tx,
			LockResource::CardHeads,
			LockKey::Uuid(card),
			|insert| {
				insert
					.columns(["card_id", "tenant"].map(Alias::new))
					.from_subquery(source)
					.on_conflict(
						OnConflict::column(Alias::new("card_id"))
							.do_nothing()
							.to_owned(),
					);
			},
		)
		.await?;
		crate::database::authority_change::set_local(&mut *tx, "lock_timeout", previous).await?;
		let mut query = Query::select();
		query
			.column(Alias::new("card_id"))
			.from(Alias::new("card_heads"))
			.and_where(Expr::col("card_id").eq(Expr::value(card)));
		let held: Option<Uuid> = crate::database::contention::row(
			"card_heads",
			card,
			lock_order::scalar_optional(
				tx,
				LockResource::CardHeads,
				vec![LockKey::Uuid(card)],
				LockMode::NoKeyUpdate,
				Some(lock_order::NonBlocking::Nowait),
				query,
			),
		)
		.await?;
		Ok(held.is_some())
	}
}
