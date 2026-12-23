//! Blob I/O outside transactions (ADR 0255 §1).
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
//! generation in the same way ([`publication_generation`]). A writer that finds
//! a catalogued object lost stores it again at a new generation
//! ([`rebind_lost`]), so no key a delayed delete may still name is reused.
pub(crate) mod deletion;
pub(crate) mod staging;
#[cfg(test)]
mod tests;

use crate::{
	Error, Result,
	database::{
		lock_order::{self, LockKey, LockResource},
		native::{self, Transaction},
	},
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

fn digest_key(tenant: &str, digest: &str) -> LockKey {
	LockKey::Text(format!("core-blob:{tenant}:{digest}"))
}

/// Take the digest's publication lock without waiting.
pub(crate) async fn try_lock_digest(
	tx: &mut Transaction,
	tenant: &str,
	digest: &str,
) -> Result<bool> {
	lock_order::try_advisory_xact(
		tx.as_mut(),
		LockResource::AdvisoryBlob,
		digest_key(tenant, digest),
		vec![digest_lock(tenant, digest)],
	)
	.await
}

/// Take the digest's publication lock, waiting behind a short holder. Every
/// holder keeps it for one short transaction. A transaction that already holds
/// a lock of a later rank, such as a Space, must not wait here: it is refused
/// with `55P03` while the digest is busy (ADR 0256 §1.8).
pub(crate) async fn lock_digest(tx: &mut Transaction, tenant: &str, digest: &str) -> Result<()> {
	lock_order::queries::advisory_xact_late(
		tx.as_mut(),
		LockResource::AdvisoryBlob,
		digest_key(tenant, digest),
		vec![digest_lock(tenant, digest)],
	)
	.await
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
pub(crate) type Catalogued = (i64, StorageGeneration);

/// The digest's catalogue row. The caller holds its lock.
pub(crate) async fn catalogued(
	tx: &mut Transaction,
	tenant: &str,
	digest: &str,
) -> Result<Option<Catalogued>> {
	let row: Option<(i64, i64)> = native::query_as(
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

/// A reservation that still protects its digest. An object reservation has no
/// lease: it lives until its release.
fn live_reservation() -> SimpleExpr {
	Expr::col(Alias::new("lease_until"))
		.is_null()
		.or(
			Expr::col(Alias::new("lease_until")).gt(SimpleExpr::FunctionCall(
				"clock_timestamp".into_iden(),
				vec![],
			)),
		)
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
			.and_where(live_reservation())
			.order_by(
				Alias::new("storage_generation"),
				reinhardt::query::Order::Desc,
			)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	match live {
		Some(live) => Ok(StorageGeneration::from_column(live)?),
		None => Ok(fresh_generation()),
	}
}

/// `table.storage_generation` is exactly `generation`.
pub(crate) fn same_generation(table: &'static str, generation: StorageGeneration) -> SimpleExpr {
	Expr::col((Alias::new(table), Alias::new("storage_generation")))
		.eq(Expr::value(generation.get()))
}

/// Move a live reservation that relied on the catalogued object at `lost`,
/// which is gone from the store, to `repair`, a generation nothing used. The
/// writer stores the bytes there after this commits and then calls
/// [`replace_lost`]: whatever removed the object may still have a delete of
/// `lost` under way (ADR 0255 §1a).
pub(crate) async fn rebind_lost(
	tx: &mut Transaction,
	tenant: &str,
	digest: &str,
	reservation: uuid::Uuid,
	lost: StorageGeneration,
	repair: StorageGeneration,
) -> Result<()> {
	let changed = || Error::Conflict("UPLOAD_RESERVATION_CHANGED".into());
	lock_digest(tx, tenant, digest).await?;
	refuse_deleting(tx, tenant, digest).await?;
	if catalogued(tx, tenant, digest)
		.await?
		.is_none_or(|(_, generation)| generation != lost)
	{
		// Another writer repaired it, or it was collected.
		return Err(changed());
	}
	let bound = native::query(
		&Query::update()
			.table(Alias::new("core_blob_uploads"))
			.value(Alias::new("storage_generation"), repair.get())
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(reservation)))
			.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(digest)))
			.and_where(live_reservation())
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?
	.rows_affected();
	if bound != 1 {
		return Err(changed());
	}
	Ok(())
}

/// Point the catalogue row at `repair`, where the bytes that were lost at
/// `lost` are stored again. The caller holds the digest lock and read the row
/// at `lost` under it.
pub(crate) async fn replace_lost(
	tx: &mut Transaction,
	tenant: &str,
	digest: &str,
	lost: StorageGeneration,
	repair: StorageGeneration,
) -> Result<()> {
	let replaced = native::query(
		&Query::update()
			.table(Alias::new("core_blobs"))
			.value(Alias::new("storage_generation"), repair.get())
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
			.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(digest)))
			.and_where(same_generation("core_blobs", lost))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?
	.rows_affected();
	if replaced != 1 {
		return Err(Error::Conflict("UPLOAD_RESERVATION_CHANGED".into()));
	}
	Ok(())
}
