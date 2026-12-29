mod harness;

use self::harness::{
	LockTarget, ProbeTable, RowLockHolder, acquire_two_with_deadline, assert_55p03_transient,
	lock_row_with_deadline,
};
use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::database::fixture::PoolFixture as _;
use crate::database::lock_order::{LockMode, LockResource};
use aidash_application::tenancy::TenancyScope;
use reinhardt::core::exception::{DatabaseError, DatabaseErrorKind};
use rstest::rstest;
use std::collections::BTreeSet;
use std::str::FromStr;
use std::sync::atomic::{AtomicU32, Ordering};

fn db_error(code: &str, kind: DatabaseErrorKind, message: &str) -> Error {
	Error::Framework(DatabaseError::new(kind, message).with_code(code).into())
}

fn sample_fence(subject_id: Uuid, generation: u64) -> AttemptFence {
	AttemptFence::new(
		"acme",
		subject_id,
		format!("op:{subject_id}:g{generation}"),
		generation,
	)
}

#[test]
fn all_seven_attempt_states_enforce_release_and_retention_invariants() {
	let labels: BTreeSet<&'static str> = AttemptState::ALL
		.into_iter()
		.map(AttemptState::as_str)
		.collect();
	assert_eq!(labels.len(), 7);

	for state in AttemptState::ALL {
		assert_eq!(AttemptState::from_str(state.as_str()).unwrap(), state);
		assert_eq!(
			state.allows_release(),
			state == AttemptState::ReservedNeverDispatched
		);
		assert_eq!(
			state.allows_new_reservation_after_fenced_revocation(),
			state == AttemptState::ReservedNeverDispatched
		);
		assert_eq!(
			state.allows_new_business_attempt(),
			state == AttemptState::AppliedOrObsolete
		);
		assert_eq!(
			state.allows_expiry_reopen(),
			state == AttemptState::ReservedNeverDispatched
		);
		assert_eq!(
			state.must_retain_for_reconciliation(),
			matches!(
				state,
				AttemptState::DispatchAuthorized
					| AttemptState::DispatchedOutcomeUnknown
					| AttemptState::ResponseObtainedReceiptPending
			)
		);
		assert!(
			!state.can_transition_to(AttemptState::ReservedNeverDispatched),
			"{state:?} must never regress to ReservedNeverDispatched"
		);
		assert!(
			!AttemptState::AppliedOrObsolete.can_transition_to(state),
			"AppliedOrObsolete must be terminal for this attempt"
		);
	}

	assert!(
		AttemptState::ReservedNeverDispatched.can_transition_to(AttemptState::DispatchAuthorized)
	);
	assert!(
		!AttemptState::ReservedNeverDispatched.can_transition_to(AttemptState::ReceiptCommitted)
	);
	assert!(
		!AttemptState::ReservedNeverDispatched.can_transition_to(AttemptState::HandoffCommitted)
	);
	assert!(
		AttemptState::DispatchAuthorized.can_transition_to(AttemptState::DispatchedOutcomeUnknown)
	);
	assert!(AttemptState::DispatchAuthorized.can_transition_to(AttemptState::HandoffCommitted));
	assert!(
		AttemptState::ResponseObtainedReceiptPending
			.can_transition_to(AttemptState::ReceiptCommitted)
	);
	assert!(
		AttemptState::ResponseObtainedReceiptPending
			.can_transition_to(AttemptState::HandoffCommitted)
	);
	assert!(
		!AttemptState::ResponseObtainedReceiptPending
			.can_transition_to(AttemptState::AppliedOrObsolete)
	);
	assert!(AttemptState::ReceiptCommitted.can_transition_to(AttemptState::HandoffCommitted));
	assert!(AttemptState::HandoffCommitted.can_transition_to(AttemptState::AppliedOrObsolete));
	assert!(AttemptState::from_str("bogus").is_err());
}

