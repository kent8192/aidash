//! Immutable node-managed objects. User paths never become host filesystem paths.
pub(crate) mod transfer;

use crate::apps::execution::capabilities::services::core::{Runtime, contracts::FileEntry};
use crate::database::leased_settlement::{
	self, CommitOutcome, SettlementDeadline, SettlementError, SettlementPolicy,
};
use crate::{Error, Result, authorization::access::Access};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use reinhardt::query::{Alias, Expr, IntoValue as _, OnConflict, PostgresQueryBuilder, Query};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use uuid::Uuid;

// Cleanup retries must not consume the connection pool while a publication
// with many files still owns its object locks.
static UPLOAD_CLEANUP: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

/// Serialize verified publication and cross-Cell adoption with local collection.
/// Return the size already charged to this Cell, if present.
pub(crate) async fn lock_blob(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	digest: &str,
) -> Result<Option<i64>> {
	lock_blob_with_deadline(tx, tenant, digest, None, "capability_object_blob").await
}

async fn lock_blob_with_deadline(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	digest: &str,
	deadline: Option<&SettlementDeadline>,
	stage: &'static str,
) -> Result<Option<i64>> {
	use crate::database::lock_order::{self, LockKey, LockResource};
	use reinhardt::query::IntoIden;
	let lock = format!("core-blob:{tenant}:{digest}");
	let guard = match deadline {
		Some(deadline) => Some(deadline.begin_lock(stage, tx.as_mut()).await?),
		None => None,
	};
	let held = lock_order::advisory_xact(
		tx.as_mut(),
		LockResource::AdvisoryBlob,
		LockKey::Text(lock.clone()),
		vec![SimpleExpr::FunctionCall(
			"hashtextextended".into_iden(),
			vec![Expr::value(lock).into(), Expr::value(0_i64).into()],
		)],
	)
	.await;
	match guard {
		Some(guard) => {
			guard.settle(tx.as_mut(), held).await?;
		}
		None => {
			held?;
		}
	}
	let size = crate::database::native::query_scalar(
		&Query::select()
			.column("size")
			.from("core_blobs")
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("digest").eq(digest))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	Ok(size)
}

async fn insert_blob(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	hash: &str,
	size: i64,
) -> Result<()> {
	crate::database::native::query(
		&Query::insert()
			.into_table("core_blobs")
			.columns(["tenant", "digest", "size"])
			.values_panic([
				reinhardt::query::Value::from(tenant),
				hash.into(),
				size.into(),
			])
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	Ok(())
}

impl Runtime {
	/// Only a committed catalogue entry vouches for a pre-existing object.
	/// A stopped writer may have left an unregistered copy, so verify it
	/// without deleting or overwriting another publisher's bytes.
	async fn store_verified(
		&self,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
		size: u64,
		existing: Option<i64>,
		input: aidash_application::ports::blob_store::BlobReader,
	) -> Result<()> {
		use aidash_application::ports::blob_store::PutResult;
		let integrity = || Error::Conflict("OBJECT_INTEGRITY".into());
		if existing.is_some_and(|prior| prior != size as i64) {
			return Err(integrity());
		}
		let store = self.blob_store().await?;
		if existing.is_some() && store.exists(tenant, digest).await? {
			return Ok(());
		}
		if store.put_if_absent(tenant, digest, size, input).await? == PutResult::AlreadyPresent
			&& existing.is_none()
		{
			let mut reader = store
				.get(tenant, digest, None)
				.await?
				.ok_or_else(integrity)?;
			let mut hash = Sha256::new();
			let mut count = 0;
			let mut buf = vec![0; 64 * 1024];
			loop {
				let n = reader.read(&mut buf).await?;
				if n == 0 {
					break;
				}
				count += n as u64;
				if count > size {
					return Err(integrity());
				}
				hash.update(&buf[..n]);
			}
			if count != size || hash.finalize().as_slice() != digest.as_bytes() {
				return Err(integrity());
			}
		}
		Ok(())
	}
}

/// The caller holds core-blob through deletion. A different reservation
/// may already have finished its put without having published a row.
async fn other_writer(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	hash: &str,
	id: Uuid,
) -> Result<bool> {
	let owner: Option<Uuid> = crate::database::native::query_scalar(
		&Query::select()
			.column("id")
			.from("core_blob_uploads")
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("digest").eq(hash))
			.and_where(Expr::col("id").ne(Expr::value(id)))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	Ok(owner.is_some())
}

struct ObjectReservation<'a> {
	id: Uuid,
	area: Option<Uuid>,
	kind: &'a str,
	size: u64,
	grandfather_existing: bool,
	conversion_credit: i64,
}

pub(crate) struct PendingObject {
	runtime: Runtime,
	id: Uuid,
	area: Option<Uuid>,
	kind: String,
	size: u64,
	written: u64,
	file: Option<tokio::fs::File>,
	hash: Sha256,
	pool: crate::database::native::Pool,
	tenant: String,
	/// Skips the retained-capacity refusal for bytes the Tenant already held
	/// before they moved into the object store (legacy attachment backfill).
	grandfather_existing: bool,
	conversion_credit: i64,
}

impl Drop for PendingObject {
	fn drop(&mut self) {
		self.runtime
			.schedule_release(self.pool.clone(), self.tenant.clone(), self.id, None);
	}
}

impl PendingObject {
	pub(crate) async fn write_block(&mut self, bytes: &[u8]) -> Result<()> {
		self.written = self
			.written
			.checked_add(bytes.len() as u64)
			.ok_or(Error::Forbidden)?;
		if self.written > self.size {
			return Err(Error::Conflict("OBJECT_SIZE_CHANGED".into()));
		}
		self.file
			.as_mut()
			.expect("pending upload file")
			.write_all(bytes)
			.await?;
		self.hash.update(bytes);
		Ok(())
	}
	pub(crate) async fn finish(
		self,
		access: &mut Access,
		expected: Option<&str>,
	) -> Result<(Uuid, String)> {
		self.finish_in(access.tx.as_mut(), &access.identity.tenant, expected)
			.await
	}
	pub(crate) async fn finish_for(
		self,
		tx: &mut crate::database::native::Transaction,
		tenant: &str,
		expected: Option<&str>,
	) -> Result<(Uuid, String)> {
		self.finish_in(tx.as_mut(), tenant, expected).await
	}
	pub(crate) async fn finish_in(
		self,
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
		tenant: &str,
		expected: Option<&str>,
	) -> Result<(Uuid, String)> {
		self.require_tenant(tenant)?;
		self.seal(expected).await?.publish_in(tx, tenant).await
	}

	fn require_tenant(&self, tenant: &str) -> Result<()> {
		if tenant != self.tenant {
			return Err(Error::Forbidden);
		}
		Ok(())
	}

