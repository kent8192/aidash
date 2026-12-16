//! Scratch generation and ticket changes during manifest reads and writes.
use super::*;
use aidash_application::ports::blob_store::{BlobReader, BlobStore, PutResult};
use sha2::Sha256;
use std::{
	ops::Range,
	sync::{Arc, Mutex},
};
use tokio::sync::Notify;
struct BlockingGate {
	digest: Digest,
	entered: Arc<Notify>,
	release: Arc<Notify>,
}

struct BlockingBlobStore {
	inner: Arc<dyn BlobStore>,
	gate: Mutex<Option<BlockingGate>>,
}

impl BlockingBlobStore {
	fn new(inner: Arc<dyn BlobStore>) -> Self {
		Self {
			inner,
			gate: Mutex::new(None),
		}
	}

	fn arm(&self, digest: Digest) -> (Arc<Notify>, Arc<Notify>) {
		let entered = Arc::new(Notify::new());
		let release = Arc::new(Notify::new());
		*self.gate.lock().unwrap() = Some(BlockingGate {
			digest,
			entered: entered.clone(),
			release: release.clone(),
		});
		(entered, release)
	}

	async fn wait_if_armed(&self, digest: Digest) {
		let gate = {
			let mut guard = self.gate.lock().unwrap();
			if guard.as_ref().is_some_and(|g| g.digest == digest) {
				guard.take()
			} else {
				None
			}
		};
		if let Some(gate) = gate {
			gate.entered.notify_one();
			gate.release.notified().await;
		}
	}
}

#[async_trait::async_trait]
impl BlobStore for BlockingBlobStore {
	async fn put_if_absent(
		&self,
		tenant: &str,
		digest: Digest,
		size: u64,
		input: BlobReader,
	) -> aidash_application::Result<PutResult> {
		self.wait_if_armed(digest).await;
		self.inner.put_if_absent(tenant, digest, size, input).await
	}

	async fn get(
		&self,
		tenant: &str,
		digest: Digest,
		range: Option<Range<u64>>,
	) -> aidash_application::Result<Option<BlobReader>> {
		self.wait_if_armed(digest).await;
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
}

#[rstest::rstest]
#[tokio::test]
async fn thread_wipe_cannot_publish_across_a_new_scratch_generation(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let reply = Arc::new(Mutex::new(serde_json::Value::Null));
	let endpoint = super::machines::stub_runner("/files/clear-status", reply).await;
	let mut rig = super::machines::Rig::new(&db, Some(&endpoint)).await;
	let blobs = Arc::new(BlockingBlobStore::new(
		rig.store.capabilities.blob_store().await.unwrap(),
	));
	rig.store.capabilities = rig
		.store
		.capabilities
		.clone()
		.with_blob_store(blobs.clone());
	let content = b"shared";
	let digest = Digest::from_bytes(Sha256::digest(content).into());
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	bases::store_content(
		&rig.store,
		&mut tx,
		"acme",
		digest,
		content.len() as u64,
		Box::pin(std::io::Cursor::new(content.to_vec())),
	)
	.await
	.unwrap();
	crate::database::native::query(
		&Query::update()
			.table("threads")
			.value("scratch_wipe_requested", true)
			.and_where(Expr::col("id").eq(Expr::value(rig.thread)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	let ticket = crate::database::native::query_scalar::<String>(
		&Query::select()
			.expr(Expr::col("xmin").cast_as("text"))
			.from("threads")
			.and_where(Expr::col("id").eq(Expr::value(rig.thread)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let kept = "shared/keep".to_owned();
	let original = SpaceBaseManifest::new(
		[
			(format!("threads/{}/remove", rig.thread), digest),
			(kept.clone(), digest),
		]
		.into(),
	)
	.unwrap();
	let before = rig
		.store
		.publish("acme", rig.space, None, &original)
		.await
		.unwrap();
	let (entered, resume) = blobs.arm(before);
	let advance = async {
		entered.notified().await;
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		assert!(try_lock_space(&mut *tx, "acme", rig.space).await.unwrap());
		crate::database::native::query(
			&Query::update()
				.table("scratch_spaces")
				.value("wipe_generation", 1_i64)
				.value("wipe_completed_generation", 1_i64)
				.and_where(Expr::col("id").eq(Expr::value(rig.space)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		resume.notify_one();
	};
	let mut wipe = ThreadWipe {
		tenant: "acme",
		space: rig.space,
		thread: rig.thread,
		ticket: &ticket,
		generation: 0,
		deleted: false,
	};
	let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
		tokio::join!(wipe_thread(&rig.store, &wipe, Some(&rig.settings)), advance)
	})
	.await
	.unwrap();
	assert!(matches!(result, Err(Error::TransactionPending)));
	let current = || async {
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let version = base(&rig.store, &mut tx, "acme", rig.space).await.unwrap();
		let pending = crate::database::native::query_scalar::<bool>(
			&Query::select()
				.column("scratch_wipe_requested")
				.from("threads")
				.and_where(Expr::col("id").eq(Expr::value(rig.thread)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		(version.digest, pending)
	};
	assert_eq!(current().await, (before.to_string(), true));
	// Retry against the new Scratch generation. This time supersede only
	// the Thread ticket while the replacement manifest is being uploaded.
	wipe.generation = 1;
	let retained = SpaceBaseManifest::new([(kept, digest)].into()).unwrap();
	let expected = Digest::from_bytes(Sha256::digest(retained.canonical_bytes()).into());
	let (uploading, resume) = blobs.arm(expected);
	let reissue = async {
		uploading.notified().await;
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		assert!(try_lock_space(&mut *tx, "acme", rig.space).await.unwrap());
		crate::database::native::query(
			&Query::update()
				.table("threads")
				.value("scratch_wipe_requested", true)
				.and_where(Expr::col("id").eq(Expr::value(rig.thread)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		let ticket = crate::database::native::query_scalar::<String>(
			&Query::select()
				.expr(Expr::col("xmin").cast_as("text"))
				.from("threads")
				.and_where(Expr::col("id").eq(Expr::value(rig.thread)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		resume.notify_one();
		ticket
	};
	let (result, next) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
		tokio::join!(wipe_thread(&rig.store, &wipe, Some(&rig.settings)), reissue)
	})
	.await
	.unwrap();
	assert_ne!(ticket, next);
	assert!(matches!(result, Err(Error::TransactionPending)));
	assert_eq!(current().await, (before.to_string(), true));

	wipe.ticket = &next;
	wipe_thread(&rig.store, &wipe, Some(&rig.settings))
		.await
		.unwrap();
	assert_eq!(current().await, (expected.to_string(), false));
}
