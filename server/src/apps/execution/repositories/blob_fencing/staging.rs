//! Leased staging reservations (ADR 0255 §1b, §1c), shared by snapshot
//! publication and the Checkpoint Tree, Fold, Stint Rebase and Space Base
//! writers.
//!
//! 1. [`reserve`] binds each digest to a `core_blob_uploads` row naming the
//!    purpose, the owner, a lease and one storage generation, in short
//!    transactions of at most [`CHUNK`] digests. A digest already catalogued
//!    still gets a temporary pin unless the caller names a durable owner that
//!    already holds it; a digest being collected is refused.
//! 2. [`upload`] writes the missing digests outside any transaction with the
//!    caller's lent `&mut OutsideTx` (or the snapshot path publishes its
//!    staged object), and records which generations were proven. A
//!    [`Renewal`] extends the leases for as long as that takes.
//!    A writer that finds a pinned digest's object gone moves the pin to a new
//!    generation with [`repair`] before it stores the bytes again.
//! 3. [`promote`] runs in the caller's short transaction, takes no
//!    `BlobStore`, re-verifies every reservation and catalogue row, registers
//!    the new `core_blobs` rows with their generation and charges the quota,
//!    then consumes the reservations with the caller's durable references.
//!
//! Lock order follows the hierarchy of ADR 0256: every digest lock in digest
//! order, then the Tenant's upload-quota lock, then the reservation rows, then
//! the quota row. The tus path tries its blob lock while holding the quota, so
//! it never waits on this order.
use super::{
	catalogued, deleting_conflict, fresh_generation, lock_digest, publication_generation,
	rebind_lost, refuse_deleting, replace_lost,
};
use crate::{
	Error, Result,
	apps::execution::{
		capabilities::services::core::Runtime, repositories::capability_objects::lock_upload_quota,
	},
	database::{
		lock_order::{self, LockKey, LockMode, LockResource},
		native::{self, Pool, Transaction},
		provider_io,
	},
};
use aidash_application::{
	OutsideTx,
	ports::blob_store::{
		BlobSource, BlobStore, PlannedUpload, StorageGeneration, UploadOutcome, upload_missing,
	},
	task_group::IsolatedHandle,
	tenancy::TenancyScope,
};
use aidash_domain::capabilities::Digest;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, IntoIden as _, PostgresQueryBuilder, Query,
	QueryStatementBuilder as _, SimpleExpr,
};
use std::{collections::HashMap, num::NonZeroUsize, sync::Arc, time::Duration};
use tokio::sync::watch;
use uuid::Uuid;

/// Digests reserved or promoted per transaction. Each holds one advisory
/// lock until commit; 256 stays well inside PostgreSQL's default lock table
/// (`max_locks_per_transaction` 64 × connections) for a pool of a few dozen.
pub(crate) const CHUNK: usize = 256;

/// What a staging reservation protects bytes for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Purpose {
	Snapshot,
	CheckpointTree,
	Fold,
	StintRebase,
	SpaceBase,
	/// A file that a Drive publication stages (`capability_objects::drive_staging`).
	/// Its lease is the one of the Drive job.
	DriveJob,
	/// The bytes of one `core_objects` row, which take over from the reservation.
	Object,
	/// The compressed events of a closed Context Journal (ADR 0243).
	JournalArchive,
}

impl Purpose {
	pub(crate) fn as_str(self) -> &'static str {
		match self {
			Self::Snapshot => "snapshot",
			Self::CheckpointTree => "checkpoint_tree",
			Self::Fold => "fold",
			Self::StintRebase => "stint_rebase",
			Self::SpaceBase => "space_base",
			Self::DriveJob => "drive_job",
			Self::Object => "object",
			Self::JournalArchive => "journal_archive",
		}
	}

	/// How long a reservation stays protected without renewal. A snapshot
	/// matches the outbox's one-hour claim on its command.
	pub(crate) fn lease(self) -> Duration {
		match self {
			Self::Snapshot => Duration::from_secs(3600),
			_ => Duration::from_secs(1800),
		}
	}
}

