//! Collection and staging against a real database: markers fence
//! publication, a delayed delete never reaches a newer generation, an
//! uncertain delete is reconciled once, reservations converge and expire,
//! Tenants never share fences, and quota refusals stay recoverable.
use super::{
	DELETING,
	deletion::{self, Collection, Marked},
	staging::{self, OwnerTable, Planned, Purpose, Reservations, StagingError, SurvivingOwner},
};
use crate::database::fixture::PoolFixture as _;
use crate::database::test_root;
use crate::{
	apps::execution::{
		capabilities::services::core::Runtime,
		repositories::capability_objects::{
			NewObject, SealedObject, digest as hash_of,
			transfer::{Reservation, Stored},
		},
		test_database::{DatabaseFixture, database},
	},
	database::{native, provider_io::blob_io},
	store::Store,
};
use aidash_application::{
	ports::blob_store::{
		BlobReader, BlobSource, BlobStore, FencedBlobs as _, OutsideIo, PutResult, StagedBlob,
		StorageGeneration, memory::MemoryBlobStore,
	},
	tenancy::{DeploymentScopeReason, TenancyScope},
};
use aidash_domain::{capabilities::Digest, nodes::DeploymentId};
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};
use std::{
	collections::HashMap,
	num::NonZeroUsize,
	ops::Range,
	sync::{
		Arc, Mutex,
		atomic::{AtomicUsize, Ordering},
	},
	time::Duration,
};
use tokio::{sync::Notify, time::timeout};
use uuid::Uuid;

const WAIT: Duration = Duration::from_secs(10);
const MAINTENANCE: TenancyScope =
	TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);

/// Holds one physical delete until released.
#[derive(Default)]
struct Gate {
	entered: Notify,
	release: Notify,
}

/// An in-memory store whose generation deletes can be held or failed.
#[derive(Default)]
struct FaultyBlobs {
	inner: MemoryBlobStore,
	failing_deletes: AtomicUsize,
	gate: Mutex<Option<Arc<Gate>>>,
}

impl FaultyBlobs {
	fn hold_next_delete(&self) -> Arc<Gate> {
		let gate = Arc::new(Gate::default());
		*self.gate.lock().unwrap() = Some(gate.clone());
		gate
	}

	fn fail_next_delete(&self) {
		self.failing_deletes.store(1, Ordering::SeqCst);
	}
}

#[async_trait::async_trait]
impl BlobStore for FaultyBlobs {
	async fn put_if_absent(
		&self,
		tenant: &str,
		digest: Digest,
		size: u64,
		input: BlobReader,
	) -> aidash_application::Result<PutResult> {
		self.inner.put_if_absent(tenant, digest, size, input).await
	}

	async fn get(
		&self,
		tenant: &str,
		digest: Digest,
		range: Option<Range<u64>>,
	) -> aidash_application::Result<Option<BlobReader>> {
		self.inner.get(tenant, digest, range).await
	}

	async fn exists(&self, tenant: &str, digest: Digest) -> aidash_application::Result<bool> {
		self.inner.exists(tenant, digest).await
	}

	async fn delete(&self, tenant: &str, digest: Digest) -> aidash_application::Result<()> {
		self.inner.delete(tenant, digest).await
	}

	async fn delete_tenant(&self, tenant: &str) -> aidash_application::Result<()> {
		self.inner.delete_tenant(tenant).await
	}

	async fn put_if_absent_at(
		&self,
		io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		size: u64,
		generation: StorageGeneration,
		input: BlobReader,
	) -> aidash_application::Result<PutResult> {
		self.inner
			.put_if_absent_at(io, tenant, digest, size, generation, input)
			.await
	}

	async fn get_at(
		&self,
		io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: StorageGeneration,
		range: Option<Range<u64>>,
	) -> aidash_application::Result<Option<BlobReader>> {
		self.inner
			.get_at(io, tenant, digest, generation, range)
			.await
	}

	async fn exists_at(
		&self,
		io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: StorageGeneration,
	) -> aidash_application::Result<bool> {
		self.inner.exists_at(io, tenant, digest, generation).await
	}

	async fn delete_at(
		&self,
		io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: StorageGeneration,
	) -> aidash_application::Result<()> {
		let gate = self.gate.lock().unwrap().take();
		if let Some(gate) = gate {
			gate.entered.notify_one();
			gate.release.notified().await;
		}
		if self
			.failing_deletes
			.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
				left.checked_sub(1)
			})
			.is_ok()
		{
			return Err(aidash_application::Error::Conflict(
				"the object store did not confirm the delete".into(),
			));
		}
		self.inner.delete_at(io, tenant, digest, generation).await
	}

	async fn stage_stream_at(
		&self,
		io: OutsideIo<'_>,
		tenant: &str,
		input: BlobReader,
	) -> aidash_application::Result<StagedBlob> {
		self.inner.stage_stream_at(io, tenant, input).await
	}

	async fn publish_staged_at(
		&self,
		io: OutsideIo<'_>,
		staged: StagedBlob,
		generation: StorageGeneration,
	) -> aidash_application::Result<PutResult> {
		self.inner.publish_staged_at(io, staged, generation).await
	}

	async fn abort_staged_at(
		&self,
		io: OutsideIo<'_>,
		staged: StagedBlob,
	) -> aidash_application::Result<()> {
		self.inner.abort_staged_at(io, staged).await
	}
}

/// The bytes a staging upload reads.
struct Bytes(HashMap<Digest, Vec<u8>>);

#[async_trait::async_trait]
impl BlobSource for Bytes {
	async fn open(&self, digest: Digest, _size: u64) -> aidash_application::Result<BlobReader> {
		let bytes = self
			.0
			.get(&digest)
			.cloned()
			.ok_or_else(|| aidash_application::Error::NotFound(digest.to_string()))?;
		Ok(Box::pin(std::io::Cursor::new(bytes)))
	}
}

struct Rig {
	store: Store,
	blobs: Arc<FaultyBlobs>,
	_root: tempfile::TempDir,
}

async fn rig(db: &DatabaseFixture, tenants: &[&str]) -> Rig {
	for tenant in tenants {
		db.tenant(tenant).await;
	}
	let mut store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://blob-fencing").unwrap(),
	)
	.await
	.unwrap();
	let root = tempfile::tempdir().unwrap();
	let mut profile = (*store.capabilities.0).clone();
	profile.storage = root.path().to_owned();
	let blobs = Arc::new(FaultyBlobs::default());
	store.capabilities = Runtime::new(profile)
		.unwrap()
		.with_blob_store(blobs.clone());
	Rig {
		store,
		blobs,
		_root: root,
	}
}

fn digest(bytes: &[u8]) -> Digest {
	hash_of(bytes).parse().unwrap()
}

fn scope(tenant: &str) -> TenancyScope {
	TenancyScope::tenant(tenant).unwrap()
}

impl Rig {
	fn dyn_blobs(&self) -> Arc<dyn BlobStore> {
		self.blobs.clone()
	}

	/// Step 1 on its own task root, which lends the token.
	async fn reserve_with(
		&self,
		tenant: &str,
		purpose: Purpose,
		owner: Uuid,
		bytes: &[u8],
		surviving: &HashMap<Digest, SurvivingOwner>,
	) -> Result<Reservations, StagingError> {
		self.reserve_planned(tenant, purpose, owner, &[bytes], surviving)
			.await
	}

	async fn reserve_planned(
		&self,
		tenant: &str,
		purpose: Purpose,
		owner: Uuid,
		payloads: &[&[u8]],
		surviving: &HashMap<Digest, SurvivingOwner>,
	) -> Result<Reservations, StagingError> {
		let runtime = self.store.capabilities.clone();
		let pool = self.store.pool.clone();
		let tenant = tenant.to_owned();
		let planned: Vec<Planned> = payloads
			.iter()
			.map(|bytes| Planned {
				digest: digest(bytes),
				size: bytes.len() as u64,
			})
			.collect();
		let surviving = surviving.clone();
		blob_io(move |outside| {
			Box::pin(async move {
				staging::reserve(
					&runtime, &pool, outside, &tenant, purpose, owner, &planned, &surviving,
				)
				.await
			})
		})
		.await
	}

