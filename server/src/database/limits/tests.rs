use super::*;
use rstest::rstest;

#[rstest]
#[case("-c statement_timeout=300000ms", Some(Duration::from_secs(330)))]
#[case(
	"-c tcp_keepalives_idle=15 -c statement_timeout=2000ms -c tcp_user_timeout=30000",
	Some(Duration::from_secs(32))
)]
#[case(
	"-c statement_timeout=1min -c statement_timeout=2000ms",
	Some(Duration::from_secs(32))
)]
#[case("-c statement_timeout=0ms", None)]
#[case("-c tcp_keepalives_idle=15", None)]
fn the_client_deadline_follows_the_limit_on_the_pool(
	#[case] options: &str,
	#[case] expected: Option<Duration>,
) {
	// Arrange
	let options = PgConnectOptions::new().options(
		options
			.split_whitespace()
			.filter(|part| *part != "-c")
			.filter_map(|part| part.split_once('=')),
	);
	// Act and assert
	assert_eq!(deadline(&options), expected);
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn a_statement_with_no_answer_fails_at_the_deadline_as_a_temporary_database_error() {
	// Arrange
	let deadline = Duration::from_secs(330);
	let started = tokio::time::Instant::now();
	// Act
	let result: DriverResult<()> = bounded(deadline, std::future::pending()).await;
	// Assert
	assert_eq!(started.elapsed(), deadline);
	assert!(crate::Error::from(result.unwrap_err()).is_transient_database());
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn an_exempt_statement_has_no_deadline() {
	// Arrange
	let started = tokio::time::Instant::now();
	let long = Duration::from_secs(10_000);
	// Act
	let result: DriverResult<u8> = UNLIMITED
		.scope(
			(),
			bounded(Duration::from_secs(1), async move {
				tokio::time::sleep(long).await;
				Ok(7)
			}),
		)
		.await;
	// Assert
	assert_eq!(result.unwrap(), 7);
	assert_eq!(started.elapsed(), long);
}

#[rstest]
#[case(sqlx::Error::PoolTimedOut, Some("database_pool_busy"))]
#[case(sqlx::Error::PoolClosed, None)]
fn only_pool_acquire_timeout_returns_the_named_busy_refusal(
	#[case] cause: sqlx::Error,
	#[case] code: Option<&str>,
) {
	let framework = DatabaseError::new(DatabaseErrorKind::Timeout, "pool acquire error")
		.with_source(cause)
		.into();
	let error = named_acquire_error(Some("control"), 16, framework);
	let response = crate::Error::from(error).http_response();
	let body: serde_json::Value = serde_json::from_slice(&response.body).unwrap();

	assert_eq!(body["code"].as_str(), code);
	if code.is_some() {
		assert_eq!(response.status, reinhardt::StatusCode::SERVICE_UNAVAILABLE);
		let message = body["error"].as_str().unwrap();
		assert!(message.contains("control"));
		assert!(message.contains("16 connections"));
	}
}

/// A transaction whose COMMIT takes effect at once and is answered late.
struct SlowCommit {
	reply: Duration,
	sent: Arc<AtomicUsize>,
}

#[async_trait]
impl TransactionExecutor for SlowCommit {
	async fn execute(&mut self, _: &str, _: Vec<QueryValue>) -> DriverResult<QueryResult> {
		unreachable!("no statement is sent")
	}
	async fn fetch_one(&mut self, _: &str, _: Vec<QueryValue>) -> DriverResult<Row> {
		unreachable!("no statement is sent")
	}
	async fn fetch_all(&mut self, _: &str, _: Vec<QueryValue>) -> DriverResult<Vec<Row>> {
		unreachable!("no statement is sent")
	}
	async fn fetch_optional(&mut self, _: &str, _: Vec<QueryValue>) -> DriverResult<Option<Row>> {
		unreachable!("no statement is sent")
	}
	async fn commit(self: Box<Self>) -> DriverResult<()> {
		self.sent.fetch_add(1, Ordering::Relaxed);
		tokio::time::sleep(self.reply).await;
		Ok(())
	}
	async fn rollback(self: Box<Self>) -> DriverResult<()> {
		Ok(())
	}
	async fn savepoint(&mut self, _: &str) -> DriverResult<()> {
		Ok(())
	}
	async fn release_savepoint(&mut self, _: &str) -> DriverResult<()> {
		Ok(())
	}
	async fn rollback_to_savepoint(&mut self, _: &str) -> DriverResult<()> {
		Ok(())
	}
}

fn slow_commit(reply: Duration, sent: &Arc<AtomicUsize>) -> Box<BoundedTransaction> {
	Box::new(BoundedTransaction {
		inner: Box::new(SlowCommit {
			reply,
			sent: sent.clone(),
		}),
		deadline: Some(Duration::from_secs(330)),
		unanswered: false,
		_permit: Admission {
			active: Arc::new(AtomicUsize::new(1)),
			_permit: None,
		},
		_held: crate::database::provider_io::Held::enter(),
	})
}

/// A settlement waits longer for its COMMIT than for anything it can repeat.
#[rstest]
#[case::slow(Duration::from_secs(4), true)]
#[case::lost(Duration::from_secs(60), false)]
#[tokio::test(start_paused = true)]
async fn a_commit_is_unknown_only_after_its_own_limit(
	#[case] reply: Duration,
	#[case] answered: bool,
) {
	use crate::apps::execution::models::event_records::publication::Publication;
	use crate::database::leased_settlement::{DEFAULT_POLICY, SettlementError, retry_settlement};
	// Arrange
	let sent = Arc::new(AtomicUsize::new(0));
	let started = tokio::time::Instant::now();
	// Act
	let result = retry_settlement("late_commit", DEFAULT_POLICY, |_| {
		let tx = slow_commit(reply, &sent);
		async move { crate::Result::Ok(Publication::default().committed(tx.commit().await)?) }
	})
	.await;
	// Assert: the COMMIT was sent once, whatever its answer.
	assert_eq!(started.elapsed(), reply.min(END_ANSWER));
	if answered {
		assert!(result.is_ok(), "{result:?}");
	} else {
		assert!(
			matches!(result, Err(SettlementError::AmbiguousCommit { .. })),
			"{result:?}"
		);
	}
	assert_eq!(sent.load(Ordering::Relaxed), 1);
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn a_settlement_without_time_left_does_not_send_its_commit() {
	use crate::database::leased_settlement::{DEFAULT_POLICY, SettlementError, retry_settlement};
	// Arrange
	let sent = Arc::new(AtomicUsize::new(0));
	// Act
	let result = retry_settlement("no_time_to_commit", DEFAULT_POLICY, |deadline| {
		let tx: Box<dyn TransactionExecutor> =
			Box::new(Remembering::new(slow_commit(Duration::ZERO, &sent)));
		async move {
			tokio::time::sleep(deadline.remaining()).await;
			crate::Result::Ok(tx.commit().await?)
		}
	})
	.await;
	// Assert: nothing was committed, so the work may be tried again later.
	assert!(
		matches!(result, Err(SettlementError::RetryExhausted { .. })),
		"{result:?}"
	);
	assert_eq!(sent.load(Ordering::Relaxed), 0);
}

/// A supervised transaction acquires its connection itself. A failure there
/// keeps SQLx's cause, so that a full pool is named, and never counts as an
/// unconfirmed disposal: no transaction was opened.
#[rstest]
#[case(
	sqlx::Error::PoolTimedOut,
	crate::database::fair_share::POOL_BUSY_CODE,
	false
)]
#[case(
	sqlx::Error::Io(std::io::Error::from(std::io::ErrorKind::ConnectionRefused)),
	NOT_OPENED_CODE,
	true
)]
#[case(sqlx::Error::PoolClosed, NOT_OPENED_CODE, false)]
fn a_failed_acquisition_opened_nothing(
	#[case] cause: sqlx::Error,
	#[case] code: &str,
	#[case] unreachable: bool,
) {
	let error = not_opened(Some("work"), 1, map_sqlx_error(cause));
	assert_eq!(error.database_error().unwrap().code(), Some(code));
	assert!(!crate::database::native::is_unconfirmed_disposal_framework(
		&error
	));
	let error = crate::Error::from(error);
	assert!(error.is_transient_database());
	assert_eq!(error.is_database_unreachable(), unreachable);
}

