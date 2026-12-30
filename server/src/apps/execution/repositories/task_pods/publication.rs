//! Space Base versions computed and stored outside any transaction, then
//! recorded in one (ADR 0255 §1b).
//!
//! A [`Draft`] is the only place a Task Layer publication reads or writes
//! blobs. It holds what the publication adds in memory, so a later step of
//! the same computation can read a blob an earlier one merged, and
//! [`Draft::stage`] reserves and uploads it. The transaction that locks the
//! Space again receives only [`Staged`] and [`NewVersion`]: neither holds a
//! `BlobStore`.
use super::{bases, fold::Files};
use crate::{
	Error, Result,
	apps::execution::{
		models::task_pods::SpaceBaseVersion,
		repositories::blob_fencing::{
			DELETING,
			staging::{self, Planned, Purpose, Reservations},
		},
	},
	database::{
		native::{self, Pool, Transaction},
		provider_io,
	},
	store::Store,
};
use aidash_application::{
	OutsideTx,
	ports::blob_store::{BlobReader, BlobSource, BlobStore},
	tenancy::TenancyScope,
};
use aidash_domain::{capabilities::Digest, scratch::space_base::SpaceBaseManifest};
use reinhardt::query::{
	Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};
use sha2::{Digest as _, Sha256};
use std::{
	collections::{BTreeSet, HashMap},
	num::NonZeroUsize,
	sync::Arc,
};
use uuid::Uuid;

/// Uploads in flight while a draft's new blobs are staged.
const UPLOADS: NonZeroUsize = NonZeroUsize::new(4).unwrap();

pub(super) fn sha(bytes: &[u8]) -> Digest {
	Digest::from_bytes(Sha256::digest(bytes).into())
}

/// Whether another attempt over fresh inputs can succeed where `error`
/// stopped one: a blob being collected, a lapsed reservation or a row that
/// changed.
pub(super) fn contended(error: &Error) -> bool {
	match error {
		Error::TransactionPending => true,
		Error::Conflict(message) => {
			message.starts_with(DELETING) || message == "UPLOAD_RESERVATION_CHANGED"
		}
		_ => false,
	}
}

/// A Space Base version whose manifest is staged but not recorded yet.
#[derive(Clone, Debug)]
pub(super) struct NewVersion {
	pub digest: Digest,
	bytes: u64,
	members: BTreeSet<String>,
	pub files: Arc<Files>,
}

impl NewVersion {
	/// Record the version, not current, in the transaction that promoted its
	/// manifest and still sees every other member owned.
	pub(super) async fn record(
		&self,
		tx: &mut Transaction,
		tenant: &str,
		space: Uuid,
	) -> Result<SpaceBaseVersion> {
		bases::record_prepared(
			&mut **tx,
			tenant,
			space,
			self.digest,
			self.bytes,
			self.members.clone(),
		)
		.await
	}
}

/// The blobs one publication reads and adds.
pub(super) struct Draft {
	store: Store,
	blobs: Arc<dyn BlobStore>,
	tenant: String,
	memory: HashMap<Digest, Arc<Vec<u8>>>,
}

impl Draft {
	/// Refuses a caller that holds a transaction open.
	pub(super) async fn new(store: &Store, tenant: &str) -> Result<Self> {
		provider_io::require_no_transaction("Space Base publication");
		Ok(Self {
			store: store.clone(),
			blobs: store.capabilities.blob_store().await?,
			tenant: tenant.to_owned(),
			memory: HashMap::new(),
		})
	}

	/// Whether the draft adds nothing.
	pub(super) fn is_empty(&self) -> bool {
		self.memory.is_empty()
	}

	pub(super) fn blobs(&self) -> &dyn BlobStore {
		self.blobs.as_ref()
	}

	pub(super) fn tenant(&self) -> &str {
		&self.tenant
	}

	/// The files of a recorded version.
	pub(super) async fn files(&self, version: &SpaceBaseVersion) -> Result<Files> {
		super::fold::load_base_with(
			self.blobs(),
			&self.tenant,
			&version.digest,
			version.manifest_bytes as u64,
		)
		.await
	}

