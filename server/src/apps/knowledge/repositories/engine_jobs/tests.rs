use super::{
	CHANGED_DURING_CALL, DUTY_AUTHORITY_UNAVAILABLE, ERROR_DETAIL_BYTES, error_detail,
	settle_while_claimed, settled,
};
use crate::{Error, semantic::remote::Failure};
use rstest::rstest;

#[rstest]
#[case::outage(Err(Error::RemoteSemantic(Failure::Unavailable)), false, ("pending", Some("engine_unavailable"), true))]
#[case::final_outage(Err(Error::RemoteSemantic(Failure::Unavailable)), true, ("failed", Some("engine_unavailable"), true))]
#[case::live_model_attempt(Err(Error::RemoteSemantic(Failure::Pending)), true, ("pending", Some("model_call_pending"), false))]
#[case::spent_ledger(Err(Error::RemoteSemantic(Failure::RetriesExhausted)), false, ("failed", Some("invalid_or_exhausted_work"), true))]
#[case::durable_budget(Err(Error::RemoteSemantic(Failure::DurableMemoryBudget)), false, ("failed", Some("invalid_or_exhausted_work"), true))]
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
	assert_eq!((actual.0.as_str(), actual.1, actual.2), expected);
}

fn pool_timeout() -> Error {
	Error::Database(sqlx::Error::PoolTimedOut)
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
	assert!(!super::is_unsettled(&crate::Error::ForbiddenBecause(
		aidash_domain::ForbiddenReason::NotVisible
	)));
}
