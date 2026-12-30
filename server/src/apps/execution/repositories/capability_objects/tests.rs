//! Two logical writers can finish the same immutable digest in either order.
use super::{NewObject, Runtime, SealedObject, digest, lease_until};
use crate::database::fixture::PoolFixture as _;
use crate::{
	apps::execution::{
		repositories::blob_fencing::deletion::{self, Collection},
		test_database::{DatabaseFixture, database},
	},
	database::{native, provider_io::blob_io},
	store::Store,
};
use aidash_application::ports::blob_store::{
	BlobReader, BlobStore, FencedBlobs as _, PutResult, memory::MemoryBlobStore,
};
use aidash_domain::{capabilities::Digest, nodes::DeploymentId};
use reinhardt::query::{
	Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};
use std::{ops::Range, sync::Arc, time::Duration};
use tokio::{io::AsyncReadExt as _, sync::Notify};

#[derive(Default)]
struct DelayedReceipt {
	inner: MemoryBlobStore,
	written: Notify,
	resume: Notify,
	deletes: std::sync::atomic::AtomicU32,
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
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
		size: u64,
		generation: aidash_application::ports::blob_store::StorageGeneration,
		input: aidash_application::ports::blob_store::BlobReader,
	) -> aidash_application::Result<aidash_application::ports::blob_store::PutResult> {
		let result = self
			.inner
			.put_if_absent_at(io, tenant, digest, size, generation, input)
			.await?;
		if result == PutResult::Inserted {
			self.written.notify_one();
			self.resume.notified().await;
		}
		Ok(result)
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
		self.deletes
			.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
		// Slower than one database settlement may take.
		tokio::time::sleep(Duration::from_millis(500)).await;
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

/// Store an object's bytes with no transaction open.
async fn stage(
	store: Store,
	bytes: &'static [u8],
	expected: Option<String>,
) -> crate::Result<SealedObject> {
	blob_io(move |outside| {
		Box::pin(async move {
			store
				.capabilities
				.stage_bytes(
					outside,
					&store.pool,
					"acme",
					NewObject {
						area: None,
						kind: "thread_attachment",
						size: bytes.len() as u64,
						grandfather_existing: false,
					},
					bytes,
					expected.as_deref(),
				)
				.await
		})
	})
	.await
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
	let slow = tokio::spawn(stage(store.clone(), bytes, None));
	tokio::time::timeout(Duration::from_secs(10), blobs.written.notified())
		.await
		.unwrap();

	// The first digest is protected only by its committed reservation.
	// The next seal must reuse and verify those bytes before the first
	// receipt returns. Replacing them would block on a second insertion.
	let sealed = stage(store.clone(), bytes, Some(hash.clone()));
	let sealed = tokio::time::timeout(Duration::from_secs(5), sealed)
		.await
		.expect("a put held the digest lock or replaced the first writer's bytes")
		.unwrap();
	let mut sweep = store.control_pool.begin(&scope).await.unwrap();
	assert_eq!(
		deletion::mark_unreferenced(&mut sweep, "acme", &hash)
			.await
			.unwrap(),
		Collection::Retained,
	);
	sweep.commit().await.unwrap();
	let mut second = store.control_pool.begin(&scope).await.unwrap();
	let (id, published) = sealed.publish_in(&mut *second, "acme").await.unwrap();
	second.commit().await.unwrap();
	assert_eq!(published, hash);
	blobs.resume.notify_one();
	let abandoned = tokio::time::timeout(Duration::from_secs(10), slow)
		.await
		.expect("the first receipt must settle")
		.unwrap()
		.unwrap();
	assert_eq!(abandoned.hash, hash);
	drop(abandoned);

	let settled = async |what: &str| {
		// The reservation goes first, whatever the store does, and the marker last.
		for table in ["core_blob_uploads", "core_blob_deletions"] {
			tokio::time::timeout(Duration::from_secs(10), async {
				while native::query_scalar::<String>(
					&Query::select()
						.column("tenant")
						.from(table)
						.and_where(Expr::col("tenant").eq("acme"))
						.limit(1)
						.to_string(PostgresQueryBuilder),
				)
				.scalar_optional(store.control_pool.in_scope(&scope))
				.await
				.unwrap()
				.is_some()
				{
					tokio::time::sleep(Duration::from_millis(25)).await;
				}
			})
			.await
			.unwrap_or_else(|_| panic!("{what}: a row stayed in {table}"));
		}
	};
	settled("both writers").await;
	let mut sweep = store.control_pool.begin(&scope).await.unwrap();
	assert_eq!(
		deletion::mark_unreferenced(&mut sweep, "acme", &hash)
			.await
			.unwrap(),
		Collection::Retained,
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
	assert_eq!(
		blobs.deletes.load(std::sync::atomic::Ordering::SeqCst),
		0,
		"published bytes stay"
	);

	// Sealing catalogues the bytes, so dropping the object only releases its
	// reservation. Collection then deletes them once, however long the store takes.
	let unowned = b"bytes of an abandoned upload";
	blobs.resume.notify_one();
	let sealed = stage(store.clone(), unowned, None).await.unwrap();
	let abandoned = sealed.hash.clone();
	drop(sealed);
	settled("the abandoned upload").await;
	assert_eq!(blobs.deletes.load(std::sync::atomic::Ordering::SeqCst), 0);
	let mut sweep = store.control_pool.begin(&scope).await.unwrap();
	let Collection::Marked(marked) = deletion::mark_unreferenced(&mut sweep, "acme", &abandoned)
		.await
		.unwrap()
	else {
		panic!("nothing refers to the abandoned bytes")
	};
	sweep.commit().await.unwrap();
	assert!(
		deletion::finish_isolated(&store.pool, blobs.clone(), marked)
			.await
			.unwrap()
	);
	settled("the collected upload").await;
	assert_eq!(blobs.deletes.load(std::sync::atomic::Ordering::SeqCst), 1);
	assert!(
		!blobs
			.exists("acme", abandoned.parse().unwrap())
			.await
			.unwrap()
	);
}

/// A writer that stopped after its put leaves a leased row that alone names the
/// key of its bytes. Only the sweep of lapsed leases may release it.
#[rstest::rstest]
#[tokio::test]
async fn the_bytes_of_a_stopped_writer_are_collected_from_its_reservation(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let scope = db.tenant("acme").await;
	let mut store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://stopped-writers").unwrap(),
	)
	.await
	.unwrap();
	let root = tempfile::tempdir().unwrap();
	let mut profile = (*store.capabilities.0).clone();
	profile.storage = root.path().to_owned();
	let blobs = Arc::new(MemoryBlobStore::default());
	store.capabilities = Runtime::new(profile)
		.unwrap()
		.with_blob_store(blobs.clone());
	let bytes = b"stored, but never catalogued";
	let writer = store.clone();
	let id = blob_io(move |outside| {
		Box::pin(async move {
			let object = NewObject {
				area: None,
				kind: "thread_attachment",
				size: bytes.len() as u64,
				grandfather_existing: false,
			};
			let runtime = &writer.capabilities;
			let mut pending = runtime
				.stage_object(outside, &writer.pool, "acme", object)
				.await
				.unwrap();
			pending.write_block(bytes).await.unwrap();
			let hash = digest(bytes);
			let target = pending.bind("acme", &hash).await.unwrap();
			runtime
				.blob_store()
				.await
				.unwrap()
				.put_generation(
					outside,
					"acme",
					hash.parse().unwrap(),
					bytes.len() as u64,
					target.writes_at(),
					Box::pin(&bytes[..]),
				)
				.await
				.unwrap();
			let id = pending.id;
			std::mem::forget(pending);
			id
		})
	})
	.await;
	native::query(
		&Query::update()
			.table("core_blob_uploads")
			.value_expr("lease_until", lease_until(Duration::ZERO))
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(store.pool.in_scope(&scope))
	.await
	.unwrap();
	let reservations = async || {
		native::query_scalar::<uuid::Uuid>(
			&Query::select()
				.column("id")
				.from("core_blob_uploads")
				.and_where(Expr::col("tenant").eq("acme"))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_all(store.pool.in_scope(&scope))
		.await
		.unwrap()
	};
	assert_eq!(reservations().await, vec![id]);
	assert_eq!(
		blobs
			.generations("acme", digest(bytes).parse().unwrap())
			.len(),
		1
	);

	crate::database::test_root(async |outside| {
		store
			.capabilities
			.reap_transfers(outside, &store.pool, None, Duration::from_secs(10))
			.await
	})
	.await
	.unwrap();
	assert!(reservations().await.is_empty());
	assert!(
		blobs
			.generations("acme", digest(bytes).parse().unwrap())
			.is_empty()
	);
}

fn db_error(
	code: &str,
	kind: reinhardt::core::exception::DatabaseErrorKind,
	message: &str,
) -> crate::Error {
	use reinhardt::core::exception::DatabaseError;
	crate::Error::Framework(DatabaseError::new(kind, message).with_code(code).into())
}

fn fast_policy() -> crate::database::leased_settlement::SettlementPolicy {
	crate::database::leased_settlement::SettlementPolicy {
		retry: crate::database::retry::Bounded {
			max_attempts: 4,
			first: Duration::from_millis(5),
			cap: Duration::from_millis(15),
			budget: Duration::from_millis(120),
		},
		lock_reserve: Duration::from_millis(10),
		max_lock_timeout: Duration::from_millis(50),
	}
}

#[tokio::test]
async fn transfer_settlement_retries_55p03_and_40p01_and_halts_on_08007() {
	use crate::database::leased_settlement::{self, CommitOutcome, SettlementError};
	use reinhardt::core::exception::DatabaseErrorKind;
	use std::sync::atomic::{AtomicU32, Ordering};

	// Transient 55P03 and 40P01 recover within one bounded settlement pass.
	let attempts = AtomicU32::new(0);
	leased_settlement::retry_settlement("capability_object_publish", fast_policy(), |_deadline| {
		let attempt = attempts.fetch_add(1, Ordering::SeqCst);
		async move {
			match attempt {
				0 => Err(db_error(
					"55P03",
					DatabaseErrorKind::Timeout,
					"lock timeout",
				)),
				1 => Err(db_error(
					"40P01",
					DatabaseErrorKind::Transaction,
					"deadlock detected",
				)),
				_ => Ok(()),
			}
		}
	})
	.await
	.unwrap();
	assert_eq!(attempts.load(Ordering::SeqCst), 3);

	// Lost commit reply (08007) halts immediately without retrying or double-charging.
	let attempts = AtomicU32::new(0);
	let err = leased_settlement::retry_settlement(
		"capability_object_publish",
		fast_policy(),
		|_deadline| {
			attempts.fetch_add(1, Ordering::SeqCst);
			async {
				Err::<(), _>(db_error(
					"08007",
					DatabaseErrorKind::Connection,
					"transaction resolution unknown",
				))
			}
		},
	)
	.await
	.unwrap_err();
	match err {
		SettlementError::AmbiguousCommit {
			error,
			outcome,
			attempts: count,
		} => {
			assert!(error.has_database_code("08007"));
			assert_eq!(outcome, CommitOutcome::UnknownLostReply);
			assert_eq!(count, 1);
		}
		other => panic!("expected AmbiguousCommit on 08007, got {other:?}"),
	}
	assert_eq!(attempts.load(Ordering::SeqCst), 1);

	// Ownership/quota conflicts are never retried.
	let attempts = AtomicU32::new(0);
	let err = leased_settlement::retry_settlement(
		"capability_object_publish",
		fast_policy(),
		|_deadline| {
			attempts.fetch_add(1, Ordering::SeqCst);
			async { Err::<(), _>(crate::Error::Conflict("UPLOAD_RESERVATION_CHANGED".into())) }
		},
	)
	.await
	.unwrap_err();
	assert!(matches!(
		err,
		SettlementError::NonRetryable { attempts: 1, .. }
	));
}

#[tokio::test(start_paused = true)]
async fn a_transfer_stops_before_its_last_confirmed_lease_ends() {
	use super::transfer::keep_alive;
	use std::sync::Mutex;
	use tokio::time::Instant;
	// Arrange: the first renewal is confirmed, every later one meets contention.
	let started = Instant::now();
	let confirmed = Mutex::new(started);
	let mut beats = 0;
	// Act
	let stopped: crate::Result<()> = keep_alive(
		&confirmed,
		|| {
			beats += 1;
			let renewed = beats == 1;
			async move { Ok(renewed) }
		},
		std::future::pending(),
	)
	.await;
	// Assert: the two-minute lease confirmed at 30 s was never outlived.
	assert!(
		matches!(stopped, Err(crate::Error::Conflict(_))),
		"{stopped:?}"
	);
	let confirmed = *confirmed.lock().unwrap();
	assert_eq!(confirmed, started + Duration::from_secs(30));
	assert!(started.elapsed() < Duration::from_secs(150));
	assert!(beats > 4, "a refused beat is repeated: {beats}");
}

#[tokio::test(start_paused = true)]
async fn a_renewed_transfer_outlives_several_leases() {
	use super::transfer::keep_alive;
	let confirmed = std::sync::Mutex::new(tokio::time::Instant::now());
	let result = keep_alive(&confirmed, || async { Ok(true) }, async {
		tokio::time::sleep(Duration::from_secs(600)).await;
		Ok(7)
	})
	.await;
	assert_eq!(result.unwrap(), 7);
}

/// A task that was not scheduled past the end of its lease must not touch the
/// store again, although its transfer and its timers are all ready by then.
#[tokio::test(start_paused = true)]
async fn a_transfer_that_resumes_after_its_lease_is_not_polled_again() {
	use super::transfer::keep_alive;
	use std::{
		cell::{Cell, RefCell},
		task::{Poll, Waker},
	};
	let confirmed = std::sync::Mutex::new(tokio::time::Instant::now());
	let polls = Cell::new(0);
	let waker = RefCell::new(None::<Waker>);
	let transfer = keep_alive(
		&confirmed,
		|| async { Ok(true) },
		std::future::poll_fn(|context| {
			polls.set(polls.get() + 1);
			if polls.get() > 1 {
				return Poll::Ready(Ok(()));
			}
			*waker.borrow_mut() = Some(context.waker().clone());
			Poll::Pending
		}),
	);
	let late = async {
		tokio::time::advance(Duration::from_secs(121)).await;
		waker.borrow_mut().take().unwrap().wake();
	};
	let (stopped, ()) = tokio::join!(transfer, late);
	assert!(
		matches!(stopped, Err(crate::Error::Conflict(_))),
		"{stopped:?}"
	);
	assert_eq!(polls.get(), 1);
}

#[tokio::test]
async fn remote_upload_spool_accounts_bytes_waits_for_space_and_enforces_bounds() {
	use super::transfer::SpoolWait;
	use crate::apps::execution::capabilities::serializers::core::BlobStorage;
	use aidash_application::worker_budget::WorkerSpool;

	let dir = tempfile::tempdir().unwrap();
	let spool = WorkerSpool::new(dir.path().to_path_buf(), 10).unwrap();
	let mut profile = crate::capabilities::Profile {
		blob_storage: BlobStorage::S3 {
			bucket: "test-bucket".into(),
		},
		..Default::default()
	};
	profile.storage = dir.path().join("unused-local-storage");
	let runtime = Runtime::new(profile)
		.unwrap()
		.with_worker_spool(spool.clone());

	// Over-ceiling requests are refused immediately with a non-retryable error.
	let oversized = runtime
		.upload_spool("tenant-a", 11, "test_oversized", SpoolWait::Wait)
		.await;
	assert!(matches!(oversized, Err(crate::Error::Invalid(_))));
	assert!(matches!(
		runtime.check_spool_ceiling(11),
		Err(crate::Error::Invalid(_))
	));
	assert_eq!(spool.snapshot().used_bytes, 0);

	// First reservation fills most of the spool.
	let mut first = runtime
		.upload_spool("tenant-a", 8, "test_first", SpoolWait::Wait)
		.await
		.unwrap();
	assert_eq!(spool.snapshot().used_bytes, 8);
	assert_eq!(first.reserved_bytes(), Some(8));

	// Writing past the reserved size fails without overrunning the budget.
	first.write_all(b"12345678").await.unwrap();
	let overflow = first.write_all(b"9").await;
	assert!(matches!(overflow, Err(crate::Error::Invalid(_))));

	// A non-waiting caller refuses immediately instead of waiting.
	let busy = runtime
		.upload_spool("tenant-b", 4, "test_nowait", SpoolWait::NoWait)
		.await;
	assert!(matches!(busy, Err(crate::Error::Unavailable(_))));

	// A waiting caller from another tenant waits until the first drops.
	let waiting_runtime = runtime.clone();
	let waiting = tokio::spawn(async move {
		waiting_runtime
			.upload_spool("tenant-b", 4, "test_wait", SpoolWait::Wait)
			.await
	});
	tokio::time::sleep(Duration::from_millis(50)).await;
	assert!(!waiting.is_finished());

	drop(first);
	let second = tokio::time::timeout(Duration::from_secs(2), waiting)
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	assert_eq!(spool.snapshot().used_bytes, 4);
	drop(second);
	assert_eq!(spool.snapshot().used_bytes, 0);
}

#[rstest::rstest]
#[tokio::test]
async fn begin_object_with_quota_refuses_immediately_when_remote_spool_is_full(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::execution::capabilities::serializers::core::BlobStorage;
	use aidash_application::{tenancy::TenancyScope, worker_budget::WorkerSpool};

	let db = database.await;
	let _scope = db.tenant("acme").await;
	let mut store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://spool-tx-refusal").unwrap(),
	)
	.await
	.unwrap();
	let dir = tempfile::tempdir().unwrap();
	let spool = WorkerSpool::new(dir.path().to_path_buf(), 16).unwrap();
	let mut profile = (*store.capabilities.0).clone();
	profile.blob_storage = BlobStorage::S3 {
		bucket: "test-bucket".into(),
	};
	profile.storage = dir.path().join("unused-local-storage");
	let blobs = Arc::new(MemoryBlobStore::default());
	store.capabilities = Runtime::new(profile)
		.unwrap()
		.with_blob_store(blobs)
		.with_worker_spool(spool.clone());

	// Hold 12 of 16 bytes so an 8-byte reservation cannot fit.
	let held = store
		.capabilities
		.upload_spool(
			"other",
			12,
			"test_holder",
			super::transfer::SpoolWait::NoWait,
		)
		.await
		.unwrap();
	assert_eq!(spool.snapshot().used_bytes, 12);

	let scope = TenancyScope::tenant("acme").unwrap();
	let result = crate::database::test_root(async |outside| {
		store
			.pool
			.scoped_with(outside, &scope, async |tx| {
				store
					.capabilities
					.begin_object_with_quota(
						tx,
						"acme",
						super::ObjectReservation {
							id: uuid::Uuid::new_v4(),
							area: None,
							kind: "thread_attachment",
							size: 8,
							grandfather_existing: true,
							conversion_credit: 0,
						},
					)
					.await
			})
			.await
	})
	.await;
	assert!(
		matches!(result, Err(crate::Error::Unavailable(_))),
		"expected retryable Unavailable refusal instead of waiting in tx"
	);

	drop(held);
	assert_eq!(spool.snapshot().used_bytes, 0);
}
