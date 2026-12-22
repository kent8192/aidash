use super::{CHANGED_DURING_CALL, ERROR_DETAIL_BYTES, error_detail, settle_while_claimed, settled};
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::{Error, semantic::remote::Failure};
use rstest::rstest;

#[rstest]
#[case::outage(Err(Error::RemoteSemantic(Failure::Unavailable)), false, ("pending", Some("engine_unavailable"), true))]
#[case::final_outage(Err(Error::RemoteSemantic(Failure::Unavailable)), true, ("failed", Some("engine_unavailable"), true))]
#[case::live_model_attempt(Err(Error::RemoteSemantic(Failure::Pending)), true, ("pending", Some("model_call_pending"), false))]
#[case::spent_ledger(Err(Error::RemoteSemantic(Failure::RetriesExhausted)), false, ("failed", Some("invalid_or_exhausted_work"), true))]
#[case::durable_budget(Err(Error::RemoteSemantic(Failure::DurableMemoryBudget)), false, ("failed", Some("invalid_or_exhausted_work"), true))]
#[case::queue_full(Err(Error::Conflict(crate::semantic::repositories::candidates::QUEUE_FULL.into())), true, ("pending", Some("candidate_queue_full"), false))]
#[case::complete(Ok(()), false, ("complete", None, true))]
#[case::budget_at_hard_limit(Err(Error::BudgetExhausted { stop: true, message: "Budget".into() }), true, ("pending", Some("budget_exhausted"), false))]
// ADR 0224: a source that moved during the provider call is retried, not
// blocked; the next attempt replays the recorded answer. On the last
// attempt it blocks, as a change found before the call does.
#[case::changed_during_call(Err(Error::Conflict(CHANGED_DURING_CALL.into())), false, ("pending", Some("sources_changed_during_call"), true))]
#[case::still_changing_on_the_last_attempt(Err(Error::Conflict(CHANGED_DURING_CALL.into())), true, ("blocked", Some("authority_or_source_changed"), true))]
#[case::other_conflict(Err(Error::Conflict("question source changed".into())), false, ("blocked", Some("authority_or_source_changed"), true))]
fn a_live_model_attempt_waits_without_consuming_a_job_attempt(
	#[case] outcome: crate::Result<()>,
	#[case] last: bool,
	#[case] expected: (&str, Option<&str>, bool),
) {
	// Act
	let actual = settled(&outcome, last);
	// Assert
	assert_eq!(actual, expected);
}

fn pool_timeout() -> Error {
	Error::Database(sqlx::Error::PoolTimedOut)
}

