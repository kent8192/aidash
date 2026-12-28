//! Shared native-memory fixture; integration and repository tests use the same ownership.
use super::DatabaseFixture;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_domain::registry::EntityRef;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use aidash_server::{
	apps::{execution::serializers::cache_salt::CacheSaltSettings, identity::models::Tenant},
	registry::{Entry, Registry},
	store::Store,
};
use reinhardt::db::orm::Model;
use serde_json::json;
use uuid::Uuid;

use crate::tenant_roots;

pub(crate) fn reference(id: &str) -> EntityRef {
	EntityRef {
		id: id.into(),
		version: "1.0.0".into(),
	}
}

pub(crate) fn agent(id: &str) -> Entry {
	entry(
		"agent",
		id,
		json!({
			"model": reference("m"),
			"instructions": "Use current evidence",
			"bindings": [],
			"remove_default": ["file_search", "file_read"]
		}),
	)
}

fn entry(kind: &str, id: &str, config: serde_json::Value) -> Entry {
	serde_json::from_value(json!({"id":id,"version":"1.0.0","kind":kind,"name":{"en":id,"ja":id},"description":{"en":"fixture"},
		"capabilities":[],"languages":["en","ja"],"config":config})).unwrap()
}

pub(crate) async fn register(registry: &Registry, entry: Entry) {
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	test_root(async |outside| registry.register(outside, &tenant, entry).await)
		.await
		.unwrap();
}

pub(crate) async fn setup_endpoint(
	database: &DatabaseFixture,
	endpoint: &str,
	thread_owner: &str,
) -> (Store, Registry, Uuid) {
	let cache_salt = CacheSaltSettings {
		keys: Vec::new(),
		current: None,
	}
	.node_keys("native-memory-fixture")
	.unwrap();
	let store = Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://native-memory").unwrap(),
	)
	.await
	.unwrap()
	.with_cache_salt(cache_salt);
	let store = aidash_server::semantic::services::memory_recovery::initialize(
		&store,
		database.recovery_directory.path().to_owned(),
	)
	.await
	.unwrap();
	// The model and embedding fixture is a Keyless endpoint on loopback (ADR 0036).
	store.keyless.permit_origin_of(endpoint).unwrap();
	// Every row of a Tenant references its root record (ADR 0050).
	let tenant = Tenant::build()
		.conductor_model(None)
		.goal_judge_model(None)
		.judgment_settings(None)
		.name("acme".to_owned())
		.label(Some("acme".to_owned()))
		.personal(false)
		.created_at(chrono::Utc::now())
		.created_by_kind("deployment_administrator".to_owned())
		.credential_max_seconds(None)
		.default_time_zone(None)
		.finish();
	store
		.pool
		.atomic(&TEST_FIXTURE, async |tx| {
			Tenant::objects().create_with_conn(tx, &tenant).await?;
			Ok(())
		})
		.await
		.unwrap();
	tenant_roots::default_node_in(store.pool.fixture_driver(), "acme").await;
	let registry = Registry::new(store.pool.clone(), &store.deployment).unwrap();
	aidash_server::database::test_root(async |outside| {
		registry
			.seed(
				outside,
				&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
			)
			.await
	})
	.await
	.unwrap();
	test_root(async |outside| registry.seed_system(outside).await)
		.await
		.unwrap();
	// Leave room for the recall envelope and the default tools.
	for definition in [
		entry(
			"model",
			"m",
			json!({"provider":"openai_compatible","model_id":"fixture","endpoint":endpoint,"context_window":65_536_u32,"provider_max_output_tokens":8192,"reasoning_effort":"high","modalities":["text"],"cost":{}}),
		),
		entry(
			"embedding",
			"e",
			json!({"provider":"openai_compatible","endpoint":endpoint,"model":"fixture","model_version":"1.0.0","dimensions":3}),
		),
		agent("a"),
	] {
		register(&registry, definition).await;
	}
	let mut bundle: aidash_domain::policy::PolicyBundle =
		serde_json::from_value(json!({"tenant":"acme","subjects":{"alice":{"kind":"user"}},"policies":[{"id":"fixture","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}]})).unwrap();
	// Like `tenants::create`, the first policy holds all built-in Agent subjects,
	// so a later `seed_system` leaves the revision alone.
	aidash_application::registry::system::install_subjects(
		&mut bundle,
		&store
			.deployment
			.node(aidash_domain::nodes::NodeName::derived("acme")),
	);
	// Written through the Authorization service so the revision history and the
	// decision log's revision reference exist, as for a real Tenant.
	aidash_server::authorization::Authorization {
		pool: store.pool.clone(),
	}
	.replace("acme", 0, bundle, "fixture")
	.await
	.unwrap();
	let thread = store
		.create_thread(
			&aidash_application::tenancy::TenancyScope::tenant("acme").unwrap(),
			thread_owner,
			"Memory",
		)
		.await
		.unwrap();
	let administrator = administrator(&store).await;
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| aidash_server::semantic::service::configure(outside,
		&store,
		&administrator,
		thread.id,
		aidash_server::semantic::ConfigureIndex {
			expected_revision: 0,
			spec: aidash_server::semantic::IndexSpec {
				embedding: serde_json::from_value(json!({"provider":"openai_compatible","endpoint":endpoint,"model":"fixture","model_version":"1.0.0","dimensions":3})).unwrap(),
				vector: aidash_domain::semantic::VectorConfig { provider: "postgres".into(), endpoint: "local".into(), credential_env: None },
				enabled: true, auto_context: false, max_sources: 64, max_results: 4,
				max_result_tokens: 8192, max_input_bytes: 16384, max_image_bytes: 8 * 1024 * 1024, max_images: 256,
			},
		},
	).await)).await.unwrap();
	(store, registry, thread.id)
}
/// The Tenant Subject that carries the fixture's memory work. A Deployment
/// Administrator holds no Tenant content authority (#484), so tests act as the
/// Tenant's own Subject, "alice", whom the fixture policy defines and allows.
pub(crate) async fn administrator(store: &Store) -> aidash_server::authorization::identity::Actor {
	let authorization = aidash_server::authorization::Authorization {
		pool: store.pool.clone(),
	};
	// The Subject uses only Catalog-approved entries (the Deployment
	// Administrator's bypass is gone, #484). A test that approved an entry
	// itself keeps its own approval, so a conflict is not an error here.
	let entries: Vec<(String, String)> =
		sqlx::query_as("SELECT id, version FROM registry WHERE tenant = 'acme'")
			.fetch_all(store.pool.fixture_driver())
			.await
			.unwrap();
	for (id, version) in entries {
		let _ = aidash_server::database::run_owner(aidash_server::database::run_root(
			async |outside| {
				authorization
					.set_catalog(
						outside,
						"acme",
						&aidash_domain::nodes::NodeName::derived("acme"),
						&EntityRef { id, version },
						0,
						true,
						"fixture",
					)
					.await
			},
		))
		.await;
	}
	let issued = test_root(async |outside| {
		authorization
			.issue_credential(outside, "acme", "alice", 3600, "fixture")
			.await
	})
	.await
	.unwrap();
	aidash_server::database::test_root(async |outside| {
		authorization.authenticate(outside, &issued.token).await
	})
	.await
	.unwrap()
}