	async fn renew(&self, reservations: &Reservations) -> Result<(), StagingError> {
		let pool = self.store.pool.clone();
		let reservations = reservations.clone();
		blob_io(move |outside| {
			Box::pin(async move { staging::renew(&pool, outside, &reservations).await })
		})
		.await
	}

	async fn abandon(&self, reservations: &Reservations) {
		let pool = self.store.pool.clone();
		let reservations = reservations.clone();
		blob_io(move |outside| {
			Box::pin(async move { staging::abandon(&pool, outside, &reservations).await })
		})
		.await
		.unwrap();
	}

	async fn reserve(
		&self,
		tenant: &str,
		purpose: Purpose,
		bytes: &[u8],
	) -> Result<Reservations, StagingError> {
		self.reserve_with(tenant, purpose, Uuid::new_v4(), bytes, &HashMap::new())
			.await
	}

	/// Step 2 on its own task root, as a writer without a token would.
	async fn upload(&self, reservations: Reservations, bytes: &[u8]) -> Reservations {
		self.upload_all(reservations, &[bytes]).await
	}

	/// Step 2 for several digests, at most four uploads at once.
	async fn upload_all(&self, mut reservations: Reservations, payloads: &[&[u8]]) -> Reservations {
		let blobs = self.dyn_blobs();
		let source: Arc<dyn BlobSource> = Arc::new(Bytes(
			payloads
				.iter()
				.map(|bytes| (digest(bytes), bytes.to_vec()))
				.collect(),
		));
		let pool = self.store.pool.clone();
		let (reservations, result) = blob_io(move |outside| {
			Box::pin(async move {
				let result = staging::upload(
					&pool,
					blobs,
					outside,
					&mut reservations,
					source,
					NonZeroUsize::new(4).unwrap(),
				)
				.await;
				(reservations, result)
			})
		})
		.await;
		result.unwrap();
		reservations
	}

	async fn promote(
		&self,
		reservations: &Reservations,
	) -> Result<staging::Promoted, StagingError> {
		let mut tx = self
			.store
			.pool
			.begin(&scope(reservations.tenant()))
			.await
			.unwrap();
		match staging::promote(&mut tx, reservations).await {
			Ok(promoted) => {
				tx.commit().await.unwrap();
				Ok(promoted)
			}
			Err(error) => {
				tx.rollback().await.unwrap();
				Err(error)
			}
		}
	}

	/// Reserve, upload and promote `bytes`; returns the catalogued generation.
	async fn publish(&self, tenant: &str, bytes: &[u8]) -> StorageGeneration {
		let reserved = self
			.reserve(tenant, Purpose::Snapshot, bytes)
			.await
			.unwrap();
		let uploaded = self.upload(reserved, bytes).await;
		let promoted = self.promote(&uploaded).await.unwrap();
		assert_eq!(promoted.catalogued, vec![digest(bytes)]);
		self.catalogued(tenant, digest(bytes))
			.await
			.expect("a staged publication is catalogued")
	}

	/// Store an object's bytes that no row names yet.
	async fn object_seal(&self, tenant: &str, bytes: &[u8]) -> crate::Result<SealedObject> {
		let store = self.store.clone();
		let (tenant, bytes) = (tenant.to_owned(), bytes.to_vec());
		blob_io(move |outside| {
			Box::pin(async move {
				store
					.capabilities
					.stage_bytes(
						outside,
						&store.pool,
						&tenant,
						NewObject {
							area: None,
							kind: "thread_attachment",
							size: bytes.len() as u64,
							grandfather_existing: false,
						},
						&bytes,
						Some(&hash_of(&bytes)),
					)
					.await
			})
		})
		.await
	}

	/// Publish through the object path; returns the object's id.
	async fn object_publish(&self, tenant: &str, bytes: &[u8]) -> crate::Result<Uuid> {
		let sealed = self.object_seal(tenant, bytes).await?;
		let mut tx = self.store.control_pool.begin(&scope(tenant)).await.unwrap();
		let (id, _) = match sealed.publish_in(tx.as_mut(), tenant).await {
			Ok(published) => published,
			Err(error) => {
				tx.rollback().await.unwrap();
				return Err(error);
			}
		};
		tx.commit().await.unwrap();
		// Dropping the pending object releases its `object` reservation on a
		// background task; wait so later assertions see settled rows.
		self.object_reservations_settle(tenant).await;
		Ok(id)
	}

