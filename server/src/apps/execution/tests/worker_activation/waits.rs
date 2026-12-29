use super::*;
#[allow(unused_imports)]
use aidash_server_test_support::isolated;

#[rstest::fixture]
fn wait_router(#[from(upstream_fixtures::hits)] calls: Arc<AtomicUsize>) -> Arc<Router> {
	Arc::new(reinhardt::test::stub::StubRouter::new().route(
		"/v1/chat/completions", http::Method::POST, reply(move |request: reinhardt::Request| {
			let calls = calls.clone();
			async move {
				let n = calls.fetch_add(1, Ordering::SeqCst);
				if n == 3 {
					assert!(request.json::<Value>().unwrap().to_string().contains("New instruction"));
				}
				let message = if n.is_multiple_of(2) {
					json!({"role":"assistant","content":null,"tool_calls":[{"id":"wait","type":"function","function":{"name":"task_wait","arguments":json!({"seconds":if n == 6 {5} else {300}}).to_string()}}]})
				} else { json!({"role":"assistant","content":"Awake"}) };
				reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":if n.is_multiple_of(2) {"tool_calls"} else {"stop"},"message":message}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).unwrap()
			}
		})
	).into_server_router())
}

async fn waiting(f: &Federation, run: Uuid) {
	let start = Instant::now();
	loop {
		let current = aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, run).await
		})
		.await
		.unwrap();
		if matches!(current.state, aidash_server::domain::RunState::Waiting(ref w) if matches!(w.as_ref(), aidash_server::domain::WaitingState::TaskWait { .. }))
		{
			return;
		}
		assert!(
			start.elapsed() < Duration::from_secs(30),
			"not waiting: {current:?}; activations: {}",
			activations(f, run).await
		);
		tokio::time::sleep(Duration::from_millis(25)).await;
	}
}