#[tokio::test]
async fn receipt_absence_alone_cannot_produce_safe_to_release() {
	let subject = Uuid::now_v7();
	let fence = sample_fence(subject, 1);

	for state in [
		AttemptState::DispatchAuthorized,
		AttemptState::DispatchedOutcomeUnknown,
		AttemptState::ResponseObtainedReceiptPending,
		AttemptState::ReceiptCommitted,
		AttemptState::HandoffCommitted,
		AttemptState::AppliedOrObsolete,
	] {
		let calls = AtomicU32::new(0);
		let safety = verify_and_revoke("test", fence.clone(), "rev-1".into(), state, |_| {
			calls.fetch_add(1, Ordering::Relaxed);
			async { Ok(RevocationDecision::RevokedNeverDispatched) }
		})
		.await
		.unwrap();
		assert_eq!(calls.load(Ordering::Relaxed), 0);
		assert!(!safety.is_safe_to_release());
		assert!(safety.proof().is_none());
		assert_eq!(
			safety.retention_reason(),
			Some(RetentionReason::from_state_without_revocation(state))
		);
	}

	for reason in [
		RetentionReason::ReceiptPresent,
		RetentionReason::DispatchAuthorized,
		RetentionReason::FenceUnavailable,
	] {
		let safety = verify_and_revoke(
			"test",
			fence.clone(),
			"rev-1".into(),
			AttemptState::ReservedNeverDispatched,
			|_| async move { Ok(RevocationDecision::Retain(reason)) },
		)
		.await
		.unwrap();
		assert!(!safety.is_safe_to_release());
		assert_eq!(safety.retention_reason(), Some(reason));
	}

	for decision in [
		RevocationDecision::RevokedNeverDispatched,
		RevocationDecision::AlreadyRevokedNeverDispatched,
	] {
		let safety = verify_and_revoke(
			"test",
			fence.clone(),
			"rev-1".into(),
			AttemptState::ReservedNeverDispatched,
			|passed| async move {
				assert_eq!(passed.generation(), 1);
				assert_eq!(passed.tenant(), "acme");
				assert_eq!(passed.subject_id(), subject);
				assert!(passed.attempt_key().contains(":g1"));
				Ok(decision)
			},
		)
		.await
		.unwrap();
		let proof = safety.proof().expect("proof must be minted");
		assert_eq!(proof.revocation_key(), "rev-1");
		assert_eq!(verify_fence(proof, &fence), Ok(()));
		assert_eq!(
			verify_fence(proof, &sample_fence(subject, 2)),
			Err(RetentionReason::FenceMismatch)
		);
		assert_eq!(
			release_if_fence_matches(proof, &fence, AttemptState::ReservedNeverDispatched),
			Ok(())
		);
		assert_eq!(
			release_if_fence_matches(proof, &fence, AttemptState::DispatchAuthorized),
			Err(RetentionReason::DispatchAuthorized)
		);
		assert_eq!(
			release_if_fence_matches(
				proof,
				&sample_fence(subject, 2),
				AttemptState::ReservedNeverDispatched,
			),
			Err(RetentionReason::FenceMismatch)
		);
	}
}

#[test]
fn expiry_and_generation_reentry_close_redispatch_windows() {
	let existing = Uuid::now_v7();

	assert_eq!(
		AttemptState::ReservedNeverDispatched.evaluate_after_expiry(false),
		ExpiryAction::ReconcileOrRevoke
	);
	assert_eq!(
		AttemptState::ReservedNeverDispatched.evaluate_after_expiry(true),
		ExpiryAction::ReplayReceipt
	);
	for state in [
		AttemptState::DispatchAuthorized,
		AttemptState::DispatchedOutcomeUnknown,
		AttemptState::ResponseObtainedReceiptPending,
	] {
		assert_eq!(
			state.evaluate_after_expiry(false),
			ExpiryAction::RetainAndReconcile
		);
		assert_eq!(
			state.evaluate_after_expiry(true),
			ExpiryAction::ReplayReceipt
		);
	}
	assert_eq!(
		AttemptState::ReceiptCommitted.evaluate_after_expiry(false),
		ExpiryAction::ReplayReceipt
	);
	assert_eq!(
		AttemptState::HandoffCommitted.evaluate_after_expiry(true),
		ExpiryAction::AwaitConsumer
	);
	assert_eq!(
		AttemptState::AppliedOrObsolete.evaluate_after_expiry(true),
		ExpiryAction::StartNewAttempt
	);

	for state in AttemptState::ALL {
		assert_eq!(
			state.on_reenter_generation(Some(existing)),
			ReentryAction::Reuse(existing)
		);
	}
	assert_eq!(
		AttemptState::ReservedNeverDispatched.on_reenter_generation(None),
		ReentryAction::MayAllocate
	);
	assert_eq!(
		AttemptState::DispatchAuthorized.on_reenter_generation(None),
		ReentryAction::Retain
	);
}

#[test]
fn crash_without_outcome_inquiry_escalates_to_intervention() {
	for state in [
		AttemptState::DispatchAuthorized,
		AttemptState::DispatchedOutcomeUnknown,
		AttemptState::ResponseObtainedReceiptPending,
	] {
		assert_eq!(
			evaluate_crash_recovery(state, OutcomeInquirySupport::Supported),
			Escalation::ReconcileViaInquiry
		);
		assert_eq!(
			evaluate_crash_recovery(state, OutcomeInquirySupport::Unsupported),
			Escalation::Intervention(RetentionReason::OutcomeUnknownAfterCrash)
		);
	}
	for state in [
		AttemptState::ReservedNeverDispatched,
		AttemptState::ReceiptCommitted,
		AttemptState::HandoffCommitted,
		AttemptState::AppliedOrObsolete,
	] {
		assert_eq!(
			evaluate_crash_recovery(state, OutcomeInquirySupport::Unsupported),
			Escalation::None
		);
	}
}

#[tokio::test]
async fn local_fast_path_skips_leased_branch() {
	let leased_called = AtomicU32::new(0);
	let local = run_local_or_leased(
		"judge_test",
		ExecutionPlan::<&str, &str>::LocalFastPath("no_goal"),
		|value| async move { Ok(value) },
		|value| {
			leased_called.fetch_add(1, Ordering::Relaxed);
			async move { Ok(value) }
		},
	)
	.await
	.unwrap();
	assert!(local.is_local_no_lease());
	assert_eq!(local.into_inner(), "no_goal");
	assert_eq!(leased_called.load(Ordering::Relaxed), 0);

	let local_called = AtomicU32::new(0);
	let leased = run_local_or_leased(
		"judge_test",
		ExecutionPlan::<&str, &str>::Leased("provider"),
		|value| {
			local_called.fetch_add(1, Ordering::Relaxed);
			async move { Ok(value) }
		},
		|value| async move { Ok(value) },
	)
	.await
	.unwrap();
	assert!(!leased.is_local_no_lease());
	assert_eq!(leased.into_inner(), "provider");
	assert_eq!(local_called.load(Ordering::Relaxed), 0);
}

