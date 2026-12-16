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
	let mut raw = pool.connection.begin().await.unwrap();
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

#[rstest]
#[case::atomic(false)]
#[case::atomic_write(true)]
#[tokio::test]
async fn orm_commit_reports_the_first_swallowed_database_error(
	#[future] database: DatabaseFixture,
	#[case] write: bool,
) {
	let db = database.await;
	let pool = db.pool().await;
	let work = async |tx: &mut reinhardt::db::orm::AtomicTransaction| -> crate::Result<()> {
		let first = native::query(DEADLOCK).execute(&mut *tx).await.unwrap_err();
		assert!(first.has_database_code("40P01"));
		Ok(())
	};
	let result = if write {
		pool.atomic_write(&TEST_FIXTURE, work).await
	} else {
		pool.atomic(&TEST_FIXTURE, work).await
	};
	let error = result.expect_err("an aborted transaction cannot acknowledge a commit");
	assert!(error.has_database_code("40P01"), "{error:?}");
}

#[rstest]
#[tokio::test]
async fn erased_savepoint_rollback_invalidates_authority_locks(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let pool = db.pool().await;
	let mut owner = pool.begin(&TEST_FIXTURE).await.unwrap();
	let epoch = owner.lock_epoch();
	owner.savepoint("before_lock").await.unwrap();
	owner.distribution().take();
	let borrowed: &mut dyn TransactionExecutor = owner.as_mut();
	borrowed.rollback_to_savepoint("before_lock").await.unwrap();
	assert_ne!(epoch, owner.lock_epoch());
	assert!(!owner.distribution().held());
	owner.rollback().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn cancelled_statement_cannot_commit_a_prefix(#[future] database: DatabaseFixture) {
	use reinhardt::query::{
		Alias, Expr, ExprTrait, LockType, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	let db = database.await;
	db.tenant("locked").await;
	let pool = db.pool().await;
	let lock = Query::select()
		.column("name")
		.from("tenants")
		.and_where(Expr::col("name").eq("locked"))
		.lock(LockType::Update)
		.to_string(PostgresQueryBuilder);
	let mut blocker = pool.begin(&TEST_FIXTURE).await.unwrap();
	native::query(&lock).execute(&mut *blocker).await.unwrap();
	let mut owner = pool.begin(&TEST_FIXTURE).await.unwrap();
	let write = Query::update()
		.table(Alias::new("nodes"))
		.value("label", "uncommitted")
		.and_where(Expr::col("tenant").eq("locked"))
		.to_string(PostgresQueryBuilder);
	assert_eq!(
		native::query(&write)
			.execute(&mut *owner)
			.await
			.unwrap()
			.rows_affected(),
		1
	);
	{
		let mut waiting = Box::pin(native::query(&lock).execute(&mut *owner));
		assert!(futures_util::poll!(&mut waiting).is_pending());
	}
	blocker.rollback().await.unwrap();
	let result = owner.commit().await;
	let check = Query::select()
		.column("label")
		.from("nodes")
		.and_where(Expr::col("tenant").eq("locked"))
		.to_string(PostgresQueryBuilder);
	let label: String = native::query_scalar(&check)
		.scalar_one(pool.in_scope(&TEST_FIXTURE))
		.await
		.unwrap();
	assert_eq!(label, "Default");
	assert!(result.is_err(), "cancellation cannot acknowledge a commit");
}

#[rstest]
#[tokio::test]
#[allow(clippy::disallowed_methods)] // Exercise a bypass through a raw Reinhardt handle.
async fn borrowed_work_rejects_another_pool_before_checkout(#[future] database: DatabaseFixture) {
	let db = database.await;
	let pool = db.pool().await;
	let other = db.pool().await;
	pool.scoped(&TEST_FIXTURE, async |tx| {
		let error = other
			.begin_serializable(&TEST_FIXTURE)
			.await
			.err()
			.expect("nested checkout");
		assert!(error.has_database_code("nested_transaction"), "{error:?}");
		tx.savepoint("still_usable").await?;
		tx.release_savepoint("still_usable").await?;
		Ok(())
	})
	.await
	.unwrap();
	pool.atomic(&TEST_FIXTURE, async |_tx| {
		let error = other
			.connection()
			.begin()
			.await
			.err()
			.expect("raw checkout");
		assert_eq!(
			error.database_error().unwrap().code(),
			Some("nested_transaction")
		);
		Ok(())
	})
	.await
	.unwrap();
	other
		.begin(&TEST_FIXTURE)
		.await
		.unwrap()
		.commit()
		.await
		.unwrap();
}
