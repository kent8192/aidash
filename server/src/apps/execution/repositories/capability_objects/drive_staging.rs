//! Lease-backed `core_blob_uploads` reservations for Drive publication staging.
//!
//! Reservations commit before any Runner/pod or blob-store write begins, so no
//! database transaction stays open during external I/O. Active leases protect
//! uncatalogued and newly uploaded digests from GC, `reap_transfers`, and
//! `reconcile_orphan_batch` until Drive adoption consumes them or expiry reaps
//! them (#2015, ADR 0234).
use super::{Runtime, insert_blob, other_writer, transfer};
use crate::{
	Error, Result,
	database::native::{self, Transaction},
};
use aidash_application::ports::blob_store::BlobReader;
use chrono::{DateTime, Utc};
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, IntoIden as _, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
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
	let row: Option<(i64, Option<Uuid>)> = native::query_as(
		&Query::select()
			.columns(["size", "reclaiming_token"].map(Alias::new))
			.from(Alias::new("core_blobs"))
			.and_where(Expr::col(Alias::new("tenant")).eq(tenant))
			.and_where(Expr::col(Alias::new("digest")).eq(digest))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["size", "reclaiming_token"])
	.fetch_optional(&mut **tx)
	.await?;
	if row.is_some_and(|(_, token)| token.is_some()) {
		return Err(Error::Conflict("OBJECT_RECLAIMING".into()));
	}
	Ok(row.map(|(size, _)| size))
}

async fn other_drive_staging(
	tx: &mut Transaction,
	tenant: &str,
	digest: &str,
	id: Uuid,
) -> Result<bool> {
	let other: Option<Uuid> = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("drive_job_staging"))
			.and_where(Expr::col(Alias::new("tenant")).eq(tenant))
			.and_where(Expr::col(Alias::new("digest")).eq(digest))
			.and_where(Expr::col(Alias::new("id")).ne(Expr::value(id)))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	Ok(other.is_some())
}

impl Runtime {
	/// Reserve a `core_blob_uploads` lease row matching a `drive_job_staging`
	/// entry in the same short transaction.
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
		let existing = existing_blob_size(tx, tenant, digest).await?;
		if existing.is_some_and(|prior| prior != size) {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		if !grandfather_existing {
			self.check_upload_quota(tx, tenant, size, false, 0).await?;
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
				.values_panic([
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
					.values_panic([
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

	/// Expire a Drive staging upload lease so recovery can reclaim it immediately
	/// once a contended digest lock clears.
	pub(crate) async fn expire_drive_staging_upload(
		&self,
		tx: &mut Transaction,
		tenant: &str,
		id: Uuid,
	) -> Result<()> {
		native::query(
			&Query::update()
				.table(Alias::new(TABLE))
				.value_expr(
					Alias::new("lease_until"),
					SimpleExpr::FunctionCall("clock_timestamp".into_iden(), vec![]),
				)
				.and_where(Expr::col(Alias::new("tenant")).eq(tenant))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
				.and_where(Expr::col(Alias::new("tus_id")).is_null())
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
		Ok(())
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

	/// Release a Drive staging reservation's `core_blob_uploads` row and delete
	/// any uncatalogued, unreferenced blob bytes under the digest advisory lock.
	/// Returns `Ok(false)` if the digest lock is contended.
	pub(crate) async fn release_drive_staging_upload(
		&self,
		tx: &mut Transaction,
		tenant: &str,
		id: Uuid,
		digest: &str,
	) -> Result<bool> {
		if !try_blob_lock(tx, tenant, digest).await? {
			return Ok(false);
		}
		let committed = existing_blob_size(tx, tenant, digest).await?;
		if committed.is_none()
			&& !other_writer(tx, tenant, digest, id).await?
			&& !other_drive_staging(tx, tenant, digest, id).await?
		{
			let parsed: aidash_domain::capabilities::Digest = digest
				.parse()
				.map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
			self.blob_store().await?.delete(tenant, parsed).await?;
		}
		native::query(
			&Query::delete()
				.from_table(Alias::new(TABLE))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
				.and_where(Expr::col(Alias::new("tenant")).eq(tenant))
				.and_where(Expr::col(Alias::new("tus_id")).is_null())
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
		Ok(true)
	}
}