#[tokio::test(start_paused = true)]
async fn single_absolute_deadline_recomputes_lock_timeout_and_refuses_zero_remaining() {
	let deadline = SettlementDeadline::from_policy(DEFAULT_POLICY);
	assert_eq!(
		deadline.remaining_lock_timeout(),
		Some(Duration::from_millis(150))
	);

	tokio::time::sleep(Duration::from_millis(60)).await;
	assert_eq!(
		deadline.remaining_lock_timeout(),
		Some(Duration::from_millis(100))
	);

	tokio::time::sleep(Duration::from_millis(110)).await;
	assert_eq!(
		deadline.remaining_lock_timeout(),
		Some(Duration::from_millis(1))
	);

	tokio::time::sleep(Duration::from_micros(29_500)).await;
	assert_eq!(deadline.remaining_lock_timeout(), None);

	tokio::time::sleep(Duration::from_millis(1)).await;
	assert!(deadline.is_expired());
	assert_eq!(deadline.remaining_lock_timeout(), None);

	let short = SettlementDeadline::from_budget(Duration::from_millis(20));
	assert_eq!(
		short.remaining_lock_timeout(),
		Some(Duration::from_millis(20))
	);
}

#[rstest]
#[case::transaction(DatabaseErrorKind::Transaction)]
#[case::timeout(DatabaseErrorKind::Timeout)]
#[tokio::test(start_paused = true)]
async fn retry_settlement_recovers_and_preserves_sqlstate_on_exhaustion(
	#[case] lock_error: DatabaseErrorKind,
) {
	let attempts = AtomicU32::new(0);
	let value = retry_settlement("recover", DEFAULT_POLICY, |_| async {
		match attempts.fetch_add(1, Ordering::Relaxed) {
			0 => Err(db_error("55P03", lock_error, "lock busy")),
			1 => Err(db_error(
				"40P01",
				DatabaseErrorKind::Transaction,
				"deadlock",
			)),
			_ => Ok(42),
		}
	})
	.await
	.unwrap();
	assert_eq!(value, 42);
	assert_eq!(attempts.load(Ordering::Relaxed), 3);

	let exhausted = retry_settlement::<(), _, _>("exhaust", DEFAULT_POLICY, |_| async {
		Err(db_error("55P03", lock_error, "lock busy"))
	})
	.await
	.unwrap_err();
	assert!(exhausted.is_retry_exhausted());
	assert_eq!(exhausted.outcome(), CommitOutcome::ConfirmedRollback);
	assert_eq!(exhausted.attempts(), 4);
	assert!(exhausted.into_error().has_database_code("55P03"));
}

#[tokio::test(start_paused = true)]
async fn retry_settlement_stops_on_lost_commit_reply_and_non_retryable_errors() {
	let lost_attempts = AtomicU32::new(0);
	let lost = retry_settlement::<(), _, _>("lost_reply", DEFAULT_POLICY, |_| async {
		lost_attempts.fetch_add(1, Ordering::Relaxed);
		Err(db_error(
			"08007",
			DatabaseErrorKind::Connection,
			"lost commit reply",
		))
	})
	.await
	.unwrap_err();
	assert_eq!(lost_attempts.load(Ordering::Relaxed), 1);
	assert_eq!(lost.attempts(), 1);
	assert!(!lost.is_retry_exhausted());
	assert_eq!(lost.outcome(), CommitOutcome::UnknownLostReply);
	assert!(matches!(lost, SettlementError::AmbiguousCommit { .. }));
	assert!(lost.error().has_database_code("08007"));

	let rollback_err =
		retry_settlement::<(), _, _>("rollback_unconfirmed", DEFAULT_POLICY, |_| async {
			Err(db_error(
				"event_rollback_unconfirmed",
				DatabaseErrorKind::Transaction,
				"rollback unconfirmed",
			))
		})
		.await
		.unwrap_err();
	assert_eq!(rollback_err.outcome(), CommitOutcome::RollbackUnconfirmed);
	assert_eq!(rollback_err.attempts(), 1);

	let fatal = retry_settlement::<(), _, _>("fatal", DEFAULT_POLICY, |_| async {
		Err(db_error(
			"22P02",
			DatabaseErrorKind::Transaction,
			"invalid text",
		))
	})
	.await
	.unwrap_err();
	assert!(matches!(fatal, SettlementError::NonRetryable { .. }));
	assert_eq!(fatal.outcome(), CommitOutcome::Failed);
	assert_eq!(fatal.attempts(), 1);

	let attempts = AtomicU32::new(0);
	let denied = retry_settlement::<(), _, _>("denied", DEFAULT_POLICY, |_| async {
		attempts.fetch_add(1, Ordering::Relaxed);
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotVisible,
		))
	})
	.await
	.unwrap_err();
	assert_eq!(attempts.load(Ordering::Relaxed), 1);
	assert!(matches!(
		denied,
		SettlementError::NonRetryable {
			error: Error::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible),
			attempts: 1
		}
	));

	let zero_budget = SettlementPolicy {
		retry: crate::database::retry::Bounded {
			budget: Duration::ZERO,
			..DEFAULT_POLICY.retry
		},
		..DEFAULT_POLICY
	};
	let immediate = retry_settlement::<(), _, _>("zero", zero_budget, |_| async { Ok(()) })
		.await
		.unwrap_err();
	assert!(immediate.is_retry_exhausted());
	assert_eq!(immediate.attempts(), 0);
}

