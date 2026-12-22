//! Lease-backed `core_blob_uploads` reservations for Drive publication staging.
//!
//! Reservations commit before any Runner/pod or blob-store write begins, so no
//! database transaction stays open during external I/O. Active leases protect
//! uncatalogued and newly uploaded digests from GC, `reap_transfers`, and
//! `reconcile_orphan_batch` until Drive adoption consumes them. An expired one
//! is released by `reap_transfers`, the only place that deletes its bytes
//! (#2015, ADR 0234).
//!
//! Every reservation names the one storage generation its bytes go to, so
//! nothing here can touch the object of another writer (ADR 0255 §1a).
use super::{Late, Placed, Runtime, Target, Transfer, insert_blob, transfer};
use crate::apps::execution::repositories::blob_fencing::{
	self, Catalogued, catalogued, staging::Purpose,
};
use crate::{
	Error, Result,
	database::{
		lock_order::{LockMode, LockResource, NonBlocking, queries},
		native::{self, Pool, Transaction},
	},
};
use aidash_application::ports::blob_store::{BlobReader, StorageGeneration};
use chrono::{DateTime, Utc};
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, IntoIden as _, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};
use uuid::Uuid;

const TABLE: &str = "core_blob_uploads";

/// Take the digest lock and read what the catalogue holds. A digest that is
/// being collected is refused; the caller stages it again once that has ended.
async fn lock_catalogue(
	tx: &mut Transaction,
	tenant: &str,
	digest: &str,
	size: i64,
) -> Result<Option<Catalogued>> {
	if !blob_fencing::try_lock_digest(tx, tenant, digest).await? {
		return Err(Error::SweepBusy("Drive blob"));
	}
	blob_fencing::refuse_deleting(tx, tenant, digest).await?;
	catalogued_as(tx, tenant, digest, size).await
}

/// The catalogue entry of the digest, which must have the expected size.
async fn catalogued_as(
	tx: &mut Transaction,
	tenant: &str,
	digest: &str,
	size: i64,
) -> Result<Option<Catalogued>> {
	let existing = catalogued(tx, tenant, digest).await?;
	if existing.is_some_and(|(prior, _)| prior != size) {
		return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
	}
	Ok(existing)
}

/// Where the put of one live reservation goes.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StagingTarget(Target);

/// Where the store acknowledged the bytes of one reservation.
#[derive(Clone, Copy, Debug)]
pub(crate) struct StagedBlob(Placed);

/// The fields of a reservation row in the order of [`insert_reservation`].
struct NewReservation<'a> {
	id: Uuid,
	tenant: &'a str,
	job: Uuid,
	digest: &'a str,
	size: i64,
	generation: StorageGeneration,
	lease_until: DateTime<Utc>,
}