	/// Store the verified blob while the reservation still protects it from GC.
	pub(crate) async fn seal(mut self, expected: Option<&str>) -> Result<SealedObject> {
		let hash = format!("{:x}", std::mem::take(&mut self.hash).finalize());
		if self.written != self.size || expected.is_some_and(|expected| hash != expected) {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		self.file
			.as_mut()
			.expect("pending upload file")
			.sync_all()
			.await?;
		let tenant = self.tenant.clone();
		// Persist the proposed digest before exposing a blob so a later
		// maintenance pass can find a write whose DB transaction rolled back.
		let intent_dir = self.runtime.0.storage.join(".intents");
		let intent_path = intent_dir.join(self.id.to_string());
		let temporary = intent_dir.join(format!(".{}.new", self.id));
		let mut options = tokio::fs::OpenOptions::new();
		options.write(true).create_new(true);
		#[cfg(unix)]
		options.mode(0o600);
		let mut intent = options.open(&temporary).await?;
		intent
			.write_all(&serde_json::to_vec(
				&serde_json::json!({"id": self.id, "tenant": tenant, "digest": hash}),
			)?)
			.await?;
		intent.sync_all().await?;
		tokio::fs::rename(&temporary, &intent_path).await?;
		tokio::fs::File::open(&intent_dir).await?.sync_all().await?;
		let digest: aidash_domain::capabilities::Digest = hash
			.parse()
			.map_err(|_| Error::Invalid("invalid object digest".into()))?;
		// Establish the hold under the same lock as GC. An earlier delete
		// must have finished before the conditional put starts.
		let pool = &self.pool;
		let runtime = &self.runtime;
		let id = self.id;
		let grandfather_existing = self.grandfather_existing;
		let conversion_credit = self.conversion_credit;
		let existing = leased_settlement::retry_settlement(
			"capability_object_hold",
			transfer::SETTLE_POLICY,
			|deadline| {
				let tenant = &tenant;
				let hash = &hash;
				async move {
					if deadline.remaining_lock_timeout().is_none() {
						return Err(Error::SweepBusy("capability_object_hold"));
					}
					let mut tx = pool.begin(&TenancyScope::tenant(tenant)?).await?;
					let existing = lock_blob_with_deadline(
						&mut tx,
						tenant,
						hash,
						Some(&deadline),
						"capability_object_hold",
					)
					.await?;
					let changed = crate::database::native::query(
						&Query::update()
							.table("core_blob_uploads")
							.value("digest", hash.clone())
							.and_where(Expr::col("id").eq(Expr::value(id)))
							.and_where(Expr::col("tenant").eq(tenant.as_str()))
							.and_where(Expr::col("digest").is_null())
							.to_string(PostgresQueryBuilder),
					)
					.execute(&mut *tx)
					.await?
					.rows_affected();
					if changed != 1 {
						return Err(Error::Conflict("UPLOAD_RESERVATION_CHANGED".into()));
					}
					if !grandfather_existing {
						runtime
							.check_upload_quota_with_deadline(
								&mut tx,
								tenant,
								0,
								true,
								conversion_credit,
								Some(&deadline),
								"capability_object_hold",
							)
							.await?;
					}
					tx.commit().await?;
					Ok(existing)
				}
			},
		)
		.await
		.map_err(SettlementError::into_error)?;
		let mut file = self.file.take().expect("pending upload file");
		file.rewind().await?;
		let started = std::time::Instant::now();
		self.runtime
			.store_verified(&tenant, digest, self.size, existing, Box::pin(file))
			.await?;

		let transport = started.elapsed();
		let publication = std::time::Instant::now();
		let size = self.size;
		let locked = leased_settlement::retry_settlement(
			"capability_object_publish",
			transfer::SETTLE_POLICY,
			|deadline| {
				let tenant = &tenant;
				let hash = &hash;
				async move {
					if deadline.remaining_lock_timeout().is_none() {
						return Err(Error::SweepBusy("capability_object_publish"));
					}
					let mut tx = pool.begin(&TenancyScope::tenant(tenant)?).await?;
					let prior = lock_blob_with_deadline(
						&mut tx,
						tenant,
						hash,
						Some(&deadline),
						"capability_object_publish",
					)
					.await?;
					let locked = std::time::Instant::now();
					// The original caller owns core-object until publication. A lost
					// caller connection may already have allowed recovery to run.
					let held: Option<Uuid> = crate::database::native::query_scalar(
						&Query::select()
							.column("id")
							.from("core_blob_uploads")
							.and_where(Expr::col("id").eq(Expr::value(id)))
							.and_where(Expr::col("tenant").eq(tenant.as_str()))
							.and_where(Expr::col("digest").eq(hash.as_str()))
							.to_string(PostgresQueryBuilder),
					)
					.scalar_optional(&mut *tx)
					.await?;
					if held.is_none() {
						return Err(Error::Conflict("UPLOAD_RESERVATION_CHANGED".into()));
					}
					if prior.is_none() {
						lock_tenant_quota_executor_with_deadline(
							tx.as_mut(),
							tenant,
							Some(&deadline),
							"capability_object_publish",
						)
						.await?;
						runtime
							.adjust_quota_tx(
								&mut tx,
								tenant,
								size as i64,
								"used_bytes",
								grandfather_existing,
								conversion_credit,
							)
							.await?;
						insert_blob(&mut tx, tenant, hash, size as i64).await?;
					} else if prior != Some(size as i64) {
						return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
					}
					tx.commit().await?;
					Ok(locked)
				}
			},
		)
		.await
		.map_err(SettlementError::into_error)?;
		tracing::debug!(
			id = %self.id, ?transport, publication = ?publication.elapsed(),
			digest_held = ?locked.elapsed(), "object catalogue committed"
		);
		Ok(SealedObject { upload: self, hash })
	}
}

/// Owns the reservation until the logical object is recorded or the upload is dropped.
pub(crate) struct SealedObject {
	upload: PendingObject,
	hash: String,
}

impl SealedObject {
	pub(crate) fn digest(&self) -> &str {
		&self.hash
	}

	pub(crate) async fn publish(self, access: &mut Access) -> Result<(Uuid, String)> {
		self.publish_in(access.tx.as_mut(), &access.identity.tenant)
			.await
	}

	async fn publish_in(
		self,
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
		tenant: &str,
	) -> Result<(Uuid, String)> {
		let Self { upload, hash } = self;
		upload.require_tenant(tenant)?;
		// The transaction that began the upload retains its object lock
		// until this logical object's publication commits or rolls back.
		crate::database::native::query(
			&Query::insert()
				.into_table(Alias::new("core_objects"))
				.columns(["id", "tenant", "area_id", "kind", "digest", "size"].map(Alias::new))
				.values(vec![
					upload.id.into(),
					tenant.to_owned().into(),
					upload.area.into_value(),
					upload.kind.clone().into(),
					hash.clone().into(),
					(upload.size as i64).into(),
				])
				.map_err(Error::Invalid)?
				.to_string(PostgresQueryBuilder),
		)
		.execute(tx)
		.await?;
		Ok((upload.id, hash))
	}
}

/// Serialize changes to a Tenant's retained-byte accounting.
pub(crate) async fn lock_tenant_quota(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
) -> Result<()> {
	lock_tenant_quota_executor(&mut **tx, tenant).await
}

/// Serialize changes to a Tenant's retained-byte accounting on a generic
/// transaction executor (#1656).
pub(crate) async fn lock_tenant_quota_executor(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
) -> Result<()> {
	lock_tenant_quota_executor_with_deadline(tx, tenant, None, "capability_object_quota").await
}

async fn lock_tenant_quota_executor_with_deadline(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	tenant: &str,
	deadline: Option<&SettlementDeadline>,
	stage: &'static str,
) -> Result<()> {
	crate::database::native::query(
		&Query::insert()
			.into_table(Alias::new("core_quotas"))
			.columns([Alias::new("tenant")])
			.values(vec![tenant.into()])
			.map_err(Error::Invalid)?
			.on_conflict(
				OnConflict::column(Alias::new("tenant"))
					.do_nothing()
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await?;
	let mut quota_query = Query::select();
	quota_query
		.column(Alias::new("tenant"))
		.from(Alias::new("core_quotas"))
		.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)));
	let guard = match deadline {
		Some(deadline) => Some(deadline.begin_lock(stage, &mut *tx).await?),
		None => None,
	};
	let held = crate::database::lock_order::scalar_one::<String>(
		&mut *tx,
		crate::database::lock_order::LockResource::CoreQuotas,
		vec![crate::database::lock_order::LockKey::Text(
			tenant.to_owned(),
		)],
		crate::database::lock_order::LockMode::Update,
		None,
		quota_query,
	)
	.await;
	let _ = match guard {
		Some(guard) => guard.settle(&mut *tx, held).await?,
		None => held?,
	};
	Ok(())
}

