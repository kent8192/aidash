//! Persistent atomic_gate records.

use crate::{Error, Result};
use reinhardt::db::associations::ForeignKeyField;
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::Model as ModelTrait;
use reinhardt::db::orm::execution::convert_values;
use reinhardt::model;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[model(app_label = "federation", table_name = "atomic_gate")]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AtomicGate {
	#[field(primary_key = true, default = true)]
	pub singleton: bool,

	#[rel(
		foreign_key,
		db_constraint = "atomic_gate_transaction_id_fkey",
		db_index = false,
		null = true
	)]
	pub transaction:
		ForeignKeyField<crate::apps::federation::transactions::models::AtomicParticipant>,
	#[field(default = 0)]
	pub commit_epoch: i64,
}

impl AtomicGate {
	pub(crate) async fn lock_exclusive(tx: &mut dyn TransactionExecutor) -> Result<Option<Uuid>> {
		// Waits for every transaction in flight under a Visibility Epoch (ADR
		// 0153). One of them can stay open through a slow tool call, and a
		// statement limit bounds statements, not open transactions, so the wait
		// keeps no limit (ADR 0113).
		let pending = |error: Error| {
			if error.has_database_code("55P03") {
				Error::TransactionPending
			} else {
				error
			}
		};
		let previous = crate::database::limits::lift(&mut *tx).await?;
		crate::database::limits::unlimited(crate::database::visibility::exclude_in(&mut *tx))
			.await
			.map_err(pending)?;
		crate::database::limits::restore(&mut *tx, previous).await?;
		// Every writer of the row holds the lock just taken, so this one has
		// nothing to wait for. A reservation already holds its targets, which
		// rank after the row, and must not wait here (ADR 0256).
		let resource = crate::database::lock_order::LockResource::AtomicGate;
		let keys = vec![crate::database::lock_order::LockKey::Text(
			"singleton".into(),
		)];
		let behavior = crate::database::lock_order::late_in(&mut *tx, resource, &keys).await?;
		let row = crate::database::lock_order::queries::query_optional_model::<Self>(
			&mut *tx,
			resource,
			keys,
			crate::database::lock_order::LockMode::Update,
			behavior,
			Query::select()
				.expr(Expr::asterisk())
				.from(Alias::new(Self::table_name()))
				.and_where(Expr::col("singleton").eq(Expr::value(true)))
				.to_owned(),
		)
		.await
		.map_err(pending)?
		.ok_or_else(|| Error::NotFound("atomic visibility gate".into()))?;
		Ok(row.transaction_id)
	}

	pub(crate) async fn reserve(tx: &mut dyn TransactionExecutor, id: Uuid) -> Result<()> {
		let (sql, values) = Query::update()
			.table(Alias::new("atomic_gate"))
			.value_expr(Alias::new("transaction_id"), Expr::value(id))
			.and_where(Expr::col("singleton").eq(reinhardt::query::Expr::value(true)))
			.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		Ok(())
	}

	pub(crate) async fn release(tx: &mut dyn TransactionExecutor, committed: bool) -> Result<()> {
		let mut query = Query::update();
		query
			.table(Alias::new("atomic_gate"))
			.value_expr(Alias::new("transaction_id"), Expr::value(None::<Uuid>))
			.and_where(Expr::col("singleton").eq(reinhardt::query::Expr::value(true)));
		if committed {
			query.value_expr(
				Alias::new("commit_epoch"),
				Expr::col("commit_epoch").add(reinhardt::query::Expr::value(1_i64)),
			);
		}
		let (sql, values) = query.build(PostgresQueryBuilder);
		tx.execute(&sql, convert_values(values)).await?;
		Ok(())
	}
}
