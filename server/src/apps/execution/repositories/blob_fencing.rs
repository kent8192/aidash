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
//! ([`staging`]). Object and tus uploads bind their reservations to a
//! generation in the same way ([`publication_generation`]), so no writer
//! reuses a legacy key that a delayed delete may still name.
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

/// Whether `error` is a [`deleting_conflict`]. It clears by itself, so a
/// caller that treats other conflicts as permanent must retry this one.
pub(crate) fn is_deleting(error: &Error) -> bool {
	matches!(error, Error::Conflict(message) if message.starts_with(DELETING))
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

/// A generation nothing used before, which is what makes a delayed delete
/// harmless. It is random rather than a database sequence: Cells with their own
/// databases share one object storage (ADR 0198), and their sequences would
/// hand out the same key for the same Tenant and digest.
pub(crate) fn fresh_generation() -> StorageGeneration {
	loop {
		// 62 random bits; the UUID variant fixes the other two.
		let value = uuid::Uuid::new_v4().as_u128() as i64 & i64::MAX;
		if let Some(generation) = StorageGeneration::new(value) {
			return generation;
		}
	}
}

/// The size and storage key `core_blobs` records for the digest.
pub(crate) type Catalogued = (i64, Option<StorageGeneration>);

/// The digest's catalogue row. The caller holds its lock.
pub(crate) async fn catalogued(
	tx: &mut Transaction,
	tenant: &str,
	digest: &str,
) -> Result<Option<Catalogued>> {
	let row: Option<(i64, Option<i64>)> = native::query_as(
		&Query::select()
			.columns([Alias::new("size"), Alias::new("storage_generation")])
			.from(Alias::new("core_blobs"))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
			.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(digest)))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["size", "storage_generation"])
	.fetch_optional(&mut **tx)
	.await?;
	match row {
		Some((size, generation)) => Ok(Some((size, StorageGeneration::from_column(generation)?))),
		None => Ok(None),
	}
}

/// The generation a writer of an uncatalogued digest stores its bytes at: the
/// one a live reservation already uploads to, so that concurrent writers share
/// one physical object, or a fresh one. The caller holds the digest lock.
pub(crate) async fn publication_generation(
	tx: &mut Transaction,
	tenant: &str,
	digest: &str,
) -> Result<StorageGeneration> {
	let live: Option<i64> = native::query_scalar(
		&Query::select()
			.column(Alias::new("storage_generation"))
			.from(Alias::new("core_blob_uploads"))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
			.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(digest)))
			.and_where(Expr::col(Alias::new("storage_generation")).is_not_null())
			// An object reservation has no lease: it lives until its release.
			.and_where(
				Expr::col(Alias::new("lease_until"))
					.is_null()
					.or(Expr::col(Alias::new("lease_until")).gt(SimpleExpr::FunctionCall(
						"clock_timestamp".into_iden(),
						vec![],
					))),
			)
			.order_by(
				Alias::new("storage_generation"),
				reinhardt::query::Order::Desc,
			)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	Ok(StorageGeneration::from_column(live)?.unwrap_or_else(fresh_generation))
}

/// `generation` as a column value (`NULL` is the legacy key).
pub(crate) fn generation_value(generation: Option<StorageGeneration>) -> SimpleExpr {
	match generation {
		Some(generation) => Expr::value(generation.get()).into(),
		None => SimpleExpr::Custom("NULL".into()),
	}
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
