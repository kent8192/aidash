//! The running build owns its system declarations (ADR 0202).
use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::authorization::{Authorization, catalog, identity::Actor};
use crate::database::fixture::PoolFixture as _;
use crate::database::test_root;
use crate::egress_tests::statements::recorded;
use crate::store::Store;
use aidash_domain::registry::EntityRef;
use rstest::rstest;
use serde_json::json;

const DEPLOYMENT: &str = "aidash://system-declarations";

async fn stored(store: &Store, tenant: &TenantName, reference: &EntityRef) -> Entry {
	store
		.pool
		.atomic(&scope(tenant), async |tx| {
			let row = records::definition(tx, tenant, &reference.id, &reference.version).await?;
			Ok(serde_json::from_value(row.metadata.0)?)
		})
		.await
		.unwrap()
}

#[rstest]
#[tokio::test]
async fn startup_overwrites_differing_system_bytes_and_reads_serve_the_build(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	database.tenant("acme").await;
	let tenant = TenantName::new("acme").unwrap();
	let store = Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse(DEPLOYMENT).unwrap(),
	)
	.await
	.unwrap();
	let authorization = Authorization {
		pool: store.pool.clone(),
	};
	authorization
		.replace(
			"acme",
			0,
			serde_json::from_value(json!({
				"tenant":"acme", "subjects":{"reader":{"kind":"user"}},
				"policies":[{"id":"read","effect":"allow","subjects":{"any":true},
					"actions":["registry.read"],"resources":{"kinds":["*"]}}]
			}))
			.unwrap(),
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
	test_root(async |outside| registry.seed_system(outside).await)
		.await
		.unwrap();
	assert_eq!(stored(&store, &tenant, &reference).await, built);
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| {
			authorization
				.set_catalog(
					outside,
					"acme",
					&aidash_domain::nodes::NodeName::derived("acme"),
					&reference,
					0,
					true,
					"fixture",
				)
				.await
		},
	))
	.await
	.unwrap();
	let issued = test_root(async |outside| {
		authorization
			.issue_credential(outside, "acme", "reader", 3600, "fixture")
			.await
	})
	.await
	.unwrap();
	let Actor::Subject(reader) = crate::database::test_root(async |outside| {
		authorization.authenticate(outside, &issued.token).await
	})
	.await
	.unwrap() else {
		panic!("expected a Tenant subject");
	};
	let mut stale = built.clone();
	stale
		.description
		.insert("en".into(), "Another build".into());
	store
		.pool
		.atomic(&scope(&tenant), async |tx| {
			records::replace_definition(tx, &tenant, &stale).await
		})
		.await
		.unwrap();

	let read = store
		.pool
		.scoped(&scope(&tenant), async |tx| {
			let (result, statements) = recorded(bindings::system_definition(
				&mut **tx, DEPLOYMENT, &reference,
			))
			.await;
			assert_eq!(statements.len(), 1, "{statements:#?}");
			result
		})
		.await
		.unwrap();
	assert_eq!(read, built);
	let (single, listed) = crate::database::provider_io::run_owner(
		crate::database::provider_io::run_root(async |outside| {
			let single = catalog::get(outside, &store, &reader, &reference).await?;
			let listed = catalog::list(outside, &store, &reader, &Search::default()).await?;
			Ok::<_, crate::Error>((single, listed))
		}),
	)
	.await
	.unwrap();
	assert_eq!(single, built);
	let listed = listed
		.into_iter()
		.filter(|entry| entry.id == reference.id && entry.version == reference.version)
		.collect::<Vec<_>>();
	assert_eq!(listed, [single]);
	assert_eq!(stored(&store, &tenant, &reference).await, stale);

	test_root(async |outside| registry.seed_system(outside).await)
		.await
		.unwrap();
	assert_eq!(stored(&store, &tenant, &reference).await, built);

	// A registration in another Tenant cannot make this build's entry visible.
	let unseeded = database.tenant("unseeded").await;
	let missing = store
		.pool
		.scoped(&unseeded, async |tx| {
			bindings::system_definition(&mut **tx, DEPLOYMENT, &reference).await
		})
		.await;
	assert!(matches!(missing, Err(crate::Error::NotFound(_))));
}
