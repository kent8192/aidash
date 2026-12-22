//! Lease-backed `core_blob_uploads` reservations for Drive publication staging.
//!
//! Reservations commit before any Runner/pod or blob-store write begins, so no
//! database transaction stays open during external I/O. Active leases protect
//! uncatalogued and newly uploaded digests from GC, `reap_transfers`, and
//! `reconcile_orphan_batch` until Drive adoption consumes them. An expired one
//! is released by `reap_transfers`, the only place that deletes its bytes
//! (#2015, ADR 0234).
use super::{Runtime, insert_blob, transfer};
use crate::{
	Error, Result,
	database::native::{self, Pool, Transaction},
};
use aidash_application::ports::blob_store::BlobReader;
use chrono::{DateTime, Utc};
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, IntoIden as _, LockBehavior, LockType, PostgresQueryBuilder,
	Query, QueryStatementBuilder as _, SimpleExpr,
};
use uuid::Uuid;

const TABLE: &str = "core_blob_uploads";

async fn try_blob_lock(tx: &mut Transaction, tenant: &str, digest: &str) -> Result<bool> {
	native::query_scalar(
		&Query::select()
			.expr(SimpleExpr::FunctionCall(
				"pg_try_advisory_xact_lock".into_iden(),
				vec![SimpleExpr::FunctionCall(
					"hashtextextended".into_iden(),
					vec![
						Expr::value(format!("core-blob:{tenant}:{digest}")).into(),
						Expr::value(0_i64).into(),
					],
				)],
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut **tx)
	.await
}

async fn existing_blob_size(
	tx: &mut Transaction,
	tenant: &str,
	digest: &str,
) -> Result<Option<i64>> {
	native::query_scalar(
		&Query::select()
			.column(Alias::new("size"))
			.from(Alias::new("core_blobs"))
			.and_where(Expr::col(Alias::new("tenant")).eq(tenant))
			.and_where(Expr::col(Alias::new("digest")).eq(digest))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await
}

/// Kept from the start of a put until its blob is catalogued.
///
/// A store may finish a put after its worker lost the claim and the reservation
/// was removed, and nothing would then name those bytes. Dropping this settles
/// the digest once more, as for every other upload.
pub(crate) struct UncataloguedPut {
	runtime: Runtime,
	pool: Pool,
	tenant: String,
	id: Uuid,
	digest: Option<String>,
}

impl UncataloguedPut {
	pub(crate) fn catalogued(mut self) {
		self.digest = None;
	}
}

impl Drop for UncataloguedPut {
	fn drop(&mut self) {
		if let Some(digest) = self.digest.take() {
			self.runtime.schedule_release(
				self.pool.clone(),
				std::mem::take(&mut self.tenant),
				self.id,
				Some(digest),
			);
		}
	}
}

impl Runtime {
	/// Reserve a `core_blob_uploads` lease row matching a `drive_job_staging`
	/// entry in the same short transaction. The digest lock is held until that
	/// commits: a collector either sees the reservation or has already deleted
	/// the blob, so the put that follows never trusts bytes about to go.
	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn reserve_drive_staging(
		&self,
		tx: &mut Transaction,
		tenant: &str,
		id: Uuid,
		digest: &str,
		size: i64,
		grandfather_existing: bool,
		lease_until: DateTime<Utc>,
	) -> Result<()> {
		if !try_blob_lock(tx, tenant, digest).await? {
			return Err(Error::SweepBusy("Drive blob"));
		}
		let existing = existing_blob_size(tx, tenant, digest).await?;
		if existing.is_some_and(|prior| prior != size) {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		native::query(
			&Query::insert()
				.into_table(Alias::new(TABLE))
				.columns(
					[
						"id",
						"tenant",
						"size",
						"digest",
						"assembling",
						"lease_until",
					]
					.map(Alias::new),
				)
				.values_panic::<_, reinhardt::query::Value>([
					id.into(),
					tenant.into(),
					size.into(),
					digest.into(),
					false.into(),
					lease_until.into(),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
		// The reservation above already counts the new bytes.
		if !grandfather_existing && existing.is_none() {
			self.check_upload_quota(tx, tenant, 0, true, 0).await?;
		}
		Ok(())
	}

	/// Restore or extend the paired `core_blob_uploads` lease when `reconcile`
	/// transfers an expired `'uploaded'` Drive staging reservation to a new owner.
	pub(crate) async fn ensure_drive_staging_upload(
		&self,
		tx: &mut Transaction,
		tenant: &str,
		id: Uuid,
		digest: &str,
		size: i64,
		lease_until: DateTime<Utc>,
	) -> Result<()> {
		let updated = native::query(
			&Query::update()
				.table(Alias::new(TABLE))
				.value("lease_until", lease_until)
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
				.and_where(Expr::col(Alias::new("tenant")).eq(tenant))
				.and_where(Expr::col(Alias::new("tus_id")).is_null())
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?
		.rows_affected();
		if updated == 0 {
			native::query(
				&Query::insert()
					.into_table(Alias::new(TABLE))
					.columns(
						[
							"id",
							"tenant",
							"size",
							"digest",
							"assembling",
							"lease_until",
						]
						.map(Alias::new),
					)
					.values_panic::<_, reinhardt::query::Value>([
						id.into(),
						tenant.into(),
						size.into(),
						digest.into(),
						false.into(),
						lease_until.into(),
					])
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?;
		}
		Ok(())
	}

	/// Extend live Drive staging upload leases together with their owning job.
	pub(crate) async fn renew_drive_staging_leases(
		&self,
		tx: &mut Transaction,
		tenant: &str,
		ids: &[Uuid],
		lease_until: DateTime<Utc>,
	) -> Result<()> {
		if ids.is_empty() {
			return Ok(());
		}
		native::query(
			&Query::update()
				.table(Alias::new(TABLE))
				.value("lease_until", lease_until)
				.and_where(Expr::col(Alias::new("tenant")).eq(tenant))
				.and_where(Expr::col(Alias::new("id")).is_in(ids.iter().copied().map(Expr::value)))
				.and_where(Expr::col(Alias::new("tus_id")).is_null())
				.and_where(transfer::active())
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
		Ok(())
	}

	/// Expire the upload leases of settled Drive staging rows, so that the
	/// transfer sweep releases them and any bytes nothing refers to. A row the
	/// sweep or a late release already holds is skipped rather than waited for.
	pub(crate) async fn expire_drive_staging_uploads(
		&self,
		tx: &mut Transaction,
		tenant: &str,
		ids: &[Uuid],
	) -> Result<()> {
		let mut free = Query::select();
		free.column(Alias::new("id"))
			.from(Alias::new(TABLE))
			.and_where(Expr::col(Alias::new("tenant")).eq(tenant))
			.and_where(Expr::col(Alias::new("id")).is_in(ids.iter().copied().map(Expr::value)))
			.and_where(Expr::col(Alias::new("tus_id")).is_null())
			.lock(LockType::Update)
			.lock_behavior(LockBehavior::SkipLocked);
		let free: Vec<Uuid> = native::query_scalar(&free.to_string(PostgresQueryBuilder))
			.scalar_all(&mut **tx)
			.await?;
		if free.is_empty() {
			return Ok(());
		}
		native::query(
			&Query::update()
				.table(Alias::new(TABLE))
				.value_expr(
					Alias::new("lease_until"),
					SimpleExpr::FunctionCall("clock_timestamp".into_iden(), vec![]),
				)
				.and_where(Expr::col(Alias::new("tenant")).eq(tenant))
				.and_where(Expr::col(Alias::new("id")).is_in(free.into_iter().map(Expr::value)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
		Ok(())
	}

	/// Take responsibility for the bytes of a put that is about to start.
	pub(crate) fn uncatalogued_put(
		&self,
		pool: &Pool,
		tenant: &str,
		id: Uuid,
		digest: &str,
	) -> UncataloguedPut {
		UncataloguedPut {
			runtime: self.clone(),
			pool: pool.clone(),
			tenant: tenant.to_owned(),
			id,
			digest: Some(digest.to_owned()),
		}
	}

	/// Upload verified bytes into the blob store with no database transaction open.
	pub(crate) async fn store_drive_staging_blob(
		&self,
		tenant: &str,
		digest: &str,
		size: u64,
		existing: Option<i64>,
		input: BlobReader,
	) -> Result<()> {
		crate::database::provider_io::require_no_transaction("drive staging blob put");
		let parsed: aidash_domain::capabilities::Digest = digest
			.parse()
			.map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
		self.store_verified(tenant, parsed, size, existing, input)
			.await
	}

	/// Record a verified Drive staging blob in `core_blobs` under the digest
	/// advisory lock once the blob store write has finished.
	pub(crate) async fn catalogue_drive_staging_blob(
		&self,
		tx: &mut Transaction,
		tenant: &str,
		id: Uuid,
		digest: &str,
		size: i64,
		grandfather_existing: bool,
	) -> Result<()> {
		if !try_blob_lock(tx, tenant, digest).await? {
			return Err(Error::SweepBusy("Drive blob"));
		}
		let held: Option<Uuid> = native::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new(TABLE))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
				.and_where(Expr::col(Alias::new("tenant")).eq(tenant))
				.and_where(Expr::col(Alias::new("digest")).eq(digest))
				.and_where(Expr::col(Alias::new("size")).eq(size))
				.and_where(Expr::col(Alias::new("tus_id")).is_null())
				.and_where(transfer::active())
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?;
		if held.is_none() {
			return Err(Error::Unavailable("Drive staging reservation lost".into()));
		}
		match existing_blob_size(tx, tenant, digest).await? {
			None => {
				self.adjust_quota_tx(tx, tenant, size, "used_bytes", grandfather_existing, 0)
					.await?;
				insert_blob(tx, tenant, digest, size).await?;
			}
			Some(prior) if prior != size => {
				return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
			}
			Some(_) => {}
		}
		Ok(())
	}

	/// Check whether `core_blobs` already holds `digest` with the expected size.
	pub(crate) async fn drive_staging_blob_matches(
		&self,
		tx: &mut Transaction,
		tenant: &str,
		digest: &str,
		size: i64,
	) -> Result<bool> {
		match existing_blob_size(tx, tenant, digest).await? {
			None => Ok(false),
			Some(prior) if prior == size => Ok(true),
			Some(_) => Err(Error::Conflict("OBJECT_INTEGRITY".into())),
		}
	}

	/// Remove the paired `core_blob_uploads` reservation in the same transaction
	/// that inserts the durable `drive_job_blobs` reference.
	pub(crate) async fn consume_drive_staging_upload(
		&self,
		tx: &mut Transaction,
		tenant: &str,
		id: Uuid,
		digest: &str,
	) -> Result<()> {
		let deleted = native::query(
			&Query::delete()
				.from_table(Alias::new(TABLE))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
				.and_where(Expr::col(Alias::new("tenant")).eq(tenant))
				.and_where(Expr::col(Alias::new("digest")).eq(digest))
				.and_where(Expr::col(Alias::new("tus_id")).is_null())
				.and_where(transfer::active())
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?
		.rows_affected();
		if deleted != 1 {
			return Err(Error::Unavailable("Drive staging reservation lost".into()));
		}
		Ok(())
	}

	/// Verify that a Drive staging upload lease is still live and return any
	/// currently catalogued `core_blobs` size before starting blob-store I/O.
	pub(crate) async fn verify_drive_staging_upload(
		&self,
		tx: &mut Transaction,
		tenant: &str,
		id: Uuid,
		digest: &str,
		size: i64,
	) -> Result<Option<i64>> {
		let held: Option<Uuid> = native::query_scalar(
			&Query::select()
				.column(Alias::new("id"))
				.from(Alias::new(TABLE))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
				.and_where(Expr::col(Alias::new("tenant")).eq(tenant))
				.and_where(Expr::col(Alias::new("digest")).eq(digest))
				.and_where(Expr::col(Alias::new("size")).eq(size))
				.and_where(Expr::col(Alias::new("tus_id")).is_null())
				.and_where(transfer::active())
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?;
		if held.is_none() {
			return Err(Error::Unavailable("Drive staging reservation lost".into()));
		}
		let existing = existing_blob_size(tx, tenant, digest).await?;
		if existing.is_some_and(|prior| prior != size) {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		Ok(existing)
	}
}