pub fn digest(bytes: &[u8]) -> String {
	format!("{:x}", Sha256::digest(bytes))
}
pub fn validate_path(path: &str) -> Result<()> {
	aidash_domain::registry::rules::validate_path(path).map_err(Into::into)
}
/// A reservation held for its release, and the stored bytes no catalogue row owns.
struct LockedRelease {
	tx: crate::database::native::Transaction,
	orphan: Option<aidash_domain::capabilities::Digest>,
}

#[derive(Clone, Copy)]
enum Release<'a> {
	Expired,
	Abandoned(Option<&'a str>),
}

impl Runtime {
	fn schedule_release(
		&self,
		pool: crate::database::native::Pool,
		tenant: String,
		id: Uuid,
		digest: Option<String>,
	) {
		let runtime = self.clone();
		if let Ok(handle) = tokio::runtime::Handle::try_current() {
			handle.spawn(async move {
				for _ in 0..40 {
					let result = {
						let Ok(_permit) = UPLOAD_CLEANUP.acquire().await else {
							return;
						};
						runtime
							.release_upload_with_policy(
								&pool,
								&tenant,
								id,
								Release::Abandoned(digest.as_deref()),
								transfer::SETTLE_POLICY,
							)
							.await
					};
					match result {
						Ok(true) => return,
						Ok(false) => {
							tokio::time::sleep(std::time::Duration::from_millis(250)).await
						}
						Err(SettlementError::RetryExhausted { error, .. }) => {
							tracing::debug!(
								%id,
								%error,
								"upload reservation cleanup hit bounded contention; retrying"
							);
							tokio::time::sleep(std::time::Duration::from_millis(250)).await
						}
						Err(SettlementError::AmbiguousCommit { error, outcome, .. }) => {
							tracing::warn!(
								%id,
								commit_outcome = ?outcome,
								%error,
								"upload reservation cleanup halted on ambiguous commit"
							);
							return;
						}
						Err(SettlementError::NonRetryable { error, .. }) => {
							tracing::warn!(%id, %error, "upload reservation cleanup pending");
							return;
						}
					}
				}
				tracing::warn!(%id, "upload reservation cleanup retries exhausted");
			});
		}
	}
	async fn reserve_upload(
		&self,
		pool: &crate::database::native::Pool,
		tenant: &str,
		id: Uuid,
		size: i64,
		grandfather_existing: bool,
	) -> Result<()> {
		leased_settlement::retry_settlement(
			"capability_object_reserve",
			transfer::SETTLE_POLICY,
			|deadline| async move {
				if deadline.remaining_lock_timeout().is_none() {
					return Err(Error::SweepBusy("capability_object_reserve"));
				}
				let mut tx = pool.begin(&TenancyScope::tenant(tenant)?).await?;
				let lock = format!("core-upload-quota:{tenant}");
				let guard = deadline
					.begin_lock("capability_object_reserve", tx.as_mut())
					.await?;
				let held = crate::database::lock_order::advisory_xact(
					tx.as_mut(),
					crate::database::lock_order::LockResource::AdvisoryUploadQuota,
					crate::database::lock_order::LockKey::Text(lock.clone()),
					vec![SimpleExpr::FunctionCall(
						reinhardt::query::IntoIden::into_iden("hashtextextended"),
						vec![Expr::value(lock).into(), Expr::value(0_i64).into()],
					)],
				)
				.await;
				guard.settle(tx.as_mut(), held).await?;
				// Bound temporary spool usage before its digest is known. Once hashed,
				// check retained capacity with deduplication before remote upload.
				if !grandfather_existing {
					self.check_upload_quota_with_deadline(
						&mut tx,
						tenant,
						size,
						false,
						0,
						Some(&deadline),
						"capability_object_reserve",
					)
					.await?;
				}
				crate::database::native::query(
					&Query::insert()
						.into_table(Alias::new("core_blob_uploads"))
						.columns(["id", "tenant", "size"].map(Alias::new))
						.values(vec![id.into(), tenant.into(), size.into()])
						.map_err(Error::Invalid)?
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut *tx)
				.await?;
				tx.commit().await?;
				Ok(())
			},
		)
		.await
		.map_err(SettlementError::into_error)
	}

	async fn check_upload_quota(
		&self,
		tx: &mut crate::database::native::Transaction,
		tenant: &str,
		additional: i64,
		include_used: bool,
		conversion_credit: i64,
	) -> Result<()> {
		self.check_upload_quota_with_deadline(
			tx,
			tenant,
			additional,
			include_used,
			conversion_credit,
			None,
			"capability_object_quota",
		)
		.await
	}

	#[allow(clippy::too_many_arguments)]
	async fn check_upload_quota_with_deadline(
		&self,
		tx: &mut crate::database::native::Transaction,
		tenant: &str,
		additional: i64,
		include_used: bool,
		conversion_credit: i64,
		deadline: Option<&SettlementDeadline>,
		stage: &'static str,
	) -> Result<()> {
		// Serialize the capacity check with commits that charge retained bytes.
		// The lock is released with this short reservation transaction, before
		// any bytes are sent to the object store.
		if deadline.is_some() {
			lock_tenant_quota_executor_with_deadline(tx.as_mut(), tenant, deadline, stage).await?;
		}
		self.adjust_quota_tx(tx, tenant, 0, "used_bytes", false, 0)
			.await?;
		let (used, reserved): (i64, i64) = crate::database::native::query_as(
			&Query::select()
				.columns([Alias::new("used_bytes"), Alias::new("reserved_bytes")])
				.from(Alias::new("core_quotas"))
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["used_bytes", "reserved_bytes"])
		.fetch_one(&mut **tx)
		.await?;
		if conversion_credit < 0 || conversion_credit > reserved {
			return Err(Error::Conflict("TRANSFER_RESERVATION_CHANGED".into()));
		}
		let reservations: Vec<(Option<String>, i64)> = crate::database::native::query_as(
			&Query::select()
				.columns([Alias::new("digest"), Alias::new("size")])
				.from(Alias::new("core_blob_uploads"))
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
				// Assemblies replace their own parts. Their net cost is checked
				// under the quota lock at publication.
				.and_where(Expr::col("assembling").is_null().or(Expr::col("assembling").eq(false)))
				.and_where(Expr::col("lease_until").is_null().or(transfer::active()))
				// Once a blob is charged it must not also consume a pending
				// reservation while the publication transaction finishes.
				.and_where(Expr::not_exists(
					Query::select()
						.expr(Expr::value(1))
						.from(Alias::new("core_blobs"))
						.and_where(Expr::col((Alias::new("core_blobs"), Alias::new("tenant")))
							.equals((Alias::new("core_blob_uploads"), Alias::new("tenant"))))
						.and_where(Expr::col((Alias::new("core_blobs"), Alias::new("digest")))
							.equals((Alias::new("core_blob_uploads"), Alias::new("digest"))))
						.to_owned(),
				))
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["digest", "size"])
		.fetch_all(&mut **tx)
		.await?;
		let committed = if include_used {
			used.checked_add(reserved - conversion_credit)
				.ok_or_else(|| Error::Conflict(STORAGE_OVERFLOW.into()))?
		} else {
			0
		};
		let mut total = additional
			.checked_add(committed)
			.ok_or_else(|| Error::Conflict(STORAGE_OVERFLOW.into()))?;
		let mut digests = std::collections::HashMap::new();
		for (digest, size) in reservations {
			// Retained storage charges identical content once. Before hashing,
			// each reservation still counts independently against spool capacity.
			if include_used
				&& let Some(digest) = digest
				&& let Some(previous) = digests.insert(digest, size)
			{
				if previous != size {
					return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
				}
				continue;
			}
			total = total
				.checked_add(size)
				.ok_or_else(|| Error::Conflict(STORAGE_OVERFLOW.into()))?;
		}
		if let Some(limit) = retained_limit(tx, tenant).await?
			&& total > limit
		{
			return Err(Error::Conflict(aidash_domain::capacity::storage_quota(
				total as u64,
				limit as u64,
			)));
		}
		Ok(())
	}

