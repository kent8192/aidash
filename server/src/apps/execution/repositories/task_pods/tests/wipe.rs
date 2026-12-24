//! Scratch generation and ticket changes during manifest reads and writes.
use super::*;
use crate::apps::execution::repositories::task_pods::publication::fixtures;
use crate::database::fixture::PoolFixture as _;
use crate::database::test_root;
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
	async fn put_if_absent_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
		size: u64,
		generation: aidash_application::ports::blob_store::StorageGeneration,
		input: aidash_application::ports::blob_store::BlobReader,
	) -> aidash_application::Result<aidash_application::ports::blob_store::PutResult> {
		self.wait_if_armed(digest).await;
		self.inner
			.put_if_absent_at(io, tenant, digest, size, generation, input)
			.await
	}
	async fn get_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
		generation: aidash_application::ports::blob_store::StorageGeneration,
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
		generation: aidash_application::ports::blob_store::StorageGeneration,
	) -> aidash_application::Result<bool> {
		self.inner.exists_at(io, tenant, digest, generation).await
	}
	async fn delete_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
		generation: aidash_application::ports::blob_store::StorageGeneration,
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

/// Ask for the Rig's Thread to be wiped; returns the ticket of the request.
async fn request_wipe(rig: &super::machines::Rig) -> String {
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	crate::database::lock_order::execute_update_for_mode(
		&mut *tx,
		crate::database::lock_order::LockResource::Threads,
		vec![crate::database::lock_order::LockKey::Uuid(rig.thread)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value("scratch_wipe_requested", true)
				.and_where(Expr::col("id").eq(Expr::value(rig.thread)));
		},
	)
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
	ticket
}

/// Removing a Thread from the Space Base locks nothing of the Space while the
/// next manifest is uploaded. A base published meanwhile makes it give the
/// upload back and try later.
#[rstest::rstest]
#[case::alone(false)]
#[case::overtaken(true)]
#[tokio::test]
async fn removing_a_thread_holds_no_lock_while_it_uploads(
	#[future] database: DatabaseFixture,
	#[case] overtaken: bool,
) {
	use super::counting::{Op, counted, unlocked_while_held};
	let db = database.await;
	let rig = super::machines::Rig::new(&db, None).await;
	let digest = fixtures::store_blobs(&rig.store, "acme", [b"shared".to_vec()]).await[0];
	let kept = fold::Files::from([("shared/keep".to_owned(), digest)]);
	let mut original = kept.clone();
	original.insert(format!("threads/{}/remove", rig.thread), digest);
	fixtures::store_version(&rig.store, "acme", rig.space, original, true).await;
	let ticket = request_wipe(&rig).await;
	let (store, blobs) = counted(&rig.store).await;
	let (thread, space) = (rig.thread, rig.space);
	let other = fold::Files::from([("shared/other".to_owned(), digest)]);

	let removed = unlocked_while_held(
		&rig.store,
		rig.space,
		blobs.hold(Op::Write),
		async move {
			let wipe = ThreadWipe {
				tenant: "acme",
				thread,
				space,
				ticket: &ticket,
				generation: 0,
				deleted: false,
			};
			test_root(async |outside| bases::remove_thread(outside, &store, &wipe).await).await
		},
		async {
			if overtaken {
				fixtures::store_version(&rig.store, "acme", rig.space, other.clone(), true).await;
			}
		},
	)
	.await;

	let current =
		test_root(async |outside| bases::ensure(outside, &rig.store, "acme", rig.space).await)
			.await
			.unwrap();
	let files = fold::load_base(
		&rig.store,
		"acme",
		&current.digest,
		current.manifest_bytes as u64,
	)
	.await
	.unwrap();
	if overtaken {
		assert!(matches!(removed, Err(Error::TransactionPending)));
		assert_eq!(files, other);
	} else {
		assert_eq!(removed.unwrap().map(|(id, _)| id), Some(current.id));
		assert_eq!(files, kept);
	}
	assert_eq!(blobs.under_transaction(), 0);
	let reservations: i64 =
		sqlx::query_scalar("SELECT count(*) FROM core_blob_uploads WHERE lease_until > now()")
			.fetch_one(rig.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(reservations, 0, "no reservation is left");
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
	let digest = fixtures::store_blobs(&rig.store, "acme", [b"shared".to_vec()]).await[0];
	let ticket = request_wipe(&rig).await;
	let kept = "shared/keep".to_owned();
	let original = SpaceBaseManifest::new(
		[
			(format!("threads/{}/remove", rig.thread), digest),
			(kept.clone(), digest),
		]
		.into(),
	)
	.unwrap();
	let before = test_root(async |outside| {
		rig.store
			.publish(outside, "acme", rig.space, None, &original)
			.await
	})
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
		tokio::join!(
			test_root(
				async |outside| wipe_thread(outside, &rig.store, &wipe, Some(&rig.settings)).await
			),
			advance
		)
	})
	.await
	.unwrap();
	assert!(matches!(result, Err(Error::TransactionPending)));
	let current = || async {
		let version =
			test_root(async |outside| bases::ensure(outside, &rig.store, "acme", rig.space).await)
				.await
				.unwrap();
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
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
		let mut tx = rig
			.store
			.control_pool
			.begin_elsewhere(&rig.scope)
			.await
			.unwrap();
		assert!(try_lock_space(&mut *tx, "acme", rig.space).await.unwrap());
		crate::database::lock_order::execute_update_for_mode(
			&mut *tx,
			crate::database::lock_order::LockResource::Threads,
			vec![crate::database::lock_order::LockKey::Uuid(rig.thread)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value("scratch_wipe_requested", true)
					.and_where(Expr::col("id").eq(Expr::value(rig.thread)));
			},
		)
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
		tokio::join!(
			test_root(
				async |outside| wipe_thread(outside, &rig.store, &wipe, Some(&rig.settings)).await
			),
			reissue
		)
	})
	.await
	.unwrap();
	assert_ne!(ticket, next);
	assert!(matches!(result, Err(Error::TransactionPending)));
	assert_eq!(current().await, (before.to_string(), true));

	wipe.ticket = &next;
	test_root(async |outside| wipe_thread(outside, &rig.store, &wipe, Some(&rig.settings)).await)
		.await
		.unwrap();
	assert_eq!(current().await, (expected.to_string(), false));
}

