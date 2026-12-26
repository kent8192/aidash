//! Durable Drive staging reservations.
//!
//! Each upload commits a `drive_job_staging` row paired with a lease-backed
//! `core_blob_uploads` row in a short transaction and closes that transaction
//! completely before performing Runner/pod or blob-store I/O. Adoption rebinds
//! worker authority in a fresh short transaction, verifies the exact claim
//! owner and `uploaded` reservation state, inserts `drive_job_blobs`, and
//! consumes both reservation rows atomically.
use super::*;
use crate::apps::execution::repositories::capability_objects::drive_staging::{
	StagedBlob, StagingTarget,
};
use crate::authorization::identity::SubjectIdentity;
use crate::database::leased_settlement::{self, DEFAULT_POLICY, SettlementError};
use crate::database::lock_order::{self, LockKey, LockMode, LockResource, NonBlocking, queries};
use aidash_application::ports::authorization::ExecutionGrantSession;
use aidash_domain::drive::pipeline::StagingState;
use aidash_domain::identity::execution::ExecutionGrant;
use chrono::{DateTime, Utc};
use reinhardt::{
	db::orm::execution::convert_values,
	query::{OnConflict, PostgresQueryBuilder, QueryStatementBuilder},
};

#[derive(Debug, Deserialize)]
pub(super) struct StagingRow {
	pub(super) id: Uuid,
	pub(super) tenant: String,
	pub(super) job_id: Uuid,
	pub(super) owner_token: Uuid,
	pub(super) digest: String,
	pub(super) size: i64,
	pub(super) state: StagingState,
	pub(super) lease_until: DateTime<Utc>,
}

#[derive(Clone, Debug)]
pub(super) struct Reservation {
	pub(super) id: Uuid,
	pub(super) tenant: String,
	pub(super) job_id: Uuid,
	pub(super) owner_token: Uuid,
	pub(super) digest: String,
	pub(super) size: i64,
	pub(super) grandfather_existing: bool,
}

pub(super) struct Admitted {
	pub(super) identity: SubjectIdentity,
	pub(super) grant: ExecutionGrant,
}

pub(super) struct Staging<'a> {
	pub(super) store: &'a Store,
	pub(super) run: &'a Run,
	identity: SubjectIdentity,
	grant: ExecutionGrant,
}

impl<'a> Staging<'a> {
	pub(super) async fn capture(run: &Run, access: &mut Access) -> Result<Admitted> {
		let grant = crate::bootstrap::execution_grant_scope(access)
			.required_grant(run.id)
			.await?;
		Ok(Admitted {
			identity: access.identity.clone(),
			grant,
		})
	}

	pub(super) fn from_admitted(store: &'a Store, run: &'a Run, admitted: Admitted) -> Self {
		Self {
			store,
			run,
			identity: admitted.identity,
			grant: admitted.grant,
		}
	}

