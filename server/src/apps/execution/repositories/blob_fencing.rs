//! Blob I/O outside transactions (ADR 0239 §1).
//!
//! Collection deletes a blob's bytes in three steps so that no transaction is
//! open during the object-store call: a short transaction commits a durable
//! deleting marker for `(tenant, digest)` after proving that nothing owns the
//! digest; the object of exactly the marked storage generation is deleted
//! outside any transaction; a second short transaction clears the marker and
//! releases the quota exactly once ([`deletion`]). While a marker exists,
//! every publication choke point refuses the digest with a retryable conflict.
//!
//! New publication reserves digests in leased `core_blob_uploads` rows bound
//! to one storage generation, uploads outside transactions and promotes the
//! reservations in a short transaction that takes no `BlobStore`
//! ([`staging`]).
pub(crate) mod deletion;
pub(crate) mod staging;
#[cfg(test)]
mod tests;

use crate::{
	Error, Result,
	database::native::{self, Transaction},
};
use aidash_application::ports::blob_store::StorageGeneration;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, IntoIden as _, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};

/// Prefix of the conflict a publication gets while its digest is collected.
pub(crate) const DELETING: &str = "BLOB_DELETING";

/// A digest is being collected: the caller retries after the marker clears.
pub(crate) fn deleting_conflict(digest: &str) -> Error {
	Error::Conflict(format!(
		"{DELETING}: the blob {digest} is being collected; retry shortly"
	))
}

fn digest_lock(tenant: &str, digest: &str) -> SimpleExpr {
	SimpleExpr::FunctionCall(
		"hashtextextended".into_iden(),
		vec![
			Expr::value(format!("core-blob:{tenant}:{digest}")).into(),
			Expr::value(0_i64).into(),
		],
	)
}

/// Take the digest's publication lock without waiting.
pub(crate) async fn try_lock_digest(
	tx: &mut Transaction,
	tenant: &str,
	digest: &str,
) -> Result<bool> {
	native::query_scalar(
		&Query::select()
			.expr(SimpleExpr::FunctionCall(
				"pg_try_advisory_xact_lock".into_iden(),
				vec![digest_lock(tenant, digest)],
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **tx)
	.await
}

/// Take the digest's publication lock, waiting behind a short holder.
pub(crate) async fn lock_digest(tx: &mut Transaction, tenant: &str, digest: &str) -> Result<()> {
	native::query(
		&Query::select()
			.expr(SimpleExpr::FunctionCall(
				// lock-wait: every holder of core-blob keeps it for one short transaction.
				"pg_advisory_xact_lock".into_iden(),
				vec![digest_lock(tenant, digest)],
			))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	Ok(())
}

/// Whether a deleting marker fences the digest. The caller holds its lock.
pub(crate) async fn deleting(tx: &mut Transaction, tenant: &str, digest: &str) -> Result<bool> {
	let marker: Option<i64> = native::query_scalar(
		&Query::select()
			.column(Alias::new("deletion_generation"))
			.from(Alias::new("core_blob_deletions"))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
			.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(digest)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	Ok(marker.is_some())
}

/// Refuse a publication of `digest` while it is collected. The caller holds
/// the digest lock, so no marker can appear before its transaction ends.
pub(crate) async fn refuse_deleting(
	tx: &mut Transaction,
	tenant: &str,
	digest: &str,
) -> Result<()> {
	if deleting(tx, tenant, digest).await? {
		return Err(deleting_conflict(digest));
	}
	Ok(())
}

/// A fresh value of the Deployment-wide generation allocator. Generations
/// are never reused, which is what makes a delayed delete harmless.
pub(crate) async fn next_generation(tx: &mut Transaction) -> Result<StorageGeneration> {
	let value: i64 = native::query_scalar(
		&Query::select()
			.expr(SimpleExpr::FunctionCall(
				"nextval".into_iden(),
				vec![Expr::value("core_blob_storage_generations").into()],
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **tx)
	.await?;
	StorageGeneration::new(value)
		.ok_or_else(|| Error::Internal("the storage generation allocator returned zero".into()))
}

/// `column` holds exactly `generation` (`None` is the legacy key).
pub(crate) fn same_generation(
	table: &'static str,
	generation: Option<StorageGeneration>,
) -> SimpleExpr {
	let column = Expr::col((Alias::new(table), Alias::new("storage_generation")));
	match generation {
		None => column.is_null(),
		Some(generation) => column.eq(Expr::value(generation.get())),
	}
}