/// Why staging refused. Every variant but [`StagingError::Other`] and
/// [`StagingError::Integrity`] is retryable by contract.
#[derive(Debug, thiserror::Error)]
pub(crate) enum StagingError {
	/// The digest is being collected; retry after the marker clears.
	#[error("BLOB_DELETING: the blob {0} is being collected; retry shortly")]
	Deleting(String),
	/// The Tenant's retained storage cannot hold the bytes now. It succeeds
	/// once storage is freed or the limit is raised.
	#[error("{0}")]
	QuotaBlocked(String),
	/// A reservation expired or was released, or a named owner went away.
	#[error("UPLOAD_RESERVATION_CHANGED")]
	ReservationChanged,
	/// Bytes or sizes disagree with the reservation or the catalogue.
	#[error("OBJECT_INTEGRITY")]
	Integrity,
	#[error(transparent)]
	Other(Error),
}

const DELETING_PREFIX: &str = super::DELETING;

impl StagingError {
	pub(crate) fn retryable(&self) -> bool {
		matches!(
			self,
			Self::Deleting(_) | Self::QuotaBlocked(_) | Self::ReservationChanged
		)
	}
}

impl From<Error> for StagingError {
	fn from(error: Error) -> Self {
		match error {
			Error::Conflict(message) if message.starts_with("STORAGE_QUOTA") => {
				Self::QuotaBlocked(message)
			}
			Error::Conflict(message) if message.starts_with(DELETING_PREFIX) => Self::Deleting(
				message
					.split_whitespace()
					.nth(3)
					.unwrap_or_default()
					.to_owned(),
			),
			Error::Conflict(message) if message == "OBJECT_INTEGRITY" => Self::Integrity,
			Error::Conflict(message) if message == "UPLOAD_RESERVATION_CHANGED" => {
				Self::ReservationChanged
			}
			other => Self::Other(other),
		}
	}
}

impl From<aidash_application::Error> for StagingError {
	fn from(error: aidash_application::Error) -> Self {
		Error::from(error).into()
	}
}

impl From<StagingError> for Error {
	fn from(error: StagingError) -> Self {
		match error {
			StagingError::Deleting(digest) => deleting_conflict(&digest),
			StagingError::QuotaBlocked(message) => Error::Conflict(message),
			StagingError::ReservationChanged => {
				Error::Conflict("UPLOAD_RESERVATION_CHANGED".into())
			}
			StagingError::Integrity => Error::Conflict("OBJECT_INTEGRITY".into()),
			StagingError::Other(error) => error,
		}
	}
}

/// A digest to stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Planned {
	pub(crate) digest: Digest,
	pub(crate) size: u64,
}

/// A table whose rows durably name a digest by `(tenant, id, digest)`.
#[allow(
	dead_code,
	reason = "every table that can stand in for a pin (ADR 0255 §1b); the current writers pin instead"
)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OwnerTable {
	Object,
	SpaceBaseVersion,
	SpaceBaseBlob,
	LayerCheckpoint,
}

impl OwnerTable {
	fn name(self) -> &'static str {
		match self {
			Self::Object => "core_objects",
			Self::SpaceBaseVersion => "execution_space_base_versions",
			Self::SpaceBaseBlob => "execution_space_base_blobs",
			Self::LayerCheckpoint => "execution_layer_checkpoints",
		}
	}

	fn resource(self) -> LockResource {
		match self {
			Self::Object => LockResource::CoreObjects,
			Self::SpaceBaseVersion => LockResource::ExecutionSpaceBaseVersions,
			Self::SpaceBaseBlob => LockResource::ExecutionSpaceBaseBlobs,
			Self::LayerCheckpoint => LockResource::ExecutionLayerCheckpoints,
		}
	}
}

/// A durable owner that already names a catalogued digest and that the
/// caller keeps until its promote transaction commits. It replaces the
/// temporary pin; promote re-verifies it and holds it with a share lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SurvivingOwner {
	pub(crate) table: OwnerTable,
	pub(crate) id: Uuid,
}

/// One reserved digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Reserved {
	/// The reservation row; `None` when a surviving owner replaced the pin.
	pub(crate) id: Option<Uuid>,
	pub(crate) digest: Digest,
	pub(crate) size: u64,
	/// The generation the reservation is bound to: the catalogued one of a
	/// digest that is already stored, until [`repair`] moves it.
	pub(crate) generation: StorageGeneration,
	/// Not catalogued at reservation: its bytes must reach `generation`'s
	/// key before promote.
	pub(crate) upload: bool,
	/// The bytes were proven at `generation`'s key by this batch.
	pub(crate) uploaded: bool,
	/// The catalogued generation whose object was gone, so that [`repair`]
	/// moved the pin to a new one. Promote points the catalogue row there.
	pub(crate) lost: Option<StorageGeneration>,
	pub(crate) owner: Option<SurvivingOwner>,
}

