//! #1847: a claim and a renewal of the same Run meet on its lease row, never
//! on the Run row. Whichever commits first keeps the Run; the other changes
//! nothing once it sees the winner's row.
use super::Store;
use super::targeted_leases::run_fixtures::run;
use crate::apps::execution::models::{Run as Record, RunLease};
use crate::apps::execution::tests::native_database::{DatabaseFixture, database};
use crate::database::fixture::PoolFixture as _;
use aidash_application::tenancy::TEST_FIXTURE;
use chrono::{DateTime, Duration, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::Model;
use rstest::rstest;
use uuid::Uuid;

struct Race {
	store: Store,
	run: Uuid,
	/// The worker whose lease expired before either side started.
	holder: Uuid,
	_database: DatabaseFixture,
}

impl Race {
	async fn new(database: DatabaseFixture, run: Record) -> Self {
		database.tenant("acme").await;
		let store = Store::from_pool(
			database.connection.clone().into_postgres().unwrap(),
			aidash_domain::nodes::DeploymentId::parse("aidash://lease-race-test").unwrap(),
		)
		.await
		.unwrap();
		let holder = Uuid::new_v4();
		let record = Record {
			lease_owner: Some(holder),
			..run
		};
		let mut db = database.lease.handle();
		Record::objects()
			.create_with_conn(&mut db, &record)
			.await
			.unwrap();
		RunLease::objects()
			.create_with_conn(
				&mut db,
				&RunLease {
					run_id: record.id,
					tenant: record.tenant.clone(),
					owner: holder,
					until: Utc::now() - Duration::seconds(1),
				},
			)
			.await
			.unwrap();
		Self {
			store,
			run: record.id,
			holder,
			_database: database,
		}
	}

	async fn claim(store: Store, run: Uuid, worker: Uuid) -> Option<Uuid> {
		let mut tx = store
			.pool
			.begin(&TEST_FIXTURE)
			.await
			.unwrap()
			.into_executor()
			.await
			.unwrap();
		let claimed = Store::lease_run_in(
			tx.as_mut(),
			worker,
			30,
			Some(run),
			store.deployment.as_str(),
			&mut None,
			false,
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		claimed.map(|claimed| claimed.id)
	}

	/// The server process that runs `tx`.
	async fn backend(tx: &mut dyn TransactionExecutor) -> i32 {
		tx.fetch_one("SELECT pg_backend_pid() AS pid", vec![])
			.await
			.unwrap()
			.get::<i32>("pid")
			.unwrap()
	}

	/// Returns once another session waits on a lock that `holder` holds, so
	/// the second side really queues behind the open first side.
	async fn blocked(&self, holder: i32) {
		let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
		loop {
			let waiting: i64 = sqlx::query_scalar(
				"SELECT count(*) FROM pg_stat_activity WHERE $1 = ANY(pg_blocking_pids(pid))",
			)
			.bind(holder)
			.fetch_one(self.store.pool.fixture_driver())
			.await
			.unwrap();
			if waiting > 0 {
				return;
			}
			assert!(
				std::time::Instant::now() < deadline,
				"the second side never waited on the lease row"
			);
			tokio::time::sleep(std::time::Duration::from_millis(20)).await;
		}
	}

	/// The Run row's owner and the lease row's owner and clock.
	async fn owners(&self) -> (Option<Uuid>, Option<(Uuid, DateTime<Utc>)>) {
		let run: Option<Uuid> =
			sqlx::query_scalar("SELECT lease_owner FROM task_executions WHERE id = $1")
				.bind(self.run)
				.fetch_one(self.store.pool.fixture_driver())
				.await
				.unwrap();
		let lease: Option<(Uuid, DateTime<Utc>)> =
			sqlx::query_as("SELECT owner, until FROM run_leases WHERE run_id = $1")
				.bind(self.run)
				.fetch_optional(self.store.pool.fixture_driver())
				.await
				.unwrap();
		(run, lease)
	}
}

#[rstest]
#[tokio::test]
async fn a_renewal_that_commits_first_keeps_the_run_from_a_waiting_claim(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	// Arrange: the holder renews its expired lease and has not committed.
	let race = Race::new(database.await, run).await;
	let mut renewal = race
		.store
		.pool
		.begin(&TEST_FIXTURE)
		.await
		.unwrap()
		.into_executor()
		.await
		.unwrap();
	assert!(
		RunLease::renew(renewal.as_mut(), race.run, race.holder, 30)
			.await
			.unwrap()
	);

	let holder = Race::backend(renewal.as_mut()).await;

	// Act: a claim that read the lease as expired waits for the renewal.
	let claimer = Uuid::new_v4();
	let claim = tokio::spawn(Race::claim(race.store.clone(), race.run, claimer));
	race.blocked(holder).await;
	renewal.commit().await.unwrap();
	let claimed = claim.await.unwrap();

	// Assert: the claim takes nothing and writes nothing.
	assert_eq!(claimed, None);
	let (owner, lease) = race.owners().await;
	assert_eq!(owner, Some(race.holder));
	let (lease_owner, until) = lease.unwrap();
	assert_eq!(lease_owner, race.holder);
	assert!(until > Utc::now());
}

#[rstest]
#[tokio::test]
async fn a_claim_that_commits_first_refuses_the_old_holders_waiting_renewal(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	// Arrange: another worker claims the expired Run and has not committed.
	let race = Race::new(database.await, run).await;
	let claimer = Uuid::new_v4();
	let mut claim = race
		.store
		.pool
		.begin(&TEST_FIXTURE)
		.await
		.unwrap()
		.into_executor()
		.await
		.unwrap();
	let claimed = Store::lease_run_in(
		claim.as_mut(),
		claimer,
		30,
		Some(race.run),
		race.store.deployment.as_str(),
		&mut None,
		false,
	)
	.await
	.unwrap();
	assert_eq!(claimed.map(|claimed| claimed.id), Some(race.run));
	let claimant = Race::backend(claim.as_mut()).await;

	// Act: the old holder comes back and renews while the claim is open.
	let store = race.store.clone();
	let (run, holder) = (race.run, race.holder);
	let renewal =
		tokio::spawn(async move { store.renew_lease(&TEST_FIXTURE, run, holder, 30).await });
	race.blocked(claimant).await;
	claim.commit().await.unwrap();
	let renewed = renewal.await.unwrap().unwrap();

	// Assert: the renewal sees the claimer's row and extends nothing.
	assert!(!renewed);
	let (owner, lease) = race.owners().await;
	assert_eq!(owner, Some(claimer));
	assert_eq!(lease.unwrap().0, claimer);
}
