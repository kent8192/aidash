//! A purge deletes stored bytes with no transaction open (ADR 0220, 0234).
use super::{TenantDeletion, capability_objects, claim};
use crate::database::test_root;
use crate::{
	apps::execution::test_database::{DatabaseFixture, database},
	database::provider_io,
	store::Store,
};
use aidash_application::ports::blob_store::{
	BlobReader, BlobStore, OutsideIo, PutResult, StagedBlob, StorageGeneration,
	memory::MemoryBlobStore,
};
use aidash_domain::{capabilities::Digest, nodes::DeploymentId};
use std::{
	ops::Range,
	sync::{
		Arc,
		atomic::{AtomicUsize, Ordering},
	},
};

/// Looks at the database from outside during every deletion, and fails the
/// first `failures` of them.
struct Probe {
	inner: MemoryBlobStore,
	pool: sqlx::PgPool,
	failures: AtomicUsize,
}

impl Probe {
	/// Neither the digest nor the deletion row is locked, and the blob's row is
	/// already gone.
	async fn nothing_is_held(&self, tenant: &str, digest: Digest) {
		assert_eq!(provider_io::open(), 0, "a transaction spans the deletion");
		let mut probe = self.pool.begin().await.unwrap();
		let free: bool =
			sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
				.bind(format!("core-blob:{tenant}:{digest}"))
				.fetch_one(&mut *probe)
				.await
				.unwrap();
		assert!(free, "the digest stays locked during the deletion");
		sqlx::query("SELECT id FROM tenant_deletions WHERE tenant = $1 FOR UPDATE NOWAIT")
			.bind(tenant)
			.execute(&mut *probe)
			.await
			.expect("the deletion row stays locked during the deletion");
		let rows: i64 =
			sqlx::query_scalar("SELECT count(*) FROM core_blobs WHERE tenant = $1 AND digest = $2")
				.bind(tenant)
				.bind(digest.to_string())
				.fetch_one(&mut *probe)
				.await
				.unwrap();
		assert_eq!(rows, 0, "a reference could still name the blob");
		let markers: i64 = sqlx::query_scalar(
			"SELECT count(*) FROM core_blob_deletions WHERE tenant = $1 AND digest = $2",
		)
		.bind(tenant)
		.bind(digest.to_string())
		.fetch_one(&mut *probe)
		.await
		.unwrap();
		assert_eq!(markers, 1, "no committed marker names what is deleted");
		probe.rollback().await.unwrap();
	}
}

#[async_trait::async_trait]
impl BlobStore for Probe {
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

	async fn delete(&self, _: &str, _: Digest) -> aidash_application::Result<()> {
		panic!("a purge deletes one generation behind its marker")
	}

	async fn delete_tenant(&self, tenant: &str) -> aidash_application::Result<()> {
		assert_eq!(provider_io::open(), 0, "a transaction spans the deletion");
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
		self.nothing_is_held(tenant, digest).await;
		if self
			.failures
			.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
				left.checked_sub(1)
			})
			.is_ok()
		{
			return Err(aidash_application::Error::Conflict(
				"the Blob Store is away".into(),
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

struct Fixture {
	_database: DatabaseFixture,
	_storage: tempfile::TempDir,
	store: Store,
	blobs: Arc<Probe>,
	digests: Vec<Digest>,
	deletion: TenantDeletion,
}

/// A claimed purge of a Tenant that stores two blobs no object names.
async fn purging(database: DatabaseFixture, failures: usize) -> Fixture {
	database.tenant("acme").await;
	let mut store = Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://tenant-purge").unwrap(),
	)
	.await
	.unwrap();
	let pool = store.pool.fixture_driver().clone();
	let storage = tempfile::tempdir().unwrap();
	let mut profile = (*store.capabilities.0).clone();
	profile.storage = storage.path().to_owned();
	let blobs = Arc::new(Probe {
		inner: MemoryBlobStore::default(),
		pool: pool.clone(),
		failures: AtomicUsize::new(failures),
	});
	store.capabilities = crate::capabilities::Runtime::new(profile)
		.unwrap()
		.with_blob_store(blobs.clone());
	let mut digests = Vec::new();
	for bytes in [b"first".as_slice(), b"second".as_slice()] {
		let digest: Digest =
			crate::apps::execution::repositories::capability_objects::digest(bytes)
				.parse()
				.unwrap();
		blobs
			.put_if_absent(
				"acme",
				digest,
				bytes.len() as u64,
				Box::pin(std::io::Cursor::new(bytes.to_vec())),
			)
			.await
			.unwrap();
		sqlx::query(
			"INSERT INTO core_blobs (tenant, digest, size, storage_generation) \
			 VALUES ('acme', $1, $2, $3)",
		)
		.bind(digest.to_string())
		.bind(bytes.len() as i64)
		.bind(StorageGeneration::UNFENCED.get())
		.execute(&pool)
		.await
		.unwrap();
		digests.push(digest);
	}
	sqlx::query("INSERT INTO core_quotas (tenant, used_bytes) VALUES ('acme', 11)")
		.execute(&pool)
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO tenant_deletions \
		 (id, tenant, deleted_at, deleted_by_kind, purge_after, purge_step, purge_failures) \
		 VALUES (gen_random_uuid(), 'acme', now() - interval '31 days', \
		 'deployment_administrator', now() - interval '1 day', 'capability_objects', 0)",
	)
	.execute(&pool)
	.await
	.unwrap();
	let deletion = crate::database::test_root(async |outside| claim(outside, &store).await)
		.await
		.unwrap()
		.remove(0);
	Fixture {
		_database: database,
		_storage: storage,
		store,
		blobs,
		digests,
		deletion,
	}
}

impl Fixture {
	async fn stored(&self) -> usize {
		let mut stored = 0;
		for digest in &self.digests {
			stored += usize::from(self.blobs.exists("acme", *digest).await.unwrap());
		}
		stored
	}
}

#[rstest::rstest]
#[tokio::test]
async fn stored_bytes_are_deleted_without_a_transaction_and_again_after_a_failure(
	#[future] database: DatabaseFixture,
) {
	let f = purging(database.await, 1).await;

	// The rows go first, so the failed attempt leaves bytes nothing names.
	test_root(async |outside| capability_objects(outside, &f.store, &f.deletion).await)
		.await
		.unwrap_err();
	assert_eq!(f.stored().await, 2);

	// The step runs again and leaves nothing stored.
	test_root(async |outside| capability_objects(outside, &f.store, &f.deletion).await)
		.await
		.unwrap();
	assert_eq!(f.stored().await, 0);
}

#[rstest::rstest]
#[tokio::test]
async fn a_purge_that_lost_its_tenant_deletes_no_bytes(#[future] database: DatabaseFixture) {
	let f = purging(database.await, 0).await;
	sqlx::query(
		"UPDATE tenant_deletions SET restored_at = now(), \
		 restored_by_kind = 'deployment_administrator', \
		 purge_lease = NULL, purge_leased_until = NULL WHERE tenant = 'acme'",
	)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();

	test_root(async |outside| capability_objects(outside, &f.store, &f.deletion).await)
		.await
		.unwrap_err();

	assert_eq!(f.stored().await, 2);
}