	async fn release_upload(
		&self,
		pool: &crate::database::native::Pool,
		tenant: &str,
		id: Uuid,
		release: Release<'_>,
	) -> Result<bool> {
		self.release_upload_with_policy(pool, tenant, id, release, transfer::SETTLE_POLICY)
			.await
			.map_err(SettlementError::into_error)
	}

	async fn release_upload_with_policy(
		&self,
		pool: &crate::database::native::Pool,
		tenant: &str,
		id: Uuid,
		release: Release<'_>,
		policy: SettlementPolicy,
	) -> std::result::Result<bool, SettlementError> {
		let locked =
			leased_settlement::retry_settlement("capability_object_release", policy, |deadline| {
				self.lock_release(pool, tenant, id, release, deadline)
			})
			.await?;
		let Some(locked) = locked else {
			return Ok(false);
		};
		// The locks keep publication and collection away while the store deletes, so
		// the transaction stays open, but the delete is no part of the database retry:
		// it takes as long as the store needs and a refused write never repeats it.
		// A failure from here on leaves the reservation for the next release.
		self.finish_release(locked, tenant, id)
			.await
			.map_err(
				|error| match leased_settlement::classify_commit_outcome(&error) {
					outcome @ CommitOutcome::ConfirmedRollback => SettlementError::RetryExhausted {
						error,
						outcome,
						attempts: 1,
					},
					outcome @ (CommitOutcome::UnknownLostReply
					| CommitOutcome::RollbackUnconfirmed) => SettlementError::AmbiguousCommit {
						error,
						outcome,
						attempts: 1,
					},
					CommitOutcome::Failed => SettlementError::NonRetryable { error, attempts: 1 },
				},
			)?;
		Ok(true)
	}

