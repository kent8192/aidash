use super::{Environment, ExecutionAuthority, ExecutionEnvironment, Guard, ModelRequest};
use crate::database::test_root;
use crate::{
	apps::execution::test_database::{DatabaseFixture, database},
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
	let _serial = crate::database::disposal::test_lock().await;
	let proxy = crate::database::native::tests::DelayProxy::start(&database.url).await;
	let proxied_connection = crate::database::runtime::connect(&proxy.url, 8)
		.await
		.unwrap();
	let context = reinhardt::InjectionContext::builder(reinhardt::SingletonScope::new()).build();
	let settings = settings::settings_for(&proxy.url);
	let mut f = crate::bootstrap::initialize(&context, &settings, proxied_connection)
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
		test_root(async |outside| {
			f.registry
				.register(
					outside,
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
		})
		.await
		.unwrap();
	}
	let agent = crate::database::test_root(async |outside| {
		f.registry
			.get(outside, &name, "recheck-agent", "1.0.0")
			.await
	})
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
	let guard = test_root(async |outside| Guard::begin(outside, &f, &run).await)
		.await
		.unwrap();
	let mut environment = Environment::new(&f, Some(&guard), &run);
	let model = environment
		.provider(serde_json::from_value(config).unwrap())
		.unwrap();
	let authority = environment.authority.as_mut().unwrap();
	authority.release().await.unwrap();

	// Complete the provider only after real resume and inference authorization,
	// while the recheck still holds the policy row FOR SHARE, and pause physical
	// rollback bytes on the wire before cancelling the recheck.
	let rechecked = Arc::new(Notify::new());
	authority.rechecked = Some(rechecked.clone());
	let baseline = crate::database::disposal::in_flight_count();
	let pause_slot = Arc::new(tokio::sync::Mutex::new(None));
	let provider_pause = Arc::clone(&pause_slot);
	let provider = async {
		rechecked.notified().await;
		assert_eq!(provider_io::open(), 0);
		let request = ModelRequest {
			instructions: "Reply".into(),
			context: json!({"task":"Reply"}).into(),
			max_output_tokens: Some(64),
			..Default::default()
		};
		let response =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					model
						.infer(outside, request, &aidash_application::ports::NoProgress)
						.await
				},
			))
			.await
			.unwrap();
		assert_eq!(response.text, "Done");
		*provider_pause.lock().await = Some(proxy.pause().await);
	};
	timeout(Duration::from_secs(30), async {
		use reinhardt::query::{
			Alias, Expr, ExprTrait, LockBehavior, LockType, PostgresQueryBuilder, Query,
			QueryStatementBuilder,
		};

		tokio::select! {
			result = authority.recheck_inference() => panic!("recheck finished before provider: {result:?}"),
			() = provider => {}
		}
		assert!(
			!guard.transaction_active().await,
			"caller must stay released"
		);

		timeout(Duration::from_secs(2), async {
			while crate::database::disposal::in_flight_count() == baseline {
				tokio::task::yield_now().await;
			}
		})
		.await
		.expect("cancelled recheck transaction must register its physical disposal hold");

		// A task-local count alone cannot detect a leaked child transaction or
		// an unconfirmed physical rollback.
		let nowait_policy = Query::select()
			.column(Alias::new("tenant"))
			.from(Alias::new("authorization_bundles"))
			.and_where(Expr::col("tenant").eq("acme"))
			.lock(LockType::Update)
			.lock_behavior(LockBehavior::Nowait)
			.to_string(PostgresQueryBuilder);
		let mut observer = database.begin_in(&tenant).await;
		let locked = crate::database::native::query_scalar::<String>(&nowait_policy)
			.scalar_one(&mut *observer)
			.await
			.expect_err("policy row lock must remain held while rollback is paused");
		observer.rollback().await.unwrap();
		assert!(
			locked.has_database_code("55P03"),
			"expected lock_not_available (55P03), got {locked:?}"
		);

		// Clone the DrainSupervisor before polling release() because drain_recheck
		// holds the recheck_drain mutex while awaiting abort_and_drain().
		let recheck_supervisor = authority.recheck_drain.lock().await.clone();
		let mut release = Box::pin(authority.release());
		assert!(
			timeout(Duration::from_millis(200), &mut release)
				.await
				.is_err(),
			"authority.release must remain fenced while recheck rollback is paused"
		);
		assert_eq!(recheck_supervisor.active_count(), 1);
		let mut observer = database.begin_in(&tenant).await;
		let still_locked = crate::database::native::query_scalar::<String>(&nowait_policy)
			.scalar_one(&mut *observer)
			.await
			.expect_err("policy row lock must still be held before proxy release");
		observer.rollback().await.unwrap();
		assert!(
			still_locked.has_database_code("55P03"),
			"expected lock_not_available (55P03), got {still_locked:?}"
		);

		drop(pause_slot.lock().await.take());
		timeout(Duration::from_secs(5), release)
			.await
			.expect("authority.release must finish once physical rollback completes")
			.unwrap();
		assert_eq!(provider_io::open(), 0);
		assert_eq!(recheck_supervisor.active_count(), 0);
		assert_eq!(crate::database::disposal::in_flight_count(), baseline);

		// Use a fresh transaction so Remembering does not replay the prior 55P03.
		let mut observer = database.begin_in(&tenant).await;
		let tenant_locked = timeout(
			Duration::from_secs(1),
			crate::database::native::query_scalar::<String>(&nowait_policy)
				.scalar_one(&mut *observer),
		)
		.await
		.expect("NOWAIT policy lock must succeed immediately after release drains")
		.unwrap();
		assert_eq!(tenant_locked, "acme");
		observer.rollback().await.unwrap();
		crate::database::test_root(async |outside| authority.resume(outside).await)
			.await
			.unwrap();
		provider_io::run_owner(provider_io::run_root(async |outside| {
			authority.inference(outside).await
		}))
		.await
		.unwrap();
		authority.release().await.unwrap();
		assert_eq!(provider_io::open(), 0);
	})
	.await
	.expect("recheck cleanup must release the policy lock");
	drop(model);
	drop(environment);

	// Only a step that calls tools holds a lease to release.
	let mut run = run;
	run.state =
		aidash_domain::RunState::ToolCall(Box::new(aidash_domain::run_state::ToolCallState {
			response_epoch: 1,
			included_input_seq: run.observed_input_seq,
			request_window: 1_000_000,
			response: aidash_domain::provider::ModelResponse {
				tool_calls: vec![aidash_domain::provider::ToolCall {
					id: "call-0".into(),
					name: "file_read".into(),
					arguments: serde_json::json!({}),
				}],
				..Default::default()
			},
			..Default::default()
		}));
	// The worker opens a Stint with the Run's lease released (ADR 0255 §4):
	// while the insert waits for the Run's row, nothing holds the policy row.
	let token = uuid::Uuid::new_v4();
	sqlx::query(
		"WITH leased AS (INSERT INTO run_leases (run_id, tenant, owner, until) \
		 SELECT id, tenant, $1, now() + interval '1 hour' FROM task_executions WHERE id = $2) \
		 UPDATE task_executions SET lease_owner = $1 WHERE id = $2",
	)
	.bind(token)
	.bind(run.id)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	provider_io::run_owner(provider_io::run_root(async |outside| {
		let mut step = super::super::worker::Step {
			guard: Some(Guard::begin(outside, &f, &run).await.unwrap()),
			run: run.clone(),
			federation: f.clone(),
			recovery: crate::bootstrap::recovery_store(&f.store),
			_active: crate::http::ActiveExecution::begin(),
			visibility: crate::database::visibility::VisibilityEpoch::begin_for(
				outside,
				&f.store,
				"agent_recheck",
			)
			.await
			.unwrap(),
			tenant: Some("acme".into()),
			offloaded: Vec::new(),
			receipt_due: false,
		};
		let mut holder =
			crate::database::scope::begin_fixture_deployment(f.store.pool.fixture_driver())
				.await
				.unwrap();
		sqlx::query("SELECT id FROM task_executions WHERE id = $1 FOR UPDATE")
			.bind(run.id)
			.execute(&mut *holder)
			.await
			.unwrap();
		let mut opening = Box::pin(step.open_stint(outside, token));
		assert!(
			timeout(Duration::from_millis(500), &mut opening)
				.await
				.is_err(),
			"the Stint waits for the Run's row"
		);
		let mut observer =
			crate::database::scope::begin_fixture_deployment(f.store.pool.fixture_driver())
				.await
				.unwrap();
		sqlx::query(
			"SELECT tenant FROM authorization_bundles WHERE tenant = 'acme' FOR UPDATE NOWAIT",
		)
		.execute(&mut *observer)
		.await
		.expect("the Run's lease is released while its Stint opens");
		observer.rollback().await.unwrap();
		holder.rollback().await.unwrap();
		timeout(Duration::from_secs(30), opening)
			.await
			.expect("the Stint opens once the row is free")
			.unwrap();
		let started = step.run.recovery.task_layer_stint;
		assert!(started.is_some());
		assert!(
			step.guard.as_ref().unwrap().transaction_active().await,
			"the lease comes back for the step"
		);
		step.open_stint(outside, token).await.unwrap();
		assert_eq!(step.run.recovery.task_layer_stint, started);
		// A retry before the Step saved its recovery state must find the same open Stint.
		step.run.recovery.task_layer_stint = None;
		step.open_stint(outside, token).await.unwrap();
		assert_eq!(step.run.recovery.task_layer_stint, started);
		step.guard.as_ref().unwrap().release().await.unwrap();
	}))
	.await;
}