	/// The bytes of a stored blob, or of one this draft added.
	pub(super) async fn read(&self, digest: Digest, limit: u64) -> Result<Vec<u8>> {
		if let Some(bytes) = self.memory.get(&digest) {
			if bytes.len() as u64 > limit {
				return Err(Error::Invalid("Fold input exceeds its size limit".into()));
			}
			return Ok(bytes.as_ref().clone());
		}
		super::fold::blob_with(self.blobs(), &self.tenant, digest, limit).await
	}

	pub(super) fn add(&mut self, bytes: Vec<u8>) -> Digest {
		let digest = sha(&bytes);
		self.memory.entry(digest).or_insert_with(|| Arc::new(bytes));
		digest
	}

	/// A version of `files`, whose manifest the draft adds.
	pub(super) fn version(&mut self, files: Files) -> Result<NewVersion> {
		let manifest = SpaceBaseManifest::new(files.clone())?;
		let bytes = manifest.canonical_bytes();
		let length = bytes.len() as u64;
		Ok(NewVersion {
			digest: self.add(bytes),
			bytes: length,
			members: manifest.files().map(|(_, d)| d.to_string()).collect(),
			files: Arc::new(files),
		})
	}

	/// The size of each of `digests` this draft added or the catalogue knows.
	/// The others are left out.
	pub(super) async fn sizes(
		&self,
		outside: &mut aidash_application::OutsideTx,
		digests: impl IntoIterator<Item = Digest>,
	) -> Result<HashMap<Digest, u64>> {
		let mut sizes = HashMap::new();
		let mut stored = BTreeSet::new();
		for digest in digests {
			match self.memory.get(&digest) {
				Some(bytes) => {
					sizes.insert(digest, bytes.len() as u64);
				}
				None => {
					stored.insert(digest.to_string());
				}
			}
		}
		if stored.is_empty() {
			return Ok(sizes);
		}
		let stored: Vec<_> = stored.into_iter().collect();
		let mut tx = self
			.store
			.control_pool
			.begin_with(outside, &TenancyScope::tenant(&self.tenant)?)
			.await?;
		for chunk in stored.chunks(staging::CHUNK) {
			sizes.extend(catalogued(&mut tx, &self.tenant, chunk).await?);
		}
		tx.commit().await?;
		Ok(sizes)
	}

	/// Reserve and upload what the draft added, and pin `pins`: stored blobs
	/// the new versions name that no version the caller locks again owns.
	/// `missing` is the refusal when a pinned blob is not stored.
	pub(super) async fn stage(
		self,
		purpose: Purpose,
		pins: BTreeSet<Digest>,
		missing: &'static str,
	) -> Result<Staged> {
		let Self {
			store,
			blobs,
			tenant,
			memory,
		} = self;
		let pool = store.control_pool.clone();
		let reservations = provider_io::blob_io(move |outside| {
			Box::pin(async move {
				stage_in(
					&store, blobs, outside, &tenant, purpose, pins, memory, missing,
				)
				.await
			})
		})
		.await?;
		Ok(Staged { pool, reservations })
	}
}

async fn catalogued(
	tx: &mut Transaction,
	tenant: &str,
	digests: &[String],
) -> Result<Vec<(Digest, u64)>> {
	native::query_as::<(String, i64)>(
		&Query::select()
			.columns(["digest", "size"])
			.from("core_blobs")
			.and_where(Expr::col("tenant").eq(tenant.to_owned()))
			.and_where(Expr::col("digest").is_in(digests.iter().cloned()))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["digest", "size"])
	.fetch_all(&mut **tx)
	.await?
	.into_iter()
	.map(|(digest, size)| {
		Ok((
			digest
				.parse()
				.map_err(|_| Error::Invalid("invalid catalogued digest".into()))?,
			u64::try_from(size)
				.map_err(|_| Error::Conflict("invalid catalogued blob size".into()))?,
		))
	})
	.collect()
}