/// An unchanged volume can renew its lease many times while a multi-Layer
/// wipe collects receipts. A change of owner must still force rediscovery.
#[rstest::rstest]
#[case::renew(false)]
#[case::hand_over(true)]
#[tokio::test]
async fn thread_wipe_receipt_survives_renewal_but_not_a_change_of_owner(
	#[case] replace: bool,
	#[future] database: DatabaseFixture,
) {
	use super::machines::{Gate, Rig, gated_stub_runner, observed, started};
	let db = database.await;
	let gate = Arc::new(Gate::default());
	let reply = Arc::new(Mutex::new(serde_json::Value::Null));
	let endpoint =
		gated_stub_runner("/files/clear-status", reply.clone(), Some(gate.clone())).await;
	let rig = Rig::new(&db, Some(&endpoint)).await;
	let owner = rig.task().await;
	let next = rig.task().await;
	let (layer, placed) = rig.place(owner).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(layer, observed(&placed, started("claim-1"), now), now)
		.await;
	let ticket = request_wipe(&rig).await;

	*reply.lock().unwrap() = serde_json::json!({
		"volume": "present", "wiped": true,
		"precondition": {"claim_uid":"claim-1", "receipt":ticket}
	});
	let wipe = ThreadWipe {
		tenant: "acme",
		thread: rig.thread,
		space: rig.space,
		ticket: &ticket,
		generation: 0,
		deleted: false,
	};
	let change = async {
		gate.entered.notified().await;
		if replace {
			let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
			assert!(hand_over(&mut tx, owner, next).await.unwrap());
			tx.commit().await.unwrap();
		} else {
			let before = rig.slot(layer).await.pod.unwrap().lease_expires_at;
			let later = now + chrono::Duration::seconds(2);
			let renewed = rig
				.step(layer, observed(&placed, started("claim-1"), later), later)
				.await;
			assert!(renewed.step.slot.pod.unwrap().lease_expires_at > before);
		}
		gate.release.notify_one();
	};
	let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
		tokio::join!(
			test_root(
				async |outside| wipe_thread(outside, &rig.store, &wipe, Some(&rig.settings)).await
			),
			change
		)
	})
	.await
	.expect("the status call must not own the Space or the Thread");
	if replace {
		assert!(matches!(result, Err(Error::TransactionPending)));
	} else {
		result.unwrap();
	}
	let pending = crate::database::native::query_scalar::<bool>(
		&Query::select()
			.column("scratch_wipe_requested")
			.from("threads")
			.and_where(Expr::col("id").eq(Expr::value(rig.thread)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(rig.store.control_pool.in_scope(&rig.scope))
	.await
	.unwrap();
	assert_eq!(pending, replace);
}
