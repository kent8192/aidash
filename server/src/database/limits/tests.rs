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
	fn event_hooks(
		&self,
	) -> Option<std::sync::Arc<dyn reinhardt::db::backends::ConnectionEventHooks>> {
		None
	}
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
	use crate::database::leased_settlement::{DEFAULT_POLICY, SettlementError, retry_settlement};
	// Arrange
	let sent = Arc::new(AtomicUsize::new(0));
	let started = tokio::time::Instant::now();
	// Act
	let result = retry_settlement("late_commit", DEFAULT_POLICY, |_| {
		let tx: Box<dyn TransactionExecutor> =
			Box::new(Remembering::new(slow_commit(reply, &sent)));
		async move { crate::Result::Ok(tx.commit().await?) }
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

struct HangingTx;

#[async_trait]
impl TransactionExecutor for HangingTx {
	fn event_hooks(
		&self,
	) -> Option<std::sync::Arc<dyn reinhardt::db::backends::ConnectionEventHooks>> {
		None
	}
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
}

#[rstest]
fn unconfirmed_rollback_preserves_outage_and_transient_classification() {
	let connection_drop: reinhardt::core::exception::Error =
		DatabaseError::new(DatabaseErrorKind::Connection, "connection reset").into();
	let wrapped = crate::Error::from(unconfirmed_rollback(connection_drop));
	assert!(wrapped.has_database_code(UNCONFIRMED_ROLLBACK_CODE));
	assert!(wrapped.is_transient_database());
	assert!(wrapped.is_database_unreachable());

	// Re-wrapping keeps the single wrapper and preserves classification.
	let rewrapped = match wrapped {
		crate::Error::Framework(framework) => crate::Error::from(unconfirmed_rollback(framework)),
		other => panic!("expected framework error, got {other:?}"),
	};
	assert!(rewrapped.has_database_code(UNCONFIRMED_ROLLBACK_CODE));
	assert!(rewrapped.is_transient_database());
	assert!(rewrapped.is_database_unreachable());

	// Non-transient preparation error followed by a connection failure on rollback
	// must still say that the database is unreachable.
	let cause = crate::Error::Invalid("preparation aborted".into());
	let rollback_drop: reinhardt::core::exception::Error =
		DatabaseError::new(DatabaseErrorKind::Connection, "lost during rollback").into();
	let combined = crate::Error::from(unconfirmed_rollback_with(cause, rollback_drop));
	assert!(combined.has_database_code(UNCONFIRMED_ROLLBACK_CODE));
	assert!(combined.is_transient_database());
	assert!(combined.is_database_unreachable());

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
}

mod outcomes;

/// SQLx retries these startup refusals until PoolTimedOut, hiding the SQLSTATE.
/// Answer real startup packets without requiring a second PostgreSQL cluster.
#[rstest]
#[case("53300", "database_connections_exhausted")]
#[case("57P03", "database_connection_failed")]
#[tokio::test]
async fn a_pool_timeout_reports_the_postgres_refusal(
	#[case] state: &'static str,
	#[case] expected: &str,
) {
	use tokio::io::{AsyncReadExt, AsyncWriteExt};
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let options = PgConnectOptions::new()
		.host("127.0.0.1")
		.port(listener.local_addr().unwrap().port())
		.ssl_mode(sqlx::postgres::PgSslMode::Disable);
	let server = tokio::spawn(async move {
		let fields = format!("SFATAL\0C{state}\0Mstartup refused\0\0");
		while let Ok((mut client, _)) = listener.accept().await {
			let Ok(length) = client.read_u32().await else {
				continue;
			};
			let mut request = vec![0; length as usize - 4];
			if client.read_exact(&mut request).await.is_err() {
				continue;
			}
			let mut reply = vec![b'E'];
			reply.extend_from_slice(&(fields.len() as u32 + 4).to_be_bytes());
			reply.extend_from_slice(fields.as_bytes());
			let _ = client.write_all(&reply).await;
		}
	});
	let driver = sqlx::postgres::PgPoolOptions::new()
		.max_connections(1)
		.acquire_timeout(Duration::from_millis(200))
		.connect_lazy_with(options);
	let backend = pool_backend(driver.clone(), Some("work"), None);
	let error = backend
		.run(async { driver.acquire().await.map(drop).map_err(map_sqlx_error) })
		.await
		.unwrap_err();
	let startup = startup_error(&driver.connect_options(), sqlx::Error::PoolTimedOut).await;
	server.abort();
	let startup_body: serde_json::Value =
		serde_json::from_slice(&startup.http_response().body).unwrap();
	assert_eq!(startup_body["code"], expected, "{startup_body}");
	let error = crate::Error::from(error);
	assert!(error.is_transient_database(), "{error:?}");
	let response = error.http_response();
	assert_eq!(response.status, reinhardt::StatusCode::SERVICE_UNAVAILABLE);
	let body: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
	assert_eq!(body["code"], expected, "{body}");
}

/// A gate can fill up with borrowers whose connection attempts never finish.
/// Only the diagnostic connection should reach this silent endpoint.
#[tokio::test(start_paused = true)]
async fn concurrent_gate_timeouts_share_one_bounded_connection_check() {
	let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
	listener.set_nonblocking(true).unwrap();
	let options = PgConnectOptions::new()
		.host("127.0.0.1")
		.port(listener.local_addr().unwrap().port())
		.ssl_mode(sqlx::postgres::PgSslMode::Disable);
	let driver = sqlx::postgres::PgPoolOptions::new()
		.max_connections(1)
		.connect_lazy_with(options);
	let fair = Arc::new(FairShare::new(1));
	let _occupied = fair.borrow().await.unwrap();
	let backend = pool_backend(driver, Some("work"), Some(fair));
	let mut first = Box::pin(backend.admit());
	let mut second = Box::pin(backend.admit());
	assert!(futures_util::poll!(&mut first).is_pending());
	assert!(futures_util::poll!(&mut second).is_pending());
	tokio::time::advance(super::super::fair_share::ACQUIRE_TIMEOUT).await;
	tokio::time::resume();
	assert!(futures_util::poll!(&mut first).is_pending());
	assert!(futures_util::poll!(&mut second).is_pending());
	for result in [first.await, second.await] {
		let error = result.err().expect("the database is unreachable");
		assert!(!crate::database::native::is_unconfirmed_disposal_framework(
			&error
		));
		assert!(crate::Error::from(error).is_database_unreachable());
	}
	assert!(listener.accept().is_ok());
	assert_eq!(
		listener.accept().unwrap_err().kind(),
		std::io::ErrorKind::WouldBlock
	);
}