	/// Hold the reservation and its blob against publication and collection.
	/// `None` means another owner has them, or nothing is left to release.
	async fn lock_release(
		&self,
		pool: &crate::database::native::Pool,
		tenant: &str,
		id: Uuid,
		release: Release<'_>,
		deadline: SettlementDeadline,
	) -> Result<Option<LockedRelease>> {
		if deadline.remaining_lock_timeout().is_none() {
			return Err(Error::SweepBusy("capability_object_release"));
		}
		let mut tx = pool.begin(&TenancyScope::tenant(tenant)?).await?;
		let lock = format!("core-object:{id}");
		let guard = deadline
			.begin_lock("capability_object_release", tx.as_mut())
			.await?;
		let held = crate::database::lock_order::try_advisory_xact(
			tx.as_mut(),
			crate::database::lock_order::LockResource::AdvisoryCapabilityObject,
			crate::database::lock_order::LockKey::Text(lock.clone()),
			vec![SimpleExpr::FunctionCall(
				reinhardt::query::IntoIden::into_iden("hashtextextended"),
				vec![Expr::value(lock).into(), Expr::value(0_i64).into()],
			)],
		)
		.await;
		let acquired = guard.settle(tx.as_mut(), held).await?;
		if !acquired {
			return Ok(None);
		}
		let mut reservation = Query::select();
		reservation
			.column("digest")
			.from("core_blob_uploads")
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("tenant").eq(tenant));
		let behavior = if matches!(release, Release::Expired) {
			// Recheck on the locked version so renewal and adoption fence
			// stale sweep candidates. Do not block a concurrent publisher.
			reservation.and_where(transfer::expired());
			Some(crate::database::lock_order::NonBlocking::SkipLocked)
		} else {
			None
		};
		let guard = deadline
			.begin_lock("capability_object_release", tx.as_mut())
			.await?;
		let held = crate::database::lock_order::scalar_optional::<Option<String>>(
			tx.as_mut(),
			crate::database::lock_order::LockResource::CoreBlobUploads,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::Update,
			behavior,
			reservation,
		)
		.await;
		let digest: Option<Option<String>> = guard.settle(tx.as_mut(), held).await?;
		let hash = match (digest, release) {
			(None, Release::Expired) => return Ok(None),
			// A store may finish a put after the expiry sweep. Reconcile that
			// digest once more, still under the normal publication lock and
			// only if no later reservation or committed catalogue row owns it.
			(None, Release::Abandoned(late)) => late.map(str::to_owned),
			(Some(hash), _) => hash,
		};
		let mut orphan = None;
		if let Some(hash) = hash {
			let lock = format!("core-blob:{tenant}:{hash}");
			let guard = deadline
				.begin_lock("capability_object_release", tx.as_mut())
				.await?;
			let held = crate::database::lock_order::try_advisory_xact(
				tx.as_mut(),
				crate::database::lock_order::LockResource::AdvisoryBlob,
				crate::database::lock_order::LockKey::Text(lock.clone()),
				vec![SimpleExpr::FunctionCall(
					reinhardt::query::IntoIden::into_iden("hashtextextended"),
					vec![Expr::value(lock).into(), Expr::value(0_i64).into()],
				)],
			)
			.await;
			let acquired = guard.settle(tx.as_mut(), held).await?;
			if !acquired {
				return Ok(None);
			}
			let committed: Option<String> = crate::database::native::query_scalar(
				&Query::select()
					.column(Alias::new("digest"))
					.from(Alias::new("core_blobs"))
					.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
					.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(&hash)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut *tx)
			.await?;
			if committed.is_none() && !other_writer(&mut tx, tenant, &hash, id).await? {
				orphan = Some(
					hash.parse()
						.map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?,
				);
			}
		}
		leased_settlement::detach(tx.as_mut()).await?;
		Ok(Some(LockedRelease { tx, orphan }))
	}

	async fn finish_release(&self, locked: LockedRelease, tenant: &str, id: Uuid) -> Result<()> {
		let LockedRelease { mut tx, orphan } = locked;
		if let Some(digest) = orphan {
			self.blob_store().await?.delete(tenant, digest).await?;
		}
		crate::database::native::query(
			&Query::delete()
				.from_table(Alias::new("core_blob_uploads"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await?;
		if let Err(error) = tx.commit().await {
			let outcome = leased_settlement::classify_commit_outcome(&error);
			if matches!(
				outcome,
				CommitOutcome::UnknownLostReply | CommitOutcome::RollbackUnconfirmed
			) {
				tracing::warn!(
					%id,
					commit_outcome = ?outcome,
					%error,
					"upload reservation release commit outcome ambiguous"
				);
			}
			return Err(error);
		}
		for path in [
			self.object_path(id),
			self.0.storage.join(".intents").join(id.to_string()),
			self.0.storage.join(".intents").join(format!(".{id}.new")),
		] {
			match tokio::fs::remove_file(path).await {
				Ok(()) => {}
				Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
				Err(error) => return Err(error.into()),
			}
		}
		Ok(())
	}
	/// Remove durable local upload intents and spools for a deleted Tenant.
	pub(crate) async fn purge_tenant_intents(
		&self,
		pool: &crate::database::native::Pool,
		tenant: &str,
	) -> Result<()> {
		// A detached transfer has no local intent file. The purge job
		// retries this step after the active writer exits or its lease lapses.
		let transferring = crate::database::native::query_scalar::<Uuid>(
			&Query::select()
				.column("id")
				.from("core_blob_uploads")
				.and_where(Expr::col("tenant").eq(tenant))
				.and_where(transfer::active())
				.limit(1)
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(pool.in_scope(&MAINTENANCE))
		.await?;
		if transferring.is_some() {
			return Err(transfer::busy());
		}
		async fn belongs_to(
			path: &std::path::Path,
			tenant: &str,
			id: Uuid,
		) -> Result<Option<bool>> {
			let mut options = tokio::fs::OpenOptions::new();
			options.read(true);
			#[cfg(unix)]
			options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
			let file = match options.open(path).await {
				Ok(file) => file,
				Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
				Err(error) => return Err(error.into()),
			};
			let metadata = file.metadata().await?;
			if !metadata.is_file() || metadata.len() > 8192 {
				return Ok(None);
			}
			let mut bytes = Vec::new();
			file.take(8193).read_to_end(&mut bytes).await?;
			let Ok(intent) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
				return Ok(None);
			};
			if intent["tenant"].as_str().is_none() || intent["id"] != id.to_string() {
				return Ok(None);
			}
			Ok(Some(intent["tenant"] == tenant))
		}
		let mut entries = match tokio::fs::read_dir(self.0.storage.join(".intents")).await {
			Ok(entries) => entries,
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
			Err(error) => return Err(error.into()),
		};
		while let Some(entry) = entries.next_entry().await? {
			let name = entry.file_name();
			let Some(name) = name.to_str() else { continue };
			let id = name
				.strip_prefix('.')
				.and_then(|s| s.strip_suffix(".new"))
				.unwrap_or(name);
			let Ok(id) = Uuid::parse_str(id) else {
				continue;
			};
			// Do not wait for unrelated Tenants' in-flight uploads.
			if belongs_to(&entry.path(), tenant, id).await? == Some(false) {
				continue;
			}
			let mut tx = pool.begin(&MAINTENANCE).await?;
			let lock = format!("core-object:{id}");
			crate::database::lock_order::advisory_xact(
				tx.as_mut(),
				crate::database::lock_order::LockResource::AdvisoryCapabilityObject,
				crate::database::lock_order::LockKey::Text(lock.clone()),
				vec![SimpleExpr::FunctionCall(
					reinhardt::query::IntoIden::into_iden("hashtextextended"),
					vec![Expr::value(lock).into(), Expr::value(0_i64).into()],
				)],
			)
			.await?;
			// Re-read after locking because the writer may have replaced the intent.
			if belongs_to(&entry.path(), tenant, id).await? != Some(true) {
				continue;
			}
			for path in [self.object_path(id), entry.path()] {
				match tokio::fs::remove_file(path).await {
					Ok(()) => {}
					Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
					Err(error) => return Err(error.into()),
				}
			}
			tx.commit().await?;
		}
		Ok(())
	}
	/// Reconcile crash/rollback debris without impersonating a user. A writer
	/// holds the same object lock until its database transaction commits. Once
	/// acquired, absence of the object row proves these bytes have no owner.
	pub(crate) async fn reconcile_orphan_batch(
		&self,
		pool: &crate::database::native::Pool,
		cursor: &mut Option<tokio::fs::ReadDir>,
	) -> Result<()> {
		let intents = self.0.storage.join(".intents");
		if cursor.is_none() {
			*cursor = match tokio::fs::read_dir(&intents).await {
				Ok(entries) => Some(entries),
				Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
				Err(e) => return Err(e.into()),
			};
		}
		for _ in 0..32 {
			let Some(entry) = cursor.as_mut().unwrap().next_entry().await? else {
				*cursor = None;
				break;
			};
			let name = entry.file_name();
			let Some(name) = name.to_str() else {
				continue;
			};
			let temporary_name = name.strip_prefix('.').and_then(|s| s.strip_suffix(".new"));
			let temporary = temporary_name.is_some();
			let id = Uuid::parse_str(temporary_name.unwrap_or(name));
			let Ok(id) = id else {
				continue;
			};
			let mut tx = pool.begin(&MAINTENANCE).await?;
			let lock = format!("core-object:{id}");
			let acquired = crate::database::lock_order::try_advisory_xact(
				tx.as_mut(),
				crate::database::lock_order::LockResource::AdvisoryCapabilityObject,
				crate::database::lock_order::LockKey::Text(lock.clone()),
				vec![SimpleExpr::FunctionCall(
					reinhardt::query::IntoIden::into_iden("hashtextextended"),
					vec![Expr::value(lock).into(), Expr::value(0_i64).into()],
				)],
			)
			.await?;
			if !acquired {
				continue;
			}
			if temporary {
				match tokio::fs::remove_file(entry.path()).await {
					Ok(()) => {}
					Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
					Err(e) => return Err(e.into()),
				}
				tx.commit().await?;
				continue;
			}
			let mut options = tokio::fs::OpenOptions::new();
			options.read(true);
			#[cfg(unix)]
			options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
			let file = match options.open(entry.path()).await {
				Ok(file) => file,
				Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
				Err(e) => return Err(e.into()),
			};
			let metadata = file.metadata().await?;
			if !metadata.is_file() || metadata.len() > 8192 {
				return Err(Error::Conflict("unsafe object ownership intent".into()));
			}
			let mut bytes = vec![];
			file.take(8193).read_to_end(&mut bytes).await?;
			let intent: serde_json::Value = match serde_json::from_slice(&bytes) {
				Ok(intent) => intent,
				Err(error) => {
					tracing::warn!(%id, %error, "skipping malformed object ownership intent");
					continue;
				}
			};
			if intent["id"] != id.to_string() || intent["tenant"].as_str().is_none_or(str::is_empty)
			{
				tracing::warn!(%id, "skipping invalid object ownership intent");
				continue;
			}
			if let Some(hash) = intent["digest"].as_str() {
				let digest = hash
					.parse()
					.map_err(|_| Error::Conflict("invalid object ownership intent".into()))?;
				let tenant = intent["tenant"].as_str().ok_or(Error::Forbidden)?;
				let lock = format!("core-blob:{tenant}:{hash}");
				let acquired = crate::database::lock_order::try_advisory_xact(
					tx.as_mut(),
					crate::database::lock_order::LockResource::AdvisoryBlob,
					crate::database::lock_order::LockKey::Text(lock.clone()),
					vec![SimpleExpr::FunctionCall(
						reinhardt::query::IntoIden::into_iden("hashtextextended"),
						vec![Expr::value(lock).into(), Expr::value(0_i64).into()],
					)],
				)
				.await?;
				if !acquired {
					continue;
				}
				let exists: Option<String> = crate::database::native::query_scalar(
					&Query::select()
						.column(Alias::new("digest"))
						.from(Alias::new("core_blobs"))
						.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
						.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(hash)))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut *tx)
				.await?;
				if exists.is_none() && !other_writer(&mut tx, tenant, hash, id).await? {
					self.blob_store().await?.delete(tenant, digest).await?;
				}
			}
			crate::database::native::query(
				&Query::delete()
					.from_table(Alias::new("core_blob_uploads"))
					.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *tx)
			.await?;
			tx.commit().await?;
			match tokio::fs::remove_file(self.object_path(id)).await {
				Ok(()) => {}
				Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
				Err(e) => return Err(e.into()),
			}

			match tokio::fs::remove_file(entry.path()).await {
				Ok(()) => {}
				Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
				Err(e) => return Err(e.into()),
			}
		}
		Ok(())
	}
	fn object_path(&self, id: Uuid) -> PathBuf {
		self.0.storage.join(id.simple().to_string())
	}
	/// Names an already stored, verified blob as a new object, without writing
	/// its bytes again. The caller's transaction must hold another row naming
	/// `digest` (an assembled upload), so collection cannot remove the blob
	/// before this object commits.
	pub(crate) async fn adopt_blob(
		&self,
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
		tenant: &str,
		kind: &str,
		digest: &str,
		size: u64,
	) -> Result<Uuid> {
		let id = Uuid::new_v4();
		crate::database::native::query(
			&Query::insert()
				.into_table(Alias::new("core_objects"))
				.columns(["id", "tenant", "area_id", "kind", "digest", "size"].map(Alias::new))
				.values(vec![
					id.into(),
					tenant.to_owned().into(),
					Option::<Uuid>::None.into_value(),
					kind.to_owned().into(),
					digest.to_owned().into(),
					i64::try_from(size)
						.map_err(|_| Error::Invalid("OBJECT_LIMIT".into()))?
						.into(),
				])
				.map_err(Error::Invalid)?
				.to_string(PostgresQueryBuilder),
		)
		.execute(tx)
		.await?;
		Ok(id)
	}
	pub(crate) async fn put(
		&self,
		access: &mut Access,
		area: Option<Uuid>,
		kind: &str,
		bytes: &[u8],
	) -> Result<(Uuid, String)> {
		let mut object = self
			.begin_object(access, area, kind, bytes.len() as u64)
			.await?;
		object.write_block(bytes).await?;
		object.finish(access, None).await
	}
	pub(crate) async fn begin_object(
		&self,
		access: &mut Access,
		area: Option<Uuid>,
		kind: &str,
		size: u64,
	) -> Result<PendingObject> {
		self.begin_object_converting(access, area, kind, size, 0)
			.await
	}
	/// The credit is owned by a serialized inbound transfer and will be
	/// released in the caller's publication transaction.
	pub(crate) async fn begin_object_converting(
		&self,
		access: &mut Access,
		area: Option<Uuid>,
		kind: &str,
		size: u64,
		conversion_credit: i64,
	) -> Result<PendingObject> {
		tokio::fs::create_dir_all(&self.0.storage).await?;
		if tokio::fs::symlink_metadata(&self.0.storage)
			.await?
			.file_type()
			.is_symlink()
		{
			return Err(Error::Invalid(
				"object storage must not be a symlink".into(),
			));
		}
		if !access.core_gc_complete {
			self.reconcile_orphans(access).await?;
			access.core_gc_complete = true;
		}
		let tenant = access.identity.tenant.clone();
		self.begin_object_with_quota(
			&mut access.tx,
			&tenant,
			ObjectReservation {
				id: Uuid::new_v4(),
				area,
				kind,
				size,
				grandfather_existing: false,
				conversion_credit,
			},
		)
		.await
	}
	pub(crate) async fn begin_object_for(
		&self,
		tx: &mut crate::database::native::Transaction,
		tenant: &str,
		area: Option<Uuid>,
		kind: &str,
		size: u64,
		grandfather_existing: bool,
	) -> Result<PendingObject> {
		self.begin_object_with_quota(
			tx,
			tenant,
			ObjectReservation {
				id: Uuid::new_v4(),
				area,
				kind,
				size,
				grandfather_existing,
				conversion_credit: 0,
			},
		)
		.await
	}
	/// Exact retained-operation receipt owner only; this does not admit execution.
	pub(crate) async fn begin_object_in(
		&self,
		tx: &mut crate::database::native::Transaction,
		tenant: &str,
		id: Uuid,
		area: Option<Uuid>,
		kind: &str,
		size: u64,
	) -> Result<PendingObject> {
		self.begin_object_with_quota(
			tx,
			tenant,
			ObjectReservation {
				id,
				area,
				kind,
				size,
				grandfather_existing: false,
				conversion_credit: 0,
			},
		)
		.await
	}
	async fn prepare_storage(&self) -> Result<()> {
		tokio::fs::create_dir_all(&self.0.storage).await?;
		if tokio::fs::symlink_metadata(&self.0.storage)
			.await?
			.file_type()
			.is_symlink()
		{
			return Err(Error::Invalid(
				"object storage must not be a symlink".into(),
			));
		}
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt;
			tokio::fs::set_permissions(&self.0.storage, std::fs::Permissions::from_mode(0o700))
				.await?;
		}
		Ok(())
	}

	async fn begin_object_with_quota(
		&self,
		tx: &mut crate::database::native::Transaction,
		tenant: &str,
		reservation: ObjectReservation<'_>,
	) -> Result<PendingObject> {
		let ObjectReservation {
			id,
			area,
			kind,
			size,
			grandfather_existing,
			conversion_credit,
		} = reservation;
		let size = i64::try_from(size).map_err(|_| Error::Invalid("OBJECT_LIMIT".into()))?;
		let pool = tx.pool().clone();
		let tenant = tenant.to_owned();
		self.prepare_storage().await?;
		// Ownership survives a database rollback or process crash. The advisory
		// lock keeps a collector from mistaking an uncommitted object for an orphan.
		let lock = format!("core-object:{id}");
		crate::database::lock_order::advisory_xact(
			tx.as_mut(),
			crate::database::lock_order::LockResource::AdvisoryCapabilityObject,
			crate::database::lock_order::LockKey::Text(lock.clone()),
			vec![SimpleExpr::FunctionCall(
				reinhardt::query::IntoIden::into_iden("hashtextextended"),
				vec![Expr::value(lock).into(), Expr::value(0_i64).into()],
			)],
		)
		.await?;
		// Refuse before anything is written for this object. Moving bytes a
		// Tenant already has into the store is never refused.
		if !grandfather_existing {
			self.check_object_volume(size)?;
		}
		let intents = self.0.storage.join(".intents");
		tokio::fs::create_dir_all(&intents).await?;
		let mut intent_options = tokio::fs::OpenOptions::new();
		intent_options.write(true).create_new(true);
		#[cfg(unix)]
		intent_options.mode(0o600);
		let temporary = intents.join(format!(".{id}.new"));
		let final_path = intents.join(id.to_string());
		// The object advisory lock serializes writers of this id. Preserve an
		// existing intent instead of replacing its recovery evidence.
		match tokio::fs::symlink_metadata(&final_path).await {
			Ok(_) => return Err(Error::Conflict("OBJECT_INTENT_EXISTS".into())),
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
			Err(error) => return Err(error.into()),
		}
		let mut intent = intent_options.open(&temporary).await?;
		intent
			.write_all(&serde_json::to_vec(
				&serde_json::json!({"id":id,"tenant":tenant,"area_id":area,"kind":kind,"size":size}),
			)?)
			.await?;
		intent.sync_all().await?;
		tokio::fs::rename(&temporary, &final_path).await?;
		tokio::fs::File::open(&intents).await?.sync_all().await?;
		self.reserve_upload(&pool, &tenant, id, size, grandfather_existing)
			.await?;
		let mut options = tokio::fs::OpenOptions::new();
		options.read(true).write(true).create_new(true);
		#[cfg(unix)]
		options.mode(0o600);
		let file = match options.open(self.object_path(id)).await {
			Ok(file) => file,
			Err(error) => {
				self.schedule_release(pool.clone(), tenant.clone(), id, None);
				return Err(error.into());
			}
		};
		Ok(PendingObject {
			runtime: self.clone(),
			id,
			area,
			kind: kind.into(),
			size: size as u64,
			written: 0,
			file: Some(file),
			hash: Sha256::new(),
			pool,
			tenant,
			grandfather_existing,
			conversion_credit,
		})
	}

	async fn reconcile_orphans(&self, access: &mut Access) -> Result<()> {
		let intents = self.0.storage.join(".intents");
		let mut entries = match tokio::fs::read_dir(&intents).await {
			Ok(entries) => entries,
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
			Err(error) => return Err(error.into()),
		};
		let known: Vec<Uuid> = {
			let query_bind_1 = &access.identity.tenant;
			crate::database::native::query_scalar(
				&Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("core_objects"))
					.and_where(
						reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("tenant"))).eq(
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_1.to_owned()).into()],
							),
						),
					)
					.to_string(PostgresQueryBuilder),
			)
			.scalar_all(&mut **access.tx)
			.await?
		};
		let known = known.into_iter().collect::<std::collections::HashSet<_>>();
		while let Some(entry) = entries.next_entry().await? {
			let Some(id) = entry
				.file_name()
				.to_str()
				.and_then(|name| Uuid::parse_str(name).ok())
			else {
				continue;
			};
			if known.contains(&id) {
				continue;
			}
			if !entry.file_type().await?.is_file() {
				return Err(Error::Conflict("unsafe object ownership intent".into()));
			}
			let metadata: serde_json::Value =
				match serde_json::from_slice(&tokio::fs::read(entry.path()).await?) {
					Ok(metadata) => metadata,
					Err(error) => {
						tracing::warn!(%id, %error, "skipping malformed object ownership intent");
						continue;
					}
				};
			if metadata["tenant"] != access.identity.tenant {
				continue;
			}
			// Digest-bearing intents also name a possibly orphaned cloud blob;
			// only the maintenance pass removes them under the digest lock.
			if metadata["digest"].is_string() {
				continue;
			}
			let lock = format!("core-object:{id}");
			let acquired = crate::database::lock_order::try_advisory_xact(
				access.tx.as_mut(),
				crate::database::lock_order::LockResource::AdvisoryCapabilityObject,
				crate::database::lock_order::LockKey::Text(lock.clone()),
				vec![SimpleExpr::FunctionCall(
					reinhardt::query::IntoIden::into_iden("hashtextextended"),
					vec![Expr::value(lock).into(), Expr::value(0_i64).into()],
				)],
			)
			.await?;
			if !acquired {
				continue;
			}
			let exists: Option<Uuid> = {
				let query_bind_1 = id;
				crate::database::native::query_scalar(
					&Query::select()
						.column(Alias::new("id"))
						.from(Alias::new("core_objects"))
						.and_where(
							reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
								SimpleExpr::CustomWithExpr(
									"(?)".to_owned(),
									vec![Expr::value(query_bind_1.to_owned()).into()],
								),
							),
						)
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(&mut **access.tx)
				.await?
			};
			if exists.is_some() {
				continue;
			}
			let reservation: Option<Uuid> = crate::database::native::query_scalar(
				&Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("core_blob_uploads"))
					.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut **access.tx)
			.await?;
			if reservation.is_some() {
				continue;
			}
			match tokio::fs::remove_file(self.object_path(id)).await {
				Ok(()) => {}
				Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
				Err(error) => return Err(error.into()),
			}
			tokio::fs::remove_file(entry.path()).await?;
		}
		Ok(())
	}
	pub(crate) async fn validate_object(
		&self,
		access: &mut Access,
		entry: &FileEntry,
	) -> Result<()> {
		let metadata: Option<(String, i64)> = {
			let query_bind_1 = entry.file_id;
			let query_bind_2 = &access.identity.tenant;
			crate::database::native::query_as(
				&Query::select()
					.columns([Alias::new("digest"), Alias::new("size")])
					.from(Alias::new("core_objects"))
					.and_where(
						reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_1.to_owned()).into()],
							),
						),
					)
					.and_where(
						reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("tenant"))).eq(
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_2.to_owned()).into()],
							),
						),
					)
					.to_string(PostgresQueryBuilder),
			)
			.columns(&["digest", "size"])
			.fetch_optional(&mut **access.tx)
			.await?
		};
		if metadata != Some((entry.digest.clone(), entry.size as i64)) {
			return Err(Error::NotFound("file unavailable".into()));
		}
		Ok(())
	}
	async fn open_object(
		&self,
		access: &mut Access,
		entry: &FileEntry,
	) -> Result<aidash_application::ports::blob_store::BlobReader> {
		self.validate_object(access, entry).await?;
		let digest = entry
			.digest
			.parse()
			.map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
		self.blob_store()
			.await?
			.get(&access.identity.tenant, digest, None)
			.await?
			.ok_or_else(|| Error::NotFound("file unavailable".into()))
	}
	pub(crate) async fn read(&self, access: &mut Access, entry: &FileEntry) -> Result<Vec<u8>> {
		let file = self.open_object(access, entry).await?;
		let mut bytes = Vec::new();
		file.take(entry.size + 1).read_to_end(&mut bytes).await?;
		if bytes.len() as u64 != entry.size {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		Ok(bytes)
	}
	/// Transfer chunks are provisional until the receiving side verifies the
	/// complete size and digest; they must never be disclosed as verified text.
	pub(crate) async fn read_chunk(
		&self,
		access: &mut Access,
		entry: &FileEntry,
		offset: u64,
	) -> Result<Vec<u8>> {
		self.read_range(access, entry, offset, 4 << 20).await
	}

	pub(crate) async fn read_range(
		&self,
		access: &mut Access,
		entry: &FileEntry,
		offset: u64,
		limit: u64,
	) -> Result<Vec<u8>> {
		if offset > entry.size {
			return Err(Error::Invalid("INVALID_READ_RANGE".into()));
		}
		// Validate the logical reference before opening a range from the store.
		self.validate_object(access, entry).await?;
		if offset == entry.size {
			return Ok(Vec::new());
		}
		let digest = entry
			.digest
			.parse()
			.map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
		let end = offset.saturating_add(limit).min(entry.size);
		let mut reader = self
			.blob_store()
			.await?
			.get(&access.identity.tenant, digest, Some(offset..end))
			.await?
			.ok_or_else(|| Error::NotFound("file unavailable".into()))?;
		let mut bytes = Vec::new();
		reader.read_to_end(&mut bytes).await?;
		if bytes.len() as u64 != end - offset {
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		Ok(bytes)
	}
}

/// The total and available bytes of the volume `path` lives on.
#[cfg(unix)]
#[allow(
	clippy::useless_conversion,
	reason = "statvfs field widths differ by platform: u64 on Linux, u32 on macOS"
)]
fn volume(path: &std::path::Path) -> std::io::Result<(u64, u64)> {
	use std::os::unix::ffi::OsStrExt as _;
	let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
	// SAFETY: `statvfs` is plain data, and the call only writes into it.
	let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
	// SAFETY: `path` is NUL-terminated and outlives the call; `stat` is writable.
	if unsafe { libc::statvfs(path.as_ptr(), &mut stat) } != 0 {
		return Err(std::io::Error::last_os_error());
	}
	// `u64::from` widens on every platform: the field types differ (u32 on macOS).
	let block = u64::from(stat.f_frsize);
	Ok((
		u64::from(stat.f_blocks).saturating_mul(block),
		u64::from(stat.f_bavail).saturating_mul(block),
	))
}

