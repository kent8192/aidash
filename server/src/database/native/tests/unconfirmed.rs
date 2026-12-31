//! What a failed transaction says about its connection. A task may go on only when nothing
//! of the transaction can still hold a lock.
use super::*;
use crate::database::{
	fair_share::POOL_BUSY_CODE,
	fixture::PoolFixture as _,
	limits::{CONNECTIONS_EXHAUSTED_CODE, NOT_OPENED_CODE, UNCONFIRMED_ROLLBACK_CODE},
	test_database::{DatabaseFixture, database},
};
use reinhardt::core::exception::{DatabaseError, DatabaseErrorKind};
use std::time::Duration;

#[rstest]
#[case::rollback_without_an_answer(
	DatabaseErrorKind::Transaction,
	Some(UNCONFIRMED_ROLLBACK_CODE),
	true
)]
#[case::lost_connection(DatabaseErrorKind::Connection, None, true)]
#[case::lost_with_a_sqlstate(DatabaseErrorKind::Connection, Some("08006"), true)]
#[case::no_answer_in_time(DatabaseErrorKind::Timeout, None, true)]
#[case::pool_busy(DatabaseErrorKind::Timeout, Some(POOL_BUSY_CODE), false)]
#[case::postgresql_full(DatabaseErrorKind::Connection, Some(CONNECTIONS_EXHAUSTED_CODE), false)]
#[case::never_opened(DatabaseErrorKind::Connection, Some(NOT_OPENED_CODE), false)]
#[case::refused_statement(DatabaseErrorKind::Transaction, Some("23505"), false)]
fn only_a_failure_that_may_leave_a_transaction_open_is_unconfirmed(
	#[case] kind: DatabaseErrorKind,
	#[case] code: Option<&str>,
	#[case] unconfirmed: bool,
) {
	let error = DatabaseError::new(kind, "failed");
	let error: reinhardt::core::exception::Error = match code {
		Some(code) => error.with_code(code),
		None => error,
	}
	.into();
	assert_eq!(is_unconfirmed_disposal_framework(&error), unconfirmed);
	assert_eq!(is_unconfirmed_disposal(&Error::from(error)), unconfirmed);
}

/// The statement that enters the scope waits for a lock here and gets no answer in time. Its
/// rollback gets none either, so the caller must not take the transaction for closed.
#[rstest]
#[tokio::test]
#[allow(clippy::disallowed_methods)] // The owner's lock on the table is the fault.
async fn a_scope_that_could_not_be_entered_or_rolled_back_is_unconfirmed(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let db = database.await;
	let acme = db.workspace("acme").await;
	let pool = db.pool().await.with_deadline(Duration::from_secs(1));
	let mut holder = db.owner_connection.begin().await.unwrap();
	TransactionExecutor::execute(
		holder.as_mut(),
		"LOCK TABLE workspaces IN ACCESS EXCLUSIVE MODE",
		vec![],
	)
	.await
	.unwrap();

	// Act
	let failed = pool.begin(&acme).await.err();
	holder.rollback().await.unwrap();

	// Assert
	let failed = failed.expect("the scope cannot be entered while the table is locked");
	assert!(
		failed.has_database_code(UNCONFIRMED_ROLLBACK_CODE),
		"{failed}"
	);
	assert!(is_unconfirmed_disposal(&failed), "{failed}");
	assert!(failed.is_transient_database(), "{failed}");
	pool.close().await;
}
