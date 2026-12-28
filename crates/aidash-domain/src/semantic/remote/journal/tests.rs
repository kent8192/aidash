use super::*;
use chrono::Duration;
fn record(state: &str) -> Record {
	Record {
		id: Uuid::new_v4(),
		home_node: "home".into(),
		grant_id: Uuid::new_v4(),
		admission_id: Uuid::new_v4(),
		digest: "digest".into(),
		binding: Value::Null,
		state: serde_json::from_value(json!(state)).unwrap(),
		cycle: 2,
		failures: 0,
		attempt_id: Some(Uuid::new_v4()),
		fence: 7,
		lease_until: None,
		next_attempt: None,
		error: None,
		receipt: None,
	}
}
#[rstest::rstest]
fn dispatched_lease_expiry_creates_backoff_instead_of_a_new_attempt() {
	let now = Utc::now();
	let mut r = record("ACTIVE");
	r.lease_until = Some(now - Duration::seconds(1));
	assert!(matches!(
		claim_plan(&r, now),
		ClaimPlan::Expired {
			failures: 1,
			delay: Some(2)
		}
	));
	r.failures = 5;
	assert!(matches!(
		claim_plan(&r, now),
		ClaimPlan::Expired {
			failures: 6,
			delay: None
		}
	));
}
/// An operation that last failed with `error`, after `failures` outage retries.
fn failed(failures: i32, error: Option<&str>) -> Record {
	let mut r = record("ACTIVE");
	r.failures = failures;
	r.error = error.map(str::to_owned);
	r
}
/// The first wait on a live attempt is a second; a repeated one backs off,
/// because each fresh claim repeats the charged thread embedding.
#[rstest::rstest]
#[case(None, 1)]
#[case(Some("unavailable"), 1)]
#[case(Some("pending"), PENDING_REPLAY_SECONDS)]
fn a_pending_failure_waits_without_consuming_an_outage_retry(
	#[case] previous: Option<&str>,
	#[case] seconds: i64,
) {
	// Arrange
	let now = Utc::now();
	// Act
	let r = retry(&failed(5, previous), Failure::Pending);
	// Assert
	assert_eq!(r.failure, Failure::Pending);
	assert_eq!(r.state, OperationState::Waiting);
	assert_eq!(r.failures, 5);
	assert_eq!(r.delay, Some(seconds));
	let mut waiting = record(r.state.as_str());
	waiting.failures = r.failures;
	waiting.next_attempt = Some(now + Duration::seconds(seconds));
	assert!(matches!(
		claim_plan(&waiting, now + Duration::seconds(seconds - 1)),
		ClaimPlan::Rejected(Failure::Pending)
	));
	assert!(matches!(
		claim_plan(&waiting, now + Duration::seconds(seconds)),
		ClaimPlan::Fresh
	));
}

#[test]
fn lost_dispatch_never_becomes_an_unsent_reservation() {
	assert_eq!(
		RemoteAttempt::Reserving.interrupted(),
		RemoteAttempt::Aborted
	);
	assert_eq!(
		RemoteAttempt::Dispatched.interrupted(),
		RemoteAttempt::Uncertain
	);
	assert_eq!(
		RemoteAttempt::Uncertain.interrupted(),
		RemoteAttempt::Uncertain
	);
	assert!(OperationState::Failed.can_retry());
}
