use super::{StreamExt, peer_responses};
use crate::database::fixture::PoolFixture as _;
use crate::{
	Error,
	apps::execution::test_database::{DatabaseFixture, database},
	database::provider_io::nested,
	store::Store,
};
use aidash_domain::{
	federation::route::Sender,
	nodes::{DeploymentId, NodeName},
	tenancy::TenantName,
};
use futures_util::poll;
use rstest::rstest;
use std::cell::Cell;
use tokio::sync::Semaphore;

/// Peers are asked together from one task, and a submission asks them while its
/// own transaction is open, so a route lookup must not open one beside another.
#[rstest]
#[tokio::test]
async fn route_lookups_of_concurrent_peer_requests_never_overlap_on_the_callers_task(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let tenancy = database.tenant("acme").await;
	let store = Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://discovery").unwrap(),
	)
	.await
	.unwrap();
	let runtime = database.federation(store);
	let sender = Sender {
		tenant: TenantName::new("acme").unwrap(),
		node: None,
		subject: Some("alice".into()),
	};
	let targets = (0..3)
		.map(|peer| NodeName::parse(&format!("absent-{peer}")).unwrap())
		.map(|node| runtime.config.deployment.node(node).to_string())
		.collect();

	let held = runtime.store.pool.begin(&tenancy).await.unwrap();
	let routes = peer_responses(targets, |node| {
		let (runtime, sender) = (&runtime, &sender);
		async move { runtime.route(sender, &node).await }
	})
	.collect::<Vec<_>>()
	.await;
	held.rollback().await.unwrap();

	assert_eq!(routes.len(), 3);
	assert!(
		routes
			.iter()
			.all(|route| matches!(route, Err(Error::Unauthorized)))
	);
	assert_eq!(nested(), 0);
}