#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn thread_wait_wakes_for_child_input_and_resume(
	#[from(activation_runtime)] _runtime: common::RuntimeFuture,
	#[from(upstream_fixtures::hits)] calls: Arc<AtomicUsize>,
	#[from(wait_router)]
	#[with(calls.clone())]
	_router: Arc<Router>,
	#[from(prepared_activation)]
	#[with("waits", _runtime.clone(), _router.clone(), None)]
	prepared: PreparedActivationFuture,
	#[future(awt)]
	#[from(initial_process)]
	#[with(prepared.clone(), "server", 0, true, false)]
	server: Process,
	#[future(awt)]
	#[from(initial_process)]
	#[with(prepared.clone(), "worker", 0, true, false)]
	process: Process,
) {
	let mut server = server;
	let mut process = process;
	let prepared = prepared.await;
	let (f, url, schema) = prepared.runtime.parts();
	let token = prepared.token.clone();
	let broker = prepared.broker.clone();
	let provider = prepared.provider.clone();
	tokio::join!(server.ready(), process.ready());
	for scenario in ["child", "input", "paused", "ceiling"] {
		let task = if scenario == "child" {
			prepared.task
		} else {
			fresh_task(&f, &token).await
		};
		let run = admit(&f, &token, task).await;
		waiting(&f, run).await;
		let before = calls.load(Ordering::SeqCst);
		let parent = aidash_server::database::test_root(async |outside| {
			f.store.task(outside, &TEST_FIXTURE, task).await
		})
		.await
		.unwrap();
		if scenario == "ceiling" {
			assert_eq!(
				calls.load(Ordering::SeqCst),
				before,
				"ceiling wait must not call the model early"
			);
		} else if scenario == "input" {
			post_json(
				&f,
				&token,
				&format!("/api/threads/{}/channel-messages", parent.thread_id),
				json!({"content":"New instruction","idempotency_key":Uuid::new_v4()}),
			)
			.await;
		} else {
			let child = post_json(
				&f,
				&token,
				&format!("/api/threads/{}/tasks", parent.thread_id),
				json!({"title":"Child","description":"Wait fixture","parent_id":task}),
			)
			.await;
			let child = Uuid::parse_str(child["id"].as_str().unwrap()).unwrap();
			let db = f.store.pool.fixture_driver();
			sqlx::query("INSERT INTO authorization_task_origins (task_id, tenant, source_run_id, root_subject, subject_chain) VALUES ($1, 'acme', $2, 'alice', ARRAY['alice','fixture-agent'])").bind(child).bind(run).execute(db).await.unwrap();
			let mut tx = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
			aidash_server::database::lock_order::execute_update_for_mode(
				&mut *tx,
				aidash_server::database::lock_order::LockResource::Tasks,
				vec![aidash_server::database::lock_order::LockKey::Uuid(child)],
				aidash_server::database::lock_order::LockMode::NoKeyUpdate,
				true,
				|update| {
					update
						.value("status", "RUNNING")
						.value("owner", "alice")
						.and_where(
							reinhardt::query::Expr::col("id")
								.eq(reinhardt::query::Expr::value(child)),
						);
				},
			)
			.await
			.unwrap();
			tx.commit().await.unwrap();
			tokio::time::sleep(Duration::from_secs(2)).await;
			assert_eq!(
				calls.load(Ordering::SeqCst),
				before,
				"starting a child must not wake the parent"
			);
			if scenario == "paused" {
				let mut tx = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
				aidash_server::database::lock_order::execute_update_for_mode(
					&mut *tx,
					aidash_server::database::lock_order::LockResource::TaskExecutions,
					vec![aidash_server::database::lock_order::LockKey::Uuid(run)],
					aidash_server::database::lock_order::LockMode::NoKeyUpdate,
					true,
					|update| {
						update
							.value("control", "PAUSED")
							.value_expr(
								reinhardt::query::Alias::new("control_source"),
								reinhardt::query::Expr::cust("CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN 'system' ELSE control_source END"),
							)
							.value_expr(
								reinhardt::query::Alias::new("control_revision"),
								reinhardt::query::Expr::cust("CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN control_revision + 1 ELSE control_revision END"),
							)
							.and_where(
								reinhardt::query::Expr::col("id")
									.eq(reinhardt::query::Expr::value(run)),
							);
					},
				)
				.await
				.unwrap();
				tx.commit().await.unwrap();
			}
			let mut tx = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
			aidash_server::database::lock_order::execute_update_for_mode(
				&mut *tx,
				aidash_server::database::lock_order::LockResource::Tasks,
				vec![aidash_server::database::lock_order::LockKey::Uuid(child)],
				aidash_server::database::lock_order::LockMode::NoKeyUpdate,
				true,
				|update| {
					update.value("status", "COMPLETED").and_where(
						reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(child)),
					);
				},
			)
			.await
			.unwrap();
			tx.commit().await.unwrap();
			if scenario == "paused" {
				tokio::time::sleep(Duration::from_secs(2)).await;
				assert_eq!(
					calls.load(Ordering::SeqCst),
					before,
					"paused Run must remain asleep"
				);
				let mut tx = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
				aidash_server::database::lock_order::execute_update_for_mode(
					&mut *tx,
					aidash_server::database::lock_order::LockResource::TaskExecutions,
					vec![aidash_server::database::lock_order::LockKey::Uuid(run)],
					aidash_server::database::lock_order::LockMode::NoKeyUpdate,
					true,
					|update| {
						update
							.value("control", "ACTIVE")
							.value_expr(
								reinhardt::query::Alias::new("control_source"),
								reinhardt::query::Expr::cust("CASE WHEN control IS DISTINCT FROM 'ACTIVE' THEN 'system' ELSE control_source END"),
							)
							.value_expr(
								reinhardt::query::Alias::new("control_revision"),
								reinhardt::query::Expr::cust("CASE WHEN control IS DISTINCT FROM 'ACTIVE' THEN control_revision + 1 ELSE control_revision END"),
							)
							.and_where(
								reinhardt::query::Expr::col("id")
									.eq(reinhardt::query::Expr::value(run)),
							);
					},
				)
				.await
				.unwrap();
				tx.commit().await.unwrap();
			}
		}
		complete(&f, run).await;
		assert_eq!(
			calls.load(Ordering::SeqCst),
			before + 1,
			"{scenario} should wake once"
		);
	}
	process.stop();
	drop(process);
	server.stop();
	drop(server);
	drop(provider);
	broker
		.context
		.delete_stream(&broker.stream_name)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
}

#[rstest::fixture]
fn operation_id() -> Uuid {
	Uuid::new_v4()
}

