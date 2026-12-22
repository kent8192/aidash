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
		self.deletes
			.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
		// Slower than one database settlement may take.
		tokio::time::sleep(Duration::from_millis(500)).await;
		self.inner.delete(tenant, digest).await
	}

	async fn delete_tenant(&self, tenant: &str) -> aidash_application::Result<()> {
		self.inner.delete_tenant(tenant).await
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
	assert_eq!(
		blobs.deletes.load(std::sync::atomic::Ordering::SeqCst),
		0,
		"published bytes stay"
	);

	// Bytes no catalogue row owns are deleted once, however long the store takes.
	let unowned = b"bytes of an abandoned upload";
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let mut pending = store
		.capabilities
		.begin_object_for(
			&mut tx,
			"acme",
			None,
			"thread_attachment",
			unowned.len() as u64,
			false,
		)
		.await
		.unwrap();
	pending.write_block(unowned).await.unwrap();
	blobs.resume.notify_one();
	let sealed = pending.seal(None).await.unwrap();
	let abandoned = sealed.digest().to_owned();
	drop(sealed);
	tx.rollback().await.unwrap();
	tokio::time::timeout(Duration::from_secs(10), async {
		while native::query_scalar::<uuid::Uuid>(
			&Query::select()
				.column("id")
				.from("core_blob_uploads")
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
	.expect("a slow store must not keep the reservation");
	assert_eq!(blobs.deletes.load(std::sync::atomic::Ordering::SeqCst), 1);
	assert!(
		!blobs
			.exists("acme", abandoned.parse().unwrap())
			.await
			.unwrap()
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

/// A bound upload may already have reached the store, so it counts as sent.
fn assert_bound_uploads_count_as_sent() {
	use super::transfer::classify_transfer_state;
	use crate::database::leased_settlement::AttemptState;

	assert_eq!(
		classify_transfer_state(false, false),
		AttemptState::ReservedNeverDispatched
	);
	let bound_uncommitted = classify_transfer_state(true, false);
	assert_eq!(bound_uncommitted, AttemptState::DispatchedOutcomeUnknown);
	assert!(!bound_uncommitted.allows_release());
	assert!(!bound_uncommitted.allows_expiry_reopen());
	assert_eq!(
		classify_transfer_state(true, true),
		AttemptState::ReceiptCommitted
	);
	assert_eq!(
		classify_transfer_state(false, true),
		AttemptState::ReceiptCommitted
	);
}

#[tokio::test]
async fn transfer_release_reconciliation_retains_bound_transfers_and_defers_55p03() {
	use super::transfer::{classify_transfer_state, reconcile_transfer_release, transfer_fence};
	use crate::database::leased_settlement::{
		ReconciliationOutcome, ReleaseApplyOutcome, RetentionReason, RevocationDecision,
		SettlementDeadline,
	};
	use reinhardt::core::exception::DatabaseErrorKind;
	use std::sync::atomic::{AtomicU32, Ordering};
	use uuid::Uuid;

	assert_bound_uploads_count_as_sent();
	let id = Uuid::now_v7();
	let upload = Uuid::now_v7();
	let unbound_fence = transfer_fence("acme", id, upload, false);
	let bound_fence = transfer_fence("acme", id, upload, true);
	let rev_key = format!("capability-transfer:{upload}:{id}:revoke");
	assert_ne!(unbound_fence, bound_fence);
	assert_ne!(unbound_fence, transfer_fence("other", id, upload, false));
	assert!(
		SettlementDeadline::from_budget(Duration::ZERO)
			.remaining_lock_timeout()
			.is_none()
	);

	// Bound transfer (put_if_absent may have executed) never releases as unexecuted.
	let revoke_calls = AtomicU32::new(0);
	let release_calls = AtomicU32::new(0);
	let outcome = reconcile_transfer_release(
		bound_fence.clone(),
		rev_key.clone(),
		classify_transfer_state(true, false),
		fast_policy(),
		|_deadline| {
			revoke_calls.fetch_add(1, Ordering::SeqCst);
			async { Ok(RevocationDecision::RevokedNeverDispatched) }
		},
		|_proof, _deadline| {
			release_calls.fetch_add(1, Ordering::SeqCst);
			async { Ok(ReleaseApplyOutcome::Released) }
		},
	)
	.await
	.unwrap();
	assert_eq!(revoke_calls.load(Ordering::SeqCst), 0);
	assert_eq!(release_calls.load(Ordering::SeqCst), 0);
	assert_eq!(
		outcome,
		ReconciliationOutcome::EscalatedIntervention {
			fence: bound_fence.clone(),
			reason: RetentionReason::OutcomeUnknownAfterCrash,
		}
	);

	// Unbound reservation releases only with a matching PreDispatchProof.
	let released = reconcile_transfer_release(
		unbound_fence.clone(),
		rev_key.clone(),
		classify_transfer_state(false, false),
		fast_policy(),
		|_deadline| async { Ok(RevocationDecision::RevokedNeverDispatched) },
		|proof, _deadline| {
			let expected = unbound_fence.clone();
			async move {
				assert!(proof.matches(&expected));
				Ok(ReleaseApplyOutcome::Released)
			}
		},
	)
	.await
	.unwrap();
	assert_eq!(
		released,
		ReconciliationOutcome::Released {
			fence: unbound_fence.clone()
		}
	);

	// Sustained 55P03 during revocation defers without calling apply_release.
	let release_calls = AtomicU32::new(0);
	let deferred = reconcile_transfer_release(
		unbound_fence.clone(),
		rev_key.clone(),
		classify_transfer_state(false, false),
		fast_policy(),
		|_deadline| async { Err(db_error("55P03", DatabaseErrorKind::Timeout, "row busy")) },
		|_proof, _deadline| {
			release_calls.fetch_add(1, Ordering::SeqCst);
			async { Ok(ReleaseApplyOutcome::Released) }
		},
	)
	.await
	.unwrap();
	assert_eq!(release_calls.load(Ordering::SeqCst), 0);
	assert_eq!(
		deferred,
		ReconciliationOutcome::DeferredForNextSweep {
			fence: unbound_fence.clone(),
			revocation_key: rev_key.clone(),
			revoked: false,
		}
	);

	// Committed catalogue blobs are retained untouched without revocation/release.
	let revoke_calls = AtomicU32::new(0);
	let release_calls = AtomicU32::new(0);
	let retained = reconcile_transfer_release(
		bound_fence.clone(),
		rev_key,
		classify_transfer_state(true, true),
		fast_policy(),
		|_deadline| {
			revoke_calls.fetch_add(1, Ordering::SeqCst);
			async { Ok(RevocationDecision::RevokedNeverDispatched) }
		},
		|_proof, _deadline| {
			release_calls.fetch_add(1, Ordering::SeqCst);
			async { Ok(ReleaseApplyOutcome::Released) }
		},
	)
	.await
	.unwrap();
	assert_eq!(revoke_calls.load(Ordering::SeqCst), 0);
	assert_eq!(release_calls.load(Ordering::SeqCst), 0);
	assert_eq!(
		retained,
		ReconciliationOutcome::Retained {
			fence: bound_fence,
			reason: RetentionReason::ReceiptCommitted,
		}
	);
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