#[tokio::test(start_paused = true)]
async fn reconcile_unpaid_release_defers_on_55p03_and_respects_fence_and_intervention() {
	let subject = Uuid::now_v7();
	let fence = sample_fence(subject, 1);

	// First sweep hits 55P03 during release and defers while keeping revocation.
	let deferred = reconcile_unpaid_release(
		"judge_reconcile",
		fence.clone(),
		"rev-g1".into(),
		AttemptState::ReservedNeverDispatched,
		OutcomeInquirySupport::Unsupported,
		DEFAULT_POLICY,
		|_| async { Ok(RevocationDecision::RevokedNeverDispatched) },
		|_, _| async {
			Err(db_error(
				"55P03",
				DatabaseErrorKind::Transaction,
				"busy card",
			))
		},
	)
	.await
	.unwrap();
	assert_eq!(
		deferred,
		ReconciliationOutcome::DeferredForNextSweep {
			fence: fence.clone(),
			revocation_key: "rev-g1".into(),
			revoked: true,
		}
	);

	// Next sweep sees prior revocation and releases cleanly.
	let expected_fence = fence.clone();
	let released = reconcile_unpaid_release(
		"judge_reconcile",
		fence,
		"rev-g1".into(),
		AttemptState::ReservedNeverDispatched,
		OutcomeInquirySupport::Unsupported,
		DEFAULT_POLICY,
		|_| async { Ok(RevocationDecision::AlreadyRevokedNeverDispatched) },
		|proof, _| {
			let expected_fence = expected_fence.clone();
			async move {
				assert_eq!(verify_fence(&proof, &expected_fence), Ok(()));
				Ok(ReleaseApplyOutcome::Released)
			}
		},
	)
	.await
	.unwrap();
	assert_eq!(
		released,
		ReconciliationOutcome::Released {
			fence: sample_fence(subject, 1)
		}
	);

	// Newer generation must never be released by an older fence.
	let newer_fence = sample_fence(subject, 2);
	let stale_release = reconcile_unpaid_release(
		"judge_reconcile",
		sample_fence(subject, 1),
		"rev-g1".into(),
		AttemptState::ReservedNeverDispatched,
		OutcomeInquirySupport::Unsupported,
		DEFAULT_POLICY,
		|_| async { Ok(RevocationDecision::AlreadyRevokedNeverDispatched) },
		|proof, _| {
			let newer = newer_fence.clone();
			async move {
				match release_if_fence_matches(
					&proof,
					&newer,
					AttemptState::ReservedNeverDispatched,
				) {
					Ok(()) => Ok(ReleaseApplyOutcome::Released),
					Err(reason) => Ok(ReleaseApplyOutcome::Retained(reason)),
				}
			}
		},
	)
	.await
	.unwrap();
	assert_eq!(
		stale_release,
		ReconciliationOutcome::Retained {
			fence: sample_fence(subject, 1),
			reason: RetentionReason::FenceMismatch,
		}
	);

	// Already released is idempotent.
	let already = reconcile_unpaid_release(
		"judge_reconcile",
		sample_fence(subject, 1),
		"rev-g1".into(),
		AttemptState::ReservedNeverDispatched,
		OutcomeInquirySupport::Unsupported,
		DEFAULT_POLICY,
		|_| async { Ok(RevocationDecision::AlreadyRevokedNeverDispatched) },
		|_, _| async { Ok(ReleaseApplyOutcome::AlreadyReleased) },
	)
	.await
	.unwrap();
	assert_eq!(
		already,
		ReconciliationOutcome::AlreadyReleased {
			fence: sample_fence(subject, 1)
		}
	);

	// Outcome-unknown attempt with no inquiry support escalates to Intervention
	// without calling revoke or release.
	let touched = AtomicU32::new(0);
	let escalated = reconcile_unpaid_release(
		"judge_reconcile",
		sample_fence(subject, 1),
		"rev-g1".into(),
		AttemptState::DispatchedOutcomeUnknown,
		OutcomeInquirySupport::Unsupported,
		DEFAULT_POLICY,
		|_| {
			touched.fetch_add(1, Ordering::Relaxed);
			async { Ok(RevocationDecision::RevokedNeverDispatched) }
		},
		|_, _| {
			touched.fetch_add(1, Ordering::Relaxed);
			async { Ok(ReleaseApplyOutcome::Released) }
		},
	)
	.await
	.unwrap();
	assert_eq!(touched.load(Ordering::Relaxed), 0);
	assert_eq!(
		escalated,
		ReconciliationOutcome::EscalatedIntervention {
			fence: sample_fence(subject, 1),
			reason: RetentionReason::OutcomeUnknownAfterCrash,
		}
	);

	// DispatchAuthorized with inquiry support is retained without touching revoke/release.
	let retained = reconcile_unpaid_release(
		"judge_reconcile",
		sample_fence(subject, 1),
		"rev-g1".into(),
		AttemptState::DispatchAuthorized,
		OutcomeInquirySupport::Supported,
		DEFAULT_POLICY,
		|_| {
			touched.fetch_add(1, Ordering::Relaxed);
			async { Ok(RevocationDecision::RevokedNeverDispatched) }
		},
		|_, _| {
			touched.fetch_add(1, Ordering::Relaxed);
			async { Ok(ReleaseApplyOutcome::Released) }
		},
	)
	.await
	.unwrap();
	assert_eq!(touched.load(Ordering::Relaxed), 0);
	assert_eq!(
		retained,
		ReconciliationOutcome::Retained {
			fence: sample_fence(subject, 1),
			reason: RetentionReason::DispatchAuthorized,
		}
	);

	// Direct retry_release_with_proof path.
	let safety = verify_and_revoke(
		"judge_reconcile",
		sample_fence(subject, 3),
		"rev-g3".into(),
		AttemptState::ReservedNeverDispatched,
		|_| async { Ok(RevocationDecision::RevokedNeverDispatched) },
	)
	.await
	.unwrap();
	let proof = safety.proof().unwrap();
	let direct = retry_release_with_proof("judge_reconcile", proof, DEFAULT_POLICY, |_, _| async {
		Ok(ReleaseApplyOutcome::Released)
	})
	.await
	.unwrap();
	assert_eq!(
		direct,
		ReconciliationOutcome::Released {
			fence: sample_fence(subject, 3)
		}
	);
}