/// #728: an outage that ends before the claim expires leaves the claim's attempt to be restored.
#[rstest]
#[tokio::test(start_paused = true)]
async fn settlement_waits_out_an_outage_instead_of_leaving_the_claim_attempt_spent() {
	// Arrange
	let writes = std::cell::Cell::new(0);
	let writes = &writes;
	// Act
	let result = settle_while_claimed(|| async move {
		writes.set(writes.get() + 1);
		if writes.get() < 4 {
			Err(pool_timeout())
		} else {
			Ok(())
		}
	})
	.await;
	// Assert
	result.unwrap();
	assert_eq!(writes.get(), 4);
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn settlement_does_not_repeat_a_failure_that_is_not_the_database() {
	// Arrange
	let writes = std::cell::Cell::new(0);
	let writes = &writes;
	// Act
	let result = settle_while_claimed(|| async move {
		writes.set(writes.get() + 1);
		Err(Error::Conflict("engine claim was replaced".into()))
	})
	.await;
	// Assert
	assert!(matches!(result, Err(Error::Conflict(_))));
	assert_eq!(writes.get(), 1);
}

/// An outage past expiry does not stop settlement when the database recovers.
#[rstest]
#[tokio::test(start_paused = true)]
async fn settlement_succeeds_after_the_claim_expires() {
	// Arrange
	let started = tokio::time::Instant::now();
	let expires = started + std::time::Duration::from_secs(30);
	// Act
	let result = settle_while_claimed(|| async {
		if tokio::time::Instant::now() < expires {
			Err(pool_timeout())
		} else {
			Ok(())
		}
	})
	.await;
	// Assert
	result.unwrap();
	let waited = started.elapsed();
	assert!(waited >= std::time::Duration::from_secs(30), "{waited:?}");
	assert!(waited < std::time::Duration::from_secs(36), "{waited:?}");
}

/// #1163: a failed job keeps the reason its fixed `last_error` code hides.
#[rstest]
#[case::short("derived memory must be unverified".to_owned())]
#[case::multibyte_over_the_cap("記".repeat(ERROR_DETAIL_BYTES))]
fn the_error_detail_keeps_the_reason_within_its_byte_cap(#[case] message: String) {
	// Arrange
	let error = Error::Invalid(message.clone());

	// Act
	let detail = error_detail(&error);

	// Assert
	assert!(detail.len() <= ERROR_DETAIL_BYTES, "{} bytes", detail.len());
	let full = error.to_string();
	assert!(full.starts_with(&detail));
	if full.len() <= ERROR_DETAIL_BYTES {
		assert_eq!(detail, full);
	} else {
		// Cut on a character boundary, as close to the cap as UTF-8 allows.
		assert!(detail.len() > ERROR_DETAIL_BYTES - '記'.len_utf8());
	}
}

/// #1932: `Claimed::read` locks the Thread for share before loading a Unit's
/// `memory_banks` row, so concurrent Observation reads (`units::load` followed
/// by `repository::list`) cannot deadlock with a memory writer (`threads` ->
/// `bump_bank`).
#[rstest]
#[tokio::test]
async fn claimed_read_locks_thread_before_bank_avoiding_writer_deadlock(
	#[future] database: DatabaseFixture,
) {
	use super::{Claimed, Input, repository, units};
	use crate::apps::knowledge::repositories::access::Lease;
	use crate::apps::knowledge::repositories::fixture;
	use crate::apps::knowledge::services::native_memory as memory;
	use crate::database::native;
	use aidash_application::tenancy::TEST_FIXTURE;
	use aidash_domain::registry::{EntityRef, bindings::memory_defaults};
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	use uuid::Uuid;

	// Arrange: a bank with one Unit and a running Observation job.
	let database = database.await;
	let bounds = fixture::bounds();
	let (store, _, thread) = fixture::setup(&database, bounds).await;
	let actor = fixture::administrator(&store).await;
	let provider = EntityRef {
		id: memory_defaults::MEMORY_ID.into(),
		version: memory_defaults::VERSION.into(),
	};
	let participant = memory::create_participant(
		&store,
		&actor,
		thread,
		memory::CreateParticipant {
			agent: fixture::reference("a"),
		},
	)
	.await
	.unwrap();
	let bank = participant.bank;
	let unit_id = Uuid::now_v7();
	let mutation = fixture::with_provenance(
		&store,
		fixture::mutation(
			&bank,
			aidash_domain::memory::Change::Add {
				id: unit_id,
				content: fixture::content("fact"),
			},
		),
	)
	.await;
	let units_written = memory::mutate(&store, &actor, mutation).await.unwrap();
	let mut seed_lease = Lease::begin(&store, &actor, thread).await.unwrap();
	let bank_id = repository::bank_id(&mut seed_lease, &bank, false)
		.await
		.unwrap()
		.unwrap();
	let authority = seed_lease.saved().unwrap();
	let policy = memory::policy(&mut seed_lease, &bank.tenant, &provider)
		.await
		.unwrap();
	let job_id = Uuid::now_v7();
	let claim = Uuid::now_v7();
	let input = Input::Observation {
		source: units_written[0].evidence(),
		origin_run: None,
	};
	super::enqueue(
		&mut seed_lease,
		&bank,
		&provider,
		&policy,
		job_id,
		input,
		"pending",
		None,
	)
	.await
	.unwrap();
	native::query(
		&Query::update()
			.table(Alias::new("memory_engine_jobs"))
			.value(Alias::new("state"), "running")
			.value(Alias::new("claim"), claim)
			.value(Alias::new("attempts"), 1_i32)
			.and_where(Expr::col("id").eq(Expr::value(job_id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **seed_lease.tx())
	.await
	.unwrap();
	seed_lease.finish(Ok::<(), Error>(())).await.unwrap();

	// Act: a writer holds the Thread write lock (`threads` -> `memory_banks`),
	// while a concurrent Observation reader runs `Claimed::read()` followed by
	// `units::load` (`memory_banks SHARE`) and `repository::list` (`threads SHARE`).
	let mut writer = Lease::within(&store, &TEST_FIXTURE).await.unwrap();
	repository::lock_thread(&mut writer, thread, true)
		.await
		.unwrap();

	let reader_store = store.clone();
	let reader_bank = bank.clone();
	let reader_provider = provider.clone();
	let reader_authority = authority.clone();
	let reader = tokio::spawn(async move {
		let claimed = Claimed {
			store: &reader_store,
			bank: &reader_bank,
			provider: &reader_provider,
			id: job_id,
			claim,
			authority: &reader_authority,
			run: None,
			duty: None,
			sources: vec![],
		};
		let mut lease = claimed.read().await?;
		let listed = repository::list(&mut lease, &reader_bank, 32, 32).await?;
		assert_eq!(listed.len(), 1);
		let loaded = units::load(&mut lease, unit_id, false).await?;
		assert!(loaded.is_some());
		lease.finish(Ok::<(), Error>(())).await
	});

	use crate::apps::knowledge::repositories::contention;
	let writer_pid = contention::pid(&mut writer).await;
	contention::waiter(&store, writer_pid).await;
	let bank_proof = crate::database::lock_order::lock_one_held::<
		crate::database::lock_order::MemoryBanks,
		crate::database::lock_order::Update,
	>(writer.tx(), bank_id)
	.await
	.unwrap()
	.unwrap();
	repository::bump_bank_locked(&mut writer, &bank_proof)
		.await
		.unwrap();
	writer.finish(Ok::<(), Error>(())).await.unwrap();

	// Assert: both transactions complete cleanly with no deadlock.
	tokio::time::timeout(std::time::Duration::from_secs(5), reader)
		.await
		.expect("reader must complete once writer releases the thread lock")
		.unwrap()
		.unwrap();
}

#[rstest]
#[tokio::test]
async fn claimed_write_locks_thread_settings_bank_before_job(#[future] database: DatabaseFixture) {
	use super::{Claimed, Input};
	use crate::apps::knowledge::repositories::{
		access::Lease, fixture, native_memory as repository,
	};
	use crate::apps::knowledge::services::native_memory as memory;
	use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
	use crate::database::native;
	use aidash_domain::registry::{EntityRef, bindings::memory_defaults};
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	use uuid::Uuid;

	let database = database.await;
	let bounds = fixture::bounds();
	let (store, _, thread) = fixture::setup(&database, bounds).await;
	let actor = fixture::administrator(&store).await;
	let provider = EntityRef {
		id: memory_defaults::MEMORY_ID.into(),
		version: memory_defaults::VERSION.into(),
	};
	let participant = memory::create_participant(
		&store,
		&actor,
		thread,
		memory::CreateParticipant {
			agent: fixture::reference("a"),
		},
	)
	.await
	.unwrap();
	let bank = participant.bank;
	let unit_id = Uuid::now_v7();
	let mutation = fixture::with_provenance(
		&store,
		fixture::mutation(
			&bank,
			aidash_domain::memory::Change::Add {
				id: unit_id,
				content: fixture::content("fact"),
			},
		),
	)
	.await;
	let units_written = memory::mutate(&store, &actor, mutation).await.unwrap();
	let mut seed_lease = Lease::begin(&store, &actor, thread).await.unwrap();
	let bank_id = repository::bank_id(&mut seed_lease, &bank, false)
		.await
		.unwrap()
		.unwrap();
	let authority = seed_lease.saved().unwrap();
	let policy = memory::policy(&mut seed_lease, &bank.tenant, &provider)
		.await
		.unwrap();
	let job_id = Uuid::now_v7();
	let claim = Uuid::now_v7();
	let input = Input::Observation {
		source: units_written[0].evidence(),
		origin_run: None,
	};
	super::enqueue(
		&mut seed_lease,
		&bank,
		&provider,
		&policy,
		job_id,
		input,
		"pending",
		None,
	)
	.await
	.unwrap();
	native::query(
		&Query::update()
			.table(Alias::new("memory_engine_jobs"))
			.value(Alias::new("state"), "running")
			.value(Alias::new("claim"), claim)
			.value(Alias::new("attempts"), 1_i32)
			.and_where(Expr::col("id").eq(Expr::value(job_id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut **seed_lease.tx())
	.await
	.unwrap();
	seed_lease.finish(Ok::<(), Error>(())).await.unwrap();

	let claimed = Claimed {
		store: &store,
		bank: &bank,
		provider: &provider,
		id: job_id,
		claim,
		authority: &authority,
		run: None,
		duty: None,
		sources: vec![],
	};
	let added = fixture::with_provenance(
		&store,
		fixture::mutation(
			&bank,
			aidash_domain::memory::Change::Add {
				id: Uuid::now_v7(),
				content: fixture::content("a learned fact"),
			},
		),
	)
	.await;
	let mut lease = claimed.write_for_work().await.unwrap();
	lock_order::set_production(lease.tx(), true);
	assert!(lock_order::is_held(
		lease.tx(),
		LockResource::Threads,
		&LockKey::Uuid(thread),
		LockMode::NoKeyUpdate,
	));
	assert!(lock_order::is_held(
		lease.tx(),
		LockResource::MemoryBankSettings,
		&LockKey::Uuid(bank_id),
		LockMode::Update,
	));
	assert!(lock_order::is_held(
		lease.tx(),
		LockResource::MemoryBanks,
		&LockKey::Uuid(bank_id),
		LockMode::Update,
	));
	// The write phase really saves a Unit, then holds its claim to the commit.
	let saved = repository::mutate(&mut lease, &added, &policy.bounds)
		.await
		.unwrap();
	assert_eq!(saved.len(), 1);
	let superseded = Claimed {
		claim: Uuid::now_v7(),
		sources: vec![],
		..claimed
	};
	assert!(matches!(
		superseded.confirm(&mut lease).await,
		Err(Error::Conflict(_))
	));
	let claimed = Claimed {
		claim,
		..superseded
	};
	claimed.confirm(&mut lease).await.unwrap();
	assert!(lock_order::is_held(
		lease.tx(),
		LockResource::MemoryEngineJobs,
		&LockKey::Uuid(job_id),
		LockMode::Update,
	));
	// A blocking lock on another bank's settings after `memory_engine_jobs`
	// (rank 3070 > 2650) must be rejected and poison the tx. This bank's own
	// settings are already held, so taking them again would be allowed.
	let other_bank = Uuid::now_v7();
	let mut late_settings = Query::select();
	late_settings
		.column(Alias::new("bank_id"))
		.from(Alias::new("memory_bank_settings"))
		.and_where(Expr::col("bank_id").eq(Expr::value(other_bank)));
	let err = lock_order::query_optional(
		lease.tx().as_mut(),
		LockResource::MemoryBankSettings,
		vec![LockKey::Uuid(other_bank)],
		LockMode::Update,
		None,
		late_settings,
		None,
	)
	.await
	.err()
	.expect("late lock on memory_bank_settings must fail");
	assert!(matches!(err, Error::LockOrderViolation), "{err:?}");
	assert!(matches!(
		lease.finish(Ok::<(), Error>(())).await,
		Err(Error::LockOrderViolation)
	));
}

#[rstest]
#[tokio::test]
async fn bump_bank_locked_rejects_foreign_or_rolled_back_proofs(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::knowledge::repositories::{
		access::Lease, fixture, native_memory as repository,
	};
	use crate::apps::knowledge::services::native_memory as memory;
	use crate::database::lock_order::{self, MemoryBanks, Update};

	let database = database.await;
	let (store, _, thread) = fixture::setup(&database, fixture::bounds()).await;
	let actor = fixture::administrator(&store).await;
	let participant = memory::create_participant(
		&store,
		&actor,
		thread,
		memory::CreateParticipant {
			agent: fixture::reference("a"),
		},
	)
	.await
	.unwrap();
	let bank = participant.bank;
	let mut owner = Lease::begin(&store, &actor, thread).await.unwrap();
	let bank_id = repository::bank_id(&mut owner, &bank, false)
		.await
		.unwrap()
		.unwrap();
	let proof = lock_order::lock_one_held::<MemoryBanks, Update>(owner.tx(), bank_id)
		.await
		.unwrap()
		.unwrap();
	repository::bump_bank_locked(&mut owner, &proof)
		.await
		.unwrap();
	owner.finish(Ok::<(), Error>(())).await.unwrap();

	// Foreign transaction proof is rejected without panicking in production mode.
	let mut foreign = Lease::begin(&store, &actor, thread).await.unwrap();
	lock_order::set_production(foreign.tx(), true);
	assert!(matches!(
		repository::bump_bank_locked(&mut foreign, &proof).await,
		Err(Error::LockOrderViolation)
	));
	assert!(matches!(
		foreign.finish(Ok::<(), Error>(())).await,
		Err(Error::LockOrderViolation)
	));

	// Savepoint-rolled-back proof is rejected even on the owning transaction.
	let mut rolled_back = Lease::begin(&store, &actor, thread).await.unwrap();
	lock_order::set_production(rolled_back.tx(), true);
	rolled_back.tx().savepoint("bank_bump").await.unwrap();
	let sp_proof = lock_order::lock_one_held::<MemoryBanks, Update>(rolled_back.tx(), bank_id)
		.await
		.unwrap()
		.unwrap();
	rolled_back
		.tx()
		.as_mut()
		.rollback_to_savepoint("bank_bump")
		.await
		.unwrap();
	assert!(matches!(
		repository::bump_bank_locked(&mut rolled_back, &sp_proof).await,
		Err(Error::LockOrderViolation)
	));
	assert!(matches!(
		rolled_back.finish(Ok::<(), Error>(())).await,
		Err(Error::LockOrderViolation)
	));
}

fn db_error(
	code: &str,
	kind: reinhardt::core::exception::DatabaseErrorKind,
	message: &str,
) -> Error {
	use reinhardt::core::exception::DatabaseError;
	Error::Framework(DatabaseError::new(kind, message).with_code(code).into())
}

fn fast_policy() -> crate::database::leased_settlement::SettlementPolicy {
	use std::time::Duration;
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
async fn settle_claim_once_retries_55p03_and_40p01_and_stops_on_08007() {
	use super::settle_claim_once;
	use crate::database::leased_settlement::{CommitOutcome, SettlementError};
	use reinhardt::core::exception::DatabaseErrorKind;
	use std::sync::atomic::{AtomicU32, Ordering};

	// Transient 55P03 and 40P01 recover within one bounded settlement pass.
	let attempts = AtomicU32::new(0);
	settle_claim_once(fast_policy(), |_deadline| {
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

	// Persistent 55P03 stops at the single wall-clock deadline.
	let attempts = AtomicU32::new(0);
	let err = settle_claim_once(fast_policy(), |_deadline| {
		attempts.fetch_add(1, Ordering::SeqCst);
		async { Err::<(), _>(db_error("55P03", DatabaseErrorKind::Timeout, "row busy")) }
	})
	.await
	.unwrap_err();
	match err {
		SettlementError::RetryExhausted {
			error,
			outcome,
			attempts: count,
		} => {
			assert!(error.has_database_code("55P03"));
			assert_eq!(outcome, CommitOutcome::ConfirmedRollback);
			assert!(count >= 2);
		}
		other => panic!("expected RetryExhausted on sustained 55P03, got {other:?}"),
	}

	// Lost commit reply (08007) halts immediately without retrying.
	let attempts = AtomicU32::new(0);
	let err = settle_claim_once(fast_policy(), |_deadline| {
		attempts.fetch_add(1, Ordering::SeqCst);
		async {
			Err::<(), _>(db_error(
				"08007",
				DatabaseErrorKind::Connection,
				"transaction resolution unknown",
			))
		}
	})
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
}

#[tokio::test]
async fn settle_while_claimed_bounds_lock_contention_and_halts_on_08007() {
	use super::settle_while_claimed_with_deadline;
	use reinhardt::core::exception::DatabaseErrorKind;
	use std::sync::atomic::{AtomicU32, Ordering};

	// Lock contention does not spin indefinitely past the short budget.
	let attempts = AtomicU32::new(0);
	let err = settle_while_claimed_with_deadline(fast_policy(), |_deadline| {
		attempts.fetch_add(1, Ordering::SeqCst);
		async { Err::<(), _>(db_error("55P03", DatabaseErrorKind::Timeout, "row busy")) }
	})
	.await
	.unwrap_err();
	assert!(err.has_database_code("55P03"), "{err:?}");
	assert!(attempts.load(Ordering::SeqCst) >= 2);
	// The holder goes on saving such an outcome beside the sweep.
	assert!(super::is_unsettled(&err));

	// 08007 stops on the very first attempt so the claim ledger is reconciled.
	let attempts = AtomicU32::new(0);
	let err = settle_while_claimed_with_deadline(fast_policy(), |_deadline| {
		attempts.fetch_add(1, Ordering::SeqCst);
		async {
			Err::<(), _>(db_error(
				"08007",
				DatabaseErrorKind::Connection,
				"transaction resolution unknown",
			))
		}
	})
	.await
	.unwrap_err();
	assert!(err.has_database_code("08007"), "{err:?}");
	assert_eq!(attempts.load(Ordering::SeqCst), 1);
	assert!(super::is_unsettled(&err));
	assert!(!super::is_unsettled(&crate::Error::Forbidden));
}

#[tokio::test]
async fn reconcile_job_release_enforces_fencing_and_retains_dispatched_claims() {
	use super::{attempt_fence, reconcile_job_release};
	use crate::database::leased_settlement::{
		AttemptState, ReconciliationOutcome, ReleaseApplyOutcome, RetentionReason,
		RevocationDecision, SettlementDeadline,
	};
	use reinhardt::core::exception::DatabaseErrorKind;
	use std::sync::atomic::{AtomicU32, Ordering};
	use std::time::Duration;
	use uuid::Uuid;

	let job_id = Uuid::now_v7();
	let claim_a = Uuid::now_v7();
	let claim_b = Uuid::now_v7();
	let fence = attempt_fence("acme", job_id, claim_a, 1);
	let rev_key = format!("engine-job:{job_id}:claim:{claim_a}:revoke");

	assert_ne!(fence, attempt_fence("acme", job_id, claim_b, 1));
	assert_ne!(fence, attempt_fence("acme", job_id, claim_a, 2));
	assert_ne!(fence, attempt_fence("other", job_id, claim_a, 1));

	// Expired deadline refuses to mint any positive lock timeout.
	assert!(
		SettlementDeadline::from_budget(Duration::ZERO)
			.remaining_lock_timeout()
			.is_none()
	);

	// Never-dispatched claim releases only with a matching PreDispatchProof.
	let released = reconcile_job_release(
		fence.clone(),
		rev_key.clone(),
		AttemptState::ReservedNeverDispatched,
		fast_policy(),
		|_deadline| async { Ok(RevocationDecision::RevokedNeverDispatched) },
		|proof, _deadline| {
			let fence = fence.clone();
			async move {
				assert!(proof.matches(&fence));
				Ok(ReleaseApplyOutcome::Released)
			}
		},
	)
	.await
	.unwrap();
	assert_eq!(
		released,
		ReconciliationOutcome::Released {
			fence: fence.clone()
		}
	);

	// Sustained 55P03 on revocation defers without calling apply_release.
	let release_calls = AtomicU32::new(0);
	let deferred = reconcile_job_release(
		fence.clone(),
		rev_key.clone(),
		AttemptState::ReservedNeverDispatched,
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
			fence: fence.clone(),
			revocation_key: rev_key.clone(),
			revoked: false,
		}
	);

	// Dispatched, authorized, and receipt-pending claims are never released.
	for state in [
		AttemptState::DispatchAuthorized,
		AttemptState::DispatchedOutcomeUnknown,
		AttemptState::ResponseObtainedReceiptPending,
	] {
		let revoke_calls = AtomicU32::new(0);
		let release_calls = AtomicU32::new(0);
		let outcome = reconcile_job_release(
			fence.clone(),
			rev_key.clone(),
			state,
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
				fence: fence.clone(),
				reason: RetentionReason::OutcomeUnknownAfterCrash,
			}
		);
	}

	// Fence mismatch on apply_release retains the newer claim untouched.
	let mismatched = reconcile_job_release(
		fence.clone(),
		rev_key,
		AttemptState::ReservedNeverDispatched,
		fast_policy(),
		|_deadline| async { Ok(RevocationDecision::RevokedNeverDispatched) },
		|_proof, _deadline| async {
			Ok(ReleaseApplyOutcome::Retained(
				RetentionReason::FenceMismatch,
			))
		},
	)
	.await
	.unwrap();
	assert_eq!(
		mismatched,
		ReconciliationOutcome::Retained {
			fence,
			reason: RetentionReason::FenceMismatch,
		}
	);
}
