//! A blob store that counts what reaches it, notices a caller that still holds
//! a database transaction, and can stop a call half-way as a slow object store
//! would, so a test can look at what is locked meanwhile.
use super::*;
use crate::database::fixture::PoolFixture as _;
use aidash_application::ports::blob_store::{
	BlobReader, BlobStore, OutsideIo, PutResult, StagedBlob, StorageGeneration,
};
use std::{
	sync::{
		Arc, Mutex,
		atomic::{AtomicUsize, Ordering},
	},
	time::Duration,
};
use tokio::sync::Notify;

/// How long held work may take to start or to finish.
const PATIENCE: Duration = Duration::from_secs(30);

/// A kind of blob store call to stop.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in super::super) enum Op {
	Read,
	/// A read of this digest.
	ReadOf(Digest),
	Write,
}

/// A stopped call: `entered` once it arrived, `release` to let it go on.
#[derive(Clone, Default)]
pub(in super::super) struct Held {
	entered: Arc<Notify>,
	release: Arc<Notify>,
}

/// A blob store that records every digest read or put, counts writes, and counts
/// calls made while the calling task held a database transaction.
pub(in super::super) struct Counting {
	inner: Arc<dyn BlobStore>,
	reads: Mutex<Vec<Digest>>,
	puts: Mutex<Vec<Digest>>,
	writes: AtomicUsize,
	under_transaction: AtomicUsize,
	held: Mutex<Option<(Op, Held)>>,
}

impl Counting {
	fn note(&self) {
		if crate::database::provider_io::open() != 0 {
			self.under_transaction.fetch_add(1, Ordering::SeqCst);
		}
	}
	async fn read(&self, digest: Digest) {
		self.note();
		self.reads.lock().unwrap().push(digest);
		self.pause(Op::Read).await;
		self.pause(Op::ReadOf(digest)).await;
	}
	async fn put(&self, digest: Digest) {
		self.puts.lock().unwrap().push(digest);
		self.write().await;
	}
	async fn write(&self) {
		self.note();
		self.writes.fetch_add(1, Ordering::SeqCst);
		self.pause(Op::Write).await;
	}
	async fn pause(&self, op: Op) {
		let held = {
			let mut held = self.held.lock().unwrap();
			if held.as_ref().is_some_and(|(armed, _)| *armed == op) {
				held.take()
			} else {
				None
			}
		};
		if let Some((_, held)) = held {
			held.entered.notify_one();
			held.release.notified().await;
		}
	}
	/// Stop the next `op` until it is released, as a slow object store would.
	pub(in super::super) fn hold(&self, op: Op) -> Held {
		let held = Held::default();
		*self.held.lock().unwrap() = Some((op, held.clone()));
		held
	}
	pub(in super::super) fn was_read(&self, digest: Digest) -> bool {
		self.reads.lock().unwrap().contains(&digest)
	}
	pub(in super::super) fn was_put(&self, digest: Digest) -> bool {
		self.puts.lock().unwrap().contains(&digest)
	}
	pub(in super::super) fn writes(&self) -> usize {
		self.writes.load(Ordering::SeqCst)
	}
	pub(in super::super) fn under_transaction(&self) -> usize {
		self.under_transaction.load(Ordering::SeqCst)
	}
}