/// A server that refuses the connection with a SQLSTATE, as while it starts,
/// opened nothing either. The SQLSTATE stays readable.
#[rstest]
#[case::starting("57P03")]
#[case::shutting_down("57P01")]
#[case::connection_exception("08006")]
fn a_refused_connection_keeps_its_sqlstate_and_opened_nothing(#[case] code: &str) {
	let refused: reinhardt::core::exception::Error = DatabaseError::new(
		DatabaseErrorKind::Connection,
		"the database is not available",
	)
	.with_code(code)
	.into();
	assert!(
		crate::database::native::is_unconfirmed_disposal_framework(&refused),
		"the same answer to a statement proves nothing about its transaction"
	);

	let error = not_opened(Some("work"), 1, refused);

	assert_eq!(error.database_error().unwrap().code(), Some(code));
	assert!(!crate::database::native::is_unconfirmed_disposal_framework(
		&error
	));
	let error = crate::Error::from(error);
	assert!(error.is_transient_database());
	assert!(error.is_database_unreachable());
}

/// A child that inherited an expected Visibility Epoch cannot read rows that
/// were never compared with it, in any build. Nothing is sent to the database.
#[tokio::test]
async fn a_checked_child_cannot_open_an_autocommit_stream() {
	use aidash_application::task_group::visibility::{
		ExpectedVisibilityEpoch, scope_expected_epoch,
	};
	let backend = pool_backend_with_deadline(
		sqlx::postgres::PgPoolOptions::new()
			.connect_lazy("postgres://unused@127.0.0.1:1/unused")
			.unwrap(),
		None,
		None,
		crate::apps::execution::models::event_records::publication::Mode::Commit,
		None,
	);
	let open = || {
		DatabaseBackend::fetch_stream(backend.as_ref(), "SELECT 1".into(), vec![], 1).map(|_| ())
	};
	let (outcome, _) = scope_expected_epoch(ExpectedVisibilityEpoch(7), async { open() }).await;
	let refused = outcome.expect_err("a checked child opens a transaction instead");
	assert_eq!(
		refused.database_error().unwrap().kind(),
		DatabaseErrorKind::Unsupported
	);
	open().expect("an unchecked caller may stream");
}

