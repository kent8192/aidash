//! A record that a Journal range was admitted into memory, so the range can
//! expire from the Journal without breaking the memory that cites it.
use super::access::Lease;
use crate::database::lock_order::{self, GatewayLock};
use crate::{Error, Result, database::native};
use reinhardt::query::{Alias, Expr, ExprTrait, Query};
use uuid::Uuid;

fn id(run: Uuid, from: u64, through: u64) -> Result<Uuid> {
	crate::semantic::native_memory::request_id(run, &format!("journal-proof:{from}:{through}"))
}

fn verify_row(row: &native::Row, run: Uuid, from: u64, through: u64) -> Result<Option<()>> {
	let saved_run: Uuid = row.try_get("run_id")?;
	let saved_from: i64 = row.try_get("from_seq")?;
	let saved_through: i64 = row.try_get("through_seq")?;
	if saved_run != run
		|| u64::try_from(saved_from).ok() != Some(from)
		|| u64::try_from(saved_through).ok() != Some(through)
	{
		return Err(Error::Conflict("memory Journal proof collision".into()));
	}
	Ok(Some(()))
}

pub(crate) async fn load(
	lease: &mut Lease<'_>,
	run: Uuid,
	from: u64,
	through: u64,
) -> Result<Option<()>> {
	let key = id(run, from, through)?;
	let mut query = Query::select();
	query
		.columns(["run_id", "from_seq", "through_seq"].map(Alias::new))
		.from(Alias::new("memory_journal_proofs"))
		.and_where(Expr::col("id").eq(Expr::value(key)));
	let Some(row) = lock_order::queries::gateway_select_optional(
		lease.tx(),
		query,
		GatewayLock::JournalProof(key).late(),
	)
	.await?
	else {
		return Ok(None);
	};
	verify_row(&row, run, from, through)
}