/// A batch of staging reservations of one Tenant, purpose and owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Reservations {
	tenant: String,
	purpose: Purpose,
	owner: Uuid,
	items: Vec<Reserved>,
}

impl Reservations {
	#[cfg(test)]
	pub(crate) fn tenant(&self) -> &str {
		&self.tenant
	}

	#[cfg(test)]
	pub(crate) fn items(&self) -> &[Reserved] {
		&self.items
	}

	pub(crate) fn get(&self, digest: Digest) -> Option<&Reserved> {
		self.items.iter().find(|item| item.digest == digest)
	}

	fn ids(&self) -> Vec<Uuid> {
		self.items.iter().filter_map(|item| item.id).collect()
	}

	/// The digests still to upload.
	pub(crate) fn plan(&self) -> Vec<PlannedUpload> {
		self.items
			.iter()
			.filter(|item| item.upload && !item.uploaded)
			.map(|item| PlannedUpload {
				digest: item.digest,
				size: item.size,
				generation: item.generation,
			})
			.collect()
	}

	/// Record bytes proven at a reserved generation: an upload outcome, or a
	/// staged object published to that generation.
	pub(crate) fn record(
		&mut self,
		digest: Digest,
		generation: StorageGeneration,
	) -> std::result::Result<(), StagingError> {
		let item = self
			.items
			.iter_mut()
			.find(|item| item.digest == digest)
			.ok_or(StagingError::ReservationChanged)?;
		if !item.upload || item.generation != generation {
			return Err(StagingError::ReservationChanged);
		}
		item.uploaded = true;
		Ok(())
	}

	/// Record that a pinned digest, whose catalogued bytes were gone, was
	/// stored again at the generation [`repair`] moved the pin to.
	pub(crate) fn record_repair(
		&mut self,
		digest: Digest,
	) -> std::result::Result<(), StagingError> {
		let item = self
			.items
			.iter_mut()
			.find(|item| item.digest == digest)
			.filter(|item| item.lost.is_some())
			.ok_or(StagingError::ReservationChanged)?;
		item.uploaded = true;
		Ok(())
	}

	fn record_all(&mut self, outcomes: &[UploadOutcome]) -> std::result::Result<(), StagingError> {
		for outcome in outcomes {
			self.record(outcome.digest, outcome.generation)?;
		}
		Ok(())
	}
}

pub(crate) fn lease_until(lease: Duration) -> SimpleExpr {
	SimpleExpr::CustomWithExpr(
		"(clock_timestamp() + make_interval(secs => ?))".into(),
		vec![Expr::value(lease.as_secs_f64()).into()],
	)
}

fn now() -> SimpleExpr {
	SimpleExpr::FunctionCall("clock_timestamp".into_iden(), vec![])
}

/// Whether `owner` still names `digest`; `lock` holds the row until commit.
async fn owner_names(
	tx: &mut Transaction,
	tenant: &str,
	owner: SurvivingOwner,
	digest: &str,
	lock: bool,
) -> Result<bool> {
	let table = owner.table.name();
	let mut query = Query::select();
	query
		.column(Alias::new("id"))
		.from(Alias::new(table))
		.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
		.and_where(Expr::col(Alias::new("id")).eq(Expr::value(owner.id)))
		.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(digest)));
	let found: Option<Uuid> = if lock {
		lock_order::late::scalar_optional(
			tx.as_mut(),
			owner.table.resource(),
			vec![LockKey::Uuid(owner.id)],
			LockMode::Share,
			query,
		)
		.await?
	} else {
		native::query_scalar(&query.to_string(PostgresQueryBuilder))
			.scalar_optional(&mut **tx)
			.await?
	};
	Ok(found.is_some())
}

fn sorted(planned: &[Planned]) -> std::result::Result<Vec<Planned>, StagingError> {
	let mut unique: HashMap<Digest, u64> = HashMap::new();
	for item in planned {
		if let Some(size) = unique.insert(item.digest, item.size)
			&& size != item.size
		{
			return Err(StagingError::Integrity);
		}
	}
	let mut items: Vec<Planned> = unique
		.into_iter()
		.map(|(digest, size)| Planned { digest, size })
		.collect();
	items.sort_by_key(|item| *item.digest.as_bytes());
	Ok(items)
}

