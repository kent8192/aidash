//! Collection's three steps (ADR 0255 §1a).
//!
//! 1. A short transaction holds the digest lock, proves that no owner names
//!    the digest (including live `core_blob_uploads` reservations) and commits
//!    a marker naming a fresh `deletion_generation` and the `storage_generation`
//!    to delete. A catalogued blob's `core_blobs` row goes in this same
//!    transaction: every inserter of an owner row that holds a foreign key to
//!    `core_blobs` takes a key-share lock on that row, so removing the row
//!    under the lock is what excludes those inserters without them having to
//!    know the marker. Its quota stays charged until step 3.
//! 2. Outside any transaction, the object of exactly that storage generation
//!    is deleted. The delete is idempotent; a crash leaves the marker.
//! 3. A short transaction removes the marker by its `deletion_generation`
//!    and, for a catalogued blob, releases its bytes from the Tenant's quota.
//!    Only the transaction that removes the marker releases the quota, so a
//!    repeated step never releases it twice.
//!
//! [`reconcile`] repeats steps 2 and 3 for markers whose collector stopped.
//! No key is reused once its marker is gone, so a delayed delete can never
//! remove a newer publication of the digest, however long its collector was
//! suspended: a writer draws a fresh generation for a digest without a
//! catalogue row and for one whose object is lost. Waiting
//! [`RECONCILE_AFTER`], longer than the bounded step 2 of a live collector
//! ([`PHASE_TWO_TIMEOUT`]), only spares repeated work.
//!
//! Node purge takes the same steps, but keeps its own fences during step 2:
//! it commits the marker with one of its transactions and deletes the object
//! and clears the marker with the next.
use super::{deleting, fresh_generation, try_lock_digest};
use crate::{
	Error, Result,
	database::{
		lock_order::{self, LockKey, LockMode, LockResource, NonBlocking},
		native::{self, Pool, Transaction},
	},
};
use aidash_application::{
	OutsideTx,
	ports::blob_store::{BlobStore, FencedBlobs as _, StorageGeneration},
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::capabilities::Digest;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, Order, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	SimpleExpr,
};
use std::{sync::Arc, time::Duration};

const MAINTENANCE: TenancyScope =
	TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);

/// The longest one physical delete of step 2 may take.
pub(crate) const PHASE_TWO_TIMEOUT: Duration = Duration::from_secs(120);

/// How old a marker must be before reconciliation takes it over from a
/// collector that stopped between steps 1 and 3.
pub(crate) const RECONCILE_AFTER: Duration = Duration::from_secs(600);

/// A committed deleting marker.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Marked {
	pub(crate) tenant: String,
	pub(crate) digest: Digest,
	pub(crate) deletion: i64,
	pub(crate) generation: StorageGeneration,
}

/// What step 1 decided for one catalogued candidate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Collection {
	Marked(Marked),
	/// An owner names the digest, or the row is already gone.
	Retained,
	/// Another transaction holds the digest or its row; try later.
	Busy,
}

fn integrity() -> Error {
	Error::Conflict("OBJECT_INTEGRITY".into())
}

