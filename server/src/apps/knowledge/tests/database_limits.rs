use crate::native_database::{DatabaseFixture, database};
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::Error;
use aidash_server::apps::knowledge::models::{SemanticEntry, SemanticIndexe};
use aidash_server::authorization::identity::Actor;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::semantic::{
	ConfigureIndex, EmbeddingConfig, IndexSpec, PutEntry, Source, VectorConfig, service,
};
use aidash_server::store::Store;
use reinhardt::db::orm::{Json, Model};
use rstest::{fixture, rstest};
use serde_json::json;

#[fixture]
fn spec() -> IndexSpec {
	IndexSpec {
		embedding: EmbeddingConfig {
			provider: "openai_compatible".into(),
			endpoint: "http://localhost:9".into(),
			provider_credential: None,
			model: "fixture".into(),
			model_version: "1".into(),
			dimensions: 8,
			inputs: [aidash_domain::semantic::EmbeddingInputKind::Text]
				.into_iter()
				.collect(),
		},
		vector: VectorConfig {
			provider: "postgres".into(),
			endpoint: "local".into(),
			credential_env: None,
		},
		enabled: true,
		auto_context: false,
		max_sources: 10,
		max_results: 5,
		max_result_tokens: 128,
		max_input_bytes: 256,
		max_image_bytes: 8 * 1024 * 1024,
		max_images: 256,
	}
}

fn memory(text: String) -> PutEntry {
	PutEntry {
		key: "memory".into(),
		expected_revision: 0,
		source: Source::Memory { text },
		agent: None,
		metadata: json!({}),
	}
}

#[rstest]
#[tokio::test]
async fn concurrent_memory_write_and_limit_reduction_preserve_the_limit(
	#[future] database: DatabaseFixture,
	mut spec: IndexSpec,
) {
	let database = database.await;
	let store = Store::from_pool(
		database.connection.into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://limits").unwrap(),
	)
	.await
	.unwrap();
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let thread = store.create_thread(&scope, "alice", "Race").await.unwrap();
	let admin = administrator(&store).await;
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		service::configure(
			outside,
			&store,
			&admin,
			thread.id,
			ConfigureIndex {
				expected_revision: 0,
				spec: spec.clone(),
			},
		)
		.await
	}))
	.await
	.unwrap();
	spec.max_input_bytes = 128;
	let actor = administrator(&store).await;
	let put_store = store.clone();
	let put_actor = actor.clone();
	let thread_id = thread.id;
	let write_task = tokio::spawn(async move {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service::put(
				outside,
				&put_store,
				&put_actor,
				thread_id,
				memory("x".repeat(240)),
			)
			.await
		}))
		.await
	});
	let reduce_store = store.clone();
	let reduce_actor = actor.clone();
	let reduce_task = tokio::spawn(async move {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service::configure(
				outside,
				&reduce_store,
				&reduce_actor,
				thread_id,
				ConfigureIndex {
					expected_revision: 1,
					spec,
				},
			)
			.await
		}))
		.await
	});
	let (write, reduce) = tokio::join!(write_task, reduce_task);
	let write = write.unwrap();
	let reduce = reduce.unwrap();
	assert_ne!(
		write.is_ok(),
		reduce.is_ok(),
		"exactly one operation must win: {write:?}, {reduce:?}"
	);
	let admin = administrator(&store).await;
	let index =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service::get_index(outside, &store, &admin, thread.id).await
		}))
		.await
		.unwrap();
	let limit = index.configuration().unwrap().max_input_bytes;
	let admin = administrator(&store).await;
	for entry in
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			service::entries(outside, &store, &admin, thread.id).await
		}))
		.await
		.unwrap()
	{
		let Source::Memory { text } = serde_json::from_value(entry.source).unwrap() else {
			panic!("memory source")
		};
		assert!(text.len() <= limit);
	}
}

#[rstest]
#[tokio::test]
async fn deployment_administrator_vectors_record_the_thread_tenant_and_remain_thread_scoped(
	#[future] database: DatabaseFixture,
	spec: IndexSpec,
) {
	use aidash_application::ports::VectorIndex;
	use aidash_domain::semantic::VectorFilter;
	use uuid::Uuid;
	let database = database.await;
	let store = Store::from_pool(
		database.connection.into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://vectors").unwrap(),
	)
	.await
	.unwrap();
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let thread = store
		.create_thread(&scope, "alice", "Deployment Administrator vectors")
		.await
		.unwrap();
	let transport = aidash_server::bootstrap::semantic_transport(&store);
	let point = Uuid::now_v7();
	let values = vec![1.0; spec.embedding.dimensions];
	transport
		.ensure_collection(
			&spec.vector,
			"deployment-administrator-fixture",
			values.len(),
		)
		.await
		.unwrap();
	transport
		.upsert(
			&spec.vector,
			"deployment-administrator-fixture",
			point,
			&values,
			json!({"thread_id":thread.id,"tenant":"acme"}),
		)
		.await
		.unwrap();
	for (scope, expected) in [(thread.id, 1), (Uuid::now_v7(), 0)] {
		let found = aidash_server::database::test_root(async |outside| {
			transport
				.query(
					outside,
					&spec.vector,
					"deployment-administrator-fixture",
					&values,
					VectorFilter {
						allowed: &[point],
						thread: scope,
						tenant: "acme",
					},
					1,
				)
				.await
		})
		.await
		.unwrap();
		assert_eq!(found.len(), expected);
	}
}

/// The Tenant Subject "alice", who acts for the Tenant in these tests. A
/// Deployment Administrator holds no Tenant content authority (#484).
async fn administrator(store: &Store) -> Actor {
	let token = crate::tenant_roots::subject_credential(store, "acme", "alice").await;
	aidash_server::database::test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: store.pool.clone(),
		}
		.authenticate(outside, &token)
		.await
	})
	.await
	.unwrap()
}
