use super::{Environment, ExecutionAuthority, ExecutionEnvironment, Guard, ModelRequest};
use crate::{
	apps::execution::test_database::{DatabaseFixture, database},
	authorization::Authorization,
	database::provider_io,
	egress_tests::settings,
	tenant_roots,
};
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tokio::{sync::Notify, time::timeout};

#[rstest::rstest]
#[tokio::test]
async fn provider_completion_cancels_open_recheck(#[future] database: DatabaseFixture) {
	let database = database.await;
	let context = reinhardt::InjectionContext::builder(reinhardt::SingletonScope::new()).build();
	let settings = settings::settings_for(&database.url);
	let mut f = crate::bootstrap::initialize(&context, &settings, database.connection.clone())
		.await
		.unwrap();
	let mut profile = (*f.store.capabilities.0).clone();
	profile.admission = true;
	f.store.capabilities = crate::capabilities::Runtime::new(profile).unwrap();
	let tenant = tenant_roots::tenant_scope(&f.store, "acme").await;
	let thread = f
		.store
		.create_thread(&tenant, "alice", "Inference cancellation")
		.await
		.unwrap();
	let name = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let server = MockServiceWorker::new();
	server.handle(
		rest::post("/v1/chat/completions").respond(MockResponse::json(json!({
			"choices":[{"finish_reason":"stop","message":{"content":"Done"}}],
			"usage":{"prompt_tokens":3,"completion_tokens":1}
		}))),
	);
	server.start().await;
	let endpoint = format!("{}/v1", server.url());
	f.store.keyless.permit_origin_of(&endpoint).unwrap();
	let config = json!({
		"provider": "openai_compatible", "model_id": "fixture", "endpoint": endpoint, "streaming":false,
		"context_window": 128000, "provider_max_output_tokens": 4096, "modalities": ["text"], "cost": {},
	});
	for (kind, id, config) in [
		("model", "recheck-model", config.clone()),
		(
			"agent",
			"recheck-agent",
			json!({
				"model": {"id": "recheck-model", "version": "1.0.0"},
				"instructions": "Test inference", "bindings": [], "remove_default": [],
			}),
		),
	] {
		f.registry
			.register(
				&name,
				serde_json::from_value(json!({
					"id": id, "version": "1.0.0", "kind": kind,
					"name": {"en": id}, "description": {"en": "Inference fixture"},
					"capabilities": [], "languages": ["en"], "schema": {"type": "object"},
					"config": config,
				}))
				.unwrap(),
			)
			.await
			.unwrap();
	}
	let agent = f
		.registry
		.get(&name, "recheck-agent", "1.0.0")
		.await
		.unwrap();

	let task = f
		.store
		.create_task(
			&tenant,
			thread.id,
			&aidash_domain::NewTask {
				title: "Inference".into(),
				description: "Reply".into(),
				requirements: json!({}),
				goal: None,
				dependencies: vec![],
				parent_id: None,
				task_model: None,
			},
			"alice",
			None,
		)
		.await
		.unwrap();
	let run = tenant_roots::admitted_run(&f, "acme", &task, &agent).await;
	let guard = Guard::begin(&f, &run).await.unwrap();
	let mut environment = Environment::new(&f, Some(&guard), &run);
	let model = environment
		.provider(serde_json::from_value(config).unwrap())
		.unwrap();
	let authority = environment.authority.as_mut().unwrap();
	authority.suspend().await.unwrap();

	// Complete the provider only after real resume and inference authorization,
	// while the recheck still holds the policy row FOR SHARE.
	let rechecked = Arc::new(Notify::new());
	authority.rechecked = Some(rechecked.clone());
	let provider = async {
		rechecked.notified().await;
		assert_eq!(provider_io::open(), 0);
		let request = ModelRequest {
			instructions: "Reply".into(),
			context: json!({"task":"Reply"}).into(),
			max_output_tokens: 64,
			..Default::default()
		};
		let response = model
			.infer(request, &aidash_application::ports::NoProgress)
			.await
			.unwrap();
		assert_eq!(response.text, "Done");
	};
	timeout(Duration::from_secs(30), async {
		tokio::select! {
			result = authority.recheck_inference() => panic!("recheck finished before provider: {result:?}"),
			() = provider => {}
		}
		assert!(
			!guard.transaction_active().await,
			"caller must stay suspended"
		);
		authority.suspend().await.unwrap();
		assert_eq!(provider_io::open(), 0);

		// A task-local count alone cannot detect a leaked child transaction.
		let mut observer = database.begin_in(&tenant).await;
		Authorization::load_with_mode(&mut observer, "acme", true)
			.await
			.unwrap();
		observer.rollback().await.unwrap();
		authority.resume().await.unwrap();
		authority.inference().await.unwrap();
		authority.suspend().await.unwrap();
		assert_eq!(provider_io::open(), 0);
	})
	.await
	.expect("recheck cleanup must release the policy lock");
}
