//! Real PostgreSQL contract: independent native replicas cannot silently repin a lost journal.
use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};

#[rstest::rstest]
#[tokio::test]
async fn two_native_replicas_and_a_restart_retain_the_first_trusted_runner_instance(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let first_replica = database.pool().await;
	let second_replica = database.pool().await;
	let deployment =
		aidash_domain::nodes::DeploymentId::parse("aidash://allocation-journal-test").unwrap();
	let one = Uuid::new_v4();
	let two = Uuid::new_v4();
	// Each replica is a process of its own, so its root is on a task of its own.
	let pin = |replica: &crate::database::native::Pool, instance: Uuid| {
		let (replica, deployment) = (replica.clone(), deployment.clone());
		tokio::spawn(crate::database::test_root(async move |outside| {
			confirm(outside, &replica, &deployment, instance).await
		}))
	};
	let (first, second) = tokio::join!(pin(&first_replica, one), pin(&second_replica, two));
	let (first, second) = (first.unwrap(), second.unwrap());
	assert_ne!(
		first.is_ok(),
		second.is_ok(),
		"exactly one first pin wins CAS"
	);
	let (winner, rejected) = if first.is_ok() {
		(one, two)
	} else {
		(two, one)
	};
	drop(first_replica);
	drop(second_replica);
	let restarted = database.pool().await;
	let (result, statements) = crate::egress_tests::statements::recorded(
		crate::database::test_root(async |outside| {
			confirm(outside, &restarted, &deployment, winner).await
		}),
	)
	.await;
	result.unwrap();
	assert_eq!(
		statements
			.iter()
			.filter(|sql| sql.contains("runner_allocation_journals"))
			.count(),
		1,
		"each poll must check the persisted pin in a single statement"
	);
	assert!(matches!(
		crate::database::test_root(async |outside| confirm(
			outside,
			&restarted,
			&deployment,
			rejected
		)
		.await)
		.await,
		Err(Error::Internal(message)) if message.contains("allocation journal identity changed")
	));
	// A failure cannot mutate the first pin; it remains recoverable by restoring that journal.
	crate::database::test_root(async |outside| {
		confirm(outside, &restarted, &deployment, winner).await
	})
	.await
	.unwrap();
}
