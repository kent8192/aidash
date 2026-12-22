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
	assert_eq!(started.elapsed(), reply.min(COMMIT_ANSWER));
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