impl Runtime {
	/// Refuse a Local object write that would fill the store's own volume past
	/// the Deployment's percentage (#1168 decision 3). It is measured on the
	/// volume the store lives on, not on a shared host disk.
	pub(crate) fn check_object_volume(&self, additional: i64) -> Result<()> {
		use crate::apps::execution::capabilities::serializers::core::BlobStorage;
		let Some(capacity) = self.2 else {
			return Ok(());
		};
		if !matches!(self.0.blob_storage, BlobStorage::Local) {
			return Ok(());
		}
		#[cfg(unix)]
		{
			let percent = capacity.object_storage_full_percent;
			let additional = u64::try_from(additional).unwrap_or(0);
			let (total, available) = volume(&self.0.storage)?;
			if aidash_domain::capacity::passes_percent(total, available, additional, percent) {
				return Err(Error::Conflict(
					aidash_domain::capacity::object_storage_full(
						&self.0.storage.display().to_string(),
						total.saturating_sub(available).saturating_add(additional),
						total,
						percent,
					),
				));
			}
		}
		Ok(())
	}
}

/// A charge whose byte count no storage could hold.
const STORAGE_OVERFLOW: &str = "STORAGE_QUOTA: the write exceeds any storage";

/// The Tenant storage limit that applies to `tenant` (#1168 decision 2), read
/// in the transaction that charges it; `None` is no limit.
async fn retained_limit(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
) -> Result<Option<i64>> {
	// Tenant storage has no `[deployment]` file value; only the rows set it.
	let limits = super::capacity_limits::effective(&mut **tx, tenant, &Default::default()).await?;
	Ok(limits
		.retained_bytes
		.map(|bytes| i64::try_from(bytes).unwrap_or(i64::MAX)))
}