/// Step 1's marker. The caller holds the digest lock, found no marker and
/// proved that nothing needs `generation` of the digest.
pub(crate) async fn mark(
	tx: &mut Transaction,
	tenant: &str,
	digest: Digest,
	generation: StorageGeneration,
	size: i64,
	catalogued: bool,
) -> Result<Marked> {
	let deletion = fresh_generation().get();
	native::query(
		&Query::insert()
			.into_table(Alias::new("core_blob_deletions"))
			.columns(
				[
					"tenant",
					"digest",
					"deletion_generation",
					"storage_generation",
					"size",
					"catalogued",
				]
				.map(Alias::new),
			)
			.values_expr(vec![
				Expr::value(tenant).into(),
				Expr::value(digest.to_string()).into(),
				Expr::value(deletion).into(),
				Expr::value(generation.get()).into(),
				Expr::value(size).into(),
				Expr::value(catalogued).into(),
			])
			.map_err(Error::Invalid)?
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	Ok(Marked {
		tenant: tenant.to_owned(),
		digest,
		deletion,
		generation,
	})
}

/// Step 1 for a catalogued blob that collection found unreferenced.
pub(crate) async fn mark_unreferenced(
	tx: &mut Transaction,
	tenant: &str,
	digest: &str,
) -> Result<Collection> {
	if !try_lock_digest(tx, tenant, digest).await? {
		return Ok(Collection::Busy);
	}
	if deleting(tx, tenant, digest).await? {
		// Another collector owns this digest until its step 3.
		return Ok(Collection::Busy);
	}
	let row = || {
		Query::select()
			.columns([Alias::new("size"), Alias::new("storage_generation")])
			.from(Alias::new("core_blobs"))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
			.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(digest)))
			.to_owned()
	};
	// A new reference takes a key-share lock on this row. Lock it before
	// checking owners so that no reference commits between the check and
	// the row's removal.
	let locked = lock_order::query_optional(
		tx.as_mut(),
		LockResource::CoreBlobs,
		vec![LockKey::Text(format!("{tenant}:{digest}"))],
		LockMode::Update,
		Some(NonBlocking::SkipLocked),
		row(),
		None,
	)
	.await?;
	let Some(locked) = locked else {
		// SKIP LOCKED also returns no row when another transaction owns it.
		let exists: Option<(i64, i64)> = native::query_as(&row().to_string(PostgresQueryBuilder))
			.columns(&["size", "storage_generation"])
			.fetch_optional(&mut **tx)
			.await?;
		return Ok(if exists.is_some() {
			Collection::Busy
		} else {
			Collection::Retained
		});
	};
	let (size, generation): (i64, i64) = (
		locked.try_get("size")?,
		locked.try_get("storage_generation")?,
	);
	// One snapshot for every owner: a handoff (a reservation becoming a
	// part, an upload becoming an object) cannot fall between two reads.
	let unowned: Option<String> = native::query_scalar(
		&crate::apps::execution::repositories::reclamation::unreferenced_blobs_query()
			.column(Alias::new("digest"))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
			.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(digest)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	if unowned.is_none() {
		return Ok(Collection::Retained);
	}
	let parsed: Digest = digest.parse().map_err(|_| integrity())?;
	let marked = mark(
		tx,
		tenant,
		parsed,
		StorageGeneration::from_column(generation)?,
		size,
		true,
	)
	.await?;
	native::query(
		&Query::delete()
			.from_table(Alias::new("core_blobs"))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
			.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(digest)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	Ok(Collection::Marked(marked))
}

/// Up to `limit` markers of one Tenant, whoever committed them.
pub(crate) async fn pending(tx: &mut Transaction, tenant: &str, limit: u64) -> Result<Vec<Marked>> {
	let rows: Vec<(String, i64, i64)> = native::query_as(
		&Query::select()
			.columns(["digest", "deletion_generation", "storage_generation"].map(Alias::new))
			.from(Alias::new("core_blob_deletions"))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
			.order_by(Alias::new("digest"), Order::Asc)
			.limit(limit)
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["digest", "deletion_generation", "storage_generation"])
	.fetch_all(&mut **tx)
	.await?;
	rows.into_iter()
		.map(|(digest, deletion, generation)| {
			Ok(Marked {
				tenant: tenant.to_owned(),
				digest: digest.parse().map_err(|_| integrity())?,
				deletion,
				generation: StorageGeneration::from_column(generation)?,
			})
		})
		.collect()
}

/// Step 2 with the caller's lent token.
pub(crate) async fn delete_marked(
	blobs: &dyn BlobStore,
	outside: &mut OutsideTx,
	marked: &Marked,
) -> Result<()> {
	match outside
		.deadline(PHASE_TWO_TIMEOUT)
		.run(blobs.delete_generation(outside, &marked.tenant, marked.digest, marked.generation))
		.await
	{
		Ok(result) => result.map_err(Into::into),
		Err(_) => Err(Error::Internal(format!(
			"deleting blob {} generation {} timed out",
			marked.digest, marked.generation
		))),
	}
}

/// Step 3: remove the marker and, once, release a catalogued blob's quota.
/// `false` when another collector already cleared it.
pub(crate) async fn clear(pool: &Pool, outside: &mut OutsideTx, marked: &Marked) -> Result<bool> {
	pool.scoped_with(outside, &MAINTENANCE, async |tx| clear_in(tx, marked).await)
		.await
}

/// Step 3 in the caller's transaction.
pub(crate) async fn clear_in(tx: &mut Transaction, marked: &Marked) -> Result<bool> {
	let removed: Option<(i64, bool)> = native::query_as(&format!(
		"{} RETURNING size, catalogued",
		Query::delete()
			.from_table(Alias::new("core_blob_deletions"))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(&marked.tenant)))
			.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(marked.digest.to_string())))
			.and_where(
				Expr::col(Alias::new("deletion_generation")).eq(Expr::value(marked.deletion))
			)
			.to_string(PostgresQueryBuilder)
	))
	.columns(&["size", "catalogued"])
	.fetch_optional(&mut **tx)
	.await?;
	let Some((size, catalogued)) = removed else {
		return Ok(false);
	};
	if catalogued {
		crate::apps::execution::repositories::capability_objects::lock_tenant_quota(
			tx,
			&marked.tenant,
		)
		.await?;
		native::query(
			&Query::update()
				.table(Alias::new("core_quotas"))
				.value_expr(
					Alias::new("used_bytes"),
					Expr::col(Alias::new("used_bytes")).sub(Expr::value(size)),
				)
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(&marked.tenant)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
	}
	Ok(true)
}

