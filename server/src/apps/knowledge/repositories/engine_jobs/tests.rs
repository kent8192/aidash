use super::{
	CHANGED_DURING_CALL, DUTY_AUTHORITY_UNAVAILABLE, ERROR_DETAIL_BYTES, error_detail,
	settle_while_claimed, settled,
};
use crate::apps::execution::test_database::{DatabaseFixture, database};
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
	assert_eq!(actual, expected);
}

/// The Run can move while Closing Extraction's model answers: its publication
/// then fails with a conflict that must be retried, not block the job.
#[rstest]
#[case::moved_source("closing Run changed during the model call", CHANGED_DURING_CALL)]
#[case::queue_full(
	crate::semantic::repositories::candidates::QUEUE_FULL,
	crate::semantic::repositories::candidates::QUEUE_FULL
)]
#[case::duty_authority(DUTY_AUTHORITY_UNAVAILABLE, DUTY_AUTHORITY_UNAVAILABLE)]
fn a_conflict_after_the_model_call_is_a_change_during_it(#[case] met: &str, #[case] kept: &str) {
	let error = super::changed_during_call(uuid::Uuid::nil(), Error::Conflict(met.into()));
	assert!(matches!(error, Error::Conflict(message) if message == kept));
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