#[allow(clippy::too_many_arguments)] // Each argument is one staging input.
async fn stage_in(
	store: &Store,
	blobs: Arc<dyn BlobStore>,
	outside: &mut OutsideTx,
	tenant: &str,
	purpose: Purpose,
	pins: BTreeSet<Digest>,
	memory: HashMap<Digest, Arc<Vec<u8>>>,
	missing: &'static str,
) -> Result<Reservations> {
	let mut planned: Vec<Planned> = memory
		.iter()
		.map(|(digest, bytes)| Planned {
			digest: *digest,
			size: bytes.len() as u64,
		})
		.collect();
	let pins: Vec<String> = pins
		.into_iter()
		.filter(|digest| !memory.contains_key(digest))
		.map(|digest| digest.to_string())
		.collect();
	for chunk in pins.chunks(staging::CHUNK) {
		let sizes = store
			.control_pool
			.scoped_with(outside, &TenancyScope::tenant(tenant)?, async |tx| {
				catalogued(tx, tenant, chunk).await
			})
			.await?;
		if sizes.len() != chunk.len() {
			return Err(Error::NotFound(missing.into()));
		}
		planned.extend(
			sizes
				.into_iter()
				.map(|(digest, size)| Planned { digest, size }),
		);
	}
	let mut reservations = staging::reserve(
		&store.capabilities,
		&store.control_pool,
		outside,
		tenant,
		purpose,
		Uuid::new_v4(),
		&planned,
		&HashMap::new(),
	)
	.await?;
	if let Err(error) = staging::upload(
		&store.control_pool,
		blobs,
		outside,
		&mut reservations,
		Arc::new(Memory(memory)),
		UPLOADS,
	)
	.await
	{
		if let Err(cleanup) = staging::abandon(&store.control_pool, outside, &reservations).await {
			tracing::warn!(error = %cleanup, "Space Base reservations left to lapse");
		}
		return Err(error.into());
	}
	Ok(reservations)
}

/// Blobs a draft added, held in memory.
struct Memory(HashMap<Digest, Arc<Vec<u8>>>);

#[async_trait::async_trait]
impl BlobSource for Memory {
	async fn open(&self, digest: Digest, _size: u64) -> aidash_application::Result<BlobReader> {
		let bytes = self
			.0
			.get(&digest)
			.ok_or_else(|| aidash_application::Error::NotFound(format!("drafted blob {digest}")))?;
		Ok(Box::pin(std::io::Cursor::new(bytes.as_ref().clone())))
	}
}

/// A draft whose bytes are proven at their reserved keys.
#[derive(Clone)]
pub(super) struct Staged {
	pool: Pool,
	reservations: Reservations,
}

impl std::fmt::Debug for Staged {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.debug_tuple("Staged").field(&self.reservations).finish()
	}
}

impl Staged {
	/// Take the digest locks [`Self::promote`] needs. They come before the
	/// Space (ADR 0256), so a transaction that locks the Space calls this first.
	pub(super) async fn lock(&self, tx: &mut Transaction) -> Result<()> {
		staging::lock(tx, &self.reservations).await
	}

	/// Catalogue the bytes in the caller's transaction, before it records the
	/// versions that name them.
	pub(super) async fn promote(&self, tx: &mut Transaction) -> Result<()> {
		staging::promote(tx, &self.reservations)
			.await
			.map_err(Error::from)?;
		Ok(())
	}

	/// Expire the reservations a transaction did not promote; collection
	/// removes what nothing else needs. Promoted ones are gone, so this is a
	/// no-op after a commit. Runs outside any transaction. A failure is
	/// logged rather than returned over the publication's own outcome: an
	/// unexpired reservation still lapses with its lease.
	pub(super) async fn release(self) {
		let Self { pool, reservations } = self;
		let released = provider_io::blob_io(move |outside| {
			Box::pin(async move { staging::abandon(&pool, outside, &reservations).await })
		})
		.await;
		if let Err(error) = released {
			tracing::warn!(
				%error,
				"could not expire Space Base reservations; their lease lapses"
			);
		}
	}
}