	/// Commit durable `drive_job_staging` and `core_blob_uploads` reservations
	/// in a short transaction and close it before any Runner/pod or blob I/O.
	pub(super) async fn reserve(
		&self,
		outside: &mut OutsideTx,
		owner: &Claim<'_>,
		files: &[(&str, u64)],
		grandfather_existing: bool,
	) -> Result<Vec<Reservation>> {
		if files.is_empty() {
			return Ok(Vec::new());
		}
		let mut checked = Vec::with_capacity(files.len());
		for &(digest, size) in files {
			digest
				.parse::<aidash_domain::capabilities::Digest>()
				.map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
			let signed_size =
				i64::try_from(size).map_err(|_| Error::Invalid("OBJECT_LIMIT".into()))?;
			// Files that already exist in a Scratch Space may always move.
			if !grandfather_existing {
				self.store
					.capabilities
					.check_part_volume(signed_size)
					.await?;
			}
			checked.push((digest.to_owned(), signed_size));
		}
		let job = owner.job;
		let owner_token = owner.owner_token();
		let store = self.store;
		let scope = self.identity.tenancy()?;
		// The Tenant's quota row ranks below the job rows held here, so a refusal
		// of it is tried again (ADR 0256).
		leased_settlement::settle!("drive_staging_reserve", DEFAULT_POLICY, |_deadline| {
			store.pool.scoped_with(outside, &scope, async |tx| {
				check_run_fence(tx.as_mut(), job).await?;
				lock_source(tx.as_mut(), job).await?;
				let drive = Query::select()
					.column("id")
					.from("drives")
					.and_where(db::col("tenant").eq(job.tenant.as_str()))
					.and_where(db::col("id").eq(Expr::value(job.drive_id)))
					.and_where(db::col("node").eq(job.plan.node.as_str()))
					.to_owned();
				if lock_order::query_optional(
					tx.as_mut(),
					LockResource::Drives,
					vec![LockKey::Uuid(job.drive_id)],
					LockMode::Share,
					Some(NonBlocking::Nowait),
					drive,
					None,
				)
				.await?
				.is_none()
				{
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::NotGranted,
					));
				}
				owner.require(tx.as_mut()).await?;
				let now = ownership::now(tx.as_mut()).await?;
				let lease_until = now + ownership::LEASE;
				let mut reservations = Vec::with_capacity(checked.len());
				for (digest, size) in checked.iter().cloned() {
					let existing_row_query = db::select("drive_job_staging", &job.tenant)
						.and_where(db::col("job_id").eq(Expr::value(job.id)))
						.and_where(db::col("digest").eq(digest.as_str()))
						.to_owned();
					let existing = queries::query_all_models::<StagingRow>(
						tx.as_mut(),
						LockResource::DriveJobStaging,
						Vec::new(),
						LockMode::Update,
						Some(NonBlocking::Nowait),
						existing_row_query,
						Some("id"),
					)
					.await?
					.pop();
					if let Some(row) = existing {
						if row.lease_until > now {
							if row.owner_token != owner_token {
								return Err(Error::SweepBusy("Drive staging"));
							}
							if row.size != size {
								return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
							}
							store
								.capabilities
								.verify_drive_staging_upload(tx, &job.tenant, row.id, &digest, size)
								.await?;
							reservations.push(Reservation {
								id: row.id,
								tenant: job.tenant.clone(),
								job_id: job.id,
								owner_token,
								digest,
								size,
								grandfather_existing,
							});
							continue;
						}
						// Replace an expired reservation under a new id. A late put or
						// release of the old one then cannot touch this one.
						db::delete(
							tx.as_mut(),
							"drive_job_staging",
							&job.tenant,
							db::col("id").eq(Expr::value(row.id)),
						)
						.await?;
					}
					let id = Uuid::new_v4();
					store
						.capabilities
						.reserve_drive_staging(
							tx,
							&job.tenant,
							id,
							job.id,
							&digest,
							size,
							grandfather_existing,
							lease_until,
						)
						.await?;
					db::insert(
						tx.as_mut(),
						"drive_job_staging",
						[
							"id",
							"tenant",
							"job_id",
							"owner_token",
							"digest",
							"size",
							"state",
							"lease_until",
							"created_at",
						],
						[
							id.into(),
							job.tenant.clone().into(),
							job.id.into(),
							owner_token.into(),
							digest.clone().into(),
							size.into(),
							StagingState::Reserved.as_str().into(),
							lease_until.into(),
							now.into(),
						],
					)
					.await?;
					reservations.push(Reservation {
						id,
						tenant: job.tenant.clone(),
						job_id: job.id,
						owner_token,
						digest,
						size,
						grandfather_existing,
					});
				}
				Ok(reservations)
			})
		})
		.map_err(SettlementError::into_error)
	}

	/// Re-check reservation and claim liveness in a short transaction before
	/// issuing the blob-store write outside any transaction.
	pub(super) async fn verify_live_before_put(
		outside: &mut OutsideTx,
		store: &Store,
		job_key: &ownership::LeaseKey,
		reservation: &Reservation,
	) -> Result<StagingTarget> {
		let _turn = job_key.turn().await;
		let scope = TenancyScope::tenant(&reservation.tenant)?;
		store
			.pool
			.scoped_with(outside, &scope, async |tx| {
				check_run_fence_fields(
					tx.as_mut(),
					&job_key.tenant,
					job_key.run_id,
					job_key.task_id,
					job_key.control_revision,
				)
				.await?;
				ownership::require_token(tx.as_mut(), job_key).await?;
				let row_query = db::select("drive_job_staging", &reservation.tenant)
					.and_where(db::col("id").eq(Expr::value(reservation.id)))
					.and_where(db::col("job_id").eq(Expr::value(reservation.job_id)))
					.and_where(db::col("owner_token").eq(Expr::value(reservation.owner_token)))
					.and_where(db::col("digest").eq(reservation.digest.as_str()))
					.and_where(db::col("size").eq(reservation.size))
					.and_where(db::col("state").is_in(["reserved", "uploaded"]))
					.and_where(db::col("lease_until").gt(ownership::clock()))
					.to_owned();
				if lock_order::query_optional(
					tx.as_mut(),
					LockResource::DriveJobStaging,
					vec![LockKey::Uuid(reservation.id)],
					LockMode::Share,
					Some(NonBlocking::Nowait),
					row_query,
					None,
				)
				.await?
				.is_none()
				{
					return Err(Error::Unavailable("Drive staging reservation lost".into()));
				}
				store
					.capabilities
					.verify_drive_staging_upload(
						tx,
						&reservation.tenant,
						reservation.id,
						&reservation.digest,
						reservation.size,
					)
					.await
			})
			.await
	}

	/// Catalogue a newly stored blob and advance the fenced staging row to
	/// `'uploaded'` so recovery can reuse it without re-reading the Pod.
	pub(super) async fn mark_uploaded(
		outside: &mut OutsideTx,
		store: &Store,
		job_key: &ownership::LeaseKey,
		reservation: &Reservation,
		staged: StagedBlob,
	) -> Result<()> {
		let _turn = job_key.turn().await;
		let scope = TenancyScope::tenant(&reservation.tenant)?;
		// See `reserve`: a refused quota row must not cost the stored bytes.
		leased_settlement::settle!("drive_staging_catalogue", DEFAULT_POLICY, |_deadline| {
			store.pool.scoped_with(outside, &scope, async |tx| {
				check_run_fence_fields(
					tx.as_mut(),
					&job_key.tenant,
					job_key.run_id,
					job_key.task_id,
					job_key.control_revision,
				)
				.await?;
				let fence = source_fence_opt(job_key.fence, job_key.task_id)?;
				lock_source_fields(tx.as_mut(), &job_key.tenant, fence).await?;
				ownership::require_token(tx.as_mut(), job_key).await?;
				let row_query = db::select("drive_job_staging", &reservation.tenant)
					.and_where(db::col("id").eq(Expr::value(reservation.id)))
					.and_where(db::col("job_id").eq(Expr::value(reservation.job_id)))
					.and_where(db::col("owner_token").eq(Expr::value(reservation.owner_token)))
					.and_where(db::col("digest").eq(reservation.digest.as_str()))
					.and_where(db::col("size").eq(reservation.size))
					.and_where(db::col("state").is_in(["reserved", "uploaded"]))
					.and_where(db::col("lease_until").gt(ownership::clock()))
					.to_owned();
				let Some(row) = queries::query_optional_model::<StagingRow>(
					tx.as_mut(),
					LockResource::DriveJobStaging,
					vec![LockKey::Uuid(reservation.id)],
					LockMode::Update,
					Some(NonBlocking::Nowait),
					row_query,
				)
				.await?
				else {
					return Err(Error::Unavailable("Drive staging reservation lost".into()));
				};
				store
					.capabilities
					.catalogue_drive_staging_blob(
						tx,
						&reservation.tenant,
						reservation.id,
						&reservation.digest,
						reservation.size,
						reservation.grandfather_existing,
						staged,
					)
					.await?;
				if row.state == StagingState::Reserved {
					// orm-query-exception: Lease-fenced conditional UPDATE against clock_timestamp() verifying rows_affected == 1.
					let (sql, values) = Query::update()
						.table("drive_job_staging")
						.value("state", StagingState::Uploaded.as_str())
						.and_where(db::col("tenant").eq(reservation.tenant.as_str()))
						.and_where(db::col("id").eq(Expr::value(reservation.id)))
						.and_where(db::col("job_id").eq(Expr::value(reservation.job_id)))
						.and_where(db::col("owner_token").eq(Expr::value(reservation.owner_token)))
						.and_where(db::col("state").eq(StagingState::Reserved.as_str()))
						.and_where(db::col("lease_until").gt(ownership::clock()))
						.build(PostgresQueryBuilder);
					if tx
						.execute(&sql, convert_values(values))
						.await?
						.rows_affected != 1
					{
						return Err(Error::Unavailable("Drive staging reservation lost".into()));
					}
				}
				Ok(())
			})
		})
		.map_err(SettlementError::into_error)
	}

	/// Rebind worker authority in a short transaction, verify the live claim
	/// and `'uploaded'` reservations, insert `drive_job_blobs`, and consume
	/// both reservation rows atomically.
	pub(super) async fn adopt(
		&self,
		outside: &mut OutsideTx,
		owner: &Claim<'_>,
		digests: &[&str],
		reservations: &[Reservation],
	) -> Result<()> {
		if digests.is_empty() && reservations.is_empty() {
			return Ok(());
		}
		let metadata = self.run.metadata();
		crate::apps::identity::services::execution::with_run_access(
			outside,
			self.store,
			&metadata,
			false,
			async |access| {
				let current_grant = crate::bootstrap::execution_grant_scope(access)
					.required_grant(self.run.id)
					.await?;
				if current_grant != self.grant
					|| access.identity.credential_id != self.identity.credential_id
					|| access.identity.tenant != self.identity.tenant
					|| access.identity.subject != self.identity.subject
				{
					return Err(Error::ForbiddenBecause(
						aidash_domain::ForbiddenReason::AuthorityChanged,
					));
				}
				authorize(access, self.run, owner.job).await?;
				owner.lock_staging(access.tx.as_mut(), digests).await?;
				for reservation in reservations {
					if reservation.owner_token != owner.owner_token()
						|| reservation.job_id != owner.job.id
						|| reservation.tenant != owner.job.tenant
					{
						return Err(Error::Unavailable("Drive staging reservation lost".into()));
					}
					let (sql, values) = Query::delete()
						.from_table("drive_job_staging")
						.and_where(db::col("tenant").eq(reservation.tenant.as_str()))
						.and_where(db::col("id").eq(Expr::value(reservation.id)))
						.and_where(db::col("job_id").eq(Expr::value(owner.job.id)))
						.and_where(db::col("owner_token").eq(Expr::value(owner.owner_token())))
						.and_where(db::col("digest").eq(reservation.digest.as_str()))
						.and_where(db::col("size").eq(reservation.size))
						.and_where(db::col("state").eq("uploaded"))
						.and_where(db::col("lease_until").gt(ownership::clock()))
						.build(PostgresQueryBuilder);
					if access
						.tx
						.as_mut()
						.execute(&sql, convert_values(values))
						.await?
						.rows_affected != 1
					{
						return Err(Error::Unavailable("Drive staging reservation lost".into()));
					}
					self.store
						.capabilities
						.consume_drive_staging_upload(
							access.tx.native_mut(),
							&reservation.tenant,
							reservation.id,
							&reservation.digest,
						)
						.await?;
				}
				if !digests.is_empty() {
					let mut insert = Query::insert();
					insert
						.into_table("drive_job_blobs")
						.columns(["id", "tenant", "job_id", "digest"]);
					for digest in digests {
						insert.values_panic::<_, reinhardt::query::Value>([
							Uuid::new_v4().into(),
							owner.job.tenant.clone().into(),
							owner.job.id.into(),
							(*digest).into(),
						]);
					}
					// A merge can produce a digest already owned by this job.
					insert.on_conflict(
						OnConflict::columns(["job_id", "digest"].map(Alias::new))
							.do_nothing()
							.to_owned(),
					);
					let (sql, values) = insert.build(PostgresQueryBuilder);
					access
						.tx
						.as_mut()
						.execute(&sql, convert_values(values))
						.await?;
				}
				Ok(())
			},
		)
		.await?
		.ok_or(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted,
		))
	}
}
