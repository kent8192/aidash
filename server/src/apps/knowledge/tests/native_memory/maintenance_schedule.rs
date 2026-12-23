//! #1450: Built-in Memory maintenance holds a Thread and must not wait for the bank's
//! settings row, which a Run start holds before it reads the Thread.
use super::fixture::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::apps::knowledge::repositories::{access::Lease, bank_settings};
use crate::apps::knowledge::services::native_memory as memory;
use crate::database::native;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_domain::memory::Bounds;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use rstest::rstest;
use uuid::Uuid;

async fn next_maintenance(
	store: &crate::store::Store,
	bank: Uuid,
) -> chrono::DateTime<chrono::Utc> {
	native::query_scalar(
		&Query::select()
			.column(Alias::new("next_maintenance"))
			.from(Alias::new("memory_bank_settings"))
			.and_where(Expr::col("bank_id").eq(Expr::value(bank)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap()
}

#[rstest]
#[tokio::test]
async fn maintenance_leaves_its_due_time_when_the_settings_row_is_locked(
	#[future] database: DatabaseFixture,
	bounds: Bounds,
) {
	// Arrange
	let database = database.await;
	let (store, _, thread) = setup(&database, bounds).await;
	let actor = administrator(&store).await;
	let participant =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			memory::create_participant(
				outside,
				&store,
				&actor,
				thread,
				memory::CreateParticipant {
					agent: reference("a"),
				},
			)
			.await
		}))
		.await
		.unwrap();
	let bank: Uuid = native::query_scalar(
		&Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("memory_banks"))
			.and_where(
				Expr::col("participant_id").eq(Expr::value(participant.bank.participant.unwrap())),
			)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(store.pool.in_scope(&TEST_FIXTURE))
	.await
	.unwrap();
	let before = next_maintenance(&store, bank).await;
	let at = before + chrono::Duration::days(1);
	// A Run start's recheck holds the row for share until its transaction ends.
	let mut reader = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let mut lock_query = Query::select();
	lock_query
		.column(Alias::new("bank_id"))
		.from(Alias::new("memory_bank_settings"))
		.and_where(Expr::col("bank_id").eq(Expr::value(bank)));
	aidash_server::database::lock_order::query_all(
		reader.as_mut(),
		aidash_server::database::lock_order::LockResource::MemoryBankSettings,
		vec![aidash_server::database::lock_order::LockKey::Uuid(bank)],
		aidash_server::database::lock_order::LockMode::Share,
		None,
		lock_query,
		None,
		None,
	)
	.await
	.unwrap();
	// Act: a waiting writer would never return while the reader is open.
	let locked =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			Lease::scoped_within(outside, &store, &TEST_FIXTURE, async |lease| {
				tokio::time::timeout(
					std::time::Duration::from_secs(5),
					bank_settings::schedule_maintenance(lease, bank, at),
				)
				.await
				.expect("maintenance must not wait for the settings row")
			})
			.await
		}))
		.await
		.unwrap();

	// Assert
	assert!(!locked);
	assert_eq!(next_maintenance(&store, bank).await, before);

	// Act: once the row is free, the time is written.
	reader.rollback().await.unwrap();
	let written =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			Lease::scoped_within(outside, &store, &TEST_FIXTURE, async |lease| {
				bank_settings::schedule_maintenance(lease, bank, at).await
			})
			.await
		}))
		.await
		.unwrap();

	// Assert
	assert!(written);
	assert_eq!(next_maintenance(&store, bank).await, at);
}