fn size_column(size: u64) -> std::result::Result<i64, StagingError> {
	i64::try_from(size).map_err(|_| StagingError::Other(Error::Invalid("OBJECT_LIMIT".into())))
}

struct NewReservation<'a> {
	id: Uuid,
	digest: &'a str,
	size: i64,
	generation: StorageGeneration,
	lease: Duration,
}

async fn insert_reservation(
	tx: &mut Transaction,
	tenant: &str,
	purpose: Purpose,
	owner: Uuid,
	new: &NewReservation<'_>,
) -> Result<()> {
	native::query(
		&Query::insert()
			.into_table(Alias::new("core_blob_uploads"))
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
			.values_expr(vec![
				Expr::value(new.id).into(),
				Expr::value(tenant).into(),
				Expr::value(new.size).into(),
				Expr::value(new.digest).into(),
				Expr::value(purpose.as_str()).into(),
				Expr::value(owner).into(),
				Expr::value(new.generation.get()).into(),
				lease_until(new.lease),
			])
			.map_err(Error::Invalid)?
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	Ok(())
}

/// One chunk's reservations, in the caller's transaction.
async fn reserve_in(
	tx: &mut Transaction,
	runtime: &Runtime,
	tenant: &str,
	purpose: Purpose,
	owner: Uuid,
	chunk: &[Planned],
	surviving: &HashMap<Digest, SurvivingOwner>,
) -> std::result::Result<Vec<Reserved>, StagingError> {
	for item in chunk {
		let hash = item.digest.to_string();
		lock_digest(tx, tenant, &hash).await?;
		refuse_deleting(tx, tenant, &hash).await?;
	}
	let mut reserved = Vec::with_capacity(chunk.len());
	for item in chunk {
		let hash = item.digest.to_string();
		let size = size_column(item.size)?;
		let (upload, generation) = match catalogued(tx, tenant, &hash).await? {
			Some((stored, _)) if stored != size => return Err(StagingError::Integrity),
			Some((_, generation)) => {
				let named = match surviving.get(&item.digest) {
					Some(candidate) => owner_names(tx, tenant, *candidate, &hash, false)
						.await?
						.then_some(*candidate),
					None => None,
				};
				if named.is_some() {
					reserved.push(Reserved {
						id: None,
						digest: item.digest,
						size: item.size,
						generation,
						upload: false,
						uploaded: false,
						lost: None,
						owner: named,
					});
					continue;
				}
				// A temporary pin of the catalogued generation.
				(false, generation)
			}
			None => (true, publication_generation(tx, tenant, &hash).await?),
		};
		let id = Uuid::new_v4();
		insert_reservation(
			tx,
			tenant,
			purpose,
			owner,
			&NewReservation {
				id,
				digest: &hash,
				size,
				generation,
				lease: purpose.lease(),
			},
		)
		.await?;
		reserved.push(Reserved {
			id: Some(id),
			digest: item.digest,
			size: item.size,
			generation,
			upload,
			uploaded: false,
			lost: None,
			owner: None,
		});
	}
	// A chunk of pins adds no bytes, so a Tenant over its limit keeps saving
	// what it already stores.
	if !reserved.iter().any(|item| item.upload) {
		return Ok(reserved);
	}
	// Admit the new rows against retained capacity. The check counts every
	// live reservation of an uncatalogued digest once, ours included.
	lock_upload_quota(tx, tenant).await?;
	runtime.check_upload_quota(tx, tenant, 0, true, 0).await?;
	Ok(reserved)
}

/// One chunk in its own short transaction.
#[allow(clippy::too_many_arguments)] // Each argument is one reservation input.
async fn reserve_chunk(
	runtime: &Runtime,
	pool: &Pool,
	outside: &mut OutsideTx,
	tenant: &str,
	purpose: Purpose,
	owner: Uuid,
	chunk: &[Planned],
	surviving: &HashMap<Digest, SurvivingOwner>,
) -> std::result::Result<Vec<Reserved>, StagingError> {
	let scope = TenancyScope::tenant(tenant)?;
	pool.scoped_with(outside, &scope, async |tx| {
		reserve_in(tx, runtime, tenant, purpose, owner, chunk, surviving)
			.await
			.map_err(Error::from)
	})
	.await
	.map_err(StagingError::from)
}

/// Step 1: reserve `planned` in chunks of [`CHUNK`]. A refusal of a later
/// chunk abandons the chunks already committed.
#[allow(clippy::too_many_arguments)] // Each argument is one reservation input.
pub(crate) async fn reserve(
	runtime: &Runtime,
	pool: &Pool,
	outside: &mut OutsideTx,
	tenant: &str,
	purpose: Purpose,
	owner: Uuid,
	planned: &[Planned],
	surviving: &HashMap<Digest, SurvivingOwner>,
) -> std::result::Result<Reservations, StagingError> {
	let mut reservations = Reservations {
		tenant: tenant.to_owned(),
		purpose,
		owner,
		items: Vec::new(),
	};
	for chunk in sorted(planned)?.chunks(CHUNK) {
		match reserve_chunk(
			runtime, pool, outside, tenant, purpose, owner, chunk, surviving,
		)
		.await
		{
			Ok(items) => reservations.items.extend(items),
			Err(error) => {
				if let Err(cleanup) = abandon(pool, outside, &reservations).await {
					tracing::warn!(error = %cleanup, "staging reservation cleanup pending");
				}
				return Err(error);
			}
		}
	}
	Ok(reservations)
}

/// The object of a pinned digest is gone: commit the pin to a generation
/// nothing used and return it. The caller stores the bytes there and calls
/// [`Reservations::record_repair`]. The lost generation is never written again,
/// because a delete of it may still be under way (ADR 0255 §1a).
pub(crate) async fn repair(
	pool: &Pool,
	outside: &mut OutsideTx,
	reservations: &mut Reservations,
	digest: Digest,
) -> std::result::Result<StorageGeneration, StagingError> {
	let scope = TenancyScope::tenant(&reservations.tenant)?;
	let tenant = reservations.tenant.clone();
	let item = reservations
		.items
		.iter_mut()
		.find(|item| item.digest == digest)
		.filter(|item| !item.upload && item.lost.is_none())
		.ok_or(StagingError::ReservationChanged)?;
	let id = item.id.ok_or(StagingError::ReservationChanged)?;
	let (lost, repair) = (item.generation, fresh_generation());
	let hash = digest.to_string();
	pool.scoped_with(outside, &scope, async |tx| {
		rebind_lost(tx, &tenant, &hash, id, lost, repair).await
	})
	.await?;
	item.generation = repair;
	item.lost = Some(lost);
	Ok(repair)
}

/// The reservations one [`Renewal`] extends together.
#[derive(Clone, Debug)]
pub(crate) struct Leases {
	pub(crate) tenant: String,
	pub(crate) purpose: Purpose,
	pub(crate) ids: Vec<Uuid>,
}

impl From<&Reservations> for Leases {
	fn from(reservations: &Reservations) -> Self {
		Self {
			tenant: reservations.tenant.clone(),
			purpose: reservations.purpose,
			ids: reservations.ids(),
		}
	}
}

/// Extend every reservation's lease. Refuses when any already lapsed.
#[cfg(test)]
pub(crate) async fn renew(
	pool: &Pool,
	outside: &mut OutsideTx,
	reservations: &Reservations,
) -> std::result::Result<(), StagingError> {
	extend(pool, outside, &reservations.into()).await
}

async fn extend(
	pool: &Pool,
	outside: &mut OutsideTx,
	leases: &Leases,
) -> std::result::Result<(), StagingError> {
	let ids = &leases.ids;
	if ids.is_empty() {
		return Ok(());
	}
	let scope = TenancyScope::tenant(&leases.tenant)?;
	pool.scoped_with(outside, &scope, async |tx| {
		let renewed = native::query(
			&Query::update()
				.table(Alias::new("core_blob_uploads"))
				.value_expr(
					Alias::new("lease_until"),
					lease_until(leases.purpose.lease()),
				)
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(&leases.tenant)))
				.and_where(Expr::col(Alias::new("id")).is_in(ids.iter().map(|id| Expr::value(*id))))
				.and_where(Expr::col(Alias::new("lease_until")).gt(now()))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?
		.rows_affected();
		if renewed != ids.len() as u64 {
			// Rolls the partial renewal back.
			return Err(StagingError::ReservationChanged.into());
		}
		Ok(())
	})
	.await
	.map_err(StagingError::from)
}

