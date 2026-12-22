//! A Card's Conductor Request ledger (ADR 0240 §1).
//!
//! One row per Card, keyed by the local Card and never by a federation trace.
//! The Card Writer is its only writer and changes it only while it holds the
//! Card's head row ([`super::CardHead`]), so a read under the head is the
//! current ledger and a write needs no lock of its own. A Card has a row once
//! its Conductor runs the request contract; a Card without one keeps the
//! legacy behavior.
use super::RunInput;
use crate::{Error, Result};
use aidash_domain::{
	conductor_request::{ClaimedInput, ConductorRequestLedger, ConductorWake},
	run_input::{CONDUCTOR_REPLY_PREFIX, CONDUCTOR_REQUEST_PREFIX},
};
use chrono::{DateTime, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::Json;
use reinhardt::model;
use reinhardt::query::{
	Alias, Expr, ExprTrait, OnConflict, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[model(app_label = "execution", table_name = "conductor_request_ledgers")]
#[derive(Serialize, Deserialize)]
pub struct ConductorRequestLedgerRow {
	#[field(primary_key = true)]
	pub card_id: Uuid,
	#[field(field_type = "text")]
	pub tenant: String,
	/// The serialized [`ConductorRequestLedger`].
	#[field]
	pub ledger: Json<Value>,
	/// Undecided requests, for the sweep and the parity check.
	#[field]
	pub open_requests: i32,
	/// A decided reply nobody has read yet, or a Conductor wake, that the host
	/// still answers for.
	#[field]
	pub owes_delivery: bool,
	/// Bumped by every change, so a replayed write can be told apart.
	#[field]
	pub revision: i64,
	#[field]
	pub updated_at: DateTime<Utc>,
}

/// A Card's ledger as the Card Writer read it.
#[derive(Debug, Clone)]
pub struct StoredLedger {
	pub ledger: ConductorRequestLedger,
	pub revision: i64,
}

/// A ledger whose every new delivery is in its Run's inbox (ADR 0240 §2): the
/// only form [`ConductorRequestLedgerRow::save`] takes. A decision whose
/// reply was never written cannot be stored as delivered and then replayed as
/// done, whichever caller decides it.
pub(crate) struct ProvedLedger<'a>(&'a ConductorRequestLedger);

impl<'a> ProvedLedger<'a> {
	/// Check what `ledger` claims beyond the stored one. The caller holds the
	/// Card's head and saves the result in the same transaction.
	pub(crate) async fn prove(
		tx: &mut dyn TransactionExecutor,
		ledger: &'a ConductorRequestLedger,
	) -> Result<Self> {
		let stored = ConductorRequestLedgerRow::load(&mut *tx, ledger.card()).await?;
		for claim in ledger.claimed_inputs_since(stored.as_ref().map(|stored| &stored.ledger)) {
			let (run, key) = inbox_key(claim);
			if RunInput::sequence(&mut *tx, run, &key).await?.is_none() {
				return Err(Error::Internal(format!(
					"the Conductor Request ledger claims input {key} of Run {run}, which its inbox does not hold"
				)));
			}
		}
		Ok(Self(ledger))
	}
}

/// The Run and the inbox key of a claimed input.
fn inbox_key(claim: ClaimedInput) -> (Uuid, String) {
	match claim {
		ClaimedInput::ConductorWake { run, input } => {
			(run, format!("{CONDUCTOR_REQUEST_PREFIX}{input}"))
		}
		ClaimedInput::Reply { run, input } => (run, format!("{CONDUCTOR_REPLY_PREFIX}{input}")),
	}
}

impl ConductorRequestLedgerRow {
	/// The Card's ledger, or `None` when the Card does not run the request
	/// contract. Read it under the Card's head to change it.
	pub(crate) async fn load(
		tx: &mut dyn TransactionExecutor,
		card: Uuid,
	) -> Result<Option<StoredLedger>> {
		let row: Option<(Value, i64)> = crate::database::native::query_as(
			&Query::select()
				.columns(["ledger", "revision"].map(Alias::new))
				.from(Alias::new("conductor_request_ledgers"))
				.and_where(Expr::col("card_id").eq(Expr::value(card)))
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["ledger", "revision"])
		.fetch_optional(&mut *tx)
		.await?;
		row.map(|(ledger, revision)| {
			Ok(StoredLedger {
				ledger: serde_json::from_value(ledger)?,
				revision,
			})
		})
		.transpose()
	}

	/// Write `ledger` as the Card's next revision. The caller holds the
	/// Card's head, which also orders the first insert. `false` when the
	/// Card's Thread is gone.
	pub(crate) async fn save(
		tx: &mut dyn TransactionExecutor,
		ProvedLedger(ledger): ProvedLedger<'_>,
		revision: i64,
	) -> Result<bool> {
		let open = i32::try_from(ledger.open_requests().count()).unwrap_or(i32::MAX);
		let source = Query::select()
			.column(Alias::new("id"))
			.column(Alias::new("tenant"))
			.expr(Expr::value(serde_json::to_value(ledger)?))
			.expr(Expr::value(open))
			.expr(Expr::value(owes_delivery(ledger)))
			.expr(Expr::value(revision))
			.expr(Expr::cust("now()"))
			.from(Alias::new("threads"))
			.and_where(Expr::col("id").eq(Expr::value(ledger.card())))
			.and_where(Expr::col("deleted_at").is_null())
			.to_owned();
		let columns = [
			"card_id",
			"tenant",
			"ledger",
			"open_requests",
			"owes_delivery",
			"revision",
			"updated_at",
		];
		let sql = Query::insert()
			.into_table(Alias::new("conductor_request_ledgers"))
			.columns(columns.map(Alias::new))
			.from_subquery(source)
			.on_conflict(
				OnConflict::column(Alias::new("card_id"))
					.update_columns(
						[
							"ledger",
							"open_requests",
							"owes_delivery",
							"revision",
							"updated_at",
						]
						.map(Alias::new),
					)
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder);
		Ok(crate::database::native::query(&sql)
			.execute(&mut *tx)
			.await?
			.rows_affected()
			== 1)
	}

	/// One page of the Cards whose ledgers have open requests or owe a
	/// delivery, with their Tenants and last change: what the 30-second sweep
	/// visits. Pages follow the Card ID, which no change moves, so a Card
	/// that stays stuck never hides the ones behind it. Read in the
	/// Deployment scope.
	pub(crate) async fn outstanding(
		tx: &mut dyn TransactionExecutor,
		after: Option<Uuid>,
		limit: u64,
	) -> Result<Vec<(Uuid, String, DateTime<Utc>)>> {
		let mut page = Query::select();
		page.columns(["card_id", "tenant", "updated_at"].map(Alias::new))
			.from(Alias::new("conductor_request_ledgers"))
			.cond_where(
				reinhardt::query::Condition::any()
					.add(Expr::col("open_requests").gt(Expr::value(0_i32)))
					.add(Expr::col("owes_delivery").eq(Expr::value(true))),
			)
			.order_by(Alias::new("card_id"), reinhardt::query::Order::Asc)
			.limit(limit);
		if let Some(after) = after {
			page.and_where(Expr::col("card_id").gt(Expr::value(after)));
		}
		crate::database::native::query_as(&page.to_string(PostgresQueryBuilder))
			.columns(&["card_id", "tenant", "updated_at"])
			.fetch_all(&mut *tx)
			.await
	}
}

/// Whether the host still answers for a delivery: a decided reply that is not
/// delivered or that its reader has not read (the reader may end first, and
/// the reply then goes to its successor), or an open request whose Conductor
/// wake is pending.
pub fn owes_delivery(ledger: &ConductorRequestLedger) -> bool {
	ledger.requests().any(|request| {
		if request.is_open() {
			*request.conductor_wake() == ConductorWake::Pending
		} else {
			request.stage().is_outstanding()
		}
	})
}

#[cfg(test)]
#[path = "../tests/conductor_request_ledgers.rs"]
mod tests;
