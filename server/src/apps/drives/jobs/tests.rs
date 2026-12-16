//! Real queue rows and independent PostgreSQL transactions. A removed Run
//! makes an unintended attempt observable without contacting a Runner.
use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, DatabaseFuture, database};
use std::time::Duration;

const TENANT: &str = "acme";

async fn worker(database: &DatabaseFixture) -> Store {
	Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		"aidash://drive-jobs".parse().unwrap(),
	)
	.await
	.unwrap()
}

async fn enqueue(database: &DatabaseFixture) -> Job {
	database.tenant(TENANT).await;
	let mut tx = database.begin_fixture().await;
	let node = NodeName::derived(TENANT);
	let drive = db::by_node(tx.as_mut(), TENANT, &node, false)
		.await
		.unwrap();
	let id = Uuid::new_v4();
	db::insert(
		tx.as_mut(),
		"drive_jobs",
		[
			"id",
			"tenant",
			"drive_id",
			"run_id",
			"task_id",
			"author",
			"plan",
			"state",
			"created_at",
		],
		[
			id.into(),
			TENANT.into(),
			drive.id.into(),
			Uuid::new_v4().into(),
			Uuid::new_v4().into(),
			"alice".into(),
			json!({"node":node,"base":"new","changes":[],"files":[],"requester":"alice"}).into(),
			"pending".into(),
			chrono::Utc::now().into(),
		],
	)
	.await
	.unwrap();
	let job = load(tx.as_mut(), TENANT, id).await.unwrap().unwrap();
	tx.commit().await.unwrap();
	job
}

async fn saved(database: &DatabaseFixture, id: Uuid) -> Job {
	let mut tx = database.begin_fixture().await;
	let job = load(tx.as_mut(), TENANT, id).await.unwrap().unwrap();
	tx.commit().await.unwrap();
	job
}

#[rstest::rstest]
#[tokio::test]
async fn drive_job_releases_its_claim_connection_before_reading_the_run(database: DatabaseFuture) {
	let database = database.await;
	let mut store = worker(&database).await;
	let id = enqueue(&database).await.id;
	// Make a second checkout impossible. The owner can still read the Run
	// and persist its absence if each local change releases its connection.
	store.pool = crate::database::runtime::connect(&database.url, 1)
		.await
		.unwrap()
		.into_postgres()
		.unwrap()
		.into();
	store.control_pool = store.pool.clone();
	tokio::time::timeout(Duration::from_secs(5), tick(&store))
		.await
		.expect("Drive job waited for its own connection")
		.unwrap();
	let job = saved(&database, id).await;
	assert_eq!(job.state, "failed");
	let result: Value = serde_json::from_str(&job.result.unwrap()).unwrap();
	assert_eq!(result["job_id"], json!(id));
	assert_eq!(result["error_code"], "not_found");
}

#[rstest::rstest]
#[tokio::test]
async fn drive_job_rechecks_due_time_after_another_worker_defers(database: DatabaseFuture) {
	let database = database.await;
	let store = worker(&database).await;
	let candidate = enqueue(&database).await;
	let id = candidate.id;
	let mut tx = database.begin_fixture().await;
	db::defer(tx.as_mut(), "drive_jobs", TENANT, id, 0)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	let outcome = process(&store, candidate).await;
	assert!(
		matches!(outcome, Ok(None)),
		"stale scan ran the job: {outcome:?}"
	);
	let job = saved(&database, id).await;
	assert_eq!(job.state, "pending");
	assert!(job.result.is_none());
	assert_eq!(job.attempts, 1);
}
