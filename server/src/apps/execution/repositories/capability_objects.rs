//! Immutable node-managed objects. User paths never become host filesystem paths.
pub(crate) mod drive_staging;
pub(crate) mod transfer;

use super::blob_fencing::staging::{Leases, Purpose, Renewal, lease_until};
use crate::apps::execution::capabilities::services::core::{Runtime, contracts::FileEntry};
use crate::database::{
	leased_settlement::{self, SettlementError, SettlementPolicy},
	lock_order::{self, LockKey, LockMode, LockResource, NonBlocking},
};
use crate::{Error, Result, authorization::access::Access};
use aidash_application::{
	OutsideTx,
	ports::blob_store::{BlobReader, BlobStore, StorageGeneration},
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use reinhardt::query::{Alias, Expr, IntoValue as _, OnConflict, PostgresQueryBuilder, Query};
use sha2::{Digest, Sha256};
use std::{path::PathBuf, sync::Arc};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use uuid::Uuid;

// Cleanup retries must not consume the connection pool while a publication
// with many files still owns its object locks.
static UPLOAD_CLEANUP: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);

/// Every reservation change is one short transaction without blob I/O, so a
/// refused attempt repeats nothing but database work (ADR 0233).
const SETTLE_POLICY: SettlementPolicy = leased_settlement::DEFAULT_POLICY;

fn text_lock(name: &str) -> Vec<SimpleExpr> {
	use reinhardt::query::IntoIden;
	vec![SimpleExpr::FunctionCall(
		"hashtextextended".into_iden(),
		vec![Expr::value(name).into(), Expr::value(0_i64).into()],
	)]
}

/// Hold an object's ownership against recovery until the transaction ends.
async fn lock_object(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	id: Uuid,
) -> Result<()> {
	let name = format!("core-object:{id}");
	lock_order::advisory_xact(
		tx,
		LockResource::AdvisoryCapabilityObject,
		LockKey::Text(name.clone()),
		text_lock(&name),
	)
	.await
}

/// [`lock_object`] for a caller that leaves an object with a live owner alone.
async fn try_lock_object(
	tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
	id: Uuid,
) -> Result<bool> {
	let name = format!("core-object:{id}");
	lock_order::try_advisory_xact(
		tx,
		LockResource::AdvisoryCapabilityObject,
		LockKey::Text(name.clone()),
		text_lock(&name),
	)
	.await
}

/// Admit one upload reservation of the Tenant at a time.
pub(super) async fn lock_upload_quota(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
) -> Result<()> {
	let name = format!("core-upload-quota:{tenant}");
	lock_order::advisory_xact(
		tx.as_mut(),
		LockResource::AdvisoryUploadQuota,
		LockKey::Text(name.clone()),
		text_lock(&name),
	)
	.await
}

/// Serialize verified publication and cross-Cell adoption with local collection.
/// Return the size already charged to this Cell and its storage key, if present.
pub(crate) async fn lock_blob(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	digest: &str,
) -> Result<Option<super::blob_fencing::Catalogued>> {
	super::blob_fencing::lock_digest(tx, tenant, digest).await?;
	// A digest being collected cannot be republished until its marker
	// clears (ADR 0255 §1a); the caller retries the whole publication.
	super::blob_fencing::refuse_deleting(tx, tenant, digest).await?;
	super::blob_fencing::catalogued(tx, tenant, digest).await
}

/// Where a reservation's bytes go (ADR 0255 §1a).
#[derive(Clone, Copy, Debug)]
struct Target {
	/// The key the reservation names.
	generation: StorageGeneration,
	/// The catalogue already names `generation`, so the bytes should be there.
	/// This is where the writer stores them again if they are not.
	repair: Option<StorageGeneration>,
}

impl Target {
	/// Choose the key for `size` bytes of the digest. The caller holds the
	/// digest lock, read `prior` under it and records the key on its
	/// reservation.
	async fn choose(
		tx: &mut crate::database::native::Transaction,
		tenant: &str,
		hash: &str,
		size: i64,
		prior: Option<super::blob_fencing::Catalogued>,
	) -> Result<Self> {
		match prior {
			Some((stored, _)) if stored != size => Err(Error::Conflict("OBJECT_INTEGRITY".into())),
			Some((_, generation)) => Ok(Self {
				generation,
				repair: Some(super::blob_fencing::fresh_generation()),
			}),
			None => Ok(Self {
				generation: super::blob_fencing::publication_generation(tx, tenant, hash).await?,
				repair: None,
			}),
		}
	}

	/// The only key this writer may store bytes at.
	fn writes_at(&self) -> StorageGeneration {
		self.repair.unwrap_or(self.generation)
	}
}

/// Where the store acknowledged a writer's bytes.
#[derive(Clone, Copy, Debug)]
struct Placed {
	generation: StorageGeneration,
	/// The catalogued generation whose object was gone.
	lost: Option<StorageGeneration>,
}

impl Placed {
	/// Settle a digest that is catalogued at `current` when its writer
	/// publishes, under the digest lock. `false` when `current` is another
	/// writer's object, so that this writer's is redundant.
	async fn settle(
		&self,
		tx: &mut crate::database::native::Transaction,
		tenant: &str,
		hash: &str,
		current: StorageGeneration,
	) -> Result<bool> {
		if self.lost == Some(current) {
			super::blob_fencing::replace_lost(tx, tenant, hash, current, self.generation).await?;
			return Ok(true);
		}
		Ok(current == self.generation)
	}
}

