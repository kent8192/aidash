//! The right to change a Card's team state (#1847, ADR 0222).
//!
//! Card writers used to lock the Card's Thread row without waiting and fail
//! when another writer held it, so the chance of success fell as the team
//! grew. A writer now locks the Card's head row first and waits its turn.
//! The head comes before any Task or Run of the Card, as the Card did.
use crate::Result;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::{Model as _, execution::convert_values};
use reinhardt::model;
use reinhardt::query::{
	Alias, Expr, ExprTrait, LockBehavior, LockType, OnConflict, PostgresQueryBuilder, Query,
	QueryStatementBuilder,
};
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
	/// Card's Thread does not exist or was deleted.
	pub(crate) async fn lock(tx: &mut dyn TransactionExecutor, card: Uuid) -> Result<bool> {
		let source = Query::select()
			.column(Alias::new("id"))
			.column(Alias::new("tenant"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(card)))
			.and_where(Expr::col("deleted_at").is_null())
			.to_owned();
		// Rewriting `tenant` with itself only takes the row lock.
		let (sql, values) = Query::insert()
			.into_table(Alias::new(Self::table_name()))
			.columns(["card_id", "tenant"].map(Alias::new))
			.from_subquery(source)
			.on_conflict(
				OnConflict::column(Alias::new("card_id"))
					.update_columns([Alias::new("tenant")])
					.to_owned(),
			)
			.build(PostgresQueryBuilder);
		Ok(tx
			.execute(&sql, convert_values(values))
			.await?
			.rows_affected
			== 1)
	}

	/// Like [`Self::lock`], but refuses (55P03) instead of waiting. For
	/// paths that may already hold a Run a Card writer waits for, such as a
	/// parent cancellation, until #1847's PR 5 moves stops to the Card
	/// Writer. `false` when the Card's Thread does not exist or was deleted.
	pub(crate) async fn lock_nowait(tx: &mut dyn TransactionExecutor, card: Uuid) -> Result<bool> {
		let source = Query::select()
			.column(Alias::new("id"))
			.column(Alias::new("tenant"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(card)))
			.and_where(Expr::col("deleted_at").is_null())
			.to_owned();
		let (sql, values) = Query::insert()
			.into_table(Alias::new(Self::table_name()))
			.columns(["card_id", "tenant"].map(Alias::new))
			.from_subquery(source)
			.on_conflict(
				OnConflict::column(Alias::new("card_id"))
					.do_nothing()
					.to_owned(),
			)
			.build(PostgresQueryBuilder);
		// NOWAIT below covers a head that exists. Creating one can still
		// wait for another writer's uncommitted first insert of the same
		// head, so that insert may wait only 1 ms (55P03 otherwise).
		let previous =
			crate::database::authority_change::current_setting(&mut *tx, "lock_timeout").await?;
		crate::database::authority_change::set_local(&mut *tx, "lock_timeout", "1ms".into())
			.await?;
		tx.execute(&sql, convert_values(values)).await?;
		crate::database::authority_change::set_local(&mut *tx, "lock_timeout", previous).await?;
		let sql = Query::select()
			.column(Alias::new("card_id"))
			.from(Alias::new(Self::table_name()))
			.and_where(Expr::col("card_id").eq(Expr::value(card)))
			.lock(LockType::NoKeyUpdate)
			.lock_behavior(LockBehavior::Nowait)
			.to_string(PostgresQueryBuilder);
		let held: Option<Uuid> = crate::database::contention::row(
			"card_heads",
			card,
			crate::database::native::query_scalar(&sql).scalar_optional(tx),
		)
		.await?;
		Ok(held.is_some())
	}
}