/// Steps 2 and 3 with the caller's lent token.
pub(crate) async fn finish(
	pool: &Pool,
	blobs: &dyn BlobStore,
	outside: &mut OutsideTx,
	marked: &Marked,
) -> Result<bool> {
	delete_marked(blobs, outside, marked).await?;
	clear(pool, outside, marked).await
}

/// Steps 2 and 3 from a caller that cannot reach a token (a maintenance
/// loop or a cleanup task): both run on their own task root, which lends
/// the token.
pub(crate) async fn finish_isolated(
	pool: &Pool,
	blobs: Arc<dyn BlobStore>,
	marked: Marked,
) -> Result<bool> {
	let pool = pool.clone();
	crate::database::provider_io::blob_io(move |outside| {
		Box::pin(async move { finish(&pool, blobs.as_ref(), outside, &marked).await })
	})
	.await
}

fn stale_before(age: Duration) -> SimpleExpr {
	SimpleExpr::CustomWithExpr(
		"(clock_timestamp() - make_interval(secs => ?))".into(),
		vec![Expr::value(age.as_secs_f64()).into()],
	)
}

/// Repeat steps 2 and 3 for up to `limit` markers older than `age`, for
/// collectors that crashed or failed after step 1. Returns the number cleared.
pub(crate) async fn reconcile(
	outside: &mut aidash_application::OutsideTx,
	pool: &Pool,
	blobs: Arc<dyn BlobStore>,
	age: Duration,
	limit: u64,
) -> Result<usize> {
	let stale: Vec<(String, String, i64, i64)> = native::query_as(
		&Query::select()
			.columns(
				[
					"tenant",
					"digest",
					"deletion_generation",
					"storage_generation",
				]
				.map(Alias::new),
			)
			.from(Alias::new("core_blob_deletions"))
			.and_where(Expr::col(Alias::new("started_at")).lte(stale_before(age)))
			.order_by(Alias::new("started_at"), Order::Asc)
			.limit(limit)
			.to_string(PostgresQueryBuilder),
	)
	.columns(&[
		"tenant",
		"digest",
		"deletion_generation",
		"storage_generation",
	])
	.fetch_all(pool.in_scope_with(outside, &MAINTENANCE))
	.await?;
	let mut cleared = 0;
	for (tenant, digest, deletion, generation) in stale {
		// Claim the marker so that two reconcilers do not repeat each other.
		let claimed = native::query(
			&Query::update()
				.table(Alias::new("core_blob_deletions"))
				.value_expr(
					Alias::new("attempts"),
					Expr::col(Alias::new("attempts")).add(Expr::value(1)),
				)
				.value_expr(
					Alias::new("started_at"),
					SimpleExpr::Custom("clock_timestamp()".into()),
				)
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(&tenant)))
				.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(&digest)))
				.and_where(Expr::col(Alias::new("deletion_generation")).eq(Expr::value(deletion)))
				.and_where(Expr::col(Alias::new("started_at")).lte(stale_before(age)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(pool.in_scope_with(outside, &MAINTENANCE))
		.await?
		.rows_affected();
		if claimed != 1 {
			continue;
		}
		let Ok(parsed) = digest.parse::<Digest>() else {
			tracing::warn!(%tenant, %digest, "deleting marker names an invalid digest");
			continue;
		};
		let Ok(generation) = StorageGeneration::from_column(generation) else {
			tracing::warn!(%tenant, %digest, "deleting marker names an invalid generation");
			continue;
		};
		let marked = Marked {
			tenant,
			digest: parsed,
			deletion,
			generation,
		};
		match finish_isolated(pool, blobs.clone(), marked.clone()).await {
			Ok(true) => cleared += 1,
			Ok(false) => {}
			Err(error) => {
				tracing::warn!(%error, tenant = %marked.tenant, digest = %marked.digest, "blob deletion still pending");
			}
		}
	}
	Ok(cleared)
}
