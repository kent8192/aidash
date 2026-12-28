//! The statement limit, through real PostgreSQL errors (#728).
use super::{DatabaseFixture, database};
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::{limits::execute_unlimited, native};
use reinhardt::db::backends::TransactionExecutor;
use rstest::rstest;

const SCOPE: TenancyScope = TenancyScope::Deployment(DeploymentScopeReason::SemanticMaintenance);
const SLEEP: &str = "SELECT pg_sleep(0.5)";

fn limited(url: &str) -> native::Pool {
	let options: sqlx::postgres::PgConnectOptions = url.parse().unwrap();
	sqlx::postgres::PgPoolOptions::new()
		.max_connections(2)
		.connect_lazy_with(options.options([("statement_timeout", "100ms")]))
		.into()
}

#[rstest]
#[tokio::test]
async fn a_statement_past_the_limit_is_a_temporary_database_error(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let database = database.await;
	let pool = limited(&database.url);
	let mut tx = pool.begin(&SCOPE).await.unwrap();
	// Act
	let error = aidash_server::Error::from(tx.execute(SLEEP, vec![]).await.unwrap_err());
	// Assert
	let application = aidash_application::Error::from(error);
	assert!(
		matches!(application, aidash_application::Error::TemporaryDatabase(_)),
		"{application}"
	);
	assert_eq!(
		aidash_server::Error::from(application)
			.http_response()
			.status
			.as_u16(),
		503
	);
}

#[rstest]
#[tokio::test]
async fn an_exempt_statement_runs_past_the_limit_and_the_limit_returns_after_it(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let database = database.await;
	let pool = limited(&database.url);
	let mut tx = pool.begin(&SCOPE).await.unwrap();
	let executor: &mut dyn TransactionExecutor = &mut *tx;
	// Act
	let exempt = execute_unlimited(&mut *executor, SLEEP, vec![]).await;
	let after = executor.execute(SLEEP, vec![]).await;
	// Assert
	exempt.unwrap();
	assert!(after.is_err());
}

#[rstest]
#[tokio::test]
async fn the_limit_survives_a_connection_being_returned_to_the_pool(
	#[future] database: DatabaseFixture,
) {
	// Arrange: `after_release` runs RESET ALL on the server's pools.
	let database = database.await;
	let options: sqlx::postgres::PgConnectOptions = database.url.parse().unwrap();
	let pool = sqlx::postgres::PgPoolOptions::new()
		.max_connections(1)
		.after_release(|connection, _| {
			Box::pin(async move {
				use sqlx::Executor as _;
				connection.execute("RESET ALL").await?;
				Ok(true)
			})
		})
		.connect_lazy_with(options.options([("statement_timeout", "100ms")]));
	sqlx::query("SELECT 1").execute(&pool).await.unwrap();
	// Act
	let result = sqlx::query(SLEEP).execute(&pool).await;
	// Assert
	assert_eq!(
		result
			.unwrap_err()
			.as_database_error()
			.unwrap()
			.code()
			.unwrap(),
		"57014"
	);
}

/// ADR 0152/0153: a pool acquisition timeout identifies the exhausted
/// resource and tells the caller to retry. Releasing it restores service.
#[rstest]
#[tokio::test]
async fn exhausted_pool_returns_a_retryable_refusal_until_release(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let driver = sqlx::postgres::PgPoolOptions::new()
		.max_connections(1)
		.acquire_timeout(std::time::Duration::from_secs(1))
		.connect(&database.url)
		.await
		.unwrap();
	let pool = native::Pool::from(driver);
	let hold = pool.begin(&SCOPE).await.unwrap();
	let error = pool.begin(&SCOPE).await.err().expect("only slot is held");
	let response = error.http_response();
	assert_eq!(response.status.as_u16(), 503);
	assert_eq!(response.headers["retry-after"], "1");
	let body: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
	assert_eq!(body["code"], "database_pool_busy");
	assert!(
		body["error"]
			.as_str()
			.unwrap()
			.contains("unnamed database pool is busy (1 connections)")
	);
	hold.rollback().await.unwrap();
	let mut recovered = pool.begin(&SCOPE).await.unwrap();
	let row = recovered
		.fetch_one("SELECT 1::integer AS alive", vec![])
		.await
		.unwrap();
	assert_eq!(row.get::<i32>("alive").unwrap(), 1);
	recovered.commit().await.unwrap();
}

/// An unanswered statement invalidates the rest of that transaction (ADR 0113).
#[rstest]
#[tokio::test]
async fn unanswered_statement_prevents_reuse_and_commit(#[future] database: DatabaseFixture) {
	let database = database.await;
	let pool = limited(&database.url);
	let mut blocker = pool.begin(&SCOPE).await.unwrap();
	let lock = 1127_i64;
	aidash_server::database::lock_order::advisory_xact(
		&mut *blocker,
		aidash_server::database::lock_order::LockResource::AdvisoryMigration,
		aidash_server::database::lock_order::LockKey::Int(lock),
		vec![reinhardt::query::Expr::value(lock).into()],
	)
	.await
	.unwrap();
	let mut tx = pool.begin(&SCOPE).await.unwrap();
	// Keep the statement pending at PostgreSQL while advancing the client clock.
	tx.execute("SET LOCAL statement_timeout = 0", vec![])
		.await
		.unwrap();
	tokio::time::pause();
	let unanswered = {
		let mut waiting = Box::pin(aidash_server::database::lock_order::advisory_xact(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::AdvisoryMigration,
			aidash_server::database::lock_order::LockKey::Int(lock),
			vec![reinhardt::query::Expr::value(lock).into()],
		));
		assert!(futures_util::poll!(&mut waiting).is_pending());
		tokio::time::advance(std::time::Duration::from_secs(31)).await;
		waiting.await.unwrap_err()
	};
	tokio::time::resume();
	assert!(
		unanswered
			.to_string()
			.contains("did not answer before the statement deadline")
	);
	blocker.rollback().await.unwrap();
	let retry = tx.fetch_one("SELECT 1", vec![]).await.unwrap_err();
	assert!(
		retry
			.to_string()
			.contains("did not answer before the statement deadline")
	);
	let refused = tx.commit().await.unwrap_err().http_response();
	assert_eq!(refused.status.as_u16(), 503);
	assert_eq!(refused.headers["retry-after"], "1");
}