/// Extends the leases of a batch while its writer does blob I/O, which has no
/// upper bound on its length. A lease that lapsed under a slow upload would
/// let collection remove the bytes before promote names them. Dropping it, as
/// a cancelled writer does, ends the renewal.
pub(crate) struct Renewal {
	stop: watch::Sender<()>,
	task: IsolatedHandle<()>,
}

impl Renewal {
	pub(crate) fn start(pool: &Pool, outside: &mut OutsideTx, reservations: &Reservations) -> Self {
		Self::every(
			pool,
			outside,
			reservations,
			reservations.purpose.lease() / 3,
		)
	}

	pub(super) fn every(
		pool: &Pool,
		outside: &mut OutsideTx,
		reservations: &Reservations,
		every: Duration,
	) -> Self {
		Self::keep(pool, outside, reservations.into(), every)
	}

	/// Renew `leases` until this drops, however long their writer takes.
	pub(crate) fn hold(pool: &Pool, outside: &mut OutsideTx, leases: Leases) -> Self {
		let every = leases.purpose.lease() / 3;
		Self::keep(pool, outside, leases, every)
	}

	fn keep(pool: &Pool, outside: &mut OutsideTx, leases: Leases, every: Duration) -> Self {
		let (stop, mut stopped) = watch::channel(());
		let pool = pool.clone();
		let task = provider_io::beside_blob_io(outside, move |outside| {
			Box::pin(async move {
				// `changed` ends with an error once the writer drops `stop`.
				while tokio::time::timeout(every, stopped.changed())
					.await
					.is_err()
				{
					match extend(&pool, outside, &leases).await {
						Ok(()) => {}
						// Promote refuses the batch; nothing is left to extend.
						Err(StagingError::ReservationChanged) => return,
						// The lease outlasts two more tries.
						Err(error) => {
							tracing::warn!(%error, "staging reservation renewal failed");
						}
					}
				}
			})
		});
		Self { stop, task }
	}