async fn insert_reservation(tx: &mut Transaction, new: NewReservation<'_>) -> Result<()> {
	native::query(
		&Query::insert()
			.into_table(Alias::new(TABLE))
			.columns(
				[
					"id",
					"tenant",
					"size",
					"digest",
					"purpose",
					"owner_id",
					"storage_generation",
					"lease_until",
				]
				.map(Alias::new),
			)
			.values_panic::<_, reinhardt::query::Value>([
				new.id.into(),
				new.tenant.into(),
				new.size.into(),
				new.digest.into(),
				Purpose::DriveJob.as_str().into(),
				new.job.into(),
				new.generation.get().into(),
				new.lease_until.into(),
			])
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	Ok(())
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
	late: Option<Late>,
}

impl UncataloguedPut {
	pub(crate) fn catalogued(mut self) {
		self.late = None;
	}
}

impl Drop for UncataloguedPut {
	fn drop(&mut self) {
		if let Some(late) = self.late.take() {
			self.runtime.schedule_release(
				self.pool.clone(),
				std::mem::take(&mut self.tenant),
				self.id,
				Some(late),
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
		job: Uuid,
		digest: &str,
		size: i64,
		grandfather_existing: bool,
		lease_until: DateTime<Utc>,
	) -> Result<()> {
		let existing = lock_catalogue(tx, tenant, digest, size).await?;
		let target = Target::choose(tx, tenant, digest, size, existing).await?;
		insert_reservation(
			tx,
			NewReservation {
				id,
				tenant,
				job,
				digest,
				size,
				generation: target.generation,
				lease_until,
			},
		)
		.await?;
		// The reservation above already counts the new bytes.
		if !grandfather_existing && existing.is_none() {
			self.check_upload_quota(tx, tenant, 0, true, 0).await?;
		}
		Ok(())
	}

	/// Restore or extend the paired `core_blob_uploads` lease when `reconcile`
	/// transfers an expired `'uploaded'` Drive staging reservation to a new owner.
	/// The caller holds the digest lock that
	/// [`Self::drive_staging_blob_matches`] took.
	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn ensure_drive_staging_upload(
		&self,
		tx: &mut Transaction,
		tenant: &str,
		id: Uuid,
		job: Uuid,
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
				.and_where(Expr::col(Alias::new("purpose")).eq(Purpose::DriveJob.as_str()))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?
		.rows_affected();
		if updated == 0 {
			let existing = catalogued_as(tx, tenant, digest, size).await?;
			let target = Target::choose(tx, tenant, digest, size, existing).await?;
			insert_reservation(
				tx,
				NewReservation {
					id,
					tenant,
					job,
					digest,
					size,
					generation: target.generation,
					lease_until,
				},
			)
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
				.and_where(Expr::col(Alias::new("purpose")).eq(Purpose::DriveJob.as_str()))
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
			.and_where(Expr::col(Alias::new("purpose")).eq(Purpose::DriveJob.as_str()));
		let free = queries::locked_ids(
			&mut **tx,
			LockResource::CoreBlobUploads,
			Vec::new(),
			LockMode::Update,
			Some(NonBlocking::SkipLocked),
			free,
			"id",
		)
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
		target: StagingTarget,
	) -> UncataloguedPut {
		UncataloguedPut {
			runtime: self.clone(),
			pool: pool.clone(),
			tenant: tenant.to_owned(),
			id,
			late: Some(Late {
				digest: digest.to_owned(),
				generation: target.0.writes_at(),
			}),
		}
	}

	/// Upload verified bytes into the blob store with no database transaction open.
	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn store_drive_staging_blob(
		&self,
		pool: &Pool,
		tenant: &str,
		id: Uuid,
		digest: &str,
		size: u64,
		target: StagingTarget,
		input: BlobReader,
	) -> Result<StagedBlob> {
		crate::database::provider_io::require_no_transaction("drive staging blob put");
		let digest: aidash_domain::capabilities::Digest = digest
			.parse()
			.map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
		self.store_verified(
			Transfer {
				pool,
				tenant,
				reservation: id,
				digest,
				size,
				target: target.0,
			},
			input,
		)
		.await
		.map(StagedBlob)
	}

	/// Record a verified Drive staging blob in `core_blobs` under the digest
	/// advisory lock once the blob store write has finished.
	#[allow(clippy::too_many_arguments)]
	pub(crate) async fn catalogue_drive_staging_blob(
		&self,
		tx: &mut Transaction,
		tenant: &str,
		id: Uuid,
		digest: &str,
		size: i64,
		grandfather_existing: bool,
		staged: StagedBlob,
	) -> Result<()> {
		let existing = lock_catalogue(tx, tenant, digest, size).await?;
		if reserved_generation(tx, tenant, id, digest, size).await? != staged.0.generation {
			return Err(Error::Unavailable("Drive staging reservation lost".into()));
		}
		match existing {
			None => {
				self.adjust_quota_tx(tx, tenant, size, "used_bytes", grandfather_existing, 0)
					.await?;
				insert_blob(tx, tenant, digest, size, staged.0.generation).await?;
			}
			// When another writer catalogued the digest at its own generation
			// first, this object is redundant. Consuming the reservation leaves
			// it to the transfer sweep.
			Some((_, current)) => {
				staged.0.settle(tx, tenant, digest, current).await?;
			}
		}
		Ok(())
	}

	/// Whether `core_blobs` already holds `digest` with the expected size, so
	/// that a new owner can take the upload over. It takes the digest lock, and
	/// a digest that is being collected does not match.
	pub(crate) async fn drive_staging_blob_matches(
		&self,
		tx: &mut Transaction,
		tenant: &str,
		digest: &str,
		size: i64,
	) -> Result<bool> {
		match lock_catalogue(tx, tenant, digest, size).await {
			Ok(existing) => Ok(existing.is_some()),
			Err(error) if blob_fencing::is_deleting(&error) => Ok(false),
			Err(error) => Err(error),
		}
	}

	/// Remove the paired `core_blob_uploads` reservation in the same transaction
	/// that inserts the durable `drive_job_blobs` reference. When the catalogue
	/// names another generation, this reservation's object is redundant: its
	/// lease ends instead, and the transfer sweep removes exactly that object.
	pub(crate) async fn consume_drive_staging_upload(
		&self,
		tx: &mut Transaction,
		tenant: &str,
		id: Uuid,
		digest: &str,
	) -> Result<()> {
		let owned = || {
			Expr::col(Alias::new("id"))
				.eq(Expr::value(id))
				.and(Expr::col(Alias::new("tenant")).eq(tenant))
				.and(Expr::col(Alias::new("digest")).eq(digest))
				.and(Expr::col(Alias::new("purpose")).eq(Purpose::DriveJob.as_str()))
				.and(transfer::active())
		};
		let current = catalogued(tx, tenant, digest)
			.await?
			.map(|(_, generation)| generation)
			.ok_or_else(|| Error::Unavailable("Drive staging blob lost".into()))?;
		let deleted = native::query(
			&Query::delete()
				.from_table(Alias::new(TABLE))
				.and_where(owned())
				.and_where(blob_fencing::same_generation(TABLE, current))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?
		.rows_affected();
		if deleted == 1 {
			return Ok(());
		}
		let expired = native::query(
			&Query::update()
				.table(Alias::new(TABLE))
				.value_expr(
					Alias::new("lease_until"),
					SimpleExpr::FunctionCall("clock_timestamp".into_iden(), vec![]),
				)
				.and_where(owned())
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?
		.rows_affected();
		if expired != 1 {
			return Err(Error::Unavailable("Drive staging reservation lost".into()));
		}
		Ok(())
	}

	/// Verify that a Drive staging upload lease is still live and choose where
	/// its bytes go, before starting blob-store I/O.
	pub(crate) async fn verify_drive_staging_upload(
		&self,
		tx: &mut Transaction,
		tenant: &str,
		id: Uuid,
		digest: &str,
		size: i64,
	) -> Result<StagingTarget> {
		let generation = reserved_generation(tx, tenant, id, digest, size).await?;
		let existing = catalogued_as(tx, tenant, digest, size).await?;
		Ok(StagingTarget(Target {
			generation,
			// A catalogued key should already hold the bytes. If it does not,
			// they are stored again under a new one.
			repair: existing
				.is_some_and(|(_, current)| current == generation)
				.then(blob_fencing::fresh_generation),
		}))
	}
}

/// The storage generation of a reservation whose lease is still live.
async fn reserved_generation(
	tx: &mut Transaction,
	tenant: &str,
	id: Uuid,
	digest: &str,
	size: i64,
) -> Result<StorageGeneration> {
	let held: Option<i64> = native::query_scalar(
		&Query::select()
			.column(Alias::new("storage_generation"))
			.from(Alias::new(TABLE))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
			.and_where(Expr::col(Alias::new("tenant")).eq(tenant))
			.and_where(Expr::col(Alias::new("digest")).eq(digest))
			.and_where(Expr::col(Alias::new("size")).eq(size))
			.and_where(Expr::col(Alias::new("purpose")).eq(Purpose::DriveJob.as_str()))
			.and_where(transfer::active())
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	match held {
		Some(generation) => Ok(StorageGeneration::from_column(generation)?),
		None => Err(Error::Unavailable("Drive staging reservation lost".into())),
	}
}
