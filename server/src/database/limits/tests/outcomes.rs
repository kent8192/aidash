//! What a caller learns from a statement: how long it may take, and what kind of
//! failure ended it.
use super::*;
use crate::database::{
	fair_share::POOL_BUSY_CODE,
	native::Pool,
	scope::TEST_FIXTURE,
	test_database::{DatabaseFixture, database},
};
use aidash_test_infra::isolated::isolated_process;

#[rstest]
#[case::off("0", Some(None))]
#[case::seconds("7", Some(Some(Duration::from_secs(7))))]
#[case::not_a_number("soon", None)]
#[tokio::test]
async fn the_statement_limit_is_configured_in_whole_seconds(
	#[case] value: &str,
	#[case] accepted: Option<Option<Duration>>,
) {
	// The process environment must not affect other tests.
	if !isolated_process(&[(LIMIT_ENV, value)]).await {
		return;
	}
	match accepted {
		Some(limit) => assert_eq!(statement_limit().unwrap(), limit),
		None => assert!(
			matches!(statement_limit(), Err(Error::Invalid(message)) if message.contains(LIMIT_ENV))
		),
	}
}

/// A refusal by PostgreSQL with this SQLSTATE.
#[derive(Debug)]
struct Refused(&'static str);

impl std::fmt::Display for Refused {
	fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		formatter.write_str("refused by the server")
	}
}

impl std::error::Error for Refused {}

impl sqlx::error::DatabaseError for Refused {
	fn message(&self) -> &str {
		"refused by the server"
	}
	fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
		Some(self.0.into())
	}
	fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
		self
	}
	fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
		self
	}
	fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
		self
	}
	fn kind(&self) -> sqlx::error::ErrorKind {
		sqlx::error::ErrorKind::Other
	}
}

fn refused(code: &'static str) -> sqlx::Error {
	sqlx::Error::Database(Box::new(Refused(code)))
}

fn coded(code: &str) -> DatabaseError {
	DatabaseError::new(DatabaseErrorKind::Transaction, "failed").with_code(code)
}

#[rstest]
#[case::connection_failure(refused("08006"), DatabaseErrorKind::Connection, Some("08006"))]
#[case::shutting_down(refused("57P01"), DatabaseErrorKind::Connection, Some("57P01"))]
#[case::canceled(refused("57014"), DatabaseErrorKind::Timeout, Some("57014"))]
#[case::deadlock(refused("40P01"), DatabaseErrorKind::Transaction, Some("40P01"))]
#[case::tls(sqlx::Error::Tls("handshake".into()), DatabaseErrorKind::Connection, None)]
#[case::protocol(sqlx::Error::Protocol("garbled".into()), DatabaseErrorKind::Connection, None)]
#[case::no_row(sqlx::Error::RowNotFound, DatabaseErrorKind::Transaction, None)]
fn a_driver_error_keeps_its_kind_sqlstate_and_cause(
	#[case] error: sqlx::Error,
	#[case] kind: DatabaseErrorKind,
	#[case] code: Option<&str>,
) {
	let expected = match code {
		Some(_) => "refused by the server".to_owned(),
		None => error.to_string(),
	};

	let mapped = map_sqlx_error(error);

	let mapped = mapped.database_error().unwrap();
	assert_eq!(mapped.kind(), kind);
	assert_eq!(mapped.code(), code);
	assert_eq!(mapped.message(), expected);
	assert!(std::error::Error::source(mapped).is_some_and(|cause| cause.is::<sqlx::Error>()));
}

fn unconfirmed(
	cause: impl std::error::Error + Send + Sync + 'static,
) -> reinhardt::core::exception::Error {
	unconfirmed_rollback_with(cause, sqlx::Error::RowNotFound)
}

