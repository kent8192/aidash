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
use reinhardt::query::{
	Alias, Expr, ExprTrait, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder,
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
	/// Where the head of `card` stands among the heads one transaction takes: a
	/// Card before every Subnode it started (ADR 0240 §6), and then by ID. The
	/// parent of a Thread never changes, so a head keeps its place.
	async fn order_keys(
		tx: &mut dyn TransactionExecutor,
		cards: &[Uuid],
	) -> Result<Vec<(LockKey, Uuid)>> {
		if cards.is_empty() {
			return Ok(Vec::new());
		}
		let parents: std::collections::BTreeMap<Uuid, Option<Uuid>> =
			crate::database::native::query_as(
				&Query::select()
					.columns(["id", "card_thread_id"].map(Alias::new))
					.from(Alias::new("threads"))
					.and_where(Expr::col("id").is_in(cards.iter().copied().map(Expr::value)))
					.to_string(PostgresQueryBuilder),
			)
			.columns(&["id", "card_thread_id"])
			.fetch_all(&mut *tx)
			.await?
			.into_iter()
			.collect();
		let mut keys: Vec<(LockKey, Uuid)> = cards
			.iter()
			.map(|card| {
				let key = match parents.get(card).copied().flatten() {
					Some(parent) => LockKey::Pair(parent, *card),
					None => LockKey::Uuid(*card),
				};
				(key, *card)
			})
			.collect();
		keys.sort_unstable();
		keys.dedup();
		Ok(keys)
	}

	/// [`Self::lock_ordered`] for several Cards, each Card before its Subnodes.
	/// A Card without a Thread is passed over.
	pub(crate) async fn lock_all_ordered(
		tx: &mut dyn TransactionExecutor,
		cards: impl IntoIterator<Item = Uuid>,
	) -> Result<()> {
		let cards: Vec<Uuid> = cards.into_iter().collect();
		for (key, card) in Self::order_keys(&mut *tx, &cards).await? {
			Self::lock_at(&mut *tx, key, card).await?;
		}
		Ok(())
	}

	/// [`Self::lock_all_ordered`] for the Cards whose heads can still be waited
	/// for. A head that precedes a lock held now is left for its writer.
	pub(crate) async fn lock_following(
		tx: &mut dyn TransactionExecutor,
		cards: impl IntoIterator<Item = Uuid>,
	) -> Result<()> {
		let cards: Vec<Uuid> = cards.into_iter().collect();
		for (key, card) in Self::order_keys(&mut *tx, &cards).await? {
			let late = lock_order::late_in(
				&mut *tx,
				LockResource::CardHeads,
				std::slice::from_ref(&key),
			)
			.await?;
			if late.is_none() {
				Self::lock_at(&mut *tx, key, card).await?;
			}
		}
		Ok(())
	}

	/// Waits for and takes the right to write the team state of `card` until
	/// the transaction ends, creating the head on first use. `false` when the
	/// Card's Thread does not exist or was deleted. A transaction that already
	/// holds a later lock is refused instead of waiting (ADR 0231 §1.8), so a
	/// writer names its Cards before anything else.
	pub(crate) async fn lock_ordered(tx: &mut dyn TransactionExecutor, card: Uuid) -> Result<bool> {
		let key = Self::key(&mut *tx, card).await?;
		Self::lock_at(tx, key, card).await
	}

	async fn key(tx: &mut dyn TransactionExecutor, card: Uuid) -> Result<LockKey> {
		Ok(Self::order_keys(tx, &[card])
			.await?
			.pop()
			.map_or(LockKey::Uuid(card), |(key, _)| key))
	}

	async fn lock_at(tx: &mut dyn TransactionExecutor, key: LockKey, card: Uuid) -> Result<bool> {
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
			key,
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
		let key = Self::key(&mut *tx, card).await?;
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
			key.clone(),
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
				vec![key],
				LockMode::NoKeyUpdate,
				Some(lock_order::NonBlocking::Nowait),
				query,
			),
		)
		.await?;
		Ok(held.is_some())
	}
}