#[rstest]
#[tokio::test]
async fn postgres_staged_lock_contention_recomputes_timeout_and_recovers(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let pool = db.pool().await;
	let scope = TenancyScope::NoTenant;
	let head_id = Uuid::now_v7();
	let thread_id = Uuid::now_v7();
	let table =
		ProbeTable::create(&db, "leased_settlement_staged_probe", &[head_id, thread_id]).await;

	// Staged two-lock contention: recomputes lock_timeout from remaining budget
	// between lock 1 and lock 2, failing lock 2 with 55P03 while lock 2 stays held.
	let second_holder = RowLockHolder::hold_probe(
		&pool,
		&scope,
		&table,
		LockResource::Threads,
		thread_id,
		LockMode::NoKeyUpdate,
	)
	.await;
	let staged = acquire_two_with_deadline(
		&pool,
		&scope,
		SettlementDeadline::from_policy(SettlementPolicy {
			retry: crate::database::retry::Bounded {
				budget: Duration::from_millis(260),
				..DEFAULT_POLICY.retry
			},
			lock_reserve: Duration::from_millis(40),
			max_lock_timeout: Duration::from_millis(200),
		}),
		"staged_probe",
		LockTarget {
			resource: LockResource::CardHeads,
			table: table.name(),
			key_column: "id",
			id: head_id,
			mode: LockMode::NoKeyUpdate,
		},
		|| tokio::time::sleep(Duration::from_millis(90)),
		LockTarget {
			resource: LockResource::Threads,
			table: table.name(),
			key_column: "id",
			id: thread_id,
			mode: LockMode::NoKeyUpdate,
		},
	)
	.await;
	second_holder.release().await;

	let first_timeout = staged.first_timeout.expect("first lock timeout recorded");
	let second_timeout = staged.second_timeout.expect("second lock timeout recorded");
	assert!(
		second_timeout < first_timeout,
		"second lock_timeout ({second_timeout:?}) must shrink below first ({first_timeout:?})"
	);
	assert_55p03_transient(&staged.outcome.unwrap_err());

	// Bounded retry recovers once the contention clears inside the budget.
	let holder = RowLockHolder::hold_probe(
		&pool,
		&scope,
		&table,
		LockResource::CardHeads,
		head_id,
		LockMode::NoKeyUpdate,
	)
	.await;
	let refused = std::sync::Arc::new(tokio::sync::Notify::new());
	let releaser = holder.spawn_release_on(refused.clone());
	let retry_policy = SettlementPolicy {
		retry: crate::database::retry::Bounded {
			max_attempts: 10,
			first: Duration::from_millis(15),
			cap: Duration::from_millis(50),
			budget: Duration::from_millis(1_500),
		},
		lock_reserve: Duration::from_millis(50),
		max_lock_timeout: Duration::from_millis(200),
	};
	let attempts = AtomicU32::new(0);
	retry_settlement("recover_probe", retry_policy, |deadline| {
		let refused = refused.clone();
		let pool = pool.clone();
		let scope = scope.clone();
		let table_name = table.name();
		let attempts = &attempts;
		async move {
			attempts.fetch_add(1, Ordering::Relaxed);
			let mut tx = pool.begin(&scope).await?;
			let locked = lock_row_with_deadline(
				&mut *tx,
				&deadline,
				"recover_probe",
				LockResource::CardHeads,
				table_name,
				"id",
				head_id,
				LockMode::NoKeyUpdate,
				&mut None,
			)
			.await;
			match locked {
				Ok(Some(_)) => {
					tx.commit().await?;
					Ok(())
				}
				Ok(None) => {
					let _ = tx.rollback().await;
					Err(Error::NotFound("probe row".into()))
				}
				Err(error) => {
					let _ = tx.rollback().await;
					assert_55p03_transient(&error);
					// The lock clears only once PostgreSQL has refused it.
					refused.notify_one();
					Err(error)
				}
			}
		}
	})
	.await
	.unwrap();
	releaser.await.unwrap();
	assert!(attempts.load(Ordering::Relaxed) >= 2);
}

