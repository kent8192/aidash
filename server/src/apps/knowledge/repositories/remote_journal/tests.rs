use super::run_settlement;
use crate::Error as NativeError;
use crate::database::leased_settlement::{CommitOutcome, SettlementError, SettlementPolicy};
use reinhardt::core::exception::{DatabaseError, DatabaseErrorKind};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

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
		async {
			Err::<(), _>(NativeError::ForbiddenBecause(
				aidash_domain::ForbiddenReason::NotVisible,
			))
		}
	})
	.await
	.unwrap_err();
	assert!(matches!(
		err,
		SettlementError::NonRetryable {
			error: NativeError::ForbiddenBecause(aidash_domain::ForbiddenReason::NotVisible),
			attempts: 1
		}
	));
}
