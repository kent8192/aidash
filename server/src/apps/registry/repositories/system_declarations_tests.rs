//! The running build owns its system declarations (ADR 0200): startup
//! overwrites a stored row whose bytes differ, and reads serve this build's.
use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::store::Store;
use aidash_domain::registry::EntityRef;
use rstest::rstest;
use serde_json::{Value, json};

const DEPLOYMENT: &str = "aidash://system-declarations";

async fn stored(store: &Store, built: &Entry) -> Value {
	sqlx::query_scalar("SELECT metadata FROM registry WHERE tenant='acme' AND id=$1 AND version=$2")
		.bind(&built.id)
		.bind(&built.version)
		.fetch_one(store.pool.fixture_driver())
		.await
		.unwrap()
}

#[rstest]
#[tokio::test]
async fn startup_overwrites_differing_system_bytes_and_reads_serve_the_build(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let database = database.await;
	let store = Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse(DEPLOYMENT).unwrap(),
	)
	.await
	.unwrap();
	let driver = store.pool.fixture_driver().clone();
	let node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	sqlx::query("INSERT INTO tenants (name,personal,created_at,created_by_kind) VALUES ('acme',false,clock_timestamp(),'deployment_administrator')").execute(&driver).await.unwrap();
	sqlx::query(
		"INSERT INTO node_names (name,tenant,created_at) VALUES ($1,'acme',clock_timestamp())",
	)
	.bind(&node)
	.execute(&driver)
	.await
	.unwrap();
	sqlx::query("INSERT INTO nodes (name,tenant,label,is_default,created_at,created_by_kind) VALUES ($1,'acme','Default',true,clock_timestamp(),'deployment_administrator')").bind(&node).execute(&driver).await.unwrap();
	crate::authorization::Authorization {
		pool: store.pool.clone(),
	}
	.replace(
		"acme",
		0,
		serde_json::from_value(json!({"tenant":"acme","subjects":{"reader":{"kind":"user"}},"policies":[{"id":"everything","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}]})).unwrap(),
		"deployment_administrator",
	)
	.await
	.unwrap();
	let registry = Registry::new(store.pool.clone(), &store.deployment).unwrap();
	let built = aidash_application::registry::system::entries(&registry.validation(), DEPLOYMENT)
		.unwrap()
		.into_iter()
		.find(|entry| entry.id == "aidash.file_read")
		.unwrap();
	let reference = EntityRef {
		id: built.id.clone(),
		version: built.version.clone(),
	};
	registry.seed_system().await.unwrap();
	assert_eq!(
		stored(&store, &built).await,
		serde_json::to_value(&built).unwrap()
	);
	sqlx::query("UPDATE registry SET metadata=jsonb_set(metadata,'{description,en}','\"stale\"') WHERE tenant='acme' AND id=$1 AND version=$2")
		.bind(&built.id)
		.bind(&built.version)
		.execute(&driver)
		.await
		.unwrap();
	let tenant = TenantName::new("acme").unwrap();

	// Act: read while the stored bytes are stale
	let read = store
		.pool
		.scoped(&scope(&tenant), async |tx| {
			bindings::system_definition(&mut **tx, DEPLOYMENT, &reference).await
		})
		.await
		.unwrap();

	// Assert
	assert_eq!(read, built, "a read serves this build's declaration");
	assert_ne!(
		stored(&store, &built).await,
		serde_json::to_value(&built).unwrap(),
		"a read does not rewrite the row"
	);

	// Act
	registry.seed_system().await.unwrap();

	// Assert
	assert_eq!(
		stored(&store, &built).await,
		serde_json::to_value(&built).unwrap(),
		"startup overwrote the stale bytes"
	);
}
