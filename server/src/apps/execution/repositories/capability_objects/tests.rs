//! Two logical writers can finish the same immutable digest in either order.
use super::{Runtime, digest};
use crate::{
	apps::execution::{
		repositories::reclamation::{BlobReclamation, reclaim_blob},
		test_database::{DatabaseFixture, database},
	},
	database::native,
	store::Store,
};
use aidash_application::ports::blob_store::{
	BlobReader, BlobStore, PutResult, memory::MemoryBlobStore,
};
use aidash_domain::{capabilities::Digest, nodes::DeploymentId};
use reinhardt::query::{
	Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};
use std::{ops::Range, sync::Arc, time::Duration};
use tokio::{io::AsyncReadExt, sync::Notify};

#[derive(Default)]
struct DelayedReceipt {
	inner: MemoryBlobStore,
	written: Notify,
	resume: Notify,
}

#[async_trait::async_trait]
impl BlobStore for DelayedReceipt {
	async fn put_if_absent(
		&self,
		tenant: &str,
		digest: Digest,
		size: u64,
		input: BlobReader,
	) -> aidash_application::Result<PutResult> {
		let result = self
			.inner
			.put_if_absent(tenant, digest, size, input)
			.await?;
		if result == PutResult::Inserted {
			self.written.notify_one();
			self.resume.notified().await;
		}
		Ok(result)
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
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
		size: u64,
		generation: Option<aidash_application::ports::blob_store::StorageGeneration>,
		input: aidash_application::ports::blob_store::BlobReader,
	) -> aidash_application::Result<aidash_application::ports::blob_store::PutResult> {
		self.inner
			.put_if_absent_at(io, tenant, digest, size, generation, input)
			.await
	}
	async fn get_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
		generation: Option<aidash_application::ports::blob_store::StorageGeneration>,
		range: Option<std::ops::Range<u64>>,
	) -> aidash_application::Result<Option<aidash_application::ports::blob_store::BlobReader>> {
		self.inner
			.get_at(io, tenant, digest, generation, range)
			.await
	}
	async fn exists_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
		generation: Option<aidash_application::ports::blob_store::StorageGeneration>,
	) -> aidash_application::Result<bool> {
		self.inner.exists_at(io, tenant, digest, generation).await
	}
	async fn delete_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
		generation: Option<aidash_application::ports::blob_store::StorageGeneration>,
	) -> aidash_application::Result<()> {
		self.inner.delete_at(io, tenant, digest, generation).await
	}
	async fn stage_stream_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		input: aidash_application::ports::blob_store::BlobReader,
	) -> aidash_application::Result<aidash_application::ports::blob_store::StagedBlob> {
		self.inner.stage_stream_at(io, tenant, input).await
	}
	async fn publish_staged_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		staged: aidash_application::ports::blob_store::StagedBlob,
		generation: aidash_application::ports::blob_store::StorageGeneration,
	) -> aidash_application::Result<aidash_application::ports::blob_store::PutResult> {
		self.inner.publish_staged_at(io, staged, generation).await
	}
	async fn abort_staged_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		staged: aidash_application::ports::blob_store::StagedBlob,
	) -> aidash_application::Result<()> {
		self.inner.abort_staged_at(io, staged).await
	}
}

#[rstest::rstest]
#[tokio::test]
async fn another_writer_can_publish_while_the_first_put_awaits_its_receipt(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let scope = db.tenant("acme").await;
	let mut store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://immutable-writers").unwrap(),
	)
	.await
	.unwrap();
	let root = tempfile::tempdir().unwrap();
	let mut profile = (*store.capabilities.0).clone();
	profile.storage = root.path().to_owned();
	let blobs = Arc::new(DelayedReceipt::default());
	store.capabilities = Runtime::new(profile)
		.unwrap()
		.with_blob_store(blobs.clone());
	let bytes = b"one physical object";
	let hash = digest(bytes);
	let prepare = async || {
		let mut tx = store.control_pool.begin(&scope).await.unwrap();
		let mut pending = store
			.capabilities
			.begin_object_for(
				&mut tx,
				"acme",
				None,
				"thread_attachment",
				bytes.len() as u64,
				false,
			)
			.await
			.unwrap();
		pending.write_block(bytes).await.unwrap();
		(tx, pending)
	};
	let (first, pending) = prepare().await;
	let slow = tokio::spawn(async move { pending.seal(None).await });
	tokio::time::timeout(Duration::from_secs(10), blobs.written.notified())
		.await
		.unwrap();

	// The first digest is protected only by its committed reservation.
	// The next seal must reuse and verify those bytes before the first
	// receipt returns. Replacing them would block on a second insertion.
	let (mut second, pending) = prepare().await;
	let sealed = tokio::time::timeout(Duration::from_secs(5), pending.seal(Some(&hash)))
		.await
		.expect("a put held the digest lock or replaced the first writer's bytes")
		.unwrap();
	let mut sweep = store.control_pool.begin(&scope).await.unwrap();
	assert_eq!(
		reclaim_blob(&store, &mut sweep, "acme", &hash)
			.await
			.unwrap(),
		BlobReclamation::Retained,
	);
	sweep.commit().await.unwrap();
	let (id, published) = sealed.publish_in(&mut *second, "acme").await.unwrap();
	second.commit().await.unwrap();
	assert_eq!(published, hash);
	blobs.resume.notify_one();
	let abandoned = tokio::time::timeout(Duration::from_secs(10), slow)
		.await
		.expect("the first receipt must settle")
		.unwrap()
		.unwrap();
	assert_eq!(abandoned.digest(), hash);
	drop(abandoned);
	first.rollback().await.unwrap();

	let pending = Query::select()
		.column("id")
		.from("core_blob_uploads")
		.and_where(Expr::col("tenant").eq("acme"))
		.limit(1)
		.to_string(PostgresQueryBuilder);
	tokio::time::timeout(Duration::from_secs(10), async {
		while native::query_scalar::<uuid::Uuid>(&pending)
			.scalar_optional(store.control_pool.in_scope(&scope))
			.await
			.unwrap()
			.is_some()
		{
			tokio::time::sleep(Duration::from_millis(25)).await;
		}
	})
	.await
	.expect("both physical reservations must eventually retire");
	let mut sweep = store.control_pool.begin(&scope).await.unwrap();
	assert_eq!(
		reclaim_blob(&store, &mut sweep, "acme", &hash)
			.await
			.unwrap(),
		BlobReclamation::Retained,
	);
	let owner = native::query_scalar::<String>(
		&Query::select()
			.column("digest")
			.from("core_objects")
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *sweep)
	.await
	.unwrap();
	let charged = native::query_scalar::<i64>(
		&Query::select()
			.column("used_bytes")
			.from("core_quotas")
			.and_where(Expr::col("tenant").eq("acme"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *sweep)
	.await
	.unwrap();
	sweep.commit().await.unwrap();
	assert_eq!(owner, hash);
	assert_eq!(charged, bytes.len() as i64);
	let mut reader = blobs
		.get("acme", hash.parse().unwrap(), None)
		.await
		.unwrap()
		.unwrap();
	let mut actual = Vec::new();
	reader.read_to_end(&mut actual).await.unwrap();
	assert_eq!(actual, bytes);
}