/// Why a charge was refused, naming the usage it would reach and the limit.
async fn quota_refusal(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	bytes: i64,
	grandfather_existing: bool,
) -> Error {
	let limit = if grandfather_existing {
		None
	} else {
		retained_limit(tx, tenant).await.ok().flatten()
	};
	let usage: Option<(i64, i64)> = crate::database::native::query_as(
		&Query::select()
			.columns([Alias::new("used_bytes"), Alias::new("reserved_bytes")])
			.from(Alias::new("core_quotas"))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["used_bytes", "reserved_bytes"])
	.fetch_optional(&mut **tx)
	.await
	.ok()
	.flatten();
	match (limit, usage) {
		(Some(limit), Some((used, reserved))) if bytes >= 0 => {
			Error::Conflict(aidash_domain::capacity::storage_quota(
				used.saturating_add(reserved).saturating_add(bytes).max(0) as u64,
				limit as u64,
			))
		}
		// A release or reservation change that no longer matches the ledger.
		_ => Error::Conflict("STORAGE_QUOTA: the storage ledger changed; retry".into()),
	}
}

impl Runtime {
	pub(crate) async fn verified(
		&self,
		access: &mut Access,
		entry: &FileEntry,
	) -> Result<aidash_application::ports::blob_store::BlobReader> {
		self.open_object(access, entry).await
	}