/// What one new object is.
#[derive(Clone, Copy, Debug)]
pub(crate) struct NewObject<'a> {
	pub(crate) area: Option<Uuid>,
	pub(crate) kind: &'a str,
	pub(crate) size: u64,
	/// Skip the capacity refusals for bytes the Tenant already holds.
	pub(crate) grandfather_existing: bool,
}

/// One writer's reserved bytes on their way to the store.
struct Transfer<'a> {
	pool: &'a crate::database::native::Pool,
	tenant: &'a str,
	reservation: Uuid,
	digest: aidash_domain::capabilities::Digest,
	size: u64,
	target: Target,
}

async fn insert_blob(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	hash: &str,
	size: i64,
	generation: StorageGeneration,
) -> Result<()> {
	crate::database::native::query(
		&Query::insert()
			.into_table("core_blobs")
			.columns(["tenant", "digest", "size", "storage_generation"])
			.values_expr(vec![
				Expr::value(tenant).into(),
				Expr::value(hash).into(),
				Expr::value(size).into(),
				Expr::value(generation.get()).into(),
			])
			.map_err(Error::Invalid)?
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	Ok(())
}

impl Runtime {
	/// Store the bytes at exactly `target`'s key. Only a committed catalogue
	/// entry vouches for a pre-existing object. A stopped writer may have left
	/// an unregistered copy, so verify it without deleting or overwriting
	/// another publisher's bytes. A catalogued object that is gone is stored
	/// again at a generation of its own, never at the lost one, because a
	/// delete of that may still be under way (ADR 0255 §1a).
	async fn store_verified(
		&self,
		outside: &mut OutsideTx,
		transfer: Transfer<'_>,
		input: BlobReader,
	) -> Result<Placed> {
		use aidash_application::ports::blob_store::{FencedBlobs as _, PutResult};
		let blobs = self.blob_store().await?;
		let Transfer {
			pool,
			tenant,
			reservation,
			digest,
			size,
			target,
		} = transfer;
		let generation = target.writes_at();
		let mut lost = None;
		if target.repair.is_some() {
			if blobs
				.exists_generation(outside, tenant, digest, target.generation)
				.await?
			{
				return Ok(Placed {
					generation: target.generation,
					lost: None,
				});
			}
			tracing::warn!(%digest, "a catalogued blob lost its bytes; storing it again");
			let scope = TenancyScope::tenant(tenant)?;
			let hash = digest.to_string();
			pool.scoped_with(outside, &scope, async |tx| {
				super::blob_fencing::rebind_lost(
					tx,
					tenant,
					&hash,
					reservation,
					target.generation,
					generation,
				)
				.await
			})
			.await?;
			lost = Some(target.generation);
		}
		let put = blobs
			.put_generation(outside, tenant, digest, size, generation, input)
			.await?;
		if put == PutResult::AlreadyPresent
			&& !blobs
				.verify_generation(outside, tenant, digest, generation, size)
				.await?
		{
			return Err(Error::Conflict("OBJECT_INTEGRITY".into()));
		}
		Ok(Placed { generation, lost })
	}

	/// [`Self::store_verified`] on a task root of its own, for the object
	/// writers that still keep their caller's transaction open across the
	/// upload ([`Self::begin_object_converting`]).
	async fn store_verified_held(
		&self,
		transfer: Transfer<'_>,
		input: BlobReader,
	) -> Result<Placed> {
		let runtime = self.clone();
		let pool = transfer.pool.clone();
		let tenant = transfer.tenant.to_owned();
		let Transfer {
			reservation,
			digest,
			size,
			target,
			..
		} = transfer;
		crate::database::provider_io::blob_io_beside_siblings(move |outside| {
			Box::pin(async move {
				runtime
					.store_verified(
						outside,
						Transfer {
							pool: &pool,
							tenant: &tenant,
							reservation,
							digest,
							size,
							target,
						},
						input,
					)
					.await
			})
		})
		.await
	}
}

/// The caller holds core-blob through deletion. A different reservation of
/// the same storage generation may already have finished its put without
/// having published a row. A reservation of another generation writes
/// another key, so it never needs this one (ADR 0255 §1a).
async fn other_writer(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	hash: &str,
	id: Uuid,
	generation: StorageGeneration,
) -> Result<bool> {
	let owner: Option<Uuid> = crate::database::native::query_scalar(
		&Query::select()
			.column("id")
			.from("core_blob_uploads")
			.and_where(Expr::col("tenant").eq(tenant))
			.and_where(Expr::col("digest").eq(hash))
			.and_where(Expr::col("id").ne(Expr::value(id)))
			.and_where(super::blob_fencing::same_generation(
				"core_blob_uploads",
				generation,
			))
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	Ok(owner.is_some())
}

/// Whether `core_blobs` catalogues the digest at exactly `generation`. Only
/// such a row vouches for that key's bytes; a row of another generation
/// names another key.
async fn catalogued_at(
	tx: &mut crate::database::native::Transaction,
	tenant: &str,
	hash: &str,
	generation: StorageGeneration,
) -> Result<bool> {
	let row: Option<String> = crate::database::native::query_scalar(
		&Query::select()
			.column(Alias::new("digest"))
			.from(Alias::new("core_blobs"))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
			.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(hash)))
			.and_where(super::blob_fencing::same_generation(
				"core_blobs",
				generation,
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut **tx)
	.await?;
	Ok(row.is_some())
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
	/// The digest and the key a put may have reached, once they are bound:
	/// recovery may release the reservation while the put is still running.
	late: Option<Late>,
	/// Keeps the lease of an object staged with no transaction open. Without
	/// one, the object lock of the caller's transaction protects the bytes.
	lease: Option<Renewal>,
}

impl Drop for PendingObject {
	fn drop(&mut self) {
		self.runtime.schedule_release(
			self.pool.clone(),
			self.tenant.clone(),
			self.id,
			self.late.take(),
		);
	}
}

impl PendingObject {
	pub(crate) async fn write_block(&mut self, bytes: &[u8]) -> Result<()> {
		self.written = self
			.written
			.checked_add(bytes.len() as u64)
			.ok_or(Error::Internal("the written byte count overflowed".into()))?;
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
	async fn finish_in(
		self,
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
		tenant: &str,
		expected: Option<&str>,
	) -> Result<(Uuid, String)> {
		self.require_tenant(tenant)?;
		self.seal_in(None, expected)
			.await?
			.publish_in(tx, tenant)
			.await
	}

	fn require_tenant(&self, tenant: &str) -> Result<()> {
		if tenant != self.tenant {
			return Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope,
			));
		}
		Ok(())
	}

	/// Store the verified blob while the reservation still protects it from GC.
	pub(crate) async fn seal(
		self,
		outside: &mut OutsideTx,
		expected: Option<&str>,
	) -> Result<SealedObject> {
		self.seal_in(Some(outside), expected).await
	}

	async fn seal_in(
		mut self,
		outside: Option<&mut OutsideTx>,
		expected: Option<&str>,
	) -> Result<SealedObject> {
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
		if self.lease.is_none() {
			// Persist the proposed digest before exposing a blob so a later
			// maintenance pass can find a write whose DB transaction rolled back.
			// A leased reservation records it in the database instead.
			self.runtime
				.write_intent(
					self.id,
					&serde_json::json!({"id": self.id, "tenant": tenant, "digest": hash}),
				)
				.await?;
		}
		let digest: aidash_domain::capabilities::Digest = hash
			.parse()
			.map_err(|_| Error::Invalid("invalid object digest".into()))?;
		// Establish the hold under the same lock as GC. An earlier delete
		// must have finished before the conditional put starts.
		let target = self.bind(&tenant, &hash).await?;
		self.late = Some(Late {
			digest: hash.clone(),
			generation: target.writes_at(),
		});
		let mut file = self.file.take().expect("pending upload file");
		file.rewind().await?;
		let started = std::time::Instant::now();
		let transfer = Transfer {
			pool: &self.pool,
			tenant: &tenant,
			reservation: self.id,
			digest,
			size: self.size,
			target,
		};
		let placed = match outside {
			Some(outside) => {
				self.runtime
					.store_verified(outside, transfer, Box::pin(file))
					.await?
			}
			None => {
				self.runtime
					.store_verified_held(transfer, Box::pin(file))
					.await?
			}
		};

		let transport = started.elapsed();
		let publication = std::time::Instant::now();
		let locked = self.catalogue(&tenant, &hash, placed).await?;
		tracing::debug!(
			id = %self.id, ?transport, publication = ?publication.elapsed(),
			digest_held = ?locked.elapsed(), "object catalogue committed"
		);
		if self.lease.is_some()
			&& let Err(error) = self.runtime.remove_upload_files(self.id).await
		{
			// The release of the reservation tries again.
			tracing::warn!(id = %self.id, %error, "stored object's spool remains");
		}
		Ok(SealedObject { upload: self, hash })
	}

	/// Let the caller's transaction take over from the reservation, which stays
	/// until that commits: every sweep needs the object lock to release it.
	async fn require_live(
		&self,
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
		hash: &str,
	) -> Result<()> {
		if !try_lock_object(&mut *tx, self.id).await? {
			return Err(Error::SweepBusy("object upload"));
		}
		let live: Option<Uuid> = crate::database::native::query_scalar(
			&Query::select()
				.column("id")
				.from("core_blob_uploads")
				.and_where(Expr::col("id").eq(Expr::value(self.id)))
				.and_where(Expr::col("tenant").eq(self.tenant.as_str()))
				.and_where(Expr::col("digest").eq(hash))
				.and_where(transfer::active())
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(tx)
		.await?;
		live.map(|_| ())
			.ok_or_else(|| Error::Conflict("UPLOAD_RESERVATION_CHANGED".into()))
	}

	/// Bind the reservation to its digest and to the key its bytes go to.
	async fn bind(&self, tenant: &str, hash: &str) -> Result<Target> {
		leased_settlement::retry_settlement("capability_object_hold", SETTLE_POLICY, |_| {
			let pool = self.pool.clone();
			let tenant = tenant.to_owned();
			let hash = hash.to_owned();
			let runtime = self.runtime.clone();
			let (id, size) = (self.id, self.size as i64);
			let grandfather_existing = self.grandfather_existing;
			let conversion_credit = self.conversion_credit;
			async move {
				crate::database::provider_io::try_isolated_root_scoped(move |outside| {
					Box::pin(async move {
						let scope = TenancyScope::tenant(&tenant)?;
						pool.scoped_with(outside, &scope, async |tx| {
							let existing = lock_blob(tx, &tenant, &hash).await?;
							let target = Target::choose(tx, &tenant, &hash, size, existing).await?;
							let changed = crate::database::native::query(
								&Query::update()
									.table("core_blob_uploads")
									.value("digest", hash.clone())
									.value_expr(
										"storage_generation",
										Expr::value(target.generation.get()),
									)
									.and_where(Expr::col("id").eq(Expr::value(id)))
									.and_where(Expr::col("tenant").eq(tenant.as_str()))
									.and_where(Expr::col("digest").is_null())
									.to_string(PostgresQueryBuilder),
							)
							.execute(&mut **tx)
							.await?
							.rows_affected();
							if changed != 1 {
								return Err(Error::Conflict("UPLOAD_RESERVATION_CHANGED".into()));
							}
							if !grandfather_existing {
								runtime
									.check_upload_quota(tx, &tenant, 0, true, conversion_credit)
									.await?;
							}
							Ok(target)
						})
						.await
					})
				})
				.await
				.map_err(|error| Error::Internal(error.to_string()))?
				.value
			}
		})
		.await
		.map_err(SettlementError::into_error)
	}

	/// Catalogue the stored bytes and charge them. Returns when the digest lock
	/// was taken.
	async fn catalogue(
		&self,
		tenant: &str,
		hash: &str,
		placed: Placed,
	) -> Result<std::time::Instant> {
		leased_settlement::retry_settlement("capability_object_publish", SETTLE_POLICY, |_| {
			let pool = self.pool.clone();
			let tenant = tenant.to_owned();
			let hash = hash.to_owned();
			let runtime = self.runtime.clone();
			let (id, size) = (self.id, self.size as i64);
			let grandfather_existing = self.grandfather_existing;
			let conversion_credit = self.conversion_credit;
			async move {
				crate::database::provider_io::try_isolated_root_scoped(move |outside| {
					Box::pin(async move {
						let scope = TenancyScope::tenant(&tenant)?;
						pool.scoped_with(outside, &scope, async |tx| {
							let prior = lock_blob(tx, &tenant, &hash).await?;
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
							.scalar_optional(&mut **tx)
							.await?;
							if held.is_none() {
								return Err(Error::Conflict("UPLOAD_RESERVATION_CHANGED".into()));
							}
							match prior {
								Some((stored, current)) if stored == size => {
									// Another writer may have catalogued the digest at its own
									// generation first. Releasing this reservation then removes
									// the redundant object.
									placed.settle(tx, &tenant, &hash, current).await?;
								}
								Some(_) => return Err(Error::Conflict("OBJECT_INTEGRITY".into())),
								None => {
									runtime
										.adjust_quota_tx(
											tx,
											&tenant,
											size,
											"used_bytes",
											grandfather_existing,
											conversion_credit,
										)
										.await?;
									insert_blob(tx, &tenant, &hash, size, placed.generation)
										.await?;
								}
							}
							Ok(locked)
						})
						.await
					})
				})
				.await
				.map_err(|error| Error::Internal(error.to_string()))?
				.value
			}
		})
		.await
		.map_err(SettlementError::into_error)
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

	/// Let a row of the caller's transaction own the blob, in place of a
	/// published object. Keep this value until that transaction commits: it
	/// holds the reservation that protects the bytes until then.
	pub(crate) async fn hold_for_owner(
		&self,
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
		tenant: &str,
	) -> Result<()> {
		self.upload.require_tenant(tenant)?;
		self.upload.require_live(tx, &self.hash).await
	}

	pub(crate) async fn publish(self, access: &mut Access) -> Result<(Uuid, String)> {
		self.publish_in(access.tx.as_mut(), &access.identity.tenant)
			.await
	}

	pub(crate) async fn publish_in(
		self,
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
		tenant: &str,
	) -> Result<(Uuid, String)> {
		let id = self.publish_reserved(tx, tenant).await?;
		Ok((id, self.hash))
	}

	/// Keep ownership of the reservation across a Journal transaction retry.
	/// A rolled-back attempt wrote no object. The next one must check the live
	/// reservation again and insert the same object ID.
	pub(crate) async fn publish_reserved(
		&self,
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
		tenant: &str,
	) -> Result<Uuid> {
		let Self { upload, hash } = self;
		upload.require_tenant(tenant)?;
		if upload.lease.is_some() {
			upload.require_live(&mut *tx, hash).await?;
		}
		// Without a lease, the transaction that began the upload retains its
		// object lock until this publication commits or rolls back.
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
		Ok(upload.id)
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
	let mut quota = Query::select();
	quota
		.column(Alias::new("tenant"))
		.from(Alias::new("core_quotas"))
		.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)));
	// A Drive publication reaches the quota with its job rows held, which rank
	// above it. It is refused then instead of waiting, and retries.
	let _: String = lock_order::late::scalar_one(
		&mut *tx,
		LockResource::CoreQuotas,
		vec![LockKey::Text(tenant.to_owned())],
		LockMode::Update,
		quota,
	)
	.await?;
	Ok(())
}

pub fn digest(bytes: &[u8]) -> String {
	format!("{:x}", Sha256::digest(bytes))
}
pub fn validate_path(path: &str) -> Result<()> {
	aidash_domain::registry::rules::validate_path(path).map_err(Into::into)
}

/// A digest and the key its reservation bound, for a writer that may finish a
/// put after its reservation is gone.
struct Late {
	digest: String,
	generation: StorageGeneration,
}

#[derive(Clone, Copy)]
enum Release<'a> {
	Expired,
	Abandoned(Option<&'a Late>),
}

/// A reservation row that is gone, and the marker of the object only it
/// needed. The marker is durable, so the object's delete can happen later or
/// in another process.
struct Released {
	marked: Option<super::blob_fencing::deletion::Marked>,
}

/// Delete the object of a released reservation and clear its marker. A failed
/// delete stays behind its marker for reconciliation.
async fn delete_released(
	pool: crate::database::native::Pool,
	blobs: Arc<dyn BlobStore>,
	marked: super::blob_fencing::deletion::Marked,
) {
	let (tenant, digest) = (marked.tenant.clone(), marked.digest);
	if let Err(error) = super::blob_fencing::deletion::finish_isolated(&pool, blobs, marked).await {
		tracing::warn!(%tenant, %digest, %error, "released upload's blob deletion pending");
	}
}

impl Runtime {
	fn schedule_release(
		&self,
		pool: crate::database::native::Pool,
		tenant: String,
		id: Uuid,
		late: Option<Late>,
	) {
		let runtime = self.clone();
		if tokio::runtime::Handle::try_current().is_ok() {
			let _ = crate::database::provider_io::spawn_detached_under(
				self.upload_releases(),
				async move {
					for _ in 0..40 {
						let result = {
							let Ok(_permit) = UPLOAD_CLEANUP.acquire().await else {
								return;
							};
							runtime
								.release_upload(
									&pool,
									&tenant,
									id,
									Release::Abandoned(late.as_ref()),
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
									"upload reservation cleanup met contention; retrying"
								);
								tokio::time::sleep(std::time::Duration::from_millis(250)).await
							}
							// `retry_settlement` logged an unknown outcome. Recovery or the
							// expiry sweep looks the reservation up again.
							Err(error) => {
								let error = error.into_error();
								tracing::warn!(%id, %error, "upload reservation cleanup pending");
								return;
							}
						}
					}
					tracing::warn!(%id, "upload reservation cleanup retries exhausted");
				},
			);
		}
	}
	async fn reserve_upload(
		&self,
		pool: &crate::database::native::Pool,
		tenant: &str,
		id: Uuid,
		size: i64,
		grandfather_existing: bool,
		leased: bool,
	) -> Result<()> {
		leased_settlement::retry_settlement("capability_object_reserve", SETTLE_POLICY, |_| {
			let pool = pool.clone();
			let tenant = tenant.to_owned();
			let runtime = self.clone();
			async move {
				crate::database::provider_io::try_isolated_root_scoped(move |outside| {
					Box::pin(async move {
						let scope = TenancyScope::tenant(&tenant)?;
						pool.scoped_with(outside, &scope, async |tx| {
							lock_upload_quota(tx, &tenant).await?;
							// Bound temporary spool usage before its digest is known. Once hashed,
							// check retained capacity with deduplication before remote upload.
							if !grandfather_existing {
								runtime
									.check_upload_quota(tx, &tenant, size, false, 0)
									.await?;
							}
							let lease: SimpleExpr = if leased {
								lease_until(Purpose::Object.lease())
							} else {
								Expr::value(None::<chrono::DateTime<chrono::Utc>>).into()
							};
							crate::database::native::query(
								&Query::insert()
									.into_table(Alias::new("core_blob_uploads"))
									.columns(
										["id", "tenant", "size", "purpose", "lease_until"]
											.map(Alias::new),
									)
									.values_expr(vec![
										Expr::value(id).into(),
										Expr::value(tenant.as_str()).into(),
										Expr::value(size).into(),
										Expr::value(Purpose::Object.as_str()).into(),
										lease,
									])
									.map_err(Error::Invalid)?
									.to_string(PostgresQueryBuilder),
							)
							.execute(&mut **tx)
							.await?;
							Ok(())
						})
						.await
					})
				})
				.await
				.map_err(|error| Error::Internal(error.to_string()))?
				.value
			}
		})
		.await
		.map_err(SettlementError::into_error)
	}

	pub(crate) async fn check_upload_quota(
		&self,
		tx: &mut crate::database::native::Transaction,
		tenant: &str,
		additional: i64,
		include_used: bool,
		conversion_credit: i64,
	) -> Result<()> {
		// Serialize the capacity check with commits that charge retained bytes.
		// The lock is released with this short reservation transaction, before
		// any bytes are sent to the object store.
		let sql = Self::prepare_quota_adjustment(tx, tenant, 0, "used_bytes", false, 0)
			.await?
			.returning(["used_bytes", "reserved_bytes"].map(Alias::new))
			.to_string(PostgresQueryBuilder);
		let usage: Option<(i64, i64)> = crate::database::native::query_as(&sql)
			.columns(&["used_bytes", "reserved_bytes"])
			.fetch_optional(&mut **tx)
			.await?;
		let Some((used, reserved)) = usage else {
			return Err(quota_refusal(tx, tenant, 0, false).await);
		};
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
	) -> std::result::Result<bool, SettlementError> {
		let Some(released) = self.release_row(pool, tenant, id, release).await? else {
			return Ok(false);
		};
		let finished = async {
			if let Some(marked) = released.marked {
				delete_released(pool.clone(), self.blob_store().await?, marked).await;
			}
			self.remove_upload_files(id).await
		};
		// The row is gone, so only the marker or the files are left to repeat.
		finished
			.await
			.map_err(|error| SettlementError::NonRetryable { error, attempts: 1 })?;
		Ok(true)
	}

	/// Release one reservation row in a transaction of its own, without any
	/// blob I/O. `None` while the row or its digest is held by someone else.
	async fn release_row(
		&self,
		pool: &crate::database::native::Pool,
		tenant: &str,
		id: Uuid,
		release: Release<'_>,
	) -> std::result::Result<Option<Released>, SettlementError> {
		leased_settlement::retry_settlement("capability_object_release", SETTLE_POLICY, |_| {
			self.try_release_row(pool, tenant, id, release)
		})
		.await
	}

	async fn try_release_row(
		&self,
		pool: &crate::database::native::Pool,
		tenant: &str,
		id: Uuid,
		release: Release<'_>,
	) -> Result<Option<Released>> {
		let pool = pool.clone();
		let tenant = tenant.to_owned();
		let expired = matches!(release, Release::Expired);
		let late = match release {
			Release::Expired => None,
			Release::Abandoned(late) => late.map(|late| (late.digest.clone(), 0, late.generation)),
		};
		crate::database::provider_io::try_isolated_root_scoped(move |outside| {
			Box::pin(async move {
				let scope = TenancyScope::tenant(&tenant)?;
				pool.scoped_with(outside, &scope, async |tx| {
					if !try_lock_object(tx.as_mut(), id).await? {
						return Ok(None);
					}
					let mut reservation = Query::select();
					reservation
						.columns(["digest", "size", "storage_generation"])
						.from("core_blob_uploads")
						.and_where(Expr::col("id").eq(Expr::value(id)))
						.and_where(Expr::col("tenant").eq(tenant.as_str()));
					let behavior = if expired {
						// Recheck on the locked version so renewal and adoption fence
						// stale sweep candidates. Do not block a concurrent publisher.
						reservation.and_where(transfer::expired());
						Some(NonBlocking::SkipLocked)
					} else {
						None
					};
					let row: Option<(Option<String>, i64, Option<i64>)> =
						lock_order::query_optional(
							tx.as_mut(),
							LockResource::CoreBlobUploads,
							vec![LockKey::Uuid(id)],
							LockMode::Update,
							behavior,
							reservation,
							None,
						)
						.await?
						.map(|row| {
							Ok::<_, Error>((
								row.try_get("digest")?,
								row.try_get("size")?,
								row.try_get("storage_generation")?,
							))
						})
						.transpose()?;
					let stored = match (row, expired) {
						(None, true) => return Ok(None),
						// A store may finish a put after recovery or the expiry sweep
						// released its reservation. Reconcile that key once more, still
						// under the normal publication lock and only if no later
						// reservation or committed catalogue row owns it.
						(None, false) => late,
						// A digest is always bound together with its key.
						(Some((Some(hash), size, Some(generation))), _) => {
							Some((hash, size, StorageGeneration::from_column(generation)?))
						}
						(Some(_), _) => None,
					};
					let mut marked = None;
					if let Some((hash, size, generation)) = stored {
						if !super::blob_fencing::try_lock_digest(tx, &tenant, &hash).await? {
							return Ok(None);
						}
						if super::blob_fencing::deleting(tx, &tenant, &hash).await? {
							// The marker's collector deletes the same digest; release
							// once it has cleared so that this generation is rechecked.
							return Ok(None);
						}
						if !catalogued_at(tx, &tenant, &hash, generation).await?
							&& !other_writer(tx, &tenant, &hash, id, generation).await?
						{
							let digest = hash
								.parse()
								.map_err(|_| Error::Conflict("OBJECT_INTEGRITY".into()))?;
							marked = Some(
								super::blob_fencing::deletion::mark(
									tx, &tenant, digest, generation, size, false,
								)
								.await?,
							);
						}
					}
					crate::database::native::query(
						&Query::delete()
							.from_table(Alias::new("core_blob_uploads"))
							.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
							.and_where(
								Expr::col(Alias::new("tenant")).eq(Expr::value(tenant.as_str())),
							)
							.to_string(PostgresQueryBuilder),
					)
					.execute(&mut **tx)
					.await?;
					Ok(Some(Released { marked }))
				})
				.await
			})
		})
		.await
		.map_err(|error| Error::Internal(error.to_string()))?
		.value
	}

	/// Remove the local spool and intent of a released reservation.
	async fn remove_upload_files(&self, id: Uuid) -> Result<()> {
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
			let path = entry.path();
			let object_path = self.object_path(id);
			let pool = pool.clone();
			let tenant_owned = tenant.to_owned();
			crate::database::provider_io::try_isolated_root_scoped(move |outside| {
				Box::pin(async move {
					pool.scoped_with(outside, &MAINTENANCE, async |tx| {
						lock_object(tx.as_mut(), id).await?;
						// Re-read after locking because the writer may have replaced the intent.
						if belongs_to(&path, &tenant_owned, id).await? != Some(true) {
							return Ok(());
						}
						for path in [object_path, path] {
							match tokio::fs::remove_file(path).await {
								Ok(()) => {}
								Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
								Err(error) => return Err(error.into()),
							}
						}
						Ok(())
					})
					.await
				})
			})
			.await
			.map_err(|error| Error::Internal(error.to_string()))?
			.value?;
		}
		Ok(())
	}
	/// Reconcile crash/rollback debris without impersonating a user. A writer
	/// holds the same object lock until its database transaction commits. Once
	/// acquired, absence of the object row proves these bytes have no owner.
	pub(crate) async fn reconcile_orphan_batch(
		&self,
		outside: &mut aidash_application::OutsideTx,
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
			let released = pool
				.scoped_with(outside, &MAINTENANCE, async |tx| {
					if !try_lock_object(tx.as_mut(), id).await? {
						return Ok(None);
					}
					// A leased reservation belongs to its writer, and once it lapses to
					// `reap_transfers`, which reads the key its bytes may have reached from
					// the row. This intent does not name that key.
					let leased: Option<Uuid> = crate::database::native::query_scalar(
						&Query::select()
							.column(Alias::new("id"))
							.from(Alias::new("core_blob_uploads"))
							.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
							.and_where(Expr::col(Alias::new("lease_until")).is_not_null())
							.limit(1)
							.to_string(PostgresQueryBuilder),
					)
					.scalar_optional(&mut **tx)
					.await?;
					if leased.is_some() {
						return Ok(None);
					}
					if temporary {
						match tokio::fs::remove_file(entry.path()).await {
							Ok(()) => {}
							Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
							Err(e) => return Err(e.into()),
						}
						return Ok(None);
					}
					let mut options = tokio::fs::OpenOptions::new();
					options.read(true);
					#[cfg(unix)]
					options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
					let file = match options.open(entry.path()).await {
						Ok(file) => file,
						Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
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
							return Ok(None);
						}
					};
					if intent["id"] != id.to_string()
						|| intent["tenant"].as_str().is_none_or(str::is_empty)
					{
						tracing::warn!(%id, "skipping invalid object ownership intent");
						return Ok(None);
					}
					let mut marked = None;
					if let Some(hash) = intent["digest"].as_str() {
						let digest = hash.parse().map_err(|_| {
							Error::Conflict("invalid object ownership intent".into())
						})?;
						let tenant = intent["tenant"].as_str().ok_or(Error::Internal(
							"an object ownership intent has no Tenant".into(),
						))?;
						if !super::blob_fencing::try_lock_digest(tx, tenant, hash).await?
							|| super::blob_fencing::deleting(tx, tenant, hash).await?
						{
							return Ok(None);
						}
						// The reservation names the key its writer bound. Without one the
						// writer has stored nothing yet, or releases its own late
						// object when it ends.
						let bound: Option<(i64, Option<i64>)> = crate::database::native::query_as(
							&Query::select()
								.columns(["size", "storage_generation"].map(Alias::new))
								.from(Alias::new("core_blob_uploads"))
								.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
								.to_string(PostgresQueryBuilder),
						)
						.columns(&["size", "storage_generation"])
						.fetch_optional(&mut **tx)
						.await?;
						if let Some((size, Some(generation))) = bound {
							let generation = StorageGeneration::from_column(generation)?;
							if !catalogued_at(tx, tenant, hash, generation).await?
								&& !other_writer(tx, tenant, hash, id, generation).await?
							{
								marked = Some(
									super::blob_fencing::deletion::mark(
										tx, tenant, digest, generation, size, false,
									)
									.await?,
								);
							}
						}
					}
					crate::database::native::query(
						&Query::delete()
							.from_table(Alias::new("core_blob_uploads"))
							.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
							.to_string(PostgresQueryBuilder),
					)
					.execute(&mut **tx)
					.await?;
					Ok(Some(Released { marked }))
				})
				.await?;
			let Some(Released { marked }) = released else {
				continue;
			};
			if let Some(marked) = marked
				&& let Err(error) = super::blob_fencing::deletion::finish(
					pool,
					self.blob_store().await?.as_ref(),
					outside,
					&marked,
				)
				.await
			{
				tracing::warn!(%id, %error, "orphan intent's blob deletion pending");
			}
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

	/// Start an object with no transaction open. The committed reservation
	/// keeps its bytes from every sweep for as long as the returned value lives
	/// (ADR 0255 §1c). Write the blocks, [`PendingObject::seal`] them, and then
	/// [`SealedObject::publish`] the object in the transaction that names it.
	pub(crate) async fn stage_object(
		&self,
		outside: &mut OutsideTx,
		pool: &crate::database::native::Pool,
		tenant: &str,
		object: NewObject<'_>,
	) -> Result<PendingObject> {
		let NewObject {
			area,
			kind,
			size,
			grandfather_existing,
		} = object;
		outside
			.require_disposed("Runtime::stage_object")
			.map_err(crate::database::limits::refused_after_unconfirmed)?;
		outside.assert_current_task("Runtime::stage_object");
		let bytes = i64::try_from(size).map_err(|_| Error::Invalid("OBJECT_LIMIT".into()))?;
		self.prepare_storage().await?;
		if !grandfather_existing {
			self.check_object_volume(bytes)?;
		}
		let id = Uuid::new_v4();
		// The lease comes first: the maintenance pass removes an intent
		// without one.
		self.reserve_upload(pool, tenant, id, bytes, grandfather_existing, true)
			.await?;
		// Dropping this releases the reservation and removes its files.
		let mut pending = PendingObject {
			runtime: self.clone(),
			id,
			area,
			kind: kind.into(),
			size,
			written: 0,
			file: None,
			hash: Sha256::new(),
			pool: pool.clone(),
			tenant: tenant.to_owned(),
			grandfather_existing,
			conversion_credit: 0,
			late: None,
			lease: Some(Renewal::hold(
				pool,
				outside,
				Leases {
					tenant: tenant.to_owned(),
					purpose: Purpose::Object,
					ids: vec![id],
				},
			)),
		};
		self.write_intent(
			id,
			&serde_json::json!({"id":id,"tenant":tenant,"area_id":area,"kind":kind,"size":size}),
		)
		.await?;
		pending.file = Some(self.create_spool(id).await?);
		Ok(pending)
	}

	/// [`Self::stage_object`] and seal of bytes held in memory.
	pub(crate) async fn stage_bytes(
		&self,
		outside: &mut OutsideTx,
		pool: &crate::database::native::Pool,
		tenant: &str,
		object: NewObject<'_>,
		bytes: &[u8],
		expected: Option<&str>,
	) -> Result<SealedObject> {
		let mut pending = self.stage_object(outside, pool, tenant, object).await?;
		pending.write_block(bytes).await?;
		pending.seal(outside, expected).await
	}

	/// Record durably which upload owns the local files of `id`.
	async fn write_intent(&self, id: Uuid, intent: &serde_json::Value) -> Result<()> {
		let intents = self.0.storage.join(".intents");
		tokio::fs::create_dir_all(&intents).await?;
		let temporary = intents.join(format!(".{id}.new"));
		let mut options = tokio::fs::OpenOptions::new();
		options.write(true).create_new(true);
		#[cfg(unix)]
		options.mode(0o600);
		let mut file = options.open(&temporary).await?;
		file.write_all(&serde_json::to_vec(intent)?).await?;
		file.sync_all().await?;
		tokio::fs::rename(&temporary, intents.join(id.to_string())).await?;
		tokio::fs::File::open(&intents).await?.sync_all().await?;
		Ok(())
	}

	/// The local file an object's blocks are collected in.
	async fn create_spool(&self, id: Uuid) -> std::io::Result<tokio::fs::File> {
		let mut options = tokio::fs::OpenOptions::new();
		options.read(true).write(true).create_new(true);
		#[cfg(unix)]
		options.mode(0o600);
		options.open(self.object_path(id)).await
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
		// Nobody else knows this new id, so the lock never waits, and its place
		// among the caller's locks does not matter (ADR 0256).
		if !try_lock_object(tx.as_mut(), id).await? {
			return Err(Error::Conflict("OBJECT_INTENT_EXISTS".into()));
		}
		// Refuse before anything is written for this object. Moving bytes a
		// Tenant already has into the store is never refused.
		if !grandfather_existing {
			self.check_object_volume(size)?;
		}
		let final_path = self.0.storage.join(".intents").join(id.to_string());
		// The object advisory lock serializes writers of this id. Preserve an
		// existing intent instead of replacing its recovery evidence.
		match tokio::fs::symlink_metadata(&final_path).await {
			Ok(_) => return Err(Error::Conflict("OBJECT_INTENT_EXISTS".into())),
			Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
			Err(error) => return Err(error.into()),
		}
		self.write_intent(
			id,
			&serde_json::json!({"id":id,"tenant":tenant,"area_id":area,"kind":kind,"size":size}),
		)
		.await?;
		self.reserve_upload(&pool, &tenant, id, size, grandfather_existing, false)
			.await?;
		let file = match self.create_spool(id).await {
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
			late: None,
			lease: None,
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
			if !try_lock_object(access.tx.as_mut(), id).await? {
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
		let sql = Self::prepare_quota_adjustment(
			tx,
			tenant,
			bytes,
			column,
			grandfather_existing,
			conversion_credit,
		)
		.await?
		.to_string(PostgresQueryBuilder);
		let changed = crate::database::native::query(&sql)
			.execute(&mut **tx)
			.await?
			.rows_affected();
		if changed != 1 {
			return Err(quota_refusal(tx, tenant, bytes, grandfather_existing).await);
		}
		Ok(())
	}

	/// Ensure the ledger exists. Only upload checks need the counters returned.
	async fn prepare_quota_adjustment(
		tx: &mut crate::database::native::Transaction,
		tenant: &str,
		bytes: i64,
		column: &str,
		grandfather_existing: bool,
		conversion_credit: i64,
	) -> Result<reinhardt::query::UpdateStatement> {
		{
			let query_bind_1 = tenant;
			// orm-query-exception: creating the ledger needs ON CONFLICT DO NOTHING.
			crate::database::native::query(
				&Query::insert()
					.into_table(Alias::new("core_quotas"))
					.columns([Alias::new("tenant")])
					.from_subquery(
						reinhardt::query::Query::select()
							.expr(Expr::value(query_bind_1.to_owned()))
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
		let limit = if grandfather_existing {
			i64::MAX
		} else {
			retained_limit(tx, tenant).await?.unwrap_or(i64::MAX)
		};
		// orm-query-exception: guard the increment against the combined usage in one update.
		let mut update = Query::update();
		update
			.table(Alias::new("core_quotas"))
			.value_expr(
				Alias::new(column),
				reinhardt::query::SimpleExpr::from(Expr::col(Alias::new(column))).add(
					SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(bytes).into()],
					),
				),
			)
			.and_where(
				reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("tenant"))).eq(
					SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(tenant.to_owned()).into()],
					),
				),
			)
			.and_where(
				Expr::col(Alias::new(column))
					.add(Expr::value(bytes))
					.between(0, limit),
			)
			// A new transfer reservation must fit alongside retained bytes.
			.and_where(if column == "reserved_bytes" && bytes > 0 {
				Expr::col(Alias::new("used_bytes"))
					.add(Expr::col(Alias::new("reserved_bytes")))
					.add(Expr::value(bytes))
					.lte(limit)
			} else {
				Expr::value(true).eq(true)
			})
			.and_where(if column == "used_bytes" && bytes > 0 && !grandfather_existing {
				Expr::col(Alias::new("used_bytes"))
					.add(Expr::col(Alias::new("reserved_bytes")))
					.sub(Expr::value(conversion_credit))
					.add(Expr::value(bytes))
					.lte(limit)
			} else {
				Expr::value(true).eq(true)
			})
			.and_where(Expr::col(Alias::new("reserved_bytes")).gte(conversion_credit));
		Ok(update)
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
		super::blob_fencing::lock_digest(tx, tenant, &digest).await?;
		let mut object = Query::select();
		object
			.columns([Alias::new("size"), Alias::new("kind")])
			.from(Alias::new("core_objects"))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
			.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(&digest)));
		let object: Option<(i64, String)> = lock_order::query_optional(
			tx.as_mut(),
			LockResource::CoreObjects,
			vec![LockKey::Uuid(id)],
			LockMode::Update,
			None,
			object,
			None,
		)
		.await?
		.map(|row| Ok::<_, Error>((row.try_get("size")?, row.try_get("kind")?)))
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