#[async_trait::async_trait]
impl BlobStore for Counting {
	async fn put_if_absent(
		&self,
		tenant: &str,
		digest: Digest,
		size: u64,
		input: BlobReader,
	) -> aidash_application::Result<PutResult> {
		self.put(digest).await;
		self.inner.put_if_absent(tenant, digest, size, input).await
	}
	async fn get(
		&self,
		tenant: &str,
		digest: Digest,
		range: Option<std::ops::Range<u64>>,
	) -> aidash_application::Result<Option<BlobReader>> {
		self.read(digest).await;
		self.inner.get(tenant, digest, range).await
	}
	async fn exists(&self, tenant: &str, digest: Digest) -> aidash_application::Result<bool> {
		self.note();
		self.inner.exists(tenant, digest).await
	}
	async fn delete(&self, tenant: &str, digest: Digest) -> aidash_application::Result<()> {
		self.write().await;
		self.inner.delete(tenant, digest).await
	}
	async fn delete_tenant(&self, tenant: &str) -> aidash_application::Result<()> {
		self.write().await;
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
		self.put(digest).await;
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
		range: Option<std::ops::Range<u64>>,
	) -> aidash_application::Result<Option<BlobReader>> {
		self.read(digest).await;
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
		self.note();
		self.inner.exists_at(io, tenant, digest, generation).await
	}
	async fn delete_at(
		&self,
		io: OutsideIo<'_>,
		tenant: &str,
		digest: Digest,
		generation: StorageGeneration,
	) -> aidash_application::Result<()> {
		self.write().await;
		self.inner.delete_at(io, tenant, digest, generation).await
	}
	async fn stage_stream_at(
		&self,
		io: OutsideIo<'_>,
		tenant: &str,
		input: BlobReader,
	) -> aidash_application::Result<StagedBlob> {
		self.write().await;
		self.inner.stage_stream_at(io, tenant, input).await
	}
	async fn publish_staged_at(
		&self,
		io: OutsideIo<'_>,
		staged: StagedBlob,
		generation: StorageGeneration,
	) -> aidash_application::Result<PutResult> {
		self.write().await;
		self.inner.publish_staged_at(io, staged, generation).await
	}
	async fn abort_staged_at(
		&self,
		io: OutsideIo<'_>,
		staged: StagedBlob,
	) -> aidash_application::Result<()> {
		self.write().await;
		self.inner.abort_staged_at(io, staged).await
	}
}

/// `store` over a [`Counting`] view of its blob store.
pub(in super::super) async fn counted(store: &Store) -> (Store, Arc<Counting>) {
	let blobs = Arc::new(Counting {
		inner: store.capabilities.blob_store().await.unwrap(),
		reads: Mutex::default(),
		puts: Mutex::default(),
		writes: AtomicUsize::new(0),
		under_transaction: AtomicUsize::new(0),
		held: Mutex::default(),
	});
	let mut store = store.clone();
	store.capabilities = store.capabilities.clone().with_blob_store(blobs.clone());
	(store, blobs)
}

/// Assert that `space`'s capacity lock and its Layers, Pods and versions can
/// all be locked at once without waiting.
pub(in super::super) async fn assert_unlocked(store: &Store, tenant: &str, space: Uuid) {
	let scope = aidash_application::tenancy::TenancyScope::tenant(tenant).unwrap();
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	locks::space(&mut *tx, tenant, space)
		.await
		.expect("nobody holds the Space");
	locks::space_rows(
		&mut *tx,
		space,
		&[
			"execution_task_pods",
			"execution_task_layers",
			"execution_space_base_versions",
		],
	)
	.await
	.expect("nobody holds the Space's rows");
	tx.rollback().await.unwrap();
}

/// Run `work` until `held` stops it at the blob store, check that nothing of
/// `space` is locked and do `meanwhile`, then let it finish.
pub(in super::super) async fn unlocked_while_held<T: Send + 'static>(
	store: &Store,
	space: Uuid,
	held: Held,
	work: impl Future<Output = T> + Send + 'static,
	meanwhile: impl Future<Output = ()>,
) -> T {
	let running = tokio::spawn(work);
	tokio::time::timeout(PATIENCE, held.entered.notified())
		.await
		.expect("the work reaches the blob store");
	assert_unlocked(store, "acme", space).await;
	meanwhile.await;
	assert!(!running.is_finished(), "the blob store still holds it");
	held.release.notify_one();
	tokio::time::timeout(PATIENCE, running)
		.await
		.expect("the work finishes once the blob store answers")
		.unwrap()
}