struct HangingTx;

#[async_trait]
impl TransactionExecutor for HangingTx {
	async fn execute(&mut self, _sql: &str, _params: Vec<QueryValue>) -> DriverResult<QueryResult> {
		std::future::pending().await
	}
	async fn fetch_one(&mut self, _sql: &str, _params: Vec<QueryValue>) -> DriverResult<Row> {
		std::future::pending().await
	}
	async fn fetch_all(&mut self, _sql: &str, _params: Vec<QueryValue>) -> DriverResult<Vec<Row>> {
		std::future::pending().await
	}
	async fn fetch_optional(
		&mut self,
		_sql: &str,
		_params: Vec<QueryValue>,
	) -> DriverResult<Option<Row>> {
		std::future::pending().await
	}
	async fn commit(self: Box<Self>) -> DriverResult<()> {
		Ok(())
	}
	async fn rollback(self: Box<Self>) -> DriverResult<()> {
		Ok(())
	}
	async fn savepoint(&mut self, _name: &str) -> DriverResult<()> {
		Ok(())
	}
	async fn release_savepoint(&mut self, _name: &str) -> DriverResult<()> {
		Ok(())
	}
	async fn rollback_to_savepoint(&mut self, _name: &str) -> DriverResult<()> {
		Ok(())
	}
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn unanswered_rollback_reports_unconfirmed_disposal_and_stays_transient() {
	use crate::apps::execution::repositories::worker::classify_failure;
	use aidash_application::recovery::ExecutionFailure;

	let mut tx = Box::new(BoundedTransaction {
		inner: Box::new(HangingTx),
		deadline: Some(Duration::from_secs(1)),
		unanswered: false,
		_permit: Admission {
			active: Arc::default(),
			_permit: None,
		},
		_held: crate::database::provider_io::Held::enter(),
	});
	let query_error = crate::Error::from(tx.execute("SELECT 1", vec![]).await.unwrap_err());
	assert!(query_error.is_transient_database());
	let rollback_error = crate::Error::from(tx.rollback().await.unwrap_err());
	assert!(rollback_error.has_database_code(UNCONFIRMED_ROLLBACK_CODE));
	assert!(rollback_error.is_transient_database());
	assert!(matches!(
		classify_failure(&rollback_error),
		ExecutionFailure::DatabaseUnavailable
	));
}

#[rstest]
fn unconfirmed_rollback_preserves_outage_and_transient_classification() {
	use crate::apps::execution::repositories::worker::classify_failure;
	use aidash_application::recovery::ExecutionFailure;

	let connection_drop: reinhardt::core::exception::Error =
		DatabaseError::new(DatabaseErrorKind::Connection, "connection reset").into();
	let wrapped = crate::Error::from(unconfirmed_rollback(connection_drop));
	assert!(wrapped.has_database_code(UNCONFIRMED_ROLLBACK_CODE));
	assert!(wrapped.is_transient_database());
	assert!(wrapped.is_database_unreachable());
	assert!(matches!(
		classify_failure(&wrapped),
		ExecutionFailure::DatabaseUnavailable
	));

	// Re-wrapping keeps the single wrapper and preserves classification.
	let rewrapped = match wrapped {
		crate::Error::Framework(framework) => crate::Error::from(unconfirmed_rollback(framework)),
		other => panic!("expected framework error, got {other:?}"),
	};
	assert!(rewrapped.has_database_code(UNCONFIRMED_ROLLBACK_CODE));
	assert!(rewrapped.is_transient_database());
	assert!(rewrapped.is_database_unreachable());

	// Non-transient preparation error followed by a connection failure on rollback
	// must still classify as DatabaseUnavailable.
	let cause = crate::Error::Invalid("preparation aborted".into());
	let rollback_drop: reinhardt::core::exception::Error =
		DatabaseError::new(DatabaseErrorKind::Connection, "lost during rollback").into();
	let combined = crate::Error::from(unconfirmed_rollback_with(cause, rollback_drop));
	assert!(combined.has_database_code(UNCONFIRMED_ROLLBACK_CODE));
	assert!(combined.is_transient_database());
	assert!(combined.is_database_unreachable());
	assert!(matches!(
		classify_failure(&combined),
		ExecutionFailure::DatabaseUnavailable
	));

	// Retryable SQLSTATE cause wrapped alongside a non-connection rollback error
	// remains transient via source inspection.
	let deadlock = crate::Error::Framework(
		DatabaseError::new(DatabaseErrorKind::Transaction, "deadlock detected")
			.with_code("40P01")
			.into(),
	);
	let rollback_tx: reinhardt::core::exception::Error =
		DatabaseError::new(DatabaseErrorKind::Transaction, "rollback refused").into();
	let retryable = crate::Error::from(unconfirmed_rollback_with(deadlock, rollback_tx));
	assert!(retryable.has_database_code(UNCONFIRMED_ROLLBACK_CODE));
	assert!(retryable.is_transient_database());
	assert!(!retryable.is_database_unreachable());
	assert!(matches!(
		classify_failure(&retryable),
		ExecutionFailure::DatabaseUnavailable
	));

	// Truly non-transient errors stay non-transient while keeping the marker.
	let bad_data = crate::Error::Framework(
		DatabaseError::new(DatabaseErrorKind::Transaction, "invalid input syntax")
			.with_code("22P02")
			.into(),
	);
	let rollback_tx: reinhardt::core::exception::Error =
		DatabaseError::new(DatabaseErrorKind::Transaction, "rollback refused").into();
	let terminal = crate::Error::from(unconfirmed_rollback_with(bad_data, rollback_tx));
	assert!(terminal.has_database_code(UNCONFIRMED_ROLLBACK_CODE));
	assert!(!terminal.is_transient_database());
	assert!(!terminal.is_database_unreachable());
	assert!(matches!(
		classify_failure(&terminal),
		ExecutionFailure::Database(_)
	));
}

#[test]
fn worker_recovery_uses_only_observed_database_codes() {
	use crate::apps::execution::repositories::worker::recovery_sqlstate;
	use aidash_application::Error;
	for code in ["40P01", "55P03", "40001"] {
		let native = crate::Error::Framework(
			DatabaseError::new(DatabaseErrorKind::Transaction, "redacted")
				.with_code(code)
				.into(),
		);
		assert_eq!(recovery_sqlstate(&native.into()).as_deref(), Some(code));
	}
	assert_eq!(
		recovery_sqlstate(&Error::Conflict("worker lease lost".into())),
		None
	);
	assert_eq!(recovery_sqlstate(&Error::TransactionPending), None);
}