	/// Stop renewing. Afterwards nothing else writes the reservations.
	pub(crate) async fn finish(self) {
		drop(self.stop);
		self.task.join().await;
	}
}

/// Step 2 for known digests: upload what is missing outside any
/// transaction with the caller's lent token, at most `concurrency` at once,
/// renewing the reservations meanwhile.
pub(crate) async fn upload(
	pool: &Pool,
	blobs: Arc<dyn BlobStore>,
	outside: &mut OutsideTx,
	reservations: &mut Reservations,
	source: Arc<dyn BlobSource>,
	concurrency: NonZeroUsize,
) -> std::result::Result<(), StagingError> {
	let every = reservations.purpose.lease() / 3;
	upload_renewing(
		pool,
		blobs,
		outside,
		reservations,
		source,
		concurrency,
		every,
	)
	.await
}

/// [`upload`] with its renewal period, which tests shorten.
pub(super) async fn upload_renewing(
	pool: &Pool,
	blobs: Arc<dyn BlobStore>,
	outside: &mut OutsideTx,
	reservations: &mut Reservations,
	source: Arc<dyn BlobSource>,
	concurrency: NonZeroUsize,
	every: Duration,
) -> std::result::Result<(), StagingError> {
	let plan = reservations.plan();
	if plan.is_empty() {
		return Ok(());
	}
	let renewal = Renewal::every(pool, outside, reservations, every);
	let outcomes = upload_missing(
		blobs,
		outside,
		&reservations.tenant,
		&plan,
		source,
		concurrency,
	)
	.await;
	renewal.finish().await;
	reservations.record_all(&outcomes?)
}

/// What promote did with each reservation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Promoted {
	/// Digests newly catalogued at their reserved generation.
	pub(crate) catalogued: Vec<Digest>,
	/// Digests another writer catalogued first at another generation: their
	/// reservations were expired so collection removes the redundant object.
	pub(crate) superseded: Vec<Digest>,
}