	async fn object_reservations_settle(&self, tenant: &str) {
		timeout(WAIT, async {
			let live = Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("core_blob_uploads"))
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
				.and_where(Expr::col(Alias::new("purpose")).eq(Expr::value("object")))
				.limit(1)
				.to_string(PostgresQueryBuilder);
			while native::query_scalar::<Uuid>(&live)
				.scalar_optional(self.store.pool.in_scope(&scope(tenant)))
				.await
				.unwrap()
				.is_some()
			{
				tokio::time::sleep(Duration::from_millis(25)).await;
			}
		})
		.await
		.expect("the object writer's reservation must be released");
	}

	/// The digest's object disappears behind the catalogue's back; also what a
	/// delayed delete of `generation` does.
	async fn delete_object(&self, tenant: &str, digest: Digest, generation: StorageGeneration) {
		let (blobs, tenant) = (self.dyn_blobs(), tenant.to_owned());
		blob_io(move |outside| {
			Box::pin(async move {
				blobs
					.delete_generation(outside, &tenant, digest, generation)
					.await
			})
		})
		.await
		.unwrap();
	}

	/// Store a pinned digest again whose object is gone, as a snapshot does.
	async fn repair(
		&self,
		mut reservations: Reservations,
		bytes: &[u8],
	) -> Result<Reservations, StagingError> {
		let (pool, blobs, bytes) = (self.store.pool.clone(), self.dyn_blobs(), bytes.to_vec());
		blob_io(move |outside| {
			Box::pin(async move {
				let (d, size) = (digest(&bytes), bytes.len() as u64);
				let generation = staging::repair(&pool, outside, &mut reservations, d).await?;
				blobs
					.put_generation(
						outside,
						reservations.tenant(),
						d,
						size,
						generation,
						Box::pin(std::io::Cursor::new(bytes)),
					)
					.await?;
				reservations.record_repair(d)?;
				Ok(reservations)
			})
		})
		.await
	}

	/// Reserve `bytes` as a tus transfer that is bound and stored.
	async fn stored_tus(&self, tenant: &str, bytes: &[u8]) -> (Reservation, Stored) {
		let mut tx = self.store.pool.begin(&scope(tenant)).await.unwrap();
		let mut hold = self
			.store
			.capabilities
			.reserve_tus(&mut tx, tenant, Uuid::new_v4(), bytes.len() as i64, false)
			.await
			.unwrap();
		hold.bind(&mut tx, &hash_of(bytes)).await.unwrap();
		tx.commit().await.unwrap();
		let bytes = bytes.to_vec();
		blob_io(move |outside| {
			Box::pin(async move {
				let stored = hold
					.put(outside, Box::pin(std::io::Cursor::new(bytes)))
					.await
					.unwrap();
				(hold, stored)
			})
		})
		.await
	}

	async fn publish_tus(&self, tenant: &str, hold: Reservation, stored: Stored) {
		let mut tx = self.store.pool.begin(&scope(tenant)).await.unwrap();
		hold.publish(&mut tx, stored, 0).await.unwrap();
		tx.commit().await.unwrap();
		hold.committed();
	}

	/// Step 1 as the collector runs it.
	async fn mark(&self, tenant: &str, digest: Digest) -> Collection {
		let mut tx = self.store.pool.begin(&MAINTENANCE).await.unwrap();
		let collection = deletion::mark_unreferenced(&mut tx, tenant, &digest.to_string())
			.await
			.unwrap();
		tx.commit().await.unwrap();
		collection
	}

	async fn marked(&self, tenant: &str, digest: Digest) -> Marked {
		match self.mark(tenant, digest).await {
			Collection::Marked(marked) => marked,
			other => panic!("expected a marker, got {other:?}"),
		}
	}

	/// Steps 2 and 3 on a separate task, like a slow collector.
	fn finish_later(&self, marked: Marked) -> tokio::task::JoinHandle<crate::Result<bool>> {
		let pool = self.store.pool.clone();
		let blobs = self.dyn_blobs();
		tokio::spawn(async move { deletion::finish_isolated(&pool, blobs, marked).await })
	}

	/// The generation `core_blobs` catalogues the digest at.
	async fn catalogued(&self, tenant: &str, digest: Digest) -> Option<StorageGeneration> {
		let row: Option<(String, i64)> = native::query_as(
			&Query::select()
				.columns([Alias::new("digest"), Alias::new("storage_generation")])
				.from(Alias::new("core_blobs"))
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
				.and_where(Expr::col(Alias::new("digest")).eq(Expr::value(digest.to_string())))
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["digest", "storage_generation"])
		.fetch_optional(self.store.pool.in_scope(&scope(tenant)))
		.await
		.unwrap();
		row.map(|(_, generation)| StorageGeneration::from_column(generation).unwrap())
	}

	async fn used(&self, tenant: &str) -> i64 {
		native::query_scalar::<i64>(
			&Query::select()
				.column(Alias::new("used_bytes"))
				.from(Alias::new("core_quotas"))
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_optional(self.store.pool.in_scope(&scope(tenant)))
		.await
		.unwrap()
		.unwrap_or(0)
	}

	/// Markers visible in `scope`.
	async fn markers_in(&self, scope: &TenancyScope) -> Vec<(String, String)> {
		native::query_as(
			&Query::select()
				.columns([Alias::new("tenant"), Alias::new("digest")])
				.from(Alias::new("core_blob_deletions"))
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["tenant", "digest"])
		.fetch_all(self.store.pool.in_scope(scope))
		.await
		.unwrap()
	}

	async fn markers(&self, tenant: &str) -> usize {
		self.markers_in(&scope(tenant)).await.len()
	}

	/// `(id, lease_until)` of the Tenant's reservations.
	async fn leases(&self, tenant: &str) -> Vec<(Uuid, chrono::DateTime<chrono::Utc>)> {
		native::query_as(
			&Query::select()
				.columns([Alias::new("id"), Alias::new("lease_until")])
				.from(Alias::new("core_blob_uploads"))
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
				.order_by(Alias::new("id"), reinhardt::query::Order::Asc)
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["id", "lease_until"])
		.fetch_all(self.store.pool.in_scope(&scope(tenant)))
		.await
		.unwrap()
	}

	/// `(id, storage_generation)` of the Tenant's reservations.
	async fn reservations(&self, tenant: &str) -> Vec<(Uuid, Option<i64>)> {
		native::query_as(
			&Query::select()
				.columns([Alias::new("id"), Alias::new("storage_generation")])
				.from(Alias::new("core_blob_uploads"))
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
				.to_string(PostgresQueryBuilder),
		)
		.columns(&["id", "storage_generation"])
		.fetch_all(self.store.pool.in_scope(&scope(tenant)))
		.await
		.unwrap()
	}

	/// A Deployment Administrator's retained-storage limit for the Tenant.
	async fn set_retained_limit(&self, tenant: &str, limit: i64) {
		let pool = self.store.pool.fixture_driver();
		let revision: Option<i64> = sqlx::query_scalar(
			&Query::select()
				.column(Alias::new("revision"))
				.from(Alias::new("core_capacity_limits"))
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(pool)
		.await
		.unwrap();
		let write = match revision {
			None => Query::insert()
				.into_table(Alias::new("core_capacity_limits"))
				.columns(["tenant", "retained_bytes", "revision"].map(Alias::new))
				.values_expr(vec![
					Expr::value(tenant).into(),
					Expr::value(limit).into(),
					Expr::value(1_i64).into(),
				])
				.unwrap()
				.to_string(PostgresQueryBuilder),
			Some(revision) => Query::update()
				.table(Alias::new("core_capacity_limits"))
				.value(Alias::new("retained_bytes"), limit)
				.value(Alias::new("revision"), revision + 1)
				.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)))
				.to_string(PostgresQueryBuilder),
		};
		sqlx::query(&write).execute(pool).await.unwrap();
	}

	/// An FK-only owner, like the upload app's shared reference, which takes
	/// no publication lock and relies on the `core_blobs` foreign key.
	async fn insert_reference(
		&self,
		tx: &mut native::Transaction,
		tenant: &str,
		digest: Digest,
	) -> crate::Result<u64> {
		Ok(native::query(
			&Query::insert()
				.into_table(Alias::new("core_blob_references"))
				.columns(["id", "tenant", "digest", "holder_kind", "holder_id"].map(Alias::new))
				.values_expr(vec![
					Expr::value(Uuid::new_v4()).into(),
					Expr::value(tenant).into(),
					Expr::value(digest.to_string()).into(),
					Expr::value("cell_attachment").into(),
					Expr::value("shared").into(),
				])
				.map_err(crate::Error::Invalid)?
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await?
		.rows_affected())
	}

	async fn delete_rows(&self, tenant: &str, table: &str, id: Option<Uuid>) {
		let mut query = Query::delete();
		query
			.from_table(Alias::new(table))
			.and_where(Expr::col(Alias::new("tenant")).eq(Expr::value(tenant)));
		if let Some(id) = id {
			query.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)));
		}
		native::query(&query.to_string(PostgresQueryBuilder))
			.execute(self.store.pool.in_scope(&scope(tenant)))
			.await
			.unwrap();
	}

	/// One full expiry pass, every page of it.
	async fn reap(&self) {
		let mut after = None;
		loop {
			after = test_root(async |outside| {
				self.store
					.capabilities
					.reap_transfers(outside, &self.store.pool, after, WAIT)
					.await
			})
			.await
			.unwrap();
			if after.is_none() {
				break;
			}
		}
	}
}