/// The kind decides whether a caller waits for the database or gives up. It is
/// found in whichever error type the failure arrives.
#[rstest]
#[case::orm_code(
	unconfirmed(reinhardt::core::exception::Error::from(coded("57014"))),
	DatabaseErrorKind::Timeout
)]
#[case::backend_kind(
	unconfirmed(DatabaseError::new(DatabaseErrorKind::Timeout, "slow")),
	DatabaseErrorKind::Timeout
)]
#[case::backend_code(unconfirmed(coded("08006")), DatabaseErrorKind::Connection)]
#[case::backend_other(unconfirmed(coded("40P01")), DatabaseErrorKind::Transaction)]
#[case::server_kind(
	unconfirmed(crate::Error::Framework(
		DatabaseError::new(DatabaseErrorKind::Connection, "gone").into()
	)),
	DatabaseErrorKind::Connection
)]
#[case::server_code(
	unconfirmed(crate::Error::Framework(coded("57P02").into())),
	DatabaseErrorKind::Connection
)]
#[case::server_io(
	unconfirmed(crate::Error::Database(sqlx::Error::Io(std::io::Error::other("reset")))),
	DatabaseErrorKind::Connection
)]
#[case::server_pool(
	unconfirmed(crate::Error::Database(sqlx::Error::PoolTimedOut)),
	DatabaseErrorKind::Timeout
)]
#[case::server_sqlstate(
	unconfirmed(crate::Error::Database(refused("57P01"))),
	DatabaseErrorKind::Connection
)]
#[case::server_other(
	unconfirmed(crate::Error::Database(refused("23505"))),
	DatabaseErrorKind::Transaction
)]
#[case::driver_protocol(
	unconfirmed(sqlx::Error::Protocol("garbled".into())),
	DatabaseErrorKind::Connection
)]
#[case::driver_pool(unconfirmed(sqlx::Error::PoolTimedOut), DatabaseErrorKind::Timeout)]
#[case::driver_sqlstate(unconfirmed(refused("57014")), DatabaseErrorKind::Timeout)]
#[case::driver_other(unconfirmed(refused("23505")), DatabaseErrorKind::Transaction)]
fn an_unconfirmed_rollback_takes_the_kind_of_its_cause(
	#[case] error: reinhardt::core::exception::Error,
	#[case] kind: DatabaseErrorKind,
) {
	let error = error.database_error().unwrap();
	assert_eq!(error.kind(), kind);
	assert_eq!(error.code(), Some(UNCONFIRMED_ROLLBACK_CODE));
}

#[rstest]
fn a_connection_lost_during_the_rollback_outweighs_the_timeout_that_caused_it() {
	let error = unconfirmed_rollback_with(sqlx::Error::PoolTimedOut, refused("57P01"));

	assert_eq!(
		error.database_error().unwrap().kind(),
		DatabaseErrorKind::Connection
	);
}

/// Every way in which the ORM and Reinhardt's queries send a statement.
const ENTRY_POINTS: [&str; 18] = [
	"execute",
	"execute_with_context",
	"execute_generated",
	"execute_generated_with_context",
	"__execute_generated",
	"fetch_one",
	"fetch_one_with_context",
	"fetch_one_generated",
	"fetch_one_generated_with_context",
	"__fetch_one_generated",
	"fetch_all",
	"fetch_all_with_context",
	"fetch_all_generated",
	"fetch_all_generated_with_context",
	"__fetch_all_generated",
	"fetch_optional",
	"fetch_optional_with_context",
	"fetch_optional_generated",
];

/// Send one statement and return how many rows its answer reports.
async fn send(tx: &mut BoundedTransaction, entry_point: &str) -> DriverResult<u64> {
	const SQL: &str = "SELECT 1";
	let built = (SQL.to_owned(), Values::new());
	let postgres = DatabaseType::Postgres;
	let result = match entry_point {
		"execute" => tx.execute(SQL, vec![]).await,
		"execute_with_context" => tx.execute_with_context(SQL, vec![], None).await,
		"execute_generated" => tx.execute_generated(built, None).await,
		"execute_generated_with_context" => {
			tx.execute_generated_with_context(SQL, Values::new(), None)
				.await
		}
		"__execute_generated" => {
			tx.__execute_generated(SQL, Values::new(), postgres, None)
				.await
		}
		_ => return fetch(tx, entry_point).await,
	};
	result.map(|result| result.rows_affected)
}

async fn fetch(tx: &mut BoundedTransaction, entry_point: &str) -> DriverResult<u64> {
	const SQL: &str = "SELECT 1";
	let built = (SQL.to_owned(), Values::new());
	let postgres = DatabaseType::Postgres;
	let rows = match entry_point {
		"fetch_one" => vec![tx.fetch_one(SQL, vec![]).await?],
		"fetch_one_with_context" => vec![tx.fetch_one_with_context(SQL, vec![], None).await?],
		"fetch_one_generated" => vec![tx.fetch_one_generated(built, None).await?],
		"fetch_one_generated_with_context" => vec![
			tx.fetch_one_generated_with_context(SQL, Values::new(), None)
				.await?,
		],
		"__fetch_one_generated" => vec![
			tx.__fetch_one_generated(SQL, Values::new(), postgres, None)
				.await?,
		],
		"fetch_all" => tx.fetch_all(SQL, vec![]).await?,
		"fetch_all_with_context" => tx.fetch_all_with_context(SQL, vec![], None).await?,
		"fetch_all_generated" => tx.fetch_all_generated(built, None).await?,
		"fetch_all_generated_with_context" => {
			tx.fetch_all_generated_with_context(SQL, Values::new(), None)
				.await?
		}
		"__fetch_all_generated" => {
			tx.__fetch_all_generated(SQL, Values::new(), postgres, None)
				.await?
		}
		"fetch_optional" => Vec::from_iter(tx.fetch_optional(SQL, vec![]).await?),
		"fetch_optional_with_context" => {
			Vec::from_iter(tx.fetch_optional_with_context(SQL, vec![], None).await?)
		}
		"fetch_optional_generated" => {
			Vec::from_iter(tx.fetch_optional_generated(built, None).await?)
		}
		other => unreachable!("unknown entry point {other}"),
	};
	Ok(rows.len() as u64)
}