#[rstest]
#[tokio::test]
async fn postgres_reconcile_releases_only_fenced_never_dispatched_row(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let pool = db.pool().await;
	let scope = TenancyScope::NoTenant;
	let releasable = Uuid::now_v7();
	let newer_gen = Uuid::now_v7();
	let dispatched = Uuid::now_v7();
	let table = ProbeTable::create(
		&db,
		"leased_settlement_fence_probe",
		&[releasable, newer_gen, dispatched],
	)
	.await;

	// The durable revocations of the attempts: `released` says that the
	// generation of the row was revoked.
	let revocations = ProbeTable::create(
		&db,
		"leased_settlement_revocation_probe",
		&[releasable, newer_gen, dispatched],
	)
	.await;

	let mut seed = pool.begin(&scope).await.unwrap();
	// Generation 1 was revoked before generation 2 began.
	revocations
		.update_row(&mut *seed, newer_gen, 1, "reserved_never_dispatched", true)
		.await
		.unwrap();
	table
		.update_row(&mut *seed, newer_gen, 2, "reserved_never_dispatched", false)
		.await
		.unwrap();
	table
		.update_row(
			&mut *seed,
			dispatched,
			1,
			"dispatched_outcome_unknown",
			false,
		)
		.await
		.unwrap();
	seed.commit().await.unwrap();

	let short_policy = SettlementPolicy {
		retry: crate::database::retry::Bounded {
			max_attempts: 2,
			first: Duration::from_millis(10),
			cap: Duration::from_millis(20),
			budget: Duration::from_millis(500),
		},
		lock_reserve: Duration::from_millis(20),
		max_lock_timeout: Duration::from_millis(60),
	};

	let apply_fenced_release = |id: Uuid, proof: PreDispatchProof, deadline: SettlementDeadline| {
		let pool = pool.clone();
		let scope = scope.clone();
		let table = &table;
		async move {
			let mut tx = pool.begin(&scope).await?;
			let result: Result<ReleaseApplyOutcome> = async {
				lock_row_with_deadline(
					&mut *tx,
					&deadline,
					"fence_probe",
					LockResource::Threads,
					table.name(),
					"id",
					id,
					LockMode::Update,
					&mut None,
				)
				.await?;
				let row = table.read_row_in(&mut *tx, id).await?;
				let current_fence = sample_fence(id, row.generation as u64);
				let current_state = AttemptState::from_str(&row.dispatch_state)?;
				let outcome = match release_if_fence_matches(&proof, &current_fence, current_state)
				{
					Ok(()) if row.released => ReleaseApplyOutcome::AlreadyReleased,
					Ok(()) => {
						table
							.update_row(&mut *tx, id, row.generation, &row.dispatch_state, true)
							.await?;
						ReleaseApplyOutcome::Released
					}
					Err(reason) => ReleaseApplyOutcome::Retained(reason),
				};
				Ok(outcome)
			}
			.await;
			match result {
				Ok(outcome) => {
					tx.commit().await?;
					Ok(outcome)
				}
				Err(error) => {
					let _ = tx.rollback().await;
					Err(error)
				}
			}
		}
	};

	let decisions = std::sync::Mutex::new(Vec::new());
	// Persist the revocation in a transaction of its own, or find the one a prior
	// call persisted, and only then report that the attempt never left.
	let revoke = |id: Uuid, deadline: SettlementDeadline| {
		let pool = pool.clone();
		let scope = scope.clone();
		let (table, revocations, decisions) = (&table, &revocations, &decisions);
		async move {
			let mut tx = pool.begin(&scope).await?;
			lock_row_with_deadline(
				&mut *tx,
				&deadline,
				"fence_probe",
				LockResource::Threads,
				revocations.name(),
				"id",
				id,
				LockMode::Update,
				&mut None,
			)
			.await?;
			let revoked = revocations.read_row_in(&mut *tx, id).await?;
			let attempt = table.read_row_in(&mut *tx, id).await?;
			let decision = if revoked.released && revoked.generation == 1 {
				RevocationDecision::AlreadyRevokedNeverDispatched
			} else if attempt.generation == 1
				&& attempt.dispatch_state == "reserved_never_dispatched"
			{
				revocations
					.update_row(&mut *tx, id, 1, &attempt.dispatch_state, true)
					.await?;
				RevocationDecision::RevokedNeverDispatched
			} else {
				RevocationDecision::Retain(RetentionReason::FenceMismatch)
			};
			tx.commit().await?;
			decisions.lock().unwrap().push(decision);
			Ok::<_, Error>(decision)
		}
	};

	// Busy row defers release on 55P03 without marking released.
	let holder = RowLockHolder::hold_probe(
		&pool,
		&scope,
		&table,
		LockResource::Threads,
		releasable,
		LockMode::Update,
	)
	.await;
	let deferred = reconcile_unpaid_release(
		"fence_probe",
		sample_fence(releasable, 1),
		"rev-releasable".into(),
		AttemptState::ReservedNeverDispatched,
		OutcomeInquirySupport::Unsupported,
		short_policy,
		|deadline| revoke(releasable, deadline),
		|proof, deadline| apply_fenced_release(releasable, proof, deadline),
	)
	.await
	.unwrap();
	assert!(matches!(
		deferred,
		ReconciliationOutcome::DeferredForNextSweep { .. }
	));
	assert!(!table.read_row(&pool, &scope, releasable).await.released);
	assert!(
		revocations
			.read_row(&pool, &scope, releasable)
			.await
			.released,
		"the revocation outlives the deferred release"
	);
	holder.release().await;

	// Next sweep releases the proven-never-dispatched row.
	let released = reconcile_unpaid_release(
		"fence_probe",
		sample_fence(releasable, 1),
		"rev-releasable".into(),
		AttemptState::ReservedNeverDispatched,
		OutcomeInquirySupport::Unsupported,
		short_policy,
		|deadline| revoke(releasable, deadline),
		|proof, deadline| apply_fenced_release(releasable, proof, deadline),
	)
	.await
	.unwrap();
	assert_eq!(
		released,
		ReconciliationOutcome::Released {
			fence: sample_fence(releasable, 1),
		}
	);
	assert!(table.read_row(&pool, &scope, releasable).await.released);
	assert_eq!(
		*decisions.lock().unwrap(),
		[
			RevocationDecision::RevokedNeverDispatched,
			RevocationDecision::AlreadyRevokedNeverDispatched,
		],
		"the next sweep reads the revocation back instead of making it again"
	);

	// Stale generation fence must never release generation 2.
	let retained = reconcile_unpaid_release(
		"fence_probe",
		sample_fence(newer_gen, 1),
		"rev-newer".into(),
		AttemptState::ReservedNeverDispatched,
		OutcomeInquirySupport::Unsupported,
		short_policy,
		|deadline| revoke(newer_gen, deadline),
		|proof, deadline| apply_fenced_release(newer_gen, proof, deadline),
	)
	.await
	.unwrap();
	assert_eq!(
		retained,
		ReconciliationOutcome::Retained {
			fence: sample_fence(newer_gen, 1),
			reason: RetentionReason::FenceMismatch,
		}
	);
	assert!(!table.read_row(&pool, &scope, newer_gen).await.released);

	// Outcome-unknown row with unsupported inquiry escalates without releasing.
	let escalated = reconcile_unpaid_release(
		"fence_probe",
		sample_fence(dispatched, 1),
		"rev-dispatched".into(),
		AttemptState::DispatchedOutcomeUnknown,
		OutcomeInquirySupport::Unsupported,
		short_policy,
		|deadline| revoke(dispatched, deadline),
		|proof, deadline| apply_fenced_release(dispatched, proof, deadline),
	)
	.await
	.unwrap();
	assert_eq!(
		escalated,
		ReconciliationOutcome::EscalatedIntervention {
			fence: sample_fence(dispatched, 1),
			reason: RetentionReason::OutcomeUnknownAfterCrash,
		}
	);
	assert!(!table.read_row(&pool, &scope, dispatched).await.released);
	assert!(
		!revocations
			.read_row(&pool, &scope, dispatched)
			.await
			.released,
		"an attempt that may have left is never revoked"
	);
}