/// Take the digest locks of [`promote`]. A transaction that locks a Space, a
/// Layer or a Pod before it promotes calls this first, because digests come
/// before all of them (ADR 0256). Otherwise a busy digest refuses it.
pub(crate) async fn lock(tx: &mut Transaction, reservations: &Reservations) -> Result<()> {
	let mut digests: Vec<Digest> = reservations.items.iter().map(|item| item.digest).collect();
	digests.sort_by_key(|digest| *digest.as_bytes());
	for digest in digests {
		lock_digest(tx, &reservations.tenant, &digest.to_string()).await?;
	}
	Ok(())
}

/// Step 3, in the caller's transaction, before it records the durable
/// references that take over from the reservations.
pub(crate) async fn promote(
	tx: &mut Transaction,
	reservations: &Reservations,
) -> std::result::Result<Promoted, StagingError> {
	let tenant = reservations.tenant.as_str();
	let mut items: Vec<&Reserved> = reservations.items.iter().collect();
	items.sort_by_key(|item| *item.digest.as_bytes());
	lock(tx, reservations).await?;
	for item in &items {
		refuse_deleting(tx, tenant, &item.digest.to_string()).await?;
	}
	let mut promoted = Promoted::default();
	let mut consumed = Vec::new();
	let mut superseded = Vec::new();
	let mut charge: i64 = 0;
	for item in items {
		let hash = item.digest.to_string();
		let size = size_column(item.size)?;
		match item.id {
			Some(id) => {
				let mut reservation = Query::select();
				reservation
					.columns(
						["digest", "size", "storage_generation", "purpose", "owner_id"]
							.map(Alias::new),
					)
					.from(Alias::new("core_blob_uploads"))
					.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
					.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
					// A lapsed reservation already belongs to the reaper.
					.and_where(Expr::col(Alias::new("lease_until")).gt(now()));
				// Fence the expiry reaper, which skips locked rows.
				let row = lock_order::late::query_optional(
					tx.as_mut(),
					LockResource::CoreBlobUploads,
					vec![LockKey::Uuid(id)],
					LockMode::Update,
					reservation,
				)
				.await?
				.map(|row| {
					Ok::<(Option<String>, i64, Option<i64>, String, Option<Uuid>), Error>((
						row.try_get("digest")?,
						row.try_get("size")?,
						row.try_get("storage_generation")?,
						row.try_get("purpose")?,
						row.try_get("owner_id")?,
					))
				})
				.transpose()?;
				let expected = (
					Some(hash.clone()),
					size,
					Some(item.generation.get()),
					reservations.purpose.as_str().to_owned(),
					Some(reservations.owner),
				);
				if row.as_ref() != Some(&expected) {
					return Err(StagingError::ReservationChanged);
				}
			}
			None => {
				let owner = item.owner.ok_or(StagingError::ReservationChanged)?;
				if !owner_names(tx, tenant, owner, &hash, true).await? {
					return Err(StagingError::ReservationChanged);
				}
			}
		}
		match catalogued(tx, tenant, &hash).await? {
			Some((stored, _)) if stored != size => return Err(StagingError::Integrity),
			Some((_, generation)) => {
				if item.upload && generation != item.generation {
					// Another writer catalogued the digest first. Keep its
					// row; our object at the reserved generation is now
					// redundant, and expiring the reservation hands it to
					// the collector's generation-precise release.
					superseded.extend(item.id);
					promoted.superseded.push(item.digest);
				} else if let Some(lost) = item.lost {
					if !item.uploaded {
						return Err(StagingError::ReservationChanged);
					}
					if generation == lost {
						replace_lost(tx, tenant, &hash, lost, item.generation).await?;
						consumed.extend(item.id);
					} else {
						// Another repair won; ours is redundant.
						superseded.extend(item.id);
						promoted.superseded.push(item.digest);
					}
				} else if generation != item.generation {
					// The pinned key is no longer the catalogued one.
					return Err(StagingError::ReservationChanged);
				} else {
					consumed.extend(item.id);
				}
			}
			None => {
				if !item.upload || !item.uploaded {
					// Bytes were never proven at the reserved key, or a pinned
					// row vanished: the reservation no longer protects them.
					return Err(StagingError::ReservationChanged);
				}
				native::query(
					&Query::insert()
						.into_table(Alias::new("core_blobs"))
						.columns(["tenant", "digest", "size", "storage_generation"].map(Alias::new))
						.values(vec![
							tenant.into(),
							hash.clone().into(),
							size.into(),
							item.generation.get().into(),
						])
						.map_err(|error| StagingError::Other(Error::Invalid(error)))?
						.to_string(PostgresQueryBuilder),
				)
				.execute(&mut **tx)
				.await?;
				charge = charge.checked_add(size).ok_or_else(|| {
					StagingError::QuotaBlocked(
						"STORAGE_QUOTA: the write exceeds any storage".into(),
					)
				})?;
				consumed.extend(item.id);
				promoted.catalogued.push(item.digest);
			}
		}
	}
	if charge > 0 {
		Runtime::adjust_quota_with_deployment_tx(tx, tenant, charge, "used_bytes", false, 0)
			.await?;
	}
	if !consumed.is_empty() {
		native::query(
			&Query::delete()
				.from_table(Alias::new("core_blob_uploads"))
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
				.and_where(
					Expr::col(Alias::new("id")).is_in(consumed.iter().map(|id| Expr::value(*id))),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?;
	}
	if !superseded.is_empty() {
		expire(tx, tenant, superseded).await?;
	}
	Ok(promoted)
}

/// End the lease of each reservation so that the reaper releases it. Returns
/// how many of them still existed.
pub(crate) async fn expire(tx: &mut Transaction, tenant: &str, ids: Vec<Uuid>) -> Result<u64> {
	let expired = native::query(
		&Query::update()
			.table(Alias::new("core_blob_uploads"))
			.value_expr(Alias::new("lease_until"), now())
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
			.and_where(Expr::col(Alias::new("id")).is_in(ids.iter().map(|id| Expr::value(*id))))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **tx)
	.await?;
	Ok(expired.rows_affected())
}

/// Give up every reservation of the batch by expiring it. The expiry reaper
/// (`reap_transfers`, every minute) then releases each one through the
/// collector's generation-precise path, deleting an object nothing else
/// needs. Releasing here instead would run blob I/O on the caller's task,
/// which in the outbox carries sibling commands' transactions.
///
/// A writer that was suspended past its lease may finish an upload after the
/// reaper released its reservation and deleted the generation. Such a late
/// object has neither a reservation nor a catalogue row, so its reservation is
/// recorded again, already expired, for the reaper to find.
pub(crate) async fn abandon(
	pool: &Pool,
	outside: &mut OutsideTx,
	reservations: &Reservations,
) -> Result<()> {
	let scope = TenancyScope::tenant(&reservations.tenant)?;
	let reserved: Vec<&Reserved> = reservations
		.items
		.iter()
		.filter(|item| item.id.is_some())
		.collect();
	for chunk in reserved.chunks(CHUNK) {
		pool.scoped_with(outside, &scope, async |tx| {
			let ids: Vec<Uuid> = chunk.iter().filter_map(|item| item.id).collect();
			expire(tx, &reservations.tenant, ids.clone()).await?;
			let kept: Vec<Uuid> = native::query_scalar(
				&Query::select()
					.column(Alias::new("id"))
					.from(Alias::new("core_blob_uploads"))
					.and_where(
						Expr::col(Alias::new("tenant")).eq(Expr::value(&reservations.tenant)),
					)
					.and_where(Expr::col(Alias::new("id")).is_in(ids.into_iter().map(Expr::value)))
					.to_string(PostgresQueryBuilder),
			)
			.scalar_all(&mut **tx)
			.await?;
			for item in chunk {
				let released = item.id.is_some_and(|id| !kept.contains(&id));
				// A put that ended in an error may still have stored bytes.
				if released && (item.upload || item.lost.is_some()) {
					record_late(tx, reservations, item).await?;
				}
			}
			Ok(())
		})
		.await?;
	}
	Ok(())
}

/// Record the released reservation of `item` again unless its generation is
/// catalogued, by this batch's own promote or by a writer that shared it.
async fn record_late(
	tx: &mut Transaction,
	reservations: &Reservations,
	item: &Reserved,
) -> Result<()> {
	let hash = item.digest.to_string();
	if let Some((_, generation)) = catalogued(tx, &reservations.tenant, &hash).await?
		&& generation == item.generation
	{
		return Ok(());
	}
	let Some(id) = item.id else {
		return Ok(());
	};
	insert_reservation(
		tx,
		&reservations.tenant,
		reservations.purpose,
		reservations.owner,
		&NewReservation {
			id,
			digest: &hash,
			size: size_column(item.size)?,
			generation: item.generation,
			lease: Duration::ZERO,
		},
	)
	.await
}