#[rstest::rstest]
#[tokio::test]
async fn collection_fences_publication_until_its_marker_clears(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = rig(&db, &["acme"]).await;
	let bytes = b"collected while fenced";
	let d = digest(bytes);
	let size = bytes.len() as i64;
	let generation = rig.publish("acme", bytes).await;
	assert_eq!(rig.used("acme").await, size);
	assert_eq!(rig.blobs.inner.generations("acme", d), vec![generation]);

	let gate = rig.blobs.hold_next_delete();
	let marked = rig.marked("acme", d).await;
	assert_eq!(marked.generation, generation);
	let collector = rig.finish_later(marked);
	timeout(WAIT, gate.entered.notified()).await.unwrap();

	// Step 2 is in flight: the marker is durable, the catalogue row is gone
	// and the quota stays charged until step 3.
	assert_eq!(rig.markers("acme").await, 1);
	assert_eq!(rig.catalogued("acme", d).await, None);
	assert_eq!(rig.used("acme").await, size);
	let refused = rig.reserve("acme", Purpose::Fold, bytes).await.unwrap_err();
	assert!(
		matches!(&refused, StagingError::Deleting(named) if *named == d.to_string()),
		"{refused:?}"
	);
	assert!(refused.retryable());
	assert!(rig.reservations("acme").await.is_empty());
	let object = rig.object_publish("acme", bytes).await.unwrap_err();
	assert!(object.to_string().contains(DELETING), "{object}");

	gate.release.notify_one();
	assert!(timeout(WAIT, collector).await.unwrap().unwrap().unwrap());
	assert_eq!(rig.markers("acme").await, 0);
	assert_eq!(rig.used("acme").await, 0);
	assert!(rig.blobs.inner.generations("acme", d).is_empty());

	// Publication resumes at a fresh generation once the marker clears.
	let again = rig.publish("acme", bytes).await;
	assert_ne!(again, generation);
	assert_eq!(rig.used("acme").await, size);
	// The refused object writer's reservation retires after the marker.
	rig.object_reservations_settle("acme").await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_delayed_delete_of_an_old_generation_cannot_remove_a_newer_publication(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = rig(&db, &["acme"]).await;
	let bytes = b"republished under a newer generation";
	let d = digest(bytes);
	let size = bytes.len() as i64;
	let first = rig.publish("acme", bytes).await;

	// The first collector stalls inside its physical delete of `first`.
	let gate = rig.blobs.hold_next_delete();
	let marked = rig.marked("acme", d).await;
	let stalled = rig.finish_later(marked);
	timeout(WAIT, gate.entered.notified()).await.unwrap();

	// Reconciliation takes the marker over, deletes `first` and releases
	// the quota once.
	let cleared = test_root(async |outside| {
		deletion::reconcile(
			outside,
			&rig.store.pool,
			rig.dyn_blobs(),
			Duration::ZERO,
			16,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(cleared, 1);
	assert_eq!(rig.markers("acme").await, 0);
	assert_eq!(rig.used("acme").await, 0);

	// A new writer publishes the digest again at a new generation.
	let second = rig.publish("acme", bytes).await;
	assert_ne!(second, first);
	assert_eq!(rig.blobs.inner.generations("acme", d), vec![second]);

	// The stalled delete of `first` lands after the new publication. It
	// names only `first`'s key, and its marker is already gone.
	gate.release.notify_one();
	assert!(!timeout(WAIT, stalled).await.unwrap().unwrap().unwrap());
	assert_eq!(rig.blobs.inner.generations("acme", d), vec![second]);
	assert_eq!(rig.catalogued("acme", d).await, Some(second));
	assert_eq!(rig.used("acme").await, size, "the quota was released twice");
}

/// A collector suspended for longer than any timeout may still delete a
/// generation after its marker was taken over. No writer stores a digest there
/// again: the object and tus paths republish at a generation of their own too.
#[rstest::rstest]
#[case::object(false)]
#[case::tus(true)]
#[tokio::test]
async fn object_and_tus_writers_never_reuse_a_collected_generation(
	#[future] database: DatabaseFixture,
	#[case] tus: bool,
) {
	let db = database.await;
	let rig = rig(&db, &["acme"]).await;
	let bytes = b"collected and uploaded again";
	let d = digest(bytes);
	let first = rig.publish("acme", bytes).await;

	let gate = rig.blobs.hold_next_delete();
	let marked = rig.marked("acme", d).await;
	let stalled = rig.finish_later(marked);
	timeout(WAIT, gate.entered.notified()).await.unwrap();
	assert_eq!(
		test_root(async |outside| deletion::reconcile(
			outside,
			&rig.store.pool,
			rig.dyn_blobs(),
			Duration::ZERO,
			16
		)
		.await)
		.await
		.unwrap(),
		1
	);

	if tus {
		let (hold, stored) = rig.stored_tus("acme", bytes).await;
		rig.publish_tus("acme", hold, stored).await;
	} else {
		rig.object_publish("acme", bytes).await.unwrap();
	}
	let second = rig.catalogued("acme", d).await.unwrap();
	assert_ne!(second, first);

	gate.release.notify_one();
	assert!(!timeout(WAIT, stalled).await.unwrap().unwrap().unwrap());
	assert_eq!(rig.blobs.inner.generations("acme", d), vec![second]);
}

/// Whatever removed a catalogued object may still have a delete of its key
/// under way. Every writer that finds it lost stores the bytes at a new
/// generation, so that delete cannot remove the repair.
#[rstest::rstest]
#[case::object("object")]
#[case::tus("tus")]
#[case::staged("staged")]
#[tokio::test]
async fn a_lost_catalogued_object_is_stored_again_at_a_new_generation(
	#[future] database: DatabaseFixture,
	#[case] writer: &str,
) {
	let db = database.await;
	let rig = rig(&db, &["acme"]).await;
	let bytes = b"catalogued, then lost from the store";
	let d = digest(bytes);
	let size = bytes.len() as i64;
	let lost = rig.publish("acme", bytes).await;
	rig.delete_object("acme", d, lost).await;

	match writer {
		"object" => {
			rig.object_publish("acme", bytes).await.unwrap();
		}
		"tus" => {
			let (hold, stored) = rig.stored_tus("acme", bytes).await;
			rig.publish_tus("acme", hold, stored).await;
		}
		_ => {
			let pinned = rig.reserve("acme", Purpose::Snapshot, bytes).await.unwrap();
			let repaired = rig.repair(pinned, bytes).await.unwrap();
			assert_eq!(
				rig.promote(&repaired).await.unwrap(),
				staging::Promoted::default()
			);
		}
	}
	let repaired = rig.catalogued("acme", d).await.unwrap();
	assert_ne!(repaired, lost);
	assert_eq!(rig.blobs.inner.generations("acme", d), vec![repaired]);
	assert_eq!(rig.used("acme").await, size, "a repair adds no bytes");

	rig.delete_object("acme", d, lost).await;
	rig.reap().await;
	assert_eq!(rig.blobs.inner.generations("acme", d), vec![repaired]);
}

/// Two writers find the same object lost. The first promote wins; the other
/// writer's copy is handed to the sweep, and a repair of a generation that is
/// no longer catalogued is refused.
#[rstest::rstest]
#[tokio::test]
async fn racing_repairs_keep_one_object(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = rig(&db, &["acme"]).await;
	let bytes = b"lost and repaired twice";
	let d = digest(bytes);
	let lost = rig.publish("acme", bytes).await;
	rig.delete_object("acme", d, lost).await;
	let (first, second, stale) = (
		rig.reserve("acme", Purpose::Snapshot, bytes).await.unwrap(),
		rig.reserve("acme", Purpose::Fold, bytes).await.unwrap(),
		rig.reserve("acme", Purpose::SpaceBase, bytes)
			.await
			.unwrap(),
	);
	let first = rig.repair(first, bytes).await.unwrap();
	let second = rig.repair(second, bytes).await.unwrap();
	assert_eq!(rig.blobs.inner.generations("acme", d).len(), 2);

	rig.promote(&first).await.unwrap();
	assert_eq!(rig.promote(&second).await.unwrap().superseded, vec![d]);
	assert!(matches!(
		rig.repair(stale.clone(), bytes).await,
		Err(StagingError::ReservationChanged)
	));
	assert!(matches!(
		rig.promote(&stale).await,
		Err(StagingError::ReservationChanged)
	));
	rig.abandon(&stale).await;
	rig.reap().await;
	let kept = first.items()[0].generation;
	assert_eq!(rig.catalogued("acme", d).await, Some(kept));
	assert_eq!(rig.blobs.inner.generations("acme", d), vec![kept]);
	assert!(rig.reservations("acme").await.is_empty());
}

/// A repair whose writer was suspended past its lease ends after the reaper
/// released its pin. Giving up finds the late object.
#[rstest::rstest]
#[tokio::test]
async fn a_repair_that_ends_after_its_release_is_still_removed(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = rig(&db, &["acme"]).await;
	let bytes = b"repaired after its pin was released";
	let d = digest(bytes);
	let lost = rig.publish("acme", bytes).await;
	rig.delete_object("acme", d, lost).await;
	let pinned = rig.reserve("acme", Purpose::Snapshot, bytes).await.unwrap();
	let repaired = rig.repair(pinned, bytes).await.unwrap();
	let late = repaired.items()[0].generation;
	sqlx::query("UPDATE core_blob_uploads SET lease_until = clock_timestamp()")
		.execute(rig.store.pool.fixture_driver())
		.await
		.unwrap();
	rig.reap().await;
	assert!(rig.reservations("acme").await.is_empty());
	assert!(rig.blobs.inner.generations("acme", d).is_empty());

	// The suspended put lands now.
	rig.blobs
		.inner
		.corrupt_for_test("acme", d, late, bytes.to_vec());
	rig.abandon(&repaired).await;
	rig.reap().await;
	assert!(rig.blobs.inner.generations("acme", d).is_empty());
	assert!(rig.reservations("acme").await.is_empty());
	assert_eq!(rig.catalogued("acme", d).await, Some(lost));
}

/// A tus transfer and a snapshot store one new digest at once. They share one
/// object while both are live; a transfer that another writer's row overtakes
/// hands its own object to the sweep instead of leaving it untracked.
#[rstest::rstest]
#[tokio::test]
async fn a_transfer_overtaken_by_another_writer_leaves_no_second_copy(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = rig(&db, &["acme"]).await;
	let bytes = b"uploaded and snapshotted at once";
	let d = digest(bytes);
	let (hold, stored) = rig.stored_tus("acme", bytes).await;
	let shared = rig.reserve("acme", Purpose::Snapshot, bytes).await.unwrap();
	assert_eq!(
		vec![shared.items()[0].generation],
		rig.blobs.inner.generations("acme", d)
	);
	rig.abandon(&shared).await;

	// Another writer's row appears at a generation of its own.
	let theirs = 77_i64;
	sqlx::query(
		"INSERT INTO core_blobs (tenant, digest, size, storage_generation) \
		 VALUES ('acme', $1, $2, $3)",
	)
	.bind(d.to_string())
	.bind(bytes.len() as i64)
	.bind(theirs)
	.execute(rig.store.pool.fixture_driver())
	.await
	.unwrap();
	rig.publish_tus("acme", hold, stored).await;
	rig.reap().await;

	assert!(rig.blobs.inner.generations("acme", d).is_empty());
	assert!(rig.reservations("acme").await.is_empty());
	assert_eq!(
		rig.catalogued("acme", d).await,
		StorageGeneration::new(theirs)
	);
}

/// Two Cells with their own databases share one object storage (ADR 0198).
/// Collection in one never removes the other's copy.
#[rstest::rstest]
#[tokio::test]
async fn cells_that_share_storage_never_collect_each_others_copy(
	#[future] database: DatabaseFixture,
	#[future]
	#[from(database)]
	other: DatabaseFixture,
) {
	let (db, other) = (database.await, other.await);
	let first = rig(&db, &["acme"]).await;
	let mut second = rig(&other, &["acme"]).await;
	second.store.capabilities = second
		.store
		.capabilities
		.clone()
		.with_blob_store(first.blobs.clone());
	second.blobs = first.blobs.clone();
	let bytes = b"the same bytes in two Cells";
	let d = digest(bytes);

	let collected = first.publish("acme", bytes).await;
	let kept = second.publish("acme", bytes).await;
	assert_ne!(collected, kept);
	let marked = first.marked("acme", d).await;
	assert!(first.finish_later(marked).await.unwrap().unwrap());
	assert_eq!(first.blobs.inner.generations("acme", d), vec![kept]);
	assert_eq!(second.catalogued("acme", d).await, Some(kept));
}

/// The reaper released the reservation of a writer that was suspended past its
/// lease, and only then its upload arrived. Giving up finds the late object.
#[rstest::rstest]
#[tokio::test]
async fn an_upload_that_ends_after_its_release_is_still_removed(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = rig(&db, &["acme"]).await;
	let bytes = b"stored after its reservation was released";
	let d = digest(bytes);
	let reserved = rig.reserve("acme", Purpose::Snapshot, bytes).await.unwrap();
	sqlx::query("UPDATE core_blob_uploads SET lease_until = clock_timestamp()")
		.execute(rig.store.pool.fixture_driver())
		.await
		.unwrap();
	rig.reap().await;
	assert!(rig.reservations("acme").await.is_empty());

	let late = rig.upload(reserved, bytes).await;
	assert_eq!(rig.blobs.inner.generations("acme", d).len(), 1);
	assert!(matches!(
		rig.promote(&late).await,
		Err(StagingError::ReservationChanged)
	));
	rig.abandon(&late).await;
	rig.reap().await;
	assert!(rig.blobs.inner.generations("acme", d).is_empty());
	assert!(rig.reservations("acme").await.is_empty());
	assert_eq!(rig.markers("acme").await, 0);

	// Giving up after a promote, which every publication does, records nothing.
	let reserved = rig.reserve("acme", Purpose::Snapshot, bytes).await.unwrap();
	let promoted = rig.upload(reserved, bytes).await;
	rig.promote(&promoted).await.unwrap();
	rig.abandon(&promoted).await;
	assert!(rig.reservations("acme").await.is_empty());
	assert_eq!(rig.blobs.inner.generations("acme", d).len(), 1);
}

#[rstest::rstest]
#[tokio::test]
async fn an_uncertain_delete_keeps_its_marker_until_reconciliation(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = rig(&db, &["acme"]).await;
	let bytes = b"deleted without a receipt";
	let d = digest(bytes);
	let size = bytes.len() as i64;
	let generation = rig.publish("acme", bytes).await;

	rig.blobs.fail_next_delete();
	let marked = rig.marked("acme", d).await;
	let failed = rig.finish_later(marked).await.unwrap();
	assert!(failed.is_err(), "{failed:?}");

	// The marker survives the failure and keeps publication fenced; the
	// quota is still charged because the bytes may still exist.
	assert_eq!(rig.markers("acme").await, 1);
	assert_eq!(rig.used("acme").await, size);
	assert_eq!(rig.blobs.inner.generations("acme", d), vec![generation]);
	assert!(matches!(
		rig.reserve("acme", Purpose::CheckpointTree, bytes).await,
		Err(StagingError::Deleting(_))
	));

	// A young marker still belongs to its collector.
	let young = test_root(async |outside| {
		deletion::reconcile(
			outside,
			&rig.store.pool,
			rig.dyn_blobs(),
			deletion::RECONCILE_AFTER,
			16,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(young, 0);
	assert_eq!(rig.markers("acme").await, 1);

	let cleared = test_root(async |outside| {
		deletion::reconcile(
			outside,
			&rig.store.pool,
			rig.dyn_blobs(),
			Duration::ZERO,
			16,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(cleared, 1);
	assert_eq!(rig.markers("acme").await, 0);
	assert_eq!(rig.used("acme").await, 0);
	assert!(rig.blobs.inner.generations("acme", d).is_empty());
	let repeated = test_root(async |outside| {
		deletion::reconcile(
			outside,
			&rig.store.pool,
			rig.dyn_blobs(),
			Duration::ZERO,
			16,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(repeated, 0);
	assert_eq!(rig.used("acme").await, 0);
	rig.publish("acme", bytes).await;
	assert_eq!(rig.used("acme").await, size);
}

#[rstest::rstest]
#[tokio::test]
async fn expired_reservations_release_only_generations_no_writer_shares(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = rig(&db, &["acme"]).await;
	let bytes = b"two writers of one digest";
	let d = digest(bytes);
	let size = bytes.len() as i64;

	// Concurrent writers of one uncatalogued digest converge on one
	// generation, and the duplicate PUT is verified, not rewritten.
	let first = rig.reserve("acme", Purpose::Fold, bytes).await.unwrap();
	let second = rig
		.reserve("acme", Purpose::StintRebase, bytes)
		.await
		.unwrap();
	let generation = first.items()[0].generation;
	assert_eq!(second.items()[0].generation, generation);
	assert!(first.items()[0].upload && second.items()[0].upload);
	let first = rig.upload(first, bytes).await;
	let second = rig.upload(second, bytes).await;
	assert!(first.items()[0].uploaded && second.items()[0].uploaded);
	assert_eq!(rig.blobs.inner.generations("acme", d), vec![generation]);

	// The first writer gives up. The reaper releases its row but keeps the
	// object, which the second writer still needs.
	rig.abandon(&first).await;
	rig.reap().await;
	let left = rig.reservations("acme").await;
	assert_eq!(
		left,
		vec![(second.items()[0].id.unwrap(), Some(generation.get()))]
	);
	assert_eq!(rig.markers("acme").await, 0);
	assert_eq!(rig.blobs.inner.generations("acme", d), vec![generation]);
	let promoted = rig.promote(&second).await.unwrap();
	assert_eq!(promoted.catalogued, vec![d]);
	assert_eq!(rig.catalogued("acme", d).await, Some(generation));
	assert_eq!(rig.used("acme").await, size);
	assert!(rig.reservations("acme").await.is_empty());
	// The promoted reservation is gone, so a late reaper pass changes nothing.
	rig.reap().await;
	assert_eq!(rig.blobs.inner.generations("acme", d), vec![generation]);

	// An abandoned upload nobody shares is deleted by exactly its generation.
	let lone = b"abandoned by its only writer";
	let reserved = rig.reserve("acme", Purpose::SpaceBase, lone).await.unwrap();
	let reserved = rig.upload(reserved, lone).await;
	assert_eq!(rig.blobs.inner.generations("acme", digest(lone)).len(), 1);
	rig.abandon(&reserved).await;
	// A lapsed reservation cannot be promoted, even before the reaper runs.
	assert!(matches!(
		rig.promote(&reserved).await,
		Err(StagingError::ReservationChanged)
	));
	assert_eq!(rig.catalogued("acme", digest(lone)).await, None);
	rig.reap().await;
	assert!(rig.blobs.inner.generations("acme", digest(lone)).is_empty());
	assert!(rig.reservations("acme").await.is_empty());
	assert_eq!(rig.markers("acme").await, 0);
	assert_eq!(rig.catalogued("acme", digest(lone)).await, None);
	assert_eq!(rig.used("acme").await, size);
}

/// The committed lease alone keeps a staged object's bytes from every sweep
/// until a transaction names them.
#[rstest::rstest]
#[tokio::test]
async fn a_staged_object_outlives_every_sweep_until_it_is_published(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = rig(&db, &["acme"]).await;
	let bytes = b"written with no transaction open";
	let d = digest(bytes);
	let store = rig.store.clone();
	let sealed = blob_io(move |outside| {
		Box::pin(async move {
			let object = NewObject {
				area: None,
				kind: "thread_attachment",
				size: bytes.len() as u64,
				grandfather_existing: false,
			};
			let (runtime, pool) = (&store.capabilities, &store.pool);
			let mut pending = runtime.stage_object(outside, pool, "acme", object).await?;
			pending.write_block(&bytes[..8]).await?;
			// Its spool and its intent look like a stopped writer's here.
			runtime
				.reconcile_orphan_batch(outside, pool, &mut None)
				.await?;
			pending.write_block(&bytes[8..]).await?;
			let sealed = pending.seal(outside, Some(&hash_of(bytes))).await?;
			runtime
				.reconcile_orphan_batch(outside, pool, &mut None)
				.await?;
			crate::Result::Ok(sealed)
		})
	})
	.await
	.unwrap();
	rig.reap().await;
	assert_eq!(rig.reservations("acme").await.len(), 1);
	assert_eq!(rig.blobs.inner.generations("acme", d).len(), 1);

	let mut tx = rig.store.pool.begin(&scope("acme")).await.unwrap();
	let (_, hash) = sealed.publish_in(tx.as_mut(), "acme").await.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(hash, hash_of(bytes));
	rig.object_reservations_settle("acme").await;
	rig.reap().await;
	assert_eq!(rig.blobs.inner.generations("acme", d).len(), 1);
	assert_eq!(rig.used("acme").await, bytes.len() as i64);
}

#[rstest::rstest]
#[tokio::test]
async fn a_staged_object_whose_lease_lapsed_is_never_published(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = rig(&db, &["acme"]).await;
	let bytes = b"its writer stopped renewing";
	let sealed = rig.object_seal("acme", bytes).await.unwrap();
	native::query(
		&Query::update()
			.table("core_blob_uploads")
			.value_expr("lease_until", staging::lease_until(Duration::ZERO))
			.and_where(Expr::col("tenant").eq("acme"))
			.to_string(PostgresQueryBuilder),
	)
	.execute(rig.store.pool.in_scope(&scope("acme")))
	.await
	.unwrap();

	let mut tx = rig.store.pool.begin(&scope("acme")).await.unwrap();
	let refused = sealed.publish_in(tx.as_mut(), "acme").await;
	assert!(
		matches!(refused, Err(crate::Error::Conflict(ref reason)) if reason == "UPLOAD_RESERVATION_CHANGED"),
		"{refused:?}"
	);
	tx.rollback().await.unwrap();
	rig.object_reservations_settle("acme").await;
	// Catalogued bytes nothing names are left to ordinary collection.
	let marked = rig.marked("acme", digest(bytes)).await;
	rig.finish_later(marked).await.unwrap().unwrap();
	assert_eq!(rig.used("acme").await, 0);
	assert!(
		rig.blobs
			.inner
			.generations("acme", digest(bytes))
			.is_empty()
	);
}

/// A slow object store holds back neither the page's other releases nor their
/// deletes, and what one page has no time to delete is left to reconciliation.
#[rstest::rstest]
#[tokio::test]
async fn a_slow_delete_never_holds_back_other_expired_reservations(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = rig(&db, &["acme"]).await;
	let expired: [&[u8]; 3] = [b"given up first", b"given up second", b"given up third"];
	let give_up = async || {
		for bytes in expired {
			let reserved = rig.reserve("acme", Purpose::Fold, bytes).await.unwrap();
			let stored = rig.upload(reserved, bytes).await;
			rig.abandon(&stored).await;
		}
	};
	let objects = || -> usize {
		expired
			.iter()
			.map(|bytes| rig.blobs.inner.generations("acme", digest(bytes)).len())
			.sum()
	};

	give_up().await;
	let gate = rig.blobs.hold_next_delete();
	let store = rig.store.clone();
	let page = tokio::spawn(async move {
		test_root(async |outside| {
			store
				.capabilities
				.reap_transfers(outside, &store.pool, None, WAIT)
				.await
		})
		.await
	});
	timeout(WAIT, gate.entered.notified()).await.unwrap();
	assert!(rig.reservations("acme").await.is_empty());
	timeout(WAIT, async {
		while rig.markers("acme").await > 1 {
			tokio::time::sleep(Duration::from_millis(25)).await;
		}
	})
	.await
	.expect("the other objects are deleted beside the held one");
	assert_eq!(objects(), 1);
	gate.release.notify_one();
	assert_eq!(timeout(WAIT, page).await.unwrap().unwrap().unwrap(), None);
	assert_eq!((objects(), rig.markers("acme").await), (0, 0));

	give_up().await;
	let next = test_root(async |outside| {
		rig.store
			.capabilities
			.reap_transfers(outside, &rig.store.pool, None, Duration::ZERO)
			.await
	})
	.await
	.unwrap();
	assert_eq!(next, None);
	assert!(rig.reservations("acme").await.is_empty());
	assert_eq!((objects(), rig.markers("acme").await), (3, 3));
	let cleared = test_root(async |outside| {
		deletion::reconcile(
			outside,
			&rig.store.pool,
			rig.dyn_blobs(),
			Duration::ZERO,
			16,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(cleared, 3);
	assert_eq!((objects(), rig.markers("acme").await), (0, 0));
}

#[rstest::rstest]
#[tokio::test]
async fn tenants_never_share_a_marker_or_a_generation_key(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = rig(&db, &["acme", "globex"]).await;
	let bytes = b"the same bytes in two tenants";
	let d = digest(bytes);
	let size = bytes.len() as i64;
	rig.publish("acme", bytes).await;

	let gate = rig.blobs.hold_next_delete();
	let marked = rig.marked("acme", d).await;
	let collector = rig.finish_later(marked);
	timeout(WAIT, gate.entered.notified()).await.unwrap();

	// The other Tenant neither sees nor is fenced by acme's marker.
	assert!(rig.markers_in(&scope("globex")).await.is_empty());
	assert_eq!(rig.markers_in(&scope("acme")).await.len(), 1);
	let globex = rig.publish("globex", bytes).await;
	assert_eq!(rig.used("globex").await, size);

	gate.release.notify_one();
	assert!(timeout(WAIT, collector).await.unwrap().unwrap().unwrap());
	assert!(rig.blobs.inner.generations("acme", d).is_empty());
	assert_eq!(rig.blobs.inner.generations("globex", d), vec![globex]);
	assert_eq!(rig.used("acme").await, 0);
	assert_eq!(rig.used("globex").await, size);
	assert_eq!(rig.catalogued("globex", d).await, Some(globex));
}

#[rstest::rstest]
#[tokio::test]
async fn upload_quota_reuses_the_locked_counters(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = rig(&db, &["acme"]).await;
	let runtime = &rig.store.capabilities;
	rig.set_retained_limit("acme", 9).await;
	let mut tx = rig.store.pool.begin(&scope("acme")).await.unwrap();
	for (column, bytes) in [("used_bytes", 6), ("reserved_bytes", 3)] {
		runtime
			.adjust_quota_tx(&mut tx, "acme", bytes, column, false, 0)
			.await
			.unwrap();
	}

	// Converting the reservation fits exactly, but credit cannot exceed it.
	let (result, statements) = crate::egress_tests::statements::recorded(
		runtime.check_upload_quota(&mut tx, "acme", 3, true, 3),
	)
	.await;
	result.unwrap();
	assert_eq!(
		statements
			.iter()
			.filter(|sql| sql.contains("core_quotas"))
			.count(),
		2,
		"only initialize and lock the quota row: {statements:?}"
	);
	assert!(matches!(
		runtime.check_upload_quota(&mut tx, "acme", 3, true, 4).await,
		Err(crate::Error::Conflict(reason)) if reason == "TRANSFER_RESERVATION_CHANGED"
	));
	tx.commit().await.unwrap();

	// Even the zero-byte update is refused when the limit falls below usage.
	rig.set_retained_limit("acme", 5).await;
	let mut tx = rig.store.pool.begin(&scope("acme")).await.unwrap();
	assert!(matches!(
		runtime.check_upload_quota(&mut tx, "acme", 0, false, 0).await,
		Err(crate::Error::Conflict(reason)) if reason == aidash_domain::capacity::storage_quota(9, 5)
	));
	tx.rollback().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn concurrent_promotes_near_the_limit_leave_one_recoverable_refusal(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = rig(&db, &["acme"]).await;
	let left = b"first of two equal sizes";
	let right = b"second of two equal size";
	assert_eq!(left.len(), right.len());
	let size = left.len() as i64;
	rig.set_retained_limit("acme", 2 * size).await;
	let left_reserved = rig.reserve("acme", Purpose::Fold, left).await.unwrap();
	let right_reserved = rig.reserve("acme", Purpose::Fold, right).await.unwrap();
	let left_reserved = rig.upload(left_reserved, left).await;
	let right_reserved = rig.upload(right_reserved, right).await;

	// The limit drops while both writers are between upload and promote.
	rig.set_retained_limit("acme", size + 1).await;
	let (a, b) = tokio::join!(rig.promote(&left_reserved), rig.promote(&right_reserved));
	let (won, blocked) = match (a, b) {
		(Ok(won), Err(blocked)) => (won, (blocked, &right_reserved)),
		(Err(blocked), Ok(won)) => (won, (blocked, &left_reserved)),
		other => panic!("exactly one promote must fit: {other:?}"),
	};
	assert_eq!(won.catalogued.len(), 1);
	let (error, retry) = blocked;
	assert!(
		matches!(&error, StagingError::QuotaBlocked(message) if message.starts_with("STORAGE_QUOTA")),
		"{error:?}"
	);
	assert!(error.retryable());
	assert_eq!(rig.used("acme").await, size);
	// The refused promote rolled back: its reservation still protects its
	// bytes, and it succeeds once the limit allows it.
	assert_eq!(rig.reservations("acme").await.len(), 1);
	rig.set_retained_limit("acme", 2 * size).await;
	let promoted = rig.promote(retry).await.unwrap();
	assert_eq!(promoted.catalogued.len(), 1);
	assert_eq!(rig.used("acme").await, 2 * size);
	assert!(rig.reservations("acme").await.is_empty());

	// A limit below what the Tenant stores refuses new bytes only: pinning a
	// catalogued digest adds none.
	rig.set_retained_limit("acme", 1).await;
	let pinned = rig.reserve("acme", Purpose::Snapshot, left).await.unwrap();
	assert_eq!(
		rig.promote(&pinned).await.unwrap(),
		staging::Promoted::default()
	);
	assert!(matches!(
		rig.reserve("acme", Purpose::Snapshot, b"new bytes").await,
		Err(StagingError::QuotaBlocked(_))
	));
}

#[rstest::rstest]
#[tokio::test]
async fn a_pin_keeps_a_catalogued_blob_whose_owner_disappears(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = rig(&db, &["acme"]).await;
	let bytes = b"already catalogued for an object";
	let d = digest(bytes);
	let object = rig.object_publish("acme", bytes).await.unwrap();
	let generation = rig.catalogued("acme", d).await.unwrap();
	assert_eq!(rig.blobs.inner.generations("acme", d), vec![generation]);

	// Without a surviving owner, an existing digest still gets a pin.
	let pinned = rig
		.reserve("acme", Purpose::SpaceBase, bytes)
		.await
		.unwrap();
	let item = &pinned.items()[0];
	assert!(item.id.is_some() && !item.upload);
	assert_eq!(item.generation, generation);

	// The digest's only owner disappears while collection runs.
	rig.delete_rows("acme", "core_objects", Some(object)).await;
	assert_eq!(rig.mark("acme", d).await, Collection::Retained);
	assert_eq!(rig.blobs.inner.generations("acme", d), vec![generation]);
	let promoted = rig.promote(&pinned).await.unwrap();
	assert_eq!(promoted, staging::Promoted::default());
	assert!(rig.reservations("acme").await.is_empty());
	assert_eq!(rig.catalogued("acme", d).await, Some(generation));

	// Only the pin protected it: once consumed without a durable owner, the
	// blob is collectable again.
	let marked = rig.marked("acme", d).await;
	assert_eq!(marked.generation, generation);
	assert!(rig.finish_later(marked).await.unwrap().unwrap());
	assert!(rig.blobs.inner.generations("acme", d).is_empty());

	// A named surviving owner replaces the pin, and promote refuses once
	// that owner is gone.
	let object = rig.object_publish("acme", bytes).await.unwrap();
	let surviving = HashMap::from([(
		d,
		SurvivingOwner {
			table: OwnerTable::Object,
			id: object,
		},
	)]);
	let owned = rig
		.reserve_with(
			"acme",
			Purpose::SpaceBase,
			Uuid::new_v4(),
			bytes,
			&surviving,
		)
		.await
		.unwrap();
	assert_eq!(owned.items()[0].id, None);
	assert!(rig.reservations("acme").await.is_empty());
	rig.delete_rows("acme", "core_objects", Some(object)).await;
	assert!(matches!(
		rig.promote(&owned).await,
		Err(StagingError::ReservationChanged)
	));
}

#[rstest::rstest]
#[tokio::test]
async fn an_owner_inserted_around_collection_cannot_reference_a_collected_row(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = rig(&db, &["acme"]).await;
	let bytes = b"referenced by foreign key alone";
	let d = digest(bytes);
	rig.publish("acme", bytes).await;

	// An uncommitted FK-only owner holds a key-share lock on the row, so
	// step 1 cannot take it.
	let mut inserter = rig.store.pool.begin(&scope("acme")).await.unwrap();
	assert_eq!(
		rig.insert_reference(&mut inserter, "acme", d)
			.await
			.unwrap(),
		1
	);
	assert_eq!(rig.mark("acme", d).await, Collection::Busy);
	inserter.commit().await.unwrap();
	assert_eq!(rig.mark("acme", d).await, Collection::Retained);
	assert_eq!(rig.markers("acme").await, 0);

	// Once step 1 removed the row, an FK-only owner cannot appear during
	// step 2: the foreign key refuses it.
	rig.delete_rows("acme", "core_blob_references", None).await;
	let gate = rig.blobs.hold_next_delete();
	let marked = rig.marked("acme", d).await;
	let collector = rig.finish_later(marked);
	timeout(WAIT, gate.entered.notified()).await.unwrap();
	let mut late = rig.store.pool.begin(&scope("acme")).await.unwrap();
	let refused = rig.insert_reference(&mut late, "acme", d).await;
	assert!(refused.is_err(), "{refused:?}");
	late.rollback().await.unwrap();

	gate.release.notify_one();
	assert!(timeout(WAIT, collector).await.unwrap().unwrap().unwrap());
	assert!(rig.blobs.inner.generations("acme", d).is_empty());
	assert_eq!(rig.used("acme").await, 0);
}

#[rstest::rstest]
#[tokio::test]
async fn renewal_extends_only_live_reservations(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = rig(&db, &["acme"]).await;
	let bytes = b"a long checkpoint tree upload";
	let reserved = rig
		.reserve("acme", Purpose::CheckpointTree, bytes)
		.await
		.unwrap();
	let before = rig.leases("acme").await;
	assert_eq!(before.len(), 1);

	rig.renew(&reserved).await.unwrap();
	let after = rig.leases("acme").await;
	assert_eq!(after[0].0, before[0].0);
	assert!(after[0].1 > before[0].1, "{after:?} must extend {before:?}");

	// A lapsed reservation is not revived: the writer must reserve again.
	rig.abandon(&reserved).await;
	let lapsed = rig.leases("acme").await;
	assert!(matches!(
		rig.renew(&reserved).await,
		Err(StagingError::ReservationChanged)
	));
	assert_eq!(rig.leases("acme").await, lapsed);
	assert!(matches!(
		rig.promote(&reserved).await,
		Err(StagingError::ReservationChanged)
	));
}

/// A source whose read waits, as an upload to slow storage does.
struct Held {
	bytes: Bytes,
	gate: Arc<Gate>,
}

#[async_trait::async_trait]
impl BlobSource for Held {
	async fn open(&self, digest: Digest, size: u64) -> aidash_application::Result<BlobReader> {
		self.gate.entered.notify_one();
		self.gate.release.notified().await;
		self.bytes.open(digest, size).await
	}
}

/// An upload that outlasts its lease keeps its reservation, so its bytes are
/// still protected when it is promoted.
#[rstest::rstest]
#[tokio::test]
async fn an_upload_longer_than_its_lease_keeps_its_reservation(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = rig(&db, &["acme"]).await;
	let bytes: &[u8] = b"a slow checkpoint tree upload";
	let mut reserved = rig
		.reserve("acme", Purpose::CheckpointTree, bytes)
		.await
		.unwrap();
	sqlx::query(
		"UPDATE core_blob_uploads SET lease_until = clock_timestamp() + interval '2 seconds'",
	)
	.execute(rig.store.pool.fixture_driver())
	.await
	.unwrap();
	let short = rig.leases("acme").await[0].1;
	let gate = Arc::new(Gate::default());
	let source = Arc::new(Held {
		bytes: Bytes(HashMap::from([(digest(bytes), bytes.to_vec())])),
		gate: gate.clone(),
	});
	let (pool, blobs) = (rig.store.pool.clone(), rig.dyn_blobs());
	let upload = tokio::spawn(blob_io(move |outside| {
		Box::pin(async move {
			staging::upload_renewing(
				&pool,
				blobs,
				outside,
				&mut reserved,
				source,
				NonZeroUsize::new(1).unwrap(),
				Duration::from_millis(100),
			)
			.await
			.map(|()| reserved)
		})
	}));
	timeout(WAIT, gate.entered.notified()).await.unwrap();
	timeout(WAIT, async {
		while rig.leases("acme").await[0].1 <= short {
			tokio::time::sleep(Duration::from_millis(25)).await;
		}
	})
	.await
	.expect("the reservation is renewed while its upload waits");
	gate.release.notify_one();
	let uploaded = timeout(WAIT, upload).await.unwrap().unwrap().unwrap();
	assert_eq!(
		rig.promote(&uploaded).await.unwrap().catalogued,
		vec![digest(bytes)]
	);
}

#[rstest::rstest]
#[tokio::test]
async fn a_refused_later_chunk_abandons_the_chunks_already_reserved(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = rig(&db, &["acme"]).await;
	let mut payloads: Vec<Vec<u8>> = (0..=staging::CHUNK)
		.map(|i| format!("chunked object {i}").into_bytes())
		.collect();
	payloads.sort_by_key(|bytes| *digest(bytes).as_bytes());
	let collected = payloads.last().unwrap().clone();
	// The digest sorting last lands in the second chunk; it is being
	// collected while the first chunk commits.
	rig.publish("acme", &collected).await;
	let used = rig.used("acme").await;
	rig.marked("acme", digest(&collected)).await;

	let refs: Vec<&[u8]> = payloads.iter().map(Vec::as_slice).collect();
	let refused = rig
		.reserve_planned(
			"acme",
			Purpose::Fold,
			Uuid::new_v4(),
			&refs,
			&HashMap::new(),
		)
		.await;
	match refused {
		Err(StagingError::Deleting(refused)) => {
			assert_eq!(refused, digest(&collected).to_string());
		}
		other => panic!("expected a retryable collection refusal, got {other:?}"),
	}
	// The first chunk committed, then was given up: nothing is left live.
	let leases = rig.leases("acme").await;
	assert_eq!(leases.len(), staging::CHUNK);
	// The maintenance loop releases only expired rows, so an empty table proves
	// it, and it releases the whole chunk in one pass, not one page a minute.
	let (stop, stopping) = tokio::sync::watch::channel(false);
	let store = rig.store.clone();
	let maintenance = tokio::spawn(test_root(async move |outside| {
		crate::apps::uploads::maintenance::release(outside, store, stopping).await
	}));
	timeout(Duration::from_secs(50), async {
		while !rig.reservations("acme").await.is_empty() {
			tokio::time::sleep(Duration::from_millis(50)).await;
		}
	})
	.await
	.expect("one pass must release every expired reservation");
	stop.send(true).unwrap();
	timeout(WAIT, maintenance).await.unwrap().unwrap().unwrap();
	assert_eq!(rig.used("acme").await, used);
}

#[rstest::rstest]
#[tokio::test]
async fn a_batch_uploads_every_missing_digest_through_bounded_tasks(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = rig(&db, &["acme"]).await;
	let payloads: Vec<Vec<u8>> = (0..6)
		.map(|i| format!("fold output {i}").into_bytes())
		.collect();
	let refs: Vec<&[u8]> = payloads.iter().map(Vec::as_slice).collect();
	let reserved = rig
		.reserve_planned(
			"acme",
			Purpose::Fold,
			Uuid::new_v4(),
			&refs,
			&HashMap::new(),
		)
		.await
		.unwrap();
	assert_eq!(reserved.plan().len(), payloads.len());

	// Six digests at concurrency four: two batches of isolated tasks.
	let uploaded = rig.upload_all(reserved, &refs).await;
	assert!(uploaded.plan().is_empty());
	for item in uploaded.items() {
		assert!(item.uploaded);
		assert_eq!(
			rig.blobs.inner.generations("acme", item.digest),
			vec![item.generation]
		);
	}
	let mut promoted = rig.promote(&uploaded).await.unwrap().catalogued;
	promoted.sort_by_key(|d| *d.as_bytes());
	let mut expected: Vec<Digest> = refs.iter().map(|bytes| digest(bytes)).collect();
	expected.sort_by_key(|d| *d.as_bytes());
	assert_eq!(promoted, expected);
	let size: usize = payloads.iter().map(Vec::len).sum();
	assert_eq!(rig.used("acme").await, size as i64);
	assert!(rig.reservations("acme").await.is_empty());
}