#[rstest::fixture]
fn operation_router(
	#[from(upstream_fixtures::hits)] calls: Arc<AtomicUsize>,
	#[from(operation_id)] id: Uuid,
) -> Arc<Router> {
	Arc::new(reinhardt::test::stub::StubRouter::new().route("/v1/chat/completions", http::Method::POST, reply(move |_request: reinhardt::Request| {
		let calls = calls.clone();
		async move {
			let first = calls.fetch_add(1, Ordering::SeqCst) == 0;
			let message = if first { json!({"role":"assistant","content":null,"tool_calls":[{"id":"poll","type":"function","function":{"name":"shell_poll","arguments":json!({"operation_id":id,"wait_seconds":300}).to_string()}}]}) } else { json!({"role":"assistant","content":"Operation finished"}) };
			reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":if first {"tool_calls"} else {"stop"},"message":message}],"usage":{"prompt_tokens":1,"completion_tokens":1}})).unwrap()
		}
	})).into_server_router())
}

#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn operation_completion_wakes_worker_without_intermediate_model_call(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
	#[from(upstream_fixtures::hits)] calls: Arc<AtomicUsize>,
	#[from(operation_id)] operation: Uuid,
	#[from(operation_router)]
	#[with(calls.clone(), operation)]
	_router: Arc<Router>,
	#[from(upstream_fixtures::provider_transport)]
	#[with(_router.clone())]
	provider: upstream_fixtures::UpstreamFuture,
	#[from(common::native_application)]
	#[with(Default::default(), aidash_server::sse::Service::new(Default::default()), Arc::new(|router| router), runtime.clone())]
	fixture: common::ApplicationFuture,
) {
	let mut owned_profile = None;
	let profile = if std::env::var_os("AIDASH_TEST_CHILD").is_some() {
		std::env::var("AIDASH_CAPABILITY_PROFILE").unwrap()
	} else {
		let directory = tempfile::tempdir().unwrap();
		let path = directory.path().join("profile.json");
		std::fs::write(&path, serde_json::to_vec(&json!({"admission":true,"storage":directory.path().join("storage"),"runner":{"endpoint":"http://127.0.0.1:1","image":format!("sandbox@sha256:{}", "a".repeat(64)),"runtime_class":"fixture","namespace":"fixture"}})).unwrap()).unwrap();
		let path = path.to_string_lossy().into_owned();
		owned_profile = Some(directory);
		path
	};
	if !isolated::isolated_process(&[
		("AIDASH_CAPABILITY_PROFILE", profile.as_str()),
		(
			"AIDASH_COMMAND_CLEANUP_TEST_TOKEN",
			"aidash-command-cleanup-fixture",
		),
	])
	.await
	{
		return;
	}
	let _owned_profile = owned_profile;
	let runtime = runtime.await;
	let provider = provider.await;
	let fixture = fixture.await;
	let (f, url, schema) = runtime.parts();
	let app = fixture.application;
	let (mut policy, token, task) = bootstrap_with_area(&f, &app, &provider.url).await;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut agent = crate::common::registry_entry(&f.registry, &tenant, "research", "1.0.0").await;
	agent.version = "1.1.0".into();
	agent.binding_normalization = None;
	// Registry history also contains superseded bundles that share poll and
	// cancel declarations with the current packages.
	let validation = aidash_server::bootstrap::registry_validation_for(&f.store);
	let offered = aidash_application::registry::system::packages::offered(
		&validation,
		&validation,
		f.config.deployment.as_str(),
	)
	.unwrap()
	.into_iter()
	.filter(|group| group.bundle.tags.iter().any(|tag| tag == "sandboxed"))
	.collect::<Vec<_>>();
	assert!(
		offered
			.iter()
			.flat_map(|group| &group.operations)
			.any(|entry| entry.id == "aidash.shell_poll")
	);
	let approvals = offered
		.iter()
		.flat_map(|group| std::iter::once(&group.bundle).chain(&group.operations))
		.map(|entry| json!({"entry":{"id":entry.id,"version":entry.version},"enabled":true,"expected_revision":0,"scope":"node"}))
		.collect::<Vec<_>>();
	let (status, body) = request(
		&app,
		&token,
		"POST",
		"/api/authorization/acme/catalog/approvals",
		json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"approvals":approvals}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	agent.config["bindings"].as_array_mut().unwrap().extend(offered.iter().map(|group| json!({"kind":"bundle","target":{"registry_deployment":f.config.deployment,"id":group.bundle.id,"version":group.bundle.version},"narrow":{},"exposure":"eager"})));
	let (status, body) = request(&app, &token, "POST", "/api/registry", json!(agent)).await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = request(&app, &token, "POST", "/api/authorization/acme/catalog", json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"research","version":"1.1.0"},"expected_revision":0,"enabled":true})).await;
	assert_eq!(status, 200, "{body}");
	policy["subjects"][aidash_domain::agent_subject(
		&default_node(&f.store, "acme").await.to_string(),
		"research",
		"1.1.0",
	)] = json!({"kind":"agent","node":aidash_domain::nodes::NodeName::derived("acme")});
	let policy_revision: i64 =
		sqlx::query_scalar("SELECT revision FROM authorization_bundles WHERE tenant = 'acme'")
			.fetch_one(f.store.pool.fixture_driver())
			.await
			.unwrap();
	let (status, body) = request(
		&app,
		&common::administrator_token(&f.store.pool).await,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":policy_revision,"bundle":policy}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = request(
		&app,
		&token,
		"POST",
		&format!("/api/tasks/{task}/claim"),
		json!({"revision":0,"agent":{"id":"research","version":"1.1.0"}}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|run| run.task_id == task)
	.unwrap();
	let db = f.store.pool.fixture_driver();
	let credential: Uuid = sqlx::query_scalar("SELECT id FROM authorization_credentials WHERE tenant = 'acme' AND subject = 'alice' ORDER BY created_at DESC LIMIT 1").fetch_one(db).await.unwrap();
	let (area, epoch, generation, revision): (Uuid, i64, i64, i64) = sqlx::query_as("SELECT a.id, a.epoch, a.generation, a.revision FROM core_execution_scopes a JOIN core_run_scopes r ON r.area_id = a.id WHERE r.run_id = $1").bind(run.id).fetch_one(db).await.unwrap();
	sqlx::query("INSERT INTO core_operations (id, area_id, run_id, credential_id, tenant, principal, request_key, digest, kind, state, epoch, generation, revision, policy_revision, subjects, input, result) VALUES ($1,$2,$3,$4,'acme','alice','wait-fixture','fixture','shell','running',$5,$6,$7,2,'[]'::jsonb,'{\"seconds\":3600}'::jsonb,'{}'::jsonb)").bind(operation).bind(area).bind(run.id).bind(credential).bind(epoch).bind(generation).bind(revision).execute(db).await.unwrap();
	let harness = aidash_server::harness::Harness {
		federation: f.clone(),
	};
	for _ in 0..20 {
		let state = aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, run.id).await
		})
		.await
		.unwrap();
		if matches!(state.state, aidash_server::domain::RunState::Waiting(ref w) if matches!(w.as_ref(), aidash_server::domain::WaitingState::Operation { .. }))
		{
			break;
		}
		assert!(
			harness.worker_once().await.unwrap(),
			"worker did not advance: {state:?}"
		);
	}
	let state = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	assert!(
		matches!(state.state, aidash_server::domain::RunState::Waiting(ref w) if matches!(w.as_ref(), aidash_server::domain::WaitingState::Operation { .. })),
		"{state:?}"
	);
	assert!(
		!harness.worker_once().await.unwrap(),
		"future wait should not occupy a worker"
	);
	assert_eq!(calls.load(Ordering::SeqCst), 1);
	sqlx::query("UPDATE core_operations SET state = 'completed' WHERE id = $1")
		.bind(operation)
		.execute(db)
		.await
		.unwrap();
	for _ in 0..20 {
		let state = aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, run.id).await
		})
		.await
		.unwrap();
		if state.phase().as_str() == "COMPLETED" {
			break;
		}
		assert!(
			harness.worker_once().await.unwrap(),
			"completion did not wake Run: {state:?}"
		);
	}
	let state = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	assert_eq!(state.phase().as_str(), "COMPLETED", "{state:?}");
	assert_eq!(calls.load(Ordering::SeqCst), 2);
	drop(app);
	drop(provider);
	cleanup(f, &url, &schema).await;
}