fn bounded_transaction(
	inner: impl TransactionExecutor + 'static,
	limit: Duration,
) -> BoundedTransaction {
	BoundedTransaction {
		inner: Box::new(inner),
		deadline: Some(limit),
		unanswered: false,
		_permit: Admission {
			active: Arc::new(AtomicUsize::new(1)),
			_permit: None,
		},
		_held: crate::database::provider_io::Held::enter(),
	}
}

/// No entry point may bypass the deadline, and none may send another statement
/// on a connection whose server stopped answering.
#[rstest]
#[tokio::test(start_paused = true)]
async fn every_statement_ends_at_the_deadline_and_nothing_is_sent_after_it() {
	let limit = Duration::from_secs(1);
	for entry_point in ENTRY_POINTS {
		let mut tx = bounded_transaction(HangingTx, limit);
		let started = tokio::time::Instant::now();

		let unanswered = send(&mut tx, entry_point).await;
		let ended = started.elapsed();
		let next = send(&mut tx, entry_point).await;

		assert_eq!(ended, limit, "{entry_point}");
		assert_eq!(started.elapsed(), limit, "{entry_point} was sent again");
		for result in [unanswered, next] {
			let error = result.expect_err(entry_point);
			assert_eq!(
				error.database_error().unwrap().kind(),
				DatabaseErrorKind::Timeout,
				"{entry_point}"
			);
		}
	}
}

/// A CockroachDB that answers every statement with one row.
struct Distributed;

#[async_trait]
impl TransactionExecutor for Distributed {
	fn event_hooks(
		&self,
	) -> Option<std::sync::Arc<dyn reinhardt::db::backends::ConnectionEventHooks>> {
		None
	}
	fn is_cockroachdb(&self) -> bool {
		true
	}
	fn supports_pgvector_error_hints(&self) -> bool {
		true
	}
	async fn execute(&mut self, _: &str, _: Vec<QueryValue>) -> DriverResult<QueryResult> {
		Ok(QueryResult {
			rows_affected: 1,
			last_insert_id: None,
		})
	}
	async fn fetch_one(&mut self, _: &str, _: Vec<QueryValue>) -> DriverResult<Row> {
		Ok(Row::new())
	}
	async fn fetch_all(&mut self, _: &str, _: Vec<QueryValue>) -> DriverResult<Vec<Row>> {
		Ok(vec![Row::new()])
	}
	async fn fetch_optional(&mut self, _: &str, _: Vec<QueryValue>) -> DriverResult<Option<Row>> {
		Ok(Some(Row::new()))
	}
	async fn commit(self: Box<Self>) -> DriverResult<()> {
		Ok(())
	}
	async fn rollback(self: Box<Self>) -> DriverResult<()> {
		Ok(())
	}
}

/// Reinhardt writes its lock clauses for what the database says it can do, so the
/// limits must not hide that.
#[rstest]
#[tokio::test]
async fn the_limits_change_neither_an_answer_nor_what_the_database_can_do() {
	let mut tx = bounded_transaction(Distributed, Duration::from_secs(60));

	for entry_point in ENTRY_POINTS {
		assert_eq!(
			send(&mut tx, entry_point).await.unwrap(),
			1,
			"{entry_point}"
		);
	}

	assert!(tx.is_cockroachdb());
	assert!(tx.supports_pgvector_error_hints());
	assert_eq!(
		tx.row_lock_capabilities(),
		RowLockCapabilities::cockroachdb()
	);
}

/// ADR 0220: work beside a held transaction may use a free connection of the
/// shared Work pool, but never queues for one behind the transaction it is beside.
#[rstest]
#[tokio::test]
async fn work_beside_a_held_transaction_gets_a_free_connection_or_a_refusal(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let db = database.await;
	let driver = crate::database::runtime::connect(&db.url, 2)
		.await
		.unwrap()
		.into_postgres()
		.unwrap();
	let pool = Pool::new(driver, Some("work"), true);
	let held = pool.begin_elsewhere(&TEST_FIXTURE).await.unwrap();

	// Act
	let beside = pool
		.scoped_beside("test", &TEST_FIXTURE, async |_| Ok(7))
		.await;
	let last = pool.begin_elsewhere(&TEST_FIXTURE).await.unwrap();
	let refused = pool
		.scoped_beside("test", &TEST_FIXTURE, async |_| Ok(7))
		.await;

	// Assert
	assert_eq!(beside.unwrap(), 7);
	let error = refused.expect_err("both connections are held");
	assert!(error.has_database_code(POOL_BUSY_CODE), "{error:?}");
	assert!(error.is_transient_database(), "{error:?}");
	assert!(
		error.to_string().contains("work database pool is busy"),
		"{error}"
	);
	for tx in [held, last] {
		tx.rollback().await.unwrap();
	}
}
