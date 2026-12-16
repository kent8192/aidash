use super::Remembering;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::database::native;
use aidash_application::tenancy::TEST_FIXTURE;
use reinhardt::db::backends::TransactionExecutor;
use rstest::rstest;

const DEADLOCK: &str = "DO $$ BEGIN RAISE EXCEPTION USING ERRCODE = '40P01'; END $$";

/// A deadlock the caller swallowed must not turn into a terminal `25P02` on the
/// next statement: the later error is the deadlock, which a step retries.
#[rstest]
#[tokio::test]
async fn a_swallowed_deadlock_resurfaces_instead_of_aborted_transaction(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let database = database.await;
	let pool = database.pool().await;
	let mut tx = pool.begin(&TEST_FIXTURE).await.unwrap();

	// Act: the first error is dropped, as the harness dropped a run-start failure.
	let first = native::query(DEADLOCK).execute(&mut *tx).await.unwrap_err();
	let later = native::query("SELECT 1")
		.execute(&mut *tx)
		.await
		.unwrap_err();

	// Assert
	assert!(first.is_transient_database(), "{first:?}");
	assert!(later.has_database_code("40P01"), "{later:?}");
	assert!(later.is_transient_database(), "{later:?}");
	tx.rollback().await.unwrap();
}

/// What the server answers an aborted transaction stays terminal: `25P02` is not
/// transient (#1450), so a bare one must not be retried.
#[rstest]
#[tokio::test]
async fn aborted_transaction_without_a_remembered_error_is_not_transient(
	#[future] database: DatabaseFixture,
) {
	// Arrange: abort the transaction on the raw executor, behind the guard.
	let database = database.await;
	let pool = database.pool().await;
	use reinhardt::db::backends::{DatabaseBackend, PostgresBackend};
	let mut raw = PostgresBackend::new(pool.driver().clone())
		.begin()
		.await
		.unwrap();
	raw.execute("SELEC 1", vec![]).await.unwrap_err();
	let mut guarded = Remembering::new(raw);

	// Act
	let later = guarded.execute("SELECT 1", vec![]).await.unwrap_err();

	// Assert
	let later = crate::Error::Framework(later);
	assert!(later.has_database_code("25P02"), "{later:?}");
	assert!(!later.is_transient_database(), "{later:?}");
}

/// Rolling back to a savepoint, or any later success, ends the abort: the
/// transaction forgets the old error and reports the next one as itself.
#[rstest]
#[tokio::test]
async fn a_savepoint_rollback_forgets_the_remembered_error(#[future] database: DatabaseFixture) {
	// Arrange
	let database = database.await;
	let pool = database.pool().await;
	let mut tx = pool.begin(&TEST_FIXTURE).await.unwrap();
	tx.savepoint("step").await.unwrap();
	native::query(DEADLOCK).execute(&mut *tx).await.unwrap_err();

	// Act
	tx.rollback_to_savepoint("step").await.unwrap();
	native::query("SELECT 1")
		.execute(&mut *tx)
		.await
		.expect("the transaction is usable again");
	native::query("SELEC 1")
		.execute(&mut *tx)
		.await
		.unwrap_err();
	let later = native::query("SELECT 1")
		.execute(&mut *tx)
		.await
		.unwrap_err();

	// Assert: the syntax error is reported, not the earlier deadlock.
	assert!(later.has_database_code("42601"), "{later:?}");
	assert!(!later.is_transient_database(), "{later:?}");
	tx.rollback().await.unwrap();
}

/// PostgreSQL turns `COMMIT` of an aborted transaction into a silent rollback; a
/// swallowed error must instead fail the commit with its own (retryable) cause.
#[rstest]
#[tokio::test]
async fn committing_an_aborted_transaction_fails_with_the_remembered_error(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let database = database.await;
	let pool = database.pool().await;
	let mut tx = pool.begin(&TEST_FIXTURE).await.unwrap();
	native::query(DEADLOCK).execute(&mut *tx).await.unwrap_err();

	// Act
	let committed = tx.commit().await.unwrap_err();

	// Assert
	assert!(committed.has_database_code("40P01"), "{committed:?}");
	assert!(committed.is_transient_database(), "{committed:?}");
}