/// Seed a released Task Layer backed by real catalogued blobs and a recorded
/// Space Base version manifest for integration test seams. Not a production
/// entry point.
pub(crate) async fn seed_saved_layer(
	outside: &mut OutsideTx,
	store: &Store,
	tenant: &str,
	space: Uuid,
	task_id: Uuid,
	files: std::collections::BTreeMap<String, Vec<u8>>,
) -> Result<Uuid> {
	use chrono::Utc;
	use reinhardt::query::Alias;

	let mut draft = Draft::new(store, tenant).await?;
	let mut manifest_files = Files::new();
	for (path, bytes) in files {
		let digest = draft.add(bytes);
		manifest_files.insert(path, digest);
	}
	let is_empty = manifest_files.is_empty();
	let next = draft.version(manifest_files)?;
	let staged = draft
		.stage(Purpose::SpaceBase, BTreeSet::new(), "fixture saved layer")
		.await?;
	let scope = TenancyScope::tenant(tenant)?;
	let layer_id = Uuid::new_v4();
	store
		.control_pool
		.scoped_with(outside, &scope, async |tx| {
			super::locks::space(&mut **tx, tenant, space).await?;
			staged.promote(tx).await?;
			let version = next.record(tx, tenant, space).await?;
			// orm-query-exception: test seam inserts execution_task_layers relying on schema defaults for omitted lifecycle columns
			let mut insert = Query::insert();
			insert
				.into_table(Alias::new("execution_task_layers"))
				.columns(
					[
						"id",
						"tenant",
						"scratch_space_id",
						"task_id",
						"task_generation",
						"base_version_id",
						"result_version_id",
						"storage_bytes",
						"last_active_at",
						"state",
						"outcome",
						"has_volume",
					]
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(layer_id),
					Expr::value(tenant.to_owned()),
					Expr::value(space),
					Expr::value(task_id),
					Expr::value(1_i64),
					Expr::value(version.id),
					Expr::value((!is_empty).then_some(version.id)),
					Expr::value(1_i64 << 20),
					Expr::value(Utc::now()),
					Expr::value("released"),
					Expr::value(if is_empty { "empty" } else { "saved" }),
					Expr::value(false),
				]);
			native::query(&insert.to_string(PostgresQueryBuilder))
				.execute(&mut **tx)
				.await?;
			Ok(())
		})
		.await?;
	Ok(layer_id)
}

/// Test fixtures: versions stored the way production stores them.
#[cfg(test)]
pub(crate) mod fixtures {
	use super::*;
	use crate::apps::execution::repositories::task_pods::locks;
	use crate::database::fixture::PoolFixture as _;

	/// Store `contents` outside any transaction and keep them catalogued.
	pub(crate) async fn store_blobs(
		store: &Store,
		tenant: &str,
		contents: impl IntoIterator<Item = Vec<u8>>,
	) -> Vec<Digest> {
		let mut draft = Draft::new(store, tenant).await.unwrap();
		let digests = contents.into_iter().map(|bytes| draft.add(bytes)).collect();
		let staged = draft
			.stage(Purpose::SpaceBase, BTreeSet::new(), "fixture blob")
			.await
			.unwrap();
		let mut tx = store
			.control_pool
			.begin(&TenancyScope::tenant(tenant).unwrap())
			.await
			.unwrap();
		staged.promote(&mut tx).await.unwrap();
		tx.commit().await.unwrap();
		digests
	}

	/// Store `files` as a version of `space`, current when asked, over blobs
	/// already catalogued.
	pub(crate) async fn store_version(
		store: &Store,
		tenant: &str,
		space: Uuid,
		files: Files,
		current: bool,
	) -> SpaceBaseVersion {
		let mut draft = Draft::new(store, tenant).await.unwrap();
		let pins = files.values().copied().collect();
		let next = draft.version(files).unwrap();
		let staged = draft
			.stage(Purpose::SpaceBase, pins, "fixture member")
			.await
			.unwrap();
		let mut tx = store
			.control_pool
			.begin(&TenancyScope::tenant(tenant).unwrap())
			.await
			.unwrap();
		locks::space(&mut *tx, tenant, space).await.unwrap();
		staged.promote(&mut tx).await.unwrap();
		let version = if current {
			let prior = bases::current_version(&mut *tx, space).await.unwrap();
			bases::swap(&mut tx, tenant, space, prior, &next)
				.await
				.unwrap()
		} else {
			next.record(&mut tx, tenant, space).await.unwrap()
		};
		tx.commit().await.unwrap();
		version
	}
}