#[test]
fn a_repeated_escalation_logs_in_full_once_per_attempt() {
	let subject = Uuid::now_v7();
	let report = |generation| {
		repeated_escalation(
			"repeated_escalation_probe",
			&sample_fence(subject, generation),
		)
	};
	assert_eq!(report(1), Report::First);
	assert_eq!(report(1), Report::Quiet);
	assert_eq!(report(2), Report::First, "a new attempt is a new failure");
}

#[rstest]
#[tokio::test]
async fn an_attempt_that_ignores_its_deadline_still_ends_with_it(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let pool = db.pool().await;
	let scope = TenancyScope::NoTenant;
	let id = Uuid::now_v7();
	let table = ProbeTable::create(&db, "leased_settlement_ambient_probe", &[id]).await;
	let holder = RowLockHolder::hold_probe(
		&pool,
		&scope,
		&table,
		LockResource::Threads,
		id,
		LockMode::Update,
	)
	.await;
	let policy = SettlementPolicy {
		retry: crate::database::retry::Bounded {
			max_attempts: 1,
			budget: Duration::from_millis(400),
			..DEFAULT_POLICY.retry
		},
		..DEFAULT_POLICY
	};

	// The write waits for a row lock implicitly and never looks at the deadline.
	let started = std::time::Instant::now();
	let refused = retry_settlement("ambient_probe", policy, |_| async {
		let mut tx = pool.begin(&scope).await?;
		table.update_row(&mut *tx, id, 2, "late", false).await?;
		tx.commit().await
	})
	.await
	.unwrap_err();
	assert!(started.elapsed() < Duration::from_secs(5));
	assert!(refused.is_retry_exhausted());
	assert_55p03_transient(refused.error());
	assert!(active().is_none());
	holder.release().await;
	assert_eq!(table.read_row(&pool, &scope, id).await.generation, 1);
}

