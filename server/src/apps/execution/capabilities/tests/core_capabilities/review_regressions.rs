use super::*;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::test_root;
use base64::{Engine, engine::general_purpose::STANDARD};
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};

#[rstest::fixture]
async fn withdrawn_operation_fixture(
	#[future] capability_fixture: CoreFixture,
) -> (CoreFixture, aidash_server::domain::Run, Value, Uuid) {
	let c = Box::pin(capability_fixture).await;
	let run = admit(&c).await;
	let (status, area) = request(
		&c.app,
		&c.token,
		"GET",
		&format!("/api/executions/{}/execution-scope", run.id),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{area}");
	let id = Uuid::new_v4();
	// Recover a committed dispatch intent whose originating credential was lost.
	sqlx::query(
		&Query::insert()
			.into_table(Alias::new("core_operations"))
			.columns(
				[
					"id",
					"area_id",
					"run_id",
					"tenant",
					"principal",
					"credential_id",
					"subjects",
					"request_key",
					"digest",
					"kind",
					"state",
					"epoch",
					"generation",
					"revision",
					"policy_revision",
					"input",
					"result",
				]
				.map(Alias::new),
			)
			.from_subquery(((1..=17).map(|i| Expr::cust(format!("${i}")))).fold(
				reinhardt::query::Query::select(),
				|mut select, expr| {
					select.expr(expr);
					select
				},
			))
			.to_string(PostgresQueryBuilder),
	)
	.bind(id)
	.bind(serde_json::from_value::<Uuid>(area["id"].clone()).unwrap())
	.bind(run.id)
	.bind("acme")
	.bind("alice")
	.bind(Uuid::new_v4())
	.bind(json!(["alice"]))
	.bind(id.to_string())
	.bind("immutable-intent")
	.bind("shell")
	.bind("prepared")
	.bind(area["epoch"].as_i64().unwrap())
	.bind(area["generation"].as_i64().unwrap())
	.bind(area["revision"].as_i64().unwrap())
	.bind(2_i64)
	.bind(json!({"command":"must never execute","seconds":1}))
	.bind(json!({}))
	.execute(c.f.store.pool.fixture_driver())
	.await
	.unwrap();
	{
		let query_bind_1 = serde_json::from_value::<Uuid>(area["id"].clone()).unwrap();
		sqlx::query(
			&Query::update()
				.table(Alias::new("core_execution_scopes"))
				.value(Alias::new("state"), "running")
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(query_bind_1.to_owned())))
				.to_string(PostgresQueryBuilder),
		)
		.execute(c.f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	(c, run, area, id)
}

#[rstest::rstest]
#[tokio::test]
async fn authority_withdrawal_before_dispatch_leaves_the_execution_scope_usable(
	#[future]
	#[from(running_withdrawn_operation_fixture)]
	withdrawn_operation_fixture: (
		CoreFixture,
		aidash_server::domain::Run,
		Value,
		Uuid,
		CapabilityWorker,
	),
) {
	let (c, run, area, id, worker) = Box::pin(withdrawn_operation_fixture).await;
	let stop = worker.stop.clone();
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(8);
	loop {
		let state: String = {
			let query_bind_1 = id;
			sqlx::query_scalar(
				&Query::select()
					.column(Alias::new("state"))
					.from(Alias::new("core_operations"))
					.and_where(
						reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
							SimpleExpr::CustomWithExpr(
								"(?)".to_owned(),
								vec![Expr::value(query_bind_1.to_owned()).into()],
							),
						),
					)
					.to_string(PostgresQueryBuilder),
			)
			.fetch_one(c.f.store.pool.fixture_driver())
			.await
		}
		.unwrap();
		if state == "withdrawn" {
			break;
		}
		assert!(tokio::time::Instant::now() < deadline, "{state}");
		tokio::time::sleep(std::time::Duration::from_millis(50)).await;
	}
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	let state: String = {
		let query_bind_1 = serde_json::from_value::<Uuid>(area["id"].clone()).unwrap();
		sqlx::query_scalar(
			&Query::select()
				.column(Alias::new("state"))
				.from(Alias::new("core_execution_scopes"))
				.and_where(
					reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						),
					),
				)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(c.f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(
		state, "active",
		"an undispatched operation has no uncertain effects"
	);
	let (status, result) = request(
		&c.app,
		&c.token,
		"POST",
		&format!("/api/executions/{}/files/search", run.id),
		json!({"query":"","mode":"path","scope":"references"}),
	)
	.await;
	assert_eq!(status, 200, "{result}");
	assert!(result["matches"].is_array(), "{result}");
	c.close().await;
}

#[rstest::fixture]
async fn extraction_queue_fixture(
	#[future] capability_fixture: CoreFixture,
) -> (CoreFixture, String, Vec<u8>) {
	let mut c = Box::pin(capability_fixture).await;
	// Distinct content per file: the same content would return one Reference.
	let original = |index: usize| format!("%PDF-private original {index}").into_bytes();

	let mut uploads = vec![];
	for index in 0..9 {
		let (status, credential) = async {
			(
				200_u16,
				common::issued_credential(&c.f.store, "acme", "alice").await,
			)
		}
		.await;
		assert_eq!(status, 200, "{credential}");
		let token = credential["token"].as_str().unwrap();
		let bytes = original(index);
		let (status, added) = tus_reference(
			&c.app,
			token,
			&format!("record-{index}.txt"),
			"text/plain",
			&bytes,
		)
		.await;
		assert_eq!(status, 200, "{added}");
		let id: Uuid = serde_json::from_value(added["reference"]["reference_id"].clone()).unwrap();
		let path = format!("/api/references/{id}");
		uploads.push((
			id,
			path,
			credential["credential"]["id"].as_str().unwrap().to_owned(),
			bytes,
		));
	}
	// Extraction scans ascending Reference IDs in batches of eight.
	uploads.sort_unstable_by_key(|(id, _, _, _)| *id);
	let (_, path, _, expected_bytes) = uploads.pop().unwrap();
	for (_, _, credential, _) in uploads {
		let (status, revoked) = common::BrowserMapping::new(&c.f, "acme", "alice")
			.await
			.send(
				"POST",
				&format!("/api/authorization/acme/credentials/{credential}/revoke"),
				json!({}),
			)
			.await;
		assert_eq!(status, 200, "{revoked}");
	}
	// Valid undispatched work can finish rollback without a runtime. Stale
	// credentials must not monopolize the first eight extraction queue slots.
	let mut profile = (*c.f.store.capabilities.0).clone();
	profile.admission = false;
	c.f.store.capabilities = Runtime::new(profile).unwrap();
	c.app.context.set_singleton(c.f.clone());
	(c, path, expected_bytes)
}

#[rstest::rstest]
#[tokio::test]
async fn stale_extraction_credentials_do_not_starve_later_uploads(
	#[future]
	#[from(running_extraction_queue_fixture)]
	extraction_queue_fixture: (CoreFixture, String, Vec<u8>, CapabilityWorker),
) {
	let (c, path, expected_bytes, worker) = Box::pin(extraction_queue_fixture).await;
	let stop = worker.stop.clone();
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
	let finished = loop {
		let (status, state) = request(&c.app, &c.token, "GET", &path, Value::Null).await;
		assert_eq!(status, 200, "{state}");
		if state["state"] == "ready" || tokio::time::Instant::now() >= deadline {
			break state;
		}
		tokio::time::sleep(std::time::Duration::from_millis(100)).await;
	};
	stop.send(true).unwrap();
	worker.await.unwrap().unwrap();
	assert_eq!(
		finished["state"], "ready",
		"stale credentials must not starve later work: {finished}"
	);
	assert_eq!(finished["extraction_state"], "admission_disabled");
	let (status, original) = request(
		&c.app,
		&c.token,
		"GET",
		&format!("{path}/download"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{original}");
	assert_eq!(
		STANDARD.decode(original["data"].as_str().unwrap()).unwrap(),
		expected_bytes,
		"the original bytes of the Reference outside the first extraction batch"
	);
	c.close().await;
}

#[rstest::fixture]
#[cfg(feature = "capability-runtime-tests")]
async fn full_mount_fixture(
	#[future] runtime_fixture: CoreFixture,
) -> (CoreFixture, aidash_server::domain::Run) {
	let mut c = Box::pin(runtime_fixture).await;
	let run = admit(&c).await;
	let skills: Value = {
		let query_bind_1 = run.id;
		sqlx::query_scalar(
			&Query::select()
				.column(Alias::new("data"))
				.from(Alias::new("core_records"))
				.and_where(
					reinhardt::query::SimpleExpr::from(Expr::col(Alias::new("id"))).eq(
						SimpleExpr::CustomWithExpr(
							"(?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						),
					),
				)
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(c.f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	let mut profile = (*c.f.store.capabilities.0).clone();
	profile.working_bytes = skills
		.as_array()
		.unwrap()
		.iter()
		.flat_map(|skill| skill["files"].as_array().unwrap())
		.map(|file| file["size"].as_u64().unwrap())
		.sum();
	assert!(profile.working_bytes > 1);
	// The admitted Binding remains exact when runtime availability changes.
	// Pod commands use the Scratch Space volume. A missing Runner refuses the call
	// at either edge of the old Working Area mount budget.
	profile.runner = None;
	c.f.store.capabilities = Runtime::new(profile).unwrap();
	c.app.context.set_singleton(c.f.clone());
	(c, run)
}

#[rstest::rstest]
#[cfg(feature = "capability-runtime-tests")]
#[case(0)]
#[case(1)]
#[tokio::test]
async fn missing_pod_runner_refuses_operation_at_either_mount_budget(
	#[future] full_mount_fixture: (CoreFixture, aidash_server::domain::Run),
	#[case] writable_bytes: u64,
) {
	let (mut c, run) = Box::pin(full_mount_fixture).await;
	let mut profile = (*c.f.store.capabilities.0).clone();
	profile.working_bytes += writable_bytes;
	c.f.store.capabilities = Runtime::new(profile).unwrap();
	c.app.context.set_singleton(c.f.clone());
	let (status, denied) = request(
		&c.app,
		&c.token,
		"POST",
		&format!("/api/executions/{}/shell", run.id),
		json!({"idempotency_key":Uuid::new_v4(),"expected_revision":1,"command":"printf must-not-run"}),
	)
	.await;
	assert_eq!(status, 409, "{denied}");
	assert!(
		denied["error"]["code"]
			.as_str()
			.unwrap()
			.starts_with("RUNTIME_UNAVAILABLE"),
		"{denied}"
	);
	let (_, area) = request(
		&c.app,
		&c.token,
		"GET",
		&format!("/api/executions/{}/execution-scope", run.id),
		Value::Null,
	)
	.await;
	assert_eq!(area["state"], "active");
	let count: i64 = sqlx::query_scalar(
		&Query::select()
			.expr(reinhardt::query::Func::count(
				Expr::col(Alias::new("id")).into(),
			))
			.from(Alias::new("core_operations"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(c.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(
		count, 0,
		"rejected admission must not leave a durable dispatch intent"
	);
	c.close().await;
}

use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};

use reinhardt::query::SimpleExpr;

#[rstest::fixture]
async fn running_withdrawn_operation_fixture(
	#[future] withdrawn_operation_fixture: (CoreFixture, aidash_server::domain::Run, Value, Uuid),
	worker_control: WorkerControl,
) -> (
	CoreFixture,
	aidash_server::domain::Run,
	Value,
	Uuid,
	CapabilityWorker,
) {
	let (c, run, area, id) = Box::pin(withdrawn_operation_fixture).await;
	let worker = CapabilityWorker {
		stop: worker_control.stop,
		handle: tokio::spawn(aidash_server::capabilities::operations::run(
			c.f.store.clone(),
			worker_control.receiver,
		)),
	};
	(c, run, area, id, worker)
}

#[rstest::fixture]
async fn running_extraction_queue_fixture(
	#[future] extraction_queue_fixture: (CoreFixture, String, Vec<u8>),
	worker_control: WorkerControl,
) -> (CoreFixture, String, Vec<u8>, CapabilityWorker) {
	let (c, path, expected_bytes) = Box::pin(extraction_queue_fixture).await;
	let worker = CapabilityWorker {
		stop: worker_control.stop,
		handle: tokio::spawn(aidash_server::capabilities::operations::run(
			c.f.store.clone(),
			worker_control.receiver,
		)),
	};
	(c, path, expected_bytes, worker)
}

#[rstest::rstest]
#[tokio::test]
async fn cached_skill_context_rechecks_descriptor_authority_before_model_retry(
	#[from(retry_calls)] calls: Arc<std::sync::atomic::AtomicUsize>,
	#[from(retry_router)]
	#[with(calls.clone())]
	_router: Arc<reinhardt::ServerRouter>,
	#[from(upstream_fixtures::provider_transport)]
	#[with(_router.clone())]
	provider: upstream_fixtures::UpstreamFuture,
	#[from(provider_endpoint)]
	#[with(provider.clone())]
	_endpoint: EndpointFuture,
	#[from(capability_fixture)]
	#[with("aidash://execution-test",_endpoint.clone())]
	core: CoreFuture,
) {
	use std::sync::atomic::Ordering;
	let c = core.await;
	let server = provider.await;
	let admitted = admit(&c).await;
	let harness = aidash_server::harness::Harness {
		federation: c.f.clone(),
	};
	harness.worker_once().await.unwrap();
	harness.worker_once().await.unwrap();
	assert_eq!(calls.load(Ordering::SeqCst), 1);
	let retry = aidash_server::database::test_root(async |outside| {
		c.f.store.run(outside, &TEST_FIXTURE, admitted.id).await
	})
	.await
	.unwrap();
	let observed = retry
		.context
		.source_observation
		.as_ref()
		.expect("Source read precedes model HTTP");
	assert!(
		!observed
			.skill
			.as_ref()
			.expect("the pinned Skill revision was cached")
			.context
			.is_empty()
	);
	let skill_digest = observed.skill.as_ref().unwrap().digest.clone();
	let mut policy = c.policy.clone();
	policy["policies"].as_array_mut().unwrap().push(json!({"id":"withdraw-skill-list","effect":"deny","subjects":{"any":true},"actions":["tool.invoke"],"resources":{"kinds":["tool"],"ids":[aidash_domain::registry::bindings::QualifiedRef::builtin(c.f.config.deployment.as_str(),"skill_list").resource_id()]}}));
	crate::common::replace_policy(&c.f.store, "acme", policy.clone()).await;
	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
	let blocked = loop {
		harness.worker_once().await.unwrap();
		let current = aidash_server::database::test_root(async |outside| {
			c.f.store.run(outside, &TEST_FIXTURE, admitted.id).await
		})
		.await
		.unwrap();
		if current.control == aidash_server::domain::RunControl::Paused {
			break current;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"cached context must not bypass revoked authority: {current:?}"
		);
		tokio::time::sleep(std::time::Duration::from_millis(50)).await;
	};
	assert_eq!(
		calls.load(Ordering::SeqCst),
		1,
		"revocation must prevent redisclosure to the model"
	);
	// The pause names the tool and the check that refused it (#530). The
	// withdrawal is a Tenant policy deny, so the check is `policy`, not
	// Catalog Approval.
	assert_eq!(
		blocked.causes.wait_detail(),
		Some("skill_list: tool.invoke was denied")
	);
	assert_eq!(
		blocked
			.context
			.source_observation
			.as_ref()
			.unwrap()
			.skill
			.as_ref()
			.unwrap()
			.digest,
		skill_digest,
		"the retry retains its original observation"
	);
	for path in [
		"/api/state".to_owned(),
		format!("/api/executions/{}", admitted.id),
	] {
		let (status, public) = request(&c.app, &c.token, "GET", &path, Value::Null).await;
		assert_eq!(status, 200, "{public}");
		let inspected = if path == "/api/state" {
			public["runs"]
				.as_array()
				.unwrap()
				.iter()
				.find(|run| run["id"] == json!(admitted.id))
				.unwrap()
		} else {
			&public["run"]
		};
		if path == "/api/state" {
			assert!(inspected.get("context").is_none());
		} else {
			assert!(inspected["context"].is_object());
			assert!(
				inspected["context"].get("source_observation").is_none(),
				"cached Source text must not be a public inspection field"
			);
		}
	}
	drop(server);
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn direct_host_http_rejects_a_withdrawn_bound_tool_before_creating_an_operation(
	#[future] capability_fixture: CoreFixture,
) {
	let c = capability_fixture.await;
	let run = admit(&c).await;
	let identity = &run
		.context
		.binding_snapshot
		.as_ref()
		.unwrap()
		.operation("outbound_get")
		.unwrap()
		.identity;
	let mut policy = c.policy.clone();
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"withdraw-bound-tool-read",
		"effect":"deny",
		"subjects":{"any":true},
		"actions":["registry.read"],
		"resources":{"kinds":["tool"],"ids":[identity.resource_id()]}
	}));
	crate::common::replace_policy(&c.f.store, "acme", policy.clone()).await;
	let (status, body) = request(
		&c.app,
		&c.token,
		"POST",
		&format!("/api/executions/{}/outbound", run.id),
		json!({"idempotency_key":Uuid::new_v4(),"url":"https://example.com/data"}),
	)
	.await;
	assert_eq!(status, 403, "{body}");
	let count: i64 = sqlx::query_scalar(
		&Query::select()
			.expr(reinhardt::query::Func::count(
				Expr::col(Alias::new("id")).into(),
			))
			.from(Alias::new("core_operations"))
			.and_where(Expr::col(Alias::new("run_id")).eq(Expr::value(run.id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(c.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(
		count, 0,
		"withdrawn binding must not create a Host operation"
	);
	c.close().await;
}

#[rstest::fixture]
fn retry_calls() -> Arc<std::sync::atomic::AtomicUsize> {
	Arc::new(std::sync::atomic::AtomicUsize::new(0))
}
#[rstest::fixture]
fn retry_router(retry_calls: Arc<std::sync::atomic::AtomicUsize>) -> Arc<reinhardt::ServerRouter> {
	Arc::new(
		reinhardt::test::stub::StubRouter::new()
			.route(
				"/v1/chat/completions",
				http::Method::POST,
				upstream_fixtures::reply(move |_| {
					let calls = retry_calls.clone();
					async move {
						calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
						reinhardt::Response::new(http::StatusCode::INTERNAL_SERVER_ERROR)
							.with_json(&json!({"error":"retry fixture"}))
							.unwrap()
					}
				}),
			)
			.into_server_router(),
	)
}

/// Maintenance starts from committed rows, independently of live tool admission.
#[rstest::fixture]
async fn command_cleanup_fixture(
	#[default(1)] operation_count: usize,
	#[future(awt)]
	#[from(common::native_application)]
	application: common::ApplicationFixture,
	core_storage: Arc<tempfile::TempDir>,
) -> (CoreFixture, Uuid, Uuid) {
	let (mut f, url, schema) = application.runtime.parts();
	let app = application.application;
	let (policy, token, task) =
		common::bootstrap_unassigned(&f, &app, "http://localhost:19999", false, false).await;
	let (status, response) = request(
		&app,
		&token,
		"POST",
		&format!("/api/tasks/{task}/delegate"),
		json!({"node_id":f.config.deployment,"agent":{"id":"research","version":"1.0.0"}}),
	)
	.await;
	assert_eq!(status, 200, "{response}");
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	let area = Uuid::new_v4();
	let id = Uuid::new_v4();
	sqlx::query(
		&Query::insert()
			.into_table(Alias::new("core_execution_scopes"))
			.columns(
				[
					"id",
					"tenant",
					"home_node",
					"agent_id",
					"owner",
					"thread_id",
					"state",
				]
				.map(Alias::new),
			)
			.values(vec![
				area.into(),
				"acme".into(),
				run.home_node.clone().into(),
				run.agent_id.clone().into(),
				"alice".into(),
				run.thread_id.into(),
				"running".into(),
			])
			.unwrap()
			.to_string(PostgresQueryBuilder),
	)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	for index in 0..operation_count {
		let id = if index == 0 { id } else { Uuid::new_v4() };
		sqlx::query(
			&Query::insert()
				.into_table(Alias::new("core_operations"))
				.columns(
					[
						"id",
						"area_id",
						"run_id",
						"tenant",
						"principal",
						"credential_id",
						"subjects",
						"request_key",
						"digest",
						"kind",
						"state",
						"epoch",
						"generation",
						"revision",
						"policy_revision",
						"input",
						"result",
					]
					.map(Alias::new),
				)
				.values(vec![
					id.into(),
					area.into(),
					run.id.into(),
					"acme".into(),
					"alice".into(),
					Uuid::new_v4().into(),
					json!(["alice"]).into(),
					id.to_string().into(),
					"immutable-intent".into(),
					"shell".into(),
					"prepared".into(),
					1_i64.into(),
					1_i64.into(),
					1_i64.into(),
					1_i64.into(),
					json!({"command":"never replay","seconds":1}).into(),
					json!({}).into(),
				])
				.unwrap()
				.to_string(PostgresQueryBuilder),
		)
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	}
	let root = core_storage.path().to_owned();
	f.store.capabilities = Runtime::new(Profile {
		admission: true,
		storage: root.clone(),
		..Profile::default()
	})
	.unwrap();
	(
		CoreFixture {
			_storage: core_storage,
			_runner_fixture: application.runtime.runner_fixture.clone(),
			f,
			app,
			token,
			policy,
			task,
			url,
			schema,
			owner_url: application.runtime.owner_url().to_owned(),
			root,
			#[cfg(feature = "capability-runtime-tests")]
			runtime_space: None,
		},
		area,
		id,
	)
}

/// A protocol stub: proves durable cleanup, not actual Kubernetes termination.
async fn cleanup_runner(
	c: &mut CoreFixture,
) -> (
	reinhardt::test::fixtures::server::TestServerGuard,
	Arc<std::sync::Mutex<Vec<Value>>>,
	Arc<std::sync::Mutex<String>>,
) {
	use std::sync::Mutex;
	let requests = Arc::new(Mutex::new(Vec::new()));

	let observed = requests.clone();
	let instance = Arc::new(Mutex::new("cleanup-runner".to_owned()));
	let health_instance = instance.clone();
	let router = reinhardt::ServerRouter::new().handler(
		"/{*rest}",
		upstream_fixtures::any_handler(move |request: reinhardt::Request| {
			let path = request.uri.path().to_owned();
			let body = request.json::<Value>().unwrap_or(Value::Null);
			observed
				.lock()
				.unwrap()
				.push(json!({"path":path,"body":body}));
			let response = if path == "/v1/health" {
				json!({"instance":*health_instance.lock().unwrap()})
			} else if path == "/v3/task-pods/observations" {
				assert_eq!(request.method.as_str(), "GET");
				json!({"boot": uuid::Uuid::nil(), "next": 0,
					"observed_at": chrono::Utc::now().timestamp(),
					"settled_at": chrono::Utc::now().timestamp(), "complete": false,
					"snapshot": {"pods": [], "volumes": [], "nodes": []}, "observations": []})
			} else {
				json!({"status":"absent"})
			};
			async move { reinhardt::Response::ok().with_json(&response).unwrap() }
		}),
	);
	let guard = upstream_fixtures::upstream(Arc::new(router)).await;
	let mut profile = (*c.f.store.capabilities.0).clone();
	profile.runner = Some(serde_json::from_value(json!({"endpoint":guard.url,"image":"fixture@sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb","runtime_class":"fixture","namespace":"fixture"})).unwrap());
	let (runtime, tls) = common::runner_stub(profile).await;
	c.f.store.capabilities = runtime;
	c._runner_fixture = Some(Arc::new(tls));
	(guard, requests, instance)
}

async fn delete_and_restore_owning_node(c: &CoreFixture) {
	let node = common::default_node(&c.f.store, "acme").await;
	let sibling = common::second_node_in(c.f.store.pool.fixture_driver(), "acme").await;
	for (path, body) in [
		(
			format!("/api/tenants/acme/nodes/{sibling}/default"),
			Value::Null,
		),
		(
			format!("/api/tenants/acme/nodes/{}/deletion", node.node),
			json!({"confirmation":node.node}),
		),
		(
			format!("/api/tenants/acme/nodes/{}/restore", node.node),
			Value::Null,
		),
	] {
		let (status, body) = common::administer_node(&c.f, "acme", &path, body).await;
		assert_eq!(status, 200, "{body}");
	}
}

#[rstest::rstest]
#[tokio::test]
async fn restoring_the_node_fences_the_previous_worker_and_closes_its_question(
	#[future] capability_fixture: CoreFixture,
) {
	let c = Box::pin(capability_fixture).await;
	let run = admit(&c).await;
	let worker = Uuid::new_v4();
	let leased = c.f.store.lease_run(worker, 300).await.unwrap().unwrap();
	assert_eq!(leased.id, run.id);
	let question =
		c.f.store
			.human_request(
				&TEST_FIXTURE,
				&run,
				"QUESTION",
				"Continue?",
				"before-deletion",
			)
			.await
			.unwrap();

	delete_and_restore_owning_node(&c).await;
	assert!(
		!c.f.store
			.renew_lease(&TEST_FIXTURE, run.id, worker, 300)
			.await
			.unwrap()
	);
	test_root(async |outside| aidash_server::generation::provision::reconcile(outside, &c.f).await)
		.await
		.unwrap();

	let ended = aidash_server::database::test_root(async |outside| {
		c.f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	assert_eq!(ended.phase().as_str(), "CANCELLED");
	use aidash_application::ports::execution::ExecutionStore as _;
	let question =
		c.f.store
			.for_run(TEST_FIXTURE)
			.human_request_by_id(question.id)
			.await
			.unwrap();
	assert_eq!(
		question.response,
		Some(json!({"answered":false,"reason":"run_ended"}))
	);
	assert_eq!(question.answered_by.as_deref(), Some("system"));
	c.close().await;
}

#[rstest::rstest]
#[tokio::test]
async fn node_deletion_due_cursor_visits_later_jobs_after_a_failed_page(
	#[future]
	#[with(35)]
	command_cleanup_fixture: (CoreFixture, Uuid, Uuid),
) {
	let (mut c, area, id) = Box::pin(command_cleanup_fixture).await;
	let (_runner, requests, instance) = cleanup_runner(&mut c).await;
	*instance.lock().unwrap() = "replacement".into();
	sqlx::query(&Query::update().table(Alias::new("core_operations"))
 .value(Alias::new("state"),"uncertain").value(Alias::new("runner_instance"),"cleanup-runner")
 .value(Alias::new("result"),json!({"termination_confirmed":false,"runner_acknowledged":true,"effects_may_have_occurred":true}))
 .and_where(Expr::col("area_id").eq(Expr::value(area))).to_string(PostgresQueryBuilder)).execute(c.f.store.pool.fixture_driver()).await.unwrap();
	let node = common::default_node(&c.f.store, "acme").await;
	let sibling = common::second_node_in(c.f.store.pool.fixture_driver(), "acme").await;
	for (path, body) in [
		(
			format!("/api/tenants/acme/nodes/{sibling}/default"),
			Value::Null,
		),
		(
			format!("/api/tenants/acme/nodes/{}/deletion", node.node),
			json!({"confirmation":node.node}),
		),
		(
			format!("/api/tenants/acme/nodes/{}/restore", node.node),
			Value::Null,
		),
	] {
		let (status, body) = common::administer_node(&c.f, "acme", &path, body).await;
		assert_eq!(status, 200, "{body}");
	}
	test_root(async |outside| aidash_server::generation::provision::reconcile(outside, &c.f).await)
		.await
		.unwrap();
	assert_eq!(
		requests.lock().unwrap().len(),
		32,
		"each selected operation stops at mismatched health"
	);
	let due = || {
		Query::select()
			.expr(Expr::cust("COUNT(*)"))
			.from(Alias::new("node_cancellation_jobs"))
			.and_where(Expr::col("kind").eq("operation"))
			.and_where(Expr::col("retry_at").lte(Expr::current_timestamp()))
			.to_string(PostgresQueryBuilder)
	};
	assert_eq!(
		sqlx::query_scalar::<_, i64>(&due())
			.fetch_one(c.f.store.pool.fixture_driver())
			.await
			.unwrap(),
		3
	);
	test_root(async |outside| {
		aidash_server::generation::provision::reconcile(outside, &c.f.clone()).await
	})
	.await
	.unwrap();
	assert_eq!(
		requests.lock().unwrap().len(),
		35,
		"failed first page must not starve the later page"
	);
	assert_eq!(
		sqlx::query_scalar::<_, i64>(&due())
			.fetch_one(c.f.store.pool.fixture_driver())
			.await
			.unwrap(),
		0
	);
	cleanup(c.f, &c.url, &c.schema).await;
}
