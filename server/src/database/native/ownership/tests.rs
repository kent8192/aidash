use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::database::fixture::PoolFixture as _;
use crate::database::native;
use rstest::rstest;
use std::time::{Duration, Instant};
use uuid::Uuid;

#[rstest]
#[tokio::test]
async fn work_beside_a_held_transaction_is_an_explicit_protocol() {
	// Act
	let inside = beside("test", async { independent() }).await;
	let outside = independent();

	// Assert
	assert!(matches!(inside, Ok(true)));
	assert!(matches!(outside, Ok(false)));
}

/// #1847, ADR 0220: work beside a held transaction must not wait on a lock
/// that is released only when the held transaction ends. Without the limit,
/// the update below would wait for the holder forever.
#[rstest]
#[tokio::test]
async fn a_transaction_beside_a_held_one_refuses_its_locks(#[future] database: DatabaseFixture) {
	// Arrange
	let database = database.await;
	let pool = database.pool().await;
	let row = Uuid::now_v7();
	// The server role cannot create tables; the owner sets up the probe.
	for ddl in [
		"CREATE TABLE beside_probe (id uuid PRIMARY KEY)".to_owned(),
		"GRANT SELECT, UPDATE ON beside_probe TO PUBLIC".to_owned(),
		format!("INSERT INTO beside_probe (id) VALUES ('{row}')"),
	] {
		database
			.owner_connection
			.execute(ddl.as_str(), vec![])
			.await
			.unwrap();
	}
	let scope = TenancyScope::NoTenant;
	let mut held = pool.begin(&scope).await.unwrap();
	native::query("SELECT id FROM beside_probe WHERE id = $1 FOR UPDATE")
		.bind(row)
		.execute(&mut *held)
		.await
		.unwrap();

	// Act
	let started = Instant::now();
	let refused = beside("test", async {
		let mut tx = pool.begin(&scope).await?;
		let updated = native::query("UPDATE beside_probe SET id = id WHERE id = $1")
			.bind(row)
			.execute(&mut *tx)
			.await;
		tx.rollback().await?;
		updated
	})
	.await;
	let waited = started.elapsed();
	held.rollback().await.unwrap();

	// Assert
	let error = refused.unwrap_err();
	assert!(error.has_database_code("55P03"), "{error:?}");
	assert!(error.is_transient_database(), "{error:?}");
	assert!(
		waited < BESIDE_LOCK_LIMIT + Duration::from_secs(2),
		"{waited:?}"
	);
}