#[tokio::test(start_paused = true)]
async fn a_slow_revocation_leaves_the_release_only_the_rest_of_the_budget() {
	let deadlines = std::sync::Mutex::new(Vec::new());
	let outcome = reconcile_unpaid_release(
		"shared_budget",
		sample_fence(Uuid::now_v7(), 1),
		"rev".into(),
		AttemptState::ReservedNeverDispatched,
		OutcomeInquirySupport::Unsupported,
		DEFAULT_POLICY,
		|deadline| {
			deadlines.lock().unwrap().push(deadline.deadline());
			async {
				tokio::time::sleep(Duration::from_millis(120)).await;
				Ok(RevocationDecision::RevokedNeverDispatched)
			}
		},
		|_, deadline| {
			deadlines.lock().unwrap().push(deadline.deadline());
			async { Ok(ReleaseApplyOutcome::Released) }
		},
	)
	.await
	.unwrap();
	assert!(matches!(outcome, ReconciliationOutcome::Released { .. }));
	let deadlines = deadlines.into_inner().unwrap();
	assert_eq!(deadlines[0], deadlines[1]);

	// A refused revocation is retried inside the same budget, and running out of it
	// says that dispatch authority may still stand.
	let refusals = AtomicU32::new(0);
	let deferred = reconcile_unpaid_release(
		"shared_budget",
		sample_fence(Uuid::now_v7(), 1),
		"rev".into(),
		AttemptState::ReservedNeverDispatched,
		OutcomeInquirySupport::Unsupported,
		DEFAULT_POLICY,
		|_| {
			refusals.fetch_add(1, Ordering::Relaxed);
			async { Err(db_error("55P03", DatabaseErrorKind::Transaction, "busy")) }
		},
		|_, _| async { Ok(ReleaseApplyOutcome::Released) },
	)
	.await
	.unwrap();
	assert!(refusals.load(Ordering::Relaxed) > 1);
	assert!(matches!(
		deferred,
		ReconciliationOutcome::DeferredForNextSweep { revoked: false, .. }
	));
}

#[tokio::test(start_paused = true)]
async fn a_deferred_release_is_swept_again_until_the_lease_expires() {
	let fence = sample_fence(Uuid::now_v7(), 1);
	let deferred = ReconciliationOutcome::DeferredForNextSweep {
		fence: fence.clone(),
		revocation_key: "rev".into(),
		revoked: true,
	};

	let passes = AtomicU32::new(0);
	let settled = reconcile_until_expiry(Duration::from_secs(30), || {
		let first = passes.fetch_add(1, Ordering::Relaxed) == 0;
		let outcome = if first {
			deferred.clone()
		} else {
			ReconciliationOutcome::Released {
				fence: fence.clone(),
			}
		};
		async move { Ok(outcome) }
	})
	.await
	.unwrap();
	assert_eq!(settled, ReconciliationOutcome::Released { fence });
	assert_eq!(passes.load(Ordering::Relaxed), 2);

	// A row that stays busy is given up when the lease ends, not before and not later.
	let started = tokio::time::Instant::now();
	let busy = reconcile_until_expiry(Duration::from_secs(2), || {
		let outcome = deferred.clone();
		async move { Ok(outcome) }
	})
	.await
	.unwrap();
	assert_eq!(busy, deferred);
	assert_eq!(started.elapsed(), Duration::from_millis(1_500));
}

#[tokio::test(start_paused = true)]
async fn an_obtained_result_is_saved_through_contention_and_a_lost_commit_reply() {
	let tries = AtomicU32::new(0);
	let policy = SettlementPolicy {
		retry: crate::database::retry::Bounded {
			max_attempts: 1,
			..DEFAULT_POLICY.retry
		},
		..DEFAULT_POLICY
	};
	let saved = persist_result("result_probe", policy, Duration::from_secs(5), |_| {
		let tried = tries.fetch_add(1, Ordering::Relaxed);
		async move {
			match tried {
				0 => Err(db_error("55P03", DatabaseErrorKind::Transaction, "busy")),
				1 => Err(db_error("08007", DatabaseErrorKind::Connection, "lost")),
				_ => Ok("saved"),
			}
		}
	})
	.await
	.unwrap();
	assert_eq!(saved, "saved");
	assert_eq!(tries.load(Ordering::Relaxed), 3);

	// A refusal that waiting cannot cure ends the save at once.
	let refusals = AtomicU32::new(0);
	let refused = persist_result("result_probe", policy, Duration::from_secs(5), |_| {
		refusals.fetch_add(1, Ordering::Relaxed);
		async {
			Err::<(), _>(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::PolicyDenied,
			))
		}
	})
	.await
	.unwrap_err();
	assert!(refused.is_forbidden());
	assert_eq!(refusals.load(Ordering::Relaxed), 1);

	// Lasting contention ends with the window and reports its own cause.
	let started = tokio::time::Instant::now();
	let busy = persist_result("result_probe", policy, Duration::from_secs(1), |_| async {
		Err::<(), _>(db_error("55P03", DatabaseErrorKind::Transaction, "busy"))
	})
	.await
	.unwrap_err();
	assert!(busy.has_database_code("55P03"));
	assert!(started.elapsed() < Duration::from_secs(1));
}
