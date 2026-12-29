//! #1847: a sender admits an input on the Run's inbox head, not on the Run
//! row the worker writes at every step. A response check still sees every
//! input a sender admitted before it.
use super::Store;
use super::targeted_leases::run_fixtures::run;
use crate::apps::execution::models::{Run as Record, RunInput, RunLease};
use crate::apps::execution::tests::native_database::{DatabaseFixture, database};
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::fixture::PoolFixture as _;
use chrono::{Duration, Utc};
use reinhardt::db::backends::TransactionExecutor;
use reinhardt::db::orm::Model;
use rstest::rstest;
use std::time::Duration as Wait;
use uuid::Uuid;

/// A node other than the Run's home, so admission publishes no Message.
const SENDER_NODE: &str = "aidash://inbox-race-sender";

struct Inbox {
	store: Store,
	run: Uuid,
	worker: Uuid,
	_database: DatabaseFixture,
}

impl Inbox {
	/// A Run that `worker` holds with a live lease.
	async fn new(database: DatabaseFixture, run: Record) -> Self {
		database.tenant("acme").await;
		let store = Store::from_pool(
			database.connection.clone().into_postgres().unwrap(),
			aidash_domain::nodes::DeploymentId::parse("aidash://inbox-race-test").unwrap(),
		)
		.await
		.unwrap();
		let worker = Uuid::new_v4();
		let record = Record {
			lease_owner: Some(worker),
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
					owner: worker,
					until: Utc::now() + Duration::seconds(60),
				},
			)
			.await
			.unwrap();
		Self {
			store,
			run: record.id,
			worker,
			_database: database,
		}
	}

	async fn begin(&self) -> Box<dyn TransactionExecutor> {
		self.store
			.pool
			.begin(&TEST_FIXTURE)
			.await
			.unwrap()
			.into_executor()
			.await
			.unwrap()
	}

	async fn admit(&self, tx: &mut dyn TransactionExecutor, key: &str) {
		RunInput::admit(tx, SENDER_NODE, self.run, "alice", "hello", key, usize::MAX)
			.await
			.unwrap();
	}

	async fn backend(tx: &mut dyn TransactionExecutor) -> i32 {
		tx.fetch_one("SELECT pg_backend_pid() AS pid", vec![])
			.await
			.unwrap()
			.get::<i32>("pid")
			.unwrap()
	}

	/// Returns once another session waits on a lock that `holder` holds.
	async fn blocked(&self, holder: i32) {
		let deadline = std::time::Instant::now() + Wait::from_secs(20);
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
				"the response check never waited on the inbox head"
			);
			tokio::time::sleep(Wait::from_millis(20)).await;
		}
	}

	async fn inputs(&self) -> i64 {
		sqlx::query_scalar("SELECT count(*) FROM run_inputs WHERE run_id = $1")
			.bind(self.run)
			.fetch_one(self.store.pool.fixture_driver())
			.await
			.unwrap()
	}
}

#[rstest]
#[tokio::test]
async fn an_admission_does_not_wait_for_the_workers_open_run_write(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	// Arrange: the worker is writing its Run row and has not committed.
	let inbox = Inbox::new(database.await, run).await;
	use reinhardt::query::ExprTrait as _;
	let mut worker = inbox.begin().await;
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *worker,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			inbox.run,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value_expr(
					reinhardt::query::Alias::new("updated_at"),
					reinhardt::query::Expr::current_timestamp(),
				)
				.and_where(
					reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(inbox.run)),
				);
		},
	)
	.await
	.unwrap();

	// Act: a sender admits an input meanwhile.
	let mut sender = inbox.begin().await;
	tokio::time::timeout(Wait::from_secs(5), inbox.admit(sender.as_mut(), "first"))
		.await
		.expect("admission waited for the worker's Run row");
	sender.commit().await.unwrap();
	worker.commit().await.unwrap();

	// Assert
	assert_eq!(inbox.inputs().await, 1);
}

#[rstest]
#[tokio::test]
async fn a_response_check_waits_for_an_open_admission_and_sees_its_input(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	// Arrange: a sender has admitted an input and has not committed.
	let inbox = Inbox::new(database.await, run).await;
	let mut sender = inbox.begin().await;
	inbox.admit(sender.as_mut(), "late").await;
	let holder = Inbox::backend(sender.as_mut()).await;

	// Act: the worker checks its response, built before that input.
	let store = inbox.store.clone();
	let (run, worker) = (inbox.run, inbox.worker);
	let check = tokio::spawn(async move {
		let mut tx = store
			.pool
			.begin(&TEST_FIXTURE)
			.await
			.unwrap()
			.into_executor()
			.await
			.unwrap();
		let result = Record::ensure_response_current(tx.as_mut(), run, worker, 0).await;
		tx.rollback().await.unwrap();
		result
	});
	inbox.blocked(holder).await;
	sender.commit().await.unwrap();

	// Assert: the response is stale once the sender commits.
	let result = check.await.unwrap();
	assert!(
		matches!(result, Err(crate::Error::StaleInference)),
		"{result:?}"
	);
}
