//! Run Input ledger reader stub until lane L1 merges.
use crate::Result;
use aidash_domain::provenance::Ledger;
use reinhardt::db::backends::TransactionExecutor;
use uuid::Uuid;

// stub until L1 merges
pub(crate) async fn ledger(tx: &mut dyn TransactionExecutor, run: Uuid) -> Result<Ledger> {
	let _ = (tx, run);
	Ok(Ledger::default())
}
