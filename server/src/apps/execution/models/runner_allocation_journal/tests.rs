//! Real PostgreSQL contract: Active-Standby Runner failover updates the
//! recorded Deployment runner instance without blocking receipt delivery (ADR 0268).
use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};

#[rstest::rstest]
#[tokio::test]
async fn runner_failover_updates_the_recorded_instance_across_replicas(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let first_replica = database.pool().await;
	let second_replica = database.pool().await;
	let deployment =
		aidash_domain::nodes::DeploymentId::parse("aidash://allocation-journal-test").unwrap();
	let one = Uuid::new_v4();
	let two = Uuid::new_v4();
	let (first, second) = tokio::join!(
		confirm(&first_replica, &deployment, one),
		confirm(&second_replica, &deployment, two),
	);
	assert!(first.is_ok(), "first replica records runner instance");
	assert!(second.is_ok(), "second replica records runner instance");
	drop(first_replica);
	drop(second_replica);
	let restarted = database.pool().await;
	confirm(&restarted, &deployment, two).await.unwrap();
	let replacement = Uuid::new_v4();
	confirm(&restarted, &deployment, replacement).await.unwrap();
	let stored: Uuid = sqlx::query_scalar(
		"SELECT runner_instance FROM runner_allocation_journals WHERE deployment = $1",
	)
	.bind(deployment.as_str())
	.fetch_one(database.pool().await.fixture_driver())
	.await
	.unwrap();
	assert_eq!(stored, replacement);
}