	/// The bytes the Tenant's storage has left after what it keeps and has
	/// reserved, or `None` when no limit applies (#1168 decisions 2 and 11).
	pub(crate) async fn free_bytes(&self, access: &mut Access) -> Result<Option<u64>> {
		let tenant = access.identity.tenant.clone();
		let tx = access.tx.native_mut();
		let Some(limit) = retained_limit(tx, &tenant).await? else {
			return Ok(None);
		};
		let usage: Option<(i64, i64)> = crate::database::native::query_as(
			&Query::select()
				.columns([Alias::new("used_bytes"), Alias::new("reserved_bytes")])
				.from(Alias::new("core_quotas"))
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(&tenant)))
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["used_bytes", "reserved_bytes"])
		.fetch_optional(&mut **tx)
		.await?;
		let (used, reserved) = usage.unwrap_or_default();
		Ok(Some(
			u64::try_from(limit.saturating_sub(used.saturating_add(reserved))).unwrap_or(0),
		))
	}

	pub(crate) async fn reserve(&self, access: &mut Access, bytes: i64) -> Result<()> {
		let tenant = access.identity.tenant.clone();
		if bytes > 0 {
			self.check_upload_quota(access.tx.native_mut(), &tenant, bytes, true, 0)
				.await?;
		}
		self.adjust_quota_tx(
			access.tx.native_mut(),
			&tenant,
			bytes,
			"reserved_bytes",
			false,
			0,
		)
		.await
	}
	pub(crate) async fn adjust_quota_tx(
		&self,
		tx: &mut crate::database::native::Transaction,
		tenant: &str,
		bytes: i64,
		column: &str,
		grandfather_existing: bool,
		conversion_credit: i64,
	) -> Result<()> {
		Self::adjust_quota_with_deployment_tx(
			tx,
			tenant,
			bytes,
			column,
			grandfather_existing,
			conversion_credit,
		)
		.await
	}

	pub(crate) async fn adjust_quota_with_deployment_tx(
		tx: &mut crate::database::native::Transaction,
		tenant: &str,
		bytes: i64,
		column: &str,
		grandfather_existing: bool,
		conversion_credit: i64,
	) -> Result<()> {
		{
			let query_bind_1 = tenant;
			crate::database::native::query(
				&Query::insert()
					.into_table(Alias::new("core_quotas"))
					.columns([Alias::new("tenant")])
					.from_subquery(
						reinhardt::query::Query::select()
							.expr(SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_1.to_owned()).into()],
							))
							.to_owned(),
					)
					.on_conflict(
						OnConflict::column(Alias::new("tenant"))
							.do_nothing()
							.to_owned(),
					)
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?
		};
		let changed = {
			let query_bind_1 = tenant;
			let query_bind_2 = bytes;
			let query_bind_3 = if grandfather_existing {
				i64::MAX
			} else {
				retained_limit(tx, tenant).await?.unwrap_or(i64::MAX)
			};
			crate::database::native::query(
				&Query::update()
					.table(Alias::new("core_quotas"))
					.value_expr(
						Alias::new(column),
						reinhardt::query::SimpleExpr::from(Expr::col(Alias::new(column))).add(
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_2.to_owned()).into()],
							),
						),
					)
					.and_where(
						reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("tenant"))).eq(
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_1.to_owned()).into()],
							),
						),
					)
					.and_where(
						Expr::col(Alias::new(column))
							.add(Expr::value(query_bind_2))
							.between(0, query_bind_3),
					)
					// A new transfer reservation must fit alongside retained bytes.
					.and_where(if column == "reserved_bytes" && bytes > 0 {
						Expr::col(Alias::new("used_bytes"))
							.add(Expr::col(Alias::new("reserved_bytes")))
							.add(Expr::value(bytes))
							.lte(query_bind_3)
					} else {
						Expr::value(true).eq(true)
					})
					.and_where(if column == "used_bytes" && bytes > 0 && !grandfather_existing {
						Expr::col(Alias::new("used_bytes"))
							.add(Expr::col(Alias::new("reserved_bytes")))
							.sub(Expr::value(conversion_credit))
							.add(Expr::value(bytes))
							.lte(query_bind_3)
					} else { Expr::value(true).eq(true) })
					.and_where(Expr::col(Alias::new("reserved_bytes")).gte(conversion_credit))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut **tx)
			.await?
		}
		.rows_affected();
		if changed != 1 {
			return Err(quota_refusal(tx, tenant, bytes, grandfather_existing).await);
		}
		Ok(())
	}
	/// Remove logical ownership; a later sweep reclaims unreferenced bytes.
	/// The caller must lock and validate the relevant cleanup or expiry record.
	pub(crate) async fn erase_committed(
		&self,
		tx: &mut crate::database::native::Transaction,
		tenant: &str,
		id: Uuid,
		purging: bool,
	) -> Result<()> {
		let digest: Option<String> = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("digest"))
				.from(Alias::new("core_objects"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(&mut **tx)
		.await?;
		let Some(digest) = digest else { return Ok(()) };
		let lock = format!("core-blob:{tenant}:{digest}");
		crate::database::lock_order::advisory_xact(
			tx.as_mut(),
			crate::database::lock_order::LockResource::AdvisoryBlob,
			crate::database::lock_order::LockKey::Text(lock.clone()),
			vec![SimpleExpr::FunctionCall(
				reinhardt::query::IntoIden::into_iden("hashtextextended"),
				vec![Expr::value(lock).into(), Expr::value(0_i64).into()],
			)],
		)
		.await?;
		let mut obj_query = Query::select();
		obj_query
			.columns([Alias::new("size"), Alias::new("kind")])
			.from(Alias::new("core_objects"))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
			.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(&digest)));
		let object: Option<(i64, String)> = crate::database::lock_order::query_optional(
			tx.as_mut(),
			crate::database::lock_order::LockResource::CoreObjects,
			vec![crate::database::lock_order::LockKey::Uuid(id)],
			crate::database::lock_order::LockMode::Update,
			None,
			obj_query,
			None,
		)
		.await?
		.map(|row| Ok::<(i64, String), Error>((row.try_get("size")?, row.try_get("kind")?)))
		.transpose()?;
		let Some((_size, kind)) = object else {
			return Ok(());
		};
		if !purging
			&& matches!(
				kind.as_str(),
				"superseded_working" | "received" | "transfer_snapshot"
			) {
			let safe: Option<Uuid> = crate::database::native::query_scalar(
				&Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("core_objects"))
					.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_optional(&mut **tx)
			.await?;
			if safe.is_none() {
				return Ok(());
			}
		}
		// A revision reference uses a restrictive foreign key: it cannot be
		// reclaimed even if a stale sweep selected this object earlier.
		crate::database::native::query(
			&Query::delete()
				.from_table(Alias::new("core_objects"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
		// Physical deletion runs in a later transaction after this removal has
		// committed, so rolling back cannot resurrect a reference to lost bytes.
		Ok(())
	}
}

use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};

use reinhardt::query::SimpleExpr;

/// The capability worker reaches every Tenant's operations and work areas.
const MAINTENANCE: TenancyScope =
	TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);

#[cfg(test)]
mod tests;
