use super::{attempt_fence, attempt_state, reconcile_attempt_release, run_settlement};
use crate::Error as NativeError;
use crate::database::leased_settlement::{
	AttemptState, CommitOutcome, ReconciliationOutcome, ReleaseApplyOutcome, RetentionReason,
	RevocationDecision, SettlementDeadline, SettlementError, SettlementPolicy,
};
use aidash_domain::semantic::remote::journal::Record as State;
use reinhardt::core::exception::{DatabaseError, DatabaseErrorKind};
use serde_json::json;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;
use uuid::Uuid;

fn db_error(code: &str, kind: DatabaseErrorKind, message: &str) -> NativeError {
	NativeError::Framework(DatabaseError::new(kind, message).with_code(code).into())
}

fn fast_policy() -> SettlementPolicy {
	SettlementPolicy {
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

fn sample_state(id: Uuid, fence: i64, state: &str) -> State {
	State {
		id,
		home_node: "aidash://home".into(),
		grant_id: Uuid::now_v7(),
		admission_id: Uuid::now_v7(),
		digest: "digest".into(),
		binding: json!({}),
		state: state.into(),
		cycle: 1,
		failures: 0,
		attempt_id: Some(Uuid::now_v7()),
		fence,
		lease_until: None,
		next_attempt: None,
		error: None,
		receipt: None,
	}
}

/// Dispatched, uncertain and unrecorded attempts all count as sent.
fn assert_states_fail_closed() {
	assert_eq!(
		attempt_state("PENDING", Some("RESERVING"), false),
		AttemptState::ReservedNeverDispatched
	);
	for external_state in ["DISPATCHED", "UNCERTAIN"] {
		let mapped = attempt_state("ACTIVE", Some(external_state), false);
		assert_eq!(mapped, AttemptState::DispatchedOutcomeUnknown);
		assert!(!mapped.allows_release());
		assert!(!mapped.allows_expiry_reopen());
	}
	assert_eq!(
		attempt_state("ACTIVE", None, false),
		AttemptState::DispatchedOutcomeUnknown
	);
	assert_eq!(
		attempt_state("ACTIVE", Some("DISPATCHED"), true),
		AttemptState::ReceiptCommitted
	);
	assert_eq!(
		attempt_state("READY", None, false),
		AttemptState::ReceiptCommitted
	);
	assert_eq!(
		attempt_state("INVALIDATED", Some("DISPATCHED"), false),
		AttemptState::AppliedOrObsolete
	);
	assert_eq!(
		attempt_state("CANCELLED", Some("RESERVING"), false),
		AttemptState::AppliedOrObsolete
	);
	assert_eq!(
		attempt_state("WAITING", Some("ABORTED"), false),
		AttemptState::AppliedOrObsolete
	);
	assert!(
		SettlementDeadline::from_budget(Duration::ZERO)
			.remaining_lock_timeout()
			.is_none()
	);
}

#[tokio::test]
async fn run_settlement_retries_55p03_and_40p01_and_halts_on_08007() {
	// Transient 55P03 and 40P01 recover within one bounded settlement pass.
	let attempts = AtomicU32::new(0);
	let value = run_settlement("remote_journal_prepare", fast_policy(), |_deadline| {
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
				_ => Ok(42_u32),
			}
		}
	})
	.await
	.unwrap();
	assert_eq!(value, 42);
	assert_eq!(attempts.load(Ordering::SeqCst), 3);

	// Sustained 55P03 exhausts the single absolute deadline.
	let err = run_settlement("remote_journal_bound", fast_policy(), |_deadline| async {
		Err::<(), _>(db_error("55P03", DatabaseErrorKind::Timeout, "row busy"))
	})
	.await
	.unwrap_err();
	match err {
		SettlementError::RetryExhausted {
			error,
			outcome,
			attempts,
		} => {
			assert!(error.has_database_code("55P03"));
			assert_eq!(outcome, CommitOutcome::ConfirmedRollback);
			assert!(attempts >= 2);
		}
		other => panic!("expected RetryExhausted on sustained 55P03, got {other:?}"),
	}

	// Lost commit reply (08007) halts immediately without retrying.
	let attempts = AtomicU32::new(0);
	let err = run_settlement("remote_journal_expire_cached", fast_policy(), |_deadline| {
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

	// Re-authorization refusals are never retried.
	let attempts = AtomicU32::new(0);
	let err = run_settlement("remote_journal_bound", fast_policy(), |_deadline| {
		attempts.fetch_add(1, Ordering::SeqCst);
		async { Err::<(), _>(NativeError::Forbidden) }
	})
	.await
	.unwrap_err();
	assert!(matches!(
		err,
		SettlementError::NonRetryable {
			error: NativeError::Forbidden,
			attempts: 1
		}
	));
}

#[tokio::test]
async fn reconcile_attempt_release_never_releases_dispatched_or_uncertain_attempts() {
	assert_states_fail_closed();
	let op_id = Uuid::now_v7();
	let record_v1 = sample_state(op_id, 1, "ACTIVE");
	let record_v2 = sample_state(op_id, 2, "ACTIVE");
	let fence = attempt_fence("acme", &record_v1);
	let rev_key = format!("remote-journal:{op_id}:fence:1:revoke");
	assert_ne!(fence, attempt_fence("acme", &record_v2));

	// Dispatched or outcome-unknown attempts escalate without revocation/release.
	for attempt_status in ["DISPATCHED", "UNCERTAIN"] {
		let revoke_calls = AtomicU32::new(0);
		let release_calls = AtomicU32::new(0);
		let outcome = reconcile_attempt_release(
			fence.clone(),
			rev_key.clone(),
			attempt_state("ACTIVE", Some(attempt_status), false),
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

	// Never-dispatched RESERVING attempt releases only with a matching proof.
	let released = reconcile_attempt_release(
		fence.clone(),
		rev_key.clone(),
		attempt_state("ACTIVE", Some("RESERVING"), false),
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

	// Sustained 55P03 on revocation defers safely without calling apply_release.
	let release_calls = AtomicU32::new(0);
	let deferred = reconcile_attempt_release(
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

	// Stale fence reported by apply_release leaves the newer operation untouched.
	let mismatched = reconcile_attempt_release(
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
