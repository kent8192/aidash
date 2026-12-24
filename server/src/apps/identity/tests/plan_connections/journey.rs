//! HTTP admission, durable owner authority and streamed Native plan inference.
use super::*;
use aidash_application::{
	ports::{InferenceProgressSink, ModelProvider},
	provider_access::Access,
	tenancy::TEST_FIXTURE,
};
use aidash_domain::{
	context::ContextEvent,
	projection::native::native_context,
	provider::{ModelContext, ModelRequest, ToolSpec, progress::InferenceProgress},
};
use aidash_integrations::{inference::responses::ResponsesProvider, keyless::Clients};
use aidash_server::apps::identity::models::AuthorizationExecution;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use reinhardt::db::orm::Model;
use std::time::Duration;

#[rstest::fixture]
fn salted_plan_runtime(
	#[default(Parts::default())] _parts: Parts,
	#[from(plan_runtime)]
	#[with(_parts.clone())]
	runtime: common::RuntimeFuture,
) -> common::RuntimeFuture {
	async move {
		let mut runtime = runtime.await;
		runtime.federation.store.cache_salt = Some(
			aidash_integrations::inference::CacheSaltKeys::new(
				&[aidash_integrations::inference::CacheSaltKey {
					version: 1,
					secret: "journey-cache-salt-fixture".into(),
				}],
				1,
			)
			.unwrap(),
		);
		runtime
	}
	.boxed()
	.shared()
}

#[rstest::fixture]
fn journey_application(
	#[default(Parts::default())] _parts: Parts,
	#[from(salted_plan_runtime)]
	#[with(_parts.clone())]
	_runtime: common::RuntimeFuture,
	#[from(plan_application)]
	#[with(_parts.clone(), _runtime.clone())]
	application: common::ApplicationFuture,
) -> common::ApplicationFuture {
	application
}

/// Exercise real admission/token resolution and substitute only the transport
/// destination after it succeeds. No grant, pin or bearer is manufactured here.
struct LocalResponses {
	admitted: AdmittedAccess,
	endpoint: String,
}
#[async_trait]
impl ProviderAccess for LocalResponses {
	async fn resolve(
		&self,
		outside: &mut aidash_application::OutsideTx,
		context: &Context,
		endpoint: &str,
		source: &Source,
	) -> Result<Access> {
		let mut access = self
			.admitted
			.resolve(outside, context, endpoint, source)
			.await?;
		assert_eq!(access.endpoint, Provider::Chatgpt.base_url());
		access.endpoint.clone_from(&self.endpoint);
		Ok(access)
	}
	async fn check(
		&self,
		outside: &mut aidash_application::OutsideTx,
		context: &Context,
		endpoint: &str,
		source: &Source,
	) -> Result<()> {
		self.admitted
			.check(outside, context, endpoint, source)
			.await
	}
	async fn plan_rejected(
		&self,
		outside: &mut aidash_application::OutsideTx,
		context: &Context,
		disposition: aidash_domain::plan_connections::Disposition,
	) -> Result<bool> {
		self.admitted
			.plan_rejected(outside, context, disposition)
			.await
	}
}

#[derive(Default)]
struct Progress(Mutex<Vec<InferenceProgress>>);
impl InferenceProgressSink for Progress {
	fn offer(&self, progress: InferenceProgress) {
		self.0.lock().unwrap().push(progress);
	}
}

async fn owner_request(fixture: &Fixture, token: &str, path: &str, body: Value) -> Value {
	let (status, body) = common::request(&fixture.app, token, "POST", path, body).await;
	assert_eq!(status, 200, "{path}: {body}");
	body
}

fn projected_request(run: &aidash_domain::Run) -> ModelRequest {
	ModelRequest {
		instructions: "Inspect both files, then report their results.".into(),
		context: ModelContext::Native(native_context(
			&run.context,
			&json!({"task":{"id":run.task_id,"description":"Read two files"},"step":run.step}),
		)),
		tools: vec![ToolSpec {
			name: "file_read".into(),
			description: "Read a file".into(),
			parameters: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
		}],
		max_output_tokens: None,
		cache_scope: Some(aidash_domain::projection::CacheScope {
			tenant: "alpha".into(),
			key_version: 1,
		}),
		..Default::default()
	}
}

/// A repository-only admission test cannot catch a router dropping the root
/// credential, a claim failing to commit its pin, or a resumed adapter omitting
/// the persisted Native tool turn. This journey crosses those real boundaries.
#[rstest::rstest]
#[tokio::test]
async fn http_claim_persists_owner_authority_for_native_streams_and_disconnect_stops_io(
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(journey_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	// Arrange: consent through the real router and fake OpenAI's PKCE exchange.
	let fixture = Fixture::new(application, parts);
	let (status, dashboard_context) = map(&fixture, "browser-a", "alice").await;
	assert_eq!(status, 200);
	let connected = connect(&fixture, "browser-a", &dashboard_context).await;
	assert_eq!(fixture.openai.calls.lock().unwrap().exchanges, 1);
	let model: aidash_server::registry::Entry = serde_json::from_value(json!({
		"id":"journey-model","version":"1.0.0","kind":"model",
		"name":{"en":"Native plan model"},"description":{"en":"Admission journey"},
		"config":{"provider":"chatgpt","model_id":"gpt-5.5","endpoint":"https://api.openai.com/v1",
			"plan_connection":"chatgpt","context_window":128000,"provider_max_output_tokens":1024,
			"modalities":["text"],"cost":{}}
	}))
	.unwrap();
	let agent: aidash_server::registry::Entry = serde_json::from_value(json!({
		"id":"journey-agent","version":"1.0.0","kind":"agent",
		"name":{"en":"Native plan agent"},"description":{"en":"Admission journey"},
		"config":{"model":{"id":"journey-model","version":"1.0.0"},
			"projection_version":"native","instructions":"Read both files","bindings":[],"remove_default":[]}
	}))
	.unwrap();
	let tenant = aidash_domain::tenancy::TenantName::new("alpha").unwrap();
	for entry in [model.clone(), agent.clone()] {
		test_root(async |outside| fixture.f.registry.register(outside, &tenant, entry).await)
			.await
			.unwrap();
	}
	let authorization = Policies {
		pool: fixture.f.store.pool.clone(),
	};
	let snapshot = aidash_server::database::test_root(async |outside| {
		authorization.snapshot(outside, "alpha").await
	})
	.await
	.unwrap();
	let mut policy = serde_json::to_value(&snapshot.bundle).unwrap();
	policy["policies"] = json!([{"id":"journey-work","effect":"allow","subjects":{"any":true},
		"actions":["*"],"resources":{"kinds":["*"]}}]);
	owner_request(
		&fixture,
		&common::administrator_token(&fixture.f.store.pool).await,
		"/api/authorization/alpha",
		json!({"expected_revision":snapshot.revision,"bundle":policy}),
	)
	.await;
	common::approve_agent(&fixture.f, "alpha", &agent).await;
	let credential = common::issued_credential(&fixture.f.store, "alpha", "alice").await;
	let token = credential["token"].as_str().unwrap();
	let thread = owner_request(
		&fixture,
		token,
		"/api/threads",
		json!({"title":"Plan journey","request":"Inspect both files","target_kind":"node","target":{"id":aidash_domain::nodes::NodeName::derived("alpha"),"version":"1"}}),
	)
	.await;
	let task = &thread["task"];

	// Act: the HTTP claim, rather than a fabricated grant or direct admit call,
	// must atomically create the executable Run, ExecutionGrant and Plan pin.
	owner_request(
		&fixture,
		token,
		&format!("/api/tasks/{}/claim", task["id"].as_str().unwrap()),
		json!({"revision":task["revision"],"agent":{"id":"journey-agent","version":"1.0.0"}}),
	)
	.await;
	let run = aidash_server::database::test_root(async |outside| {
		fixture.f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	let grant = fixture
		.f
		.store
		.control_pool
		.atomic(&TenancyScope::tenant("alpha").unwrap(), async |tx| {
			Ok(AuthorizationExecution::objects()
				.filter(AuthorizationExecution::field_run_id().eq(run.id))
				.get_with_db(tx)
				.await?)
		})
		.await
		.unwrap();
	assert_eq!(grant.root_subject, "alice");
	assert_eq!(
		grant.subject_chain.first().map(String::as_str),
		Some("alice")
	);
	assert_eq!(
		grant.credential_id().to_string(),
		credential["credential"]["id"].as_str().unwrap()
	);
	assert_eq!(grant.task_id(), run.task_id);
	assert_eq!(grant.thread_id(), run.thread_id);
	let pin = aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			pinned(
				outside,
				&fixture.f.store.control_pool,
				"alpha",
				run.id,
				Provider::Chatgpt,
			)
			.await
		},
	))
	.await
	.unwrap();
	assert_eq!(
		pin.identity,
		identity_of(&fixture.f, "plan-connection-alice").await
	);
	assert_eq!(
		pin.connection.to_string(),
		connected["connection"]["id"].as_str().unwrap()
	);

	let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
	let captured = seen.clone();
	let router = reinhardt::test::stub::StubRouter::new().route("/responses", http::Method::POST,
		common::upstream_fixtures::reply(move |request: reinhardt::Request| {
			let captured = captured.clone();
			let body = request.json::<Value>().unwrap();
			let bearer = request.headers[http::header::AUTHORIZATION].to_str().unwrap().to_owned();
			async move {
				let mut seen = captured.lock().unwrap();
				seen.push((bearer, body));
				let output = if seen.len() == 1 { json!([
					{"type":"reasoning","encrypted_content":"journey-opaque-reasoning"},
					{"type":"function_call","namespace":"aidash","call_id":"journey-call-a","name":"file_read","arguments":"{\"path\":\"a.txt\"}"},
					{"type":"function_call","namespace":"aidash","call_id":"journey-call-b","name":"file_read","arguments":"{\"path\":\"b.txt\"}"}
				]) } else { json!([{"type":"message","content":[{"type":"output_text","text":"Both files inspected."}]}]) };
				let delta = if seen.len() == 1 {
					json!({"type":"response.reasoning_summary_text.delta","delta":"journey-opaque-reasoning"})
				} else {
					json!({"type":"response.output_text.delta","delta":"Both files inspected."})
				};
				let completed = json!({"type":"response.completed","response":{"status":"completed","output":output,
					"usage":{"input_tokens":100,"output_tokens":20,"output_tokens_details":{"reasoning_tokens":3}}}});
				reinhardt::Response::ok().with_header("content-type", "text/event-stream")
					.with_body(format!("data: {delta}\n\ndata: {completed}\n\n"))
			}
		})).into_server_router();
	let upstream = common::upstream_fixtures::upstream(Arc::new(router)).await;
	let provider = ResponsesProvider {
		clients: Clients::new(
			reqwest::Client::new(),
			Duration::from_secs(30),
			Duration::from_secs(5),
		)
		.unwrap(),
		config: serde_json::from_value(model.config).unwrap(),
		access: Arc::new(LocalResponses {
			admitted: AdmittedAccess {
				store: fixture.f.store.clone(),
			},
			endpoint: upstream.url.clone(),
		}),
		context: Context {
			tenant: "alpha".into(),
			run: Some(run.id),
			..Default::default()
		},
		cache_salt: fixture.f.store.cache_salt.clone(),
		media_opener: None,
	};
	let progress = Progress::default();
	let response =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				provider
					.infer(outside, projected_request(&run), &progress)
					.await
			},
		))
		.await
		.unwrap();
	assert_eq!(
		response
			.tool_calls
			.iter()
			.map(|call| call.id.as_str())
			.collect::<Vec<_>>(),
		["journey-call-a", "journey-call-b"]
	);

	// Persist the actual provider calls and deterministic mock tool results
	// through the production lease-fenced projection + Context Journal save.
	let worker = Uuid::new_v4();
	let mut leased = fixture
		.f
		.store
		.lease_run(worker, 60)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(leased.id, run.id);
	leased.context.push(ContextEvent::Assistant {
		provider_activity: vec![],
		epoch: i64::from(leased.step),
		text: response.text,
		calls: response
			.tool_calls
			.iter()
			.map(|call| call.id.clone())
			.collect(),
		reasoning: None,
	});
	for call in response.tool_calls {
		let result = json!({"path":call.arguments["path"],"text":"fixture file contents"});
		leased.context.push(ContextEvent::tool(call, result));
	}
	fixture
		.f
		.store
		.save_run(
			&TEST_FIXTURE,
			&leased,
			worker,
			aidash_domain::run_state::RunEventKind::SourcesObserved,
		)
		.await
		.unwrap();
	drop(leased);
	let resumed = aidash_server::database::test_root(async |outside| {
		fixture.f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	assert_eq!(resumed.context.history.len(), 3);
	let journal = table_text(&fixture.f, "run_context_events").await;
	assert!(journal.contains("journey-call-a") && journal.contains("journey-call-b"));
	assert!(!journal.contains("journey-opaque-reasoning"));
	let next_request = projected_request(&resumed);
	let response =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				provider
					.infer(outside, next_request.clone(), &progress)
					.await
			},
		))
		.await
		.unwrap();
	assert_eq!(response.text, "Both files inspected.");
	{
		let seen = seen.lock().unwrap();
		assert_eq!(seen.len(), 2);
		for (bearer, body) in seen.iter() {
			assert_eq!(bearer, "Bearer plan-access-1");
			assert_eq!(body["model"], "gpt-5.5");
			assert_eq!(body["store"], false);
			assert_eq!(body["stream"], true);
			assert!(body.get("previous_response_id").is_none());
			assert!(!body.to_string().contains("journey-opaque-reasoning"));
		}
		let items = seen[1].1["input"].as_array().unwrap();
		let calls = items
			.iter()
			.filter(|item| {
				item["type"] == "function_call" || item["type"] == "function_call_output"
			})
			.map(|item| {
				(
					item["type"].as_str().unwrap(),
					item["call_id"].as_str().unwrap(),
				)
			})
			.collect::<Vec<_>>();
		assert_eq!(
			calls,
			[
				("function_call", "journey-call-a"),
				("function_call", "journey-call-b"),
				("function_call_output", "journey-call-a"),
				("function_call_output", "journey-call-b")
			]
		);
		for (item, path) in items
			.iter()
			.filter(|item| item["type"] == "function_call_output")
			.zip(["a.txt", "b.txt"])
		{
			let output: Value = serde_json::from_str(item["output"].as_str().unwrap()).unwrap();
			assert_eq!(output["content"]["path"], path);
			assert_eq!(output["content"]["text"], "fixture file contents");
		}
	}
	assert!(progress.0.lock().unwrap().iter().any(
		|item| matches!(item, InferenceProgress::Text { text } if text == "Both files inspected.")
	));
	assert!(!format!("{:?}", progress.0.lock().unwrap()).contains("journey-opaque-reasoning"));

	// The same admitted Run must stop before transport after HTTP disconnect.
	let status = send(
		&fixture,
		"browser-a",
		&dashboard_context,
		"GET",
		PLAN,
		Value::Null,
	)
	.await;
	let disconnected = send(
		&fixture,
		"browser-a",
		&dashboard_context,
		"DELETE",
		PLAN,
		json!({"expected_revision":json_body(&status)["connection"]["revision"]}),
	)
	.await;
	assert_eq!(disconnected.status(), 200, "{}", json_body(&disconnected));
	assert!(matches!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| provider.infer(outside, next_request, &progress).await
		))
		.await,
		Err(Error::Plan(Failure::NotConnected))
	));
	assert_eq!(
		seen.lock().unwrap().len(),
		2,
		"disconnect must stop before any provider HTTP"
	);
	fixture.cleanup().await;
}

async fn start_plan_worker(fixture: &Fixture, model_id: &str) -> aidash_server::harness::Harness {
	let model: aidash_server::registry::Entry = serde_json::from_value(json!({
		"id":"allowance-model","version":"1.0.0","kind":"model",
		"name":{"en":"Plan model"},"description":{"en":"Allowance journey"},
		"config":{"provider":"chatgpt","model_id":model_id,"endpoint":"https://api.openai.com/v1",
			"plan_connection":"chatgpt","context_window":128000,"provider_max_output_tokens":1024,
			"modalities":["text"],"cost":{}}
	}))
	.unwrap();
	let agent: aidash_server::registry::Entry = serde_json::from_value(json!({
		"id":"allowance-agent","version":"1.0.0","kind":"agent",
		"name":{"en":"Plan agent"},"description":{"en":"Allowance journey"},
		"config":{"model":{"id":"allowance-model","version":"1.0.0"},
			"projection_version":"native","instructions":"Answer","bindings":[],
			"remove_default":["file_search","file_read"]}
	}))
	.unwrap();
	let tenant = aidash_domain::tenancy::TenantName::new("alpha").unwrap();
	for entry in [model, agent.clone()] {
		test_root(async |outside| fixture.f.registry.register(outside, &tenant, entry).await)
			.await
			.unwrap();
	}
	let authorization = Policies {
		pool: fixture.f.store.pool.clone(),
	};
	let snapshot = aidash_server::database::test_root(async |outside| {
		authorization.snapshot(outside, "alpha").await
	})
	.await
	.unwrap();
	let mut policy = serde_json::to_value(&snapshot.bundle).unwrap();
	policy["policies"] = json!([{"id":"allowance-work","effect":"allow","subjects":{"any":true},
		"actions":["*"],"resources":{"kinds":["*"]}}]);
	owner_request(
		fixture,
		&common::administrator_token(&fixture.f.store.pool).await,
		"/api/authorization/alpha",
		json!({"expected_revision":snapshot.revision,"bundle":policy}),
	)
	.await;
	common::approve_agent(&fixture.f, "alpha", &agent).await;
	let credential = common::issued_credential(&fixture.f.store, "alpha", "alice").await;
	let token = credential["token"].as_str().unwrap();
	common::start_agent_on_node(
		&fixture.app,
		token,
		"alpha",
		"Allowance",
		"Answer once",
		None,
		"allowance-agent",
	)
	.await;
	aidash_server::harness::Harness {
		federation: fixture.f.for_workers().await.unwrap(),
	}
}

#[rstest::rstest]
#[tokio::test]
async fn a_plan_refresh_has_two_attempts_and_one_accepted_response(
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(journey_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	use aidash_domain::{RunPhase, provider::cache::Diagnostic};
	use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
	let fixture = Fixture::new(application, parts);
	let (status, dashboard_context) = map(&fixture, "browser-a", "alice").await;
	assert_eq!(status, 200);
	connect(&fixture, "browser-a", &dashboard_context).await;
	let model_id = "gpt-journey-refresh";
	let openai = MockServiceWorker::new();
	openai.start().await;
	aidash_integrations::inference::responses::plan_endpoint_for_test::redirect(
		model_id,
		&openai.url(),
	);
	openai.handle(rest::post("/responses").respond_with(move |request| {
		if request.headers["authorization"] == "Bearer plan-access-1" {
			return MockResponse::json(json!({"detail":"expired"})).with_status(401);
		}
		let completed = json!({"type":"response.completed","response":{"status":"completed",
			"output":[{"type":"message","content":[{"type":"output_text","text":"Only once."}]}],
			"usage":{"input_tokens":10,"output_tokens":3}}});
		MockResponse::text(format!("data: {completed}\n\n"))
			.with_header("content-type", "text/event-stream")
	}));
	let worker = start_plan_worker(&fixture, model_id).await;
	let run_of = async || {
		aidash_server::database::test_root(async |outside| {
			fixture.f.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap()
		.remove(0)
	};
	let mut run = run_of().await;
	for _ in 0..10 {
		if run.phase() == RunPhase::Completed {
			break;
		}
		worker.worker_once().await.unwrap();
		run = run_of().await;
	}
	assert_eq!(run.phase(), RunPhase::Completed, "{run:?}");
	assert_eq!(fixture.openai.calls.lock().unwrap().refreshes, 1);
	let posts = openai.calls_to("/responses").all();
	assert_eq!(posts.len(), 2);
	assert_eq!(posts[0].headers["authorization"], "Bearer plan-access-1");
	assert_eq!(posts[1].headers["authorization"], "Bearer plan-access-101");
	assert_eq!(
		posts[0].headers["session-id"],
		posts[1].headers["session-id"]
	);
	let first: Value = posts[0].body_json().unwrap();
	let second: Value = posts[1].body_json().unwrap();
	assert_eq!(first, second);

	let pool = fixture.f.store.pool.fixture_driver();
	let usage = Query::select()
		.columns(["attempt_id", "outcome", "input_tokens", "output_tokens"])
		.from("inference_usage")
		.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
		.and_where(Expr::col("purpose").eq(Expr::value("main")))
		.order_by("created_at", reinhardt::query::Order::Asc)
		.to_string(PostgresQueryBuilder);
	let rows = sqlx::query_as::<_, (uuid::Uuid, String, Option<i64>, Option<i64>)>(&usage)
		.fetch_all(pool)
		.await
		.unwrap();
	assert_eq!(
		rows.len(),
		posts.len(),
		"each POST needs an Inference Attempt: {rows:?}"
	);
	assert_ne!(rows[0].0, rows[1].0);
	assert_eq!(rows[0], (rows[0].0, "rejected".into(), None, None));
	assert_eq!(rows[1], (rows[1].0, "completed".into(), Some(10), Some(3)));
	let mut records = Vec::new();
	for row in &rows {
		let query = Query::select()
			.column("body")
			.from("cache_diagnostics")
			.and_where(Expr::col("attempt_id").eq(Expr::value(row.0)))
			.to_string(PostgresQueryBuilder);
		let value: Value = sqlx::query_scalar(&query).fetch_one(pool).await.unwrap();
		records.push(serde_json::from_value::<Diagnostic>(value).unwrap());
	}
	assert_eq!(records[0].snapshot, records[1].snapshot);
	assert_eq!(records[1].evidence.previous, Some(rows[0].0));
	assert!(records[1].evidence.identical_input);
	assert_eq!(
		run.context
			.events()
			.filter(|entry| matches!(entry, ContextEvent::Assistant { .. }))
			.count(),
		1
	);
	fixture.cleanup().await;
}

/// The Plan adapter must forward the provider's counts unchanged. The fixture
/// supplies an exact 99.99% boundary across two unequal previous inputs.
#[rstest::rstest]
#[tokio::test]
async fn a_plan_run_separates_previous_input_reuse_from_all_input_hits(
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(journey_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	use aidash_domain::{
		RunPhase,
		projection::rollout::{Features, Route},
		registry::EntityRef,
	};
	use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};

	let fixture = Fixture::new(application, parts);
	let (status, context) = map(&fixture, "browser-a", "alice").await;
	assert_eq!(status, 200);
	connect(&fixture, "browser-a", &context).await;
	let model_id = "gpt-journey-prefix";
	let openai = MockServiceWorker::new();
	openai.start().await;
	aidash_integrations::inference::responses::plan_endpoint_for_test::redirect(
		model_id,
		&openai.url(),
	);
	const LOOKUPS: [&str; 2] = ["skill_list", "agent_discover"];
	openai.handle(rest::post("/responses").respond_with(|request| {
		let body: Value = request.body_json().unwrap();
		let turn = body["input"]
			.as_array()
			.unwrap()
			.iter()
			.filter(|item| item["type"] == "function_call_output")
			.count();
		let output = if let Some(name) = LOOKUPS.get(turn) {
			json!([{"type":"function_call","namespace":"aidash","call_id":format!("call-{turn}"),
				"name":name,"arguments":"{}"}])
		} else {
			json!([{"type":"message","content":[{"type":"output_text","text":"Both checked."}]}])
		};
		let (input, read) = [(29_000, 0), (31_000, 28_997), (33_000, 30_997)][turn];
		let completed = json!({"type":"response.completed","response":{"status":"completed","output":output,
			"usage":{"input_tokens":input,"input_tokens_details":{"cached_tokens":read},"output_tokens":9}}});
		MockResponse::text(format!("data: {completed}\n\n"))
			.with_header("content-type", "text/event-stream")
	}));
	let worker = start_plan_worker(&fixture, model_id).await;
	// Pin before the first dispatch without changing the process environment.
	let store = &fixture.f.store;
	let owner = Uuid::new_v4();
	let mut run = store.lease_run(owner, 120).await.unwrap().unwrap();
	run.context.pin_native_cache(
		&[Route {
			model: EntityRef {
				id: "allowance-model".into(),
				version: "1.0.0".into(),
			},
			features: Features {
				rendering: true,
				on_demand_service_guidance: true,
				tool_results: true,
				..Default::default()
			},
		}],
		1,
	);
	assert!(run.context.cache_features().rendering);
	store
		.save_run(
			&TEST_FIXTURE,
			&run,
			owner,
			aidash_domain::run_state::RunEventKind::Thinking,
		)
		.await
		.unwrap();
	store
		.release_lease(&TEST_FIXTURE, run.id, owner)
		.await
		.unwrap();
	for _ in 0..16 {
		worker.worker_once().await.unwrap();
		run = aidash_server::database::test_root(async |outside| {
			store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap()
		.remove(0);
		if run.phase() == RunPhase::Completed {
			break;
		}
	}
	assert_eq!(run.phase(), RunPhase::Completed, "{run:?}");

	let posts = openai.calls_to("/responses").all();
	assert_eq!(posts.len(), 3);
	let session = &posts[0].headers["session-id"];
	assert!(!session.is_empty());
	let bodies: Vec<Value> = posts
		.iter()
		.map(|post| {
			assert_eq!(&post.headers["session-id"], session);
			let body: Value = post.body_json().unwrap();
			assert_eq!(body["prompt_cache_key"], json!(session));
			body
		})
		.collect();
	assert_eq!(bodies[0]["input"][0]["role"], "developer");
	let namespace = &bodies[0]["tools"][0];
	assert_eq!(namespace["type"], "namespace");
	assert_eq!(namespace["name"], "aidash");
	let tools = namespace["tools"].as_array().unwrap();
	for name in LOOKUPS {
		assert!(tools.iter().any(|tool| tool["name"] == name));
	}
	for pair in bodies.windows(2) {
		assert_eq!(pair[0]["tools"], pair[1]["tools"]);
		assert_eq!(pair[0]["instructions"], pair[1]["instructions"]);
		let first = pair[0]["input"].as_array().unwrap();
		let next = pair[1]["input"].as_array().unwrap();
		assert!(next.len() > first.len() && next.starts_with(first));
	}
	let response = send(
		&fixture,
		"browser-a",
		&context,
		"GET",
		&format!(
			"/api/tenants/alpha/cache-diagnostics?run={}&purpose=main",
			run.id
		),
		Value::Null,
	)
	.await;
	assert_eq!(response.status(), 200, "{}", json_body(&response));
	let report = &json_body(&response)["overall"];
	assert_eq!(report["attempts"], 3);
	assert_eq!(report["diagnostics"], 3);
	assert_eq!(report["preservation"]["verdict"], "pass");
	assert_eq!(report["previous_input"]["numerator"], 59_994);
	assert_eq!(report["previous_input"]["denominator"], 60_000);
	assert_eq!(report["previous_input"]["verdict"], "pass");
	assert_eq!(report["hit"]["numerator"], 59_994);
	assert_eq!(report["hit"]["denominator"], 93_000);
	assert_eq!(report["hit"]["verdict"], "miss");
	fixture.cleanup().await;
}

/// An exhausted plan allowance does not fail the Run (ADR 0129): the worker
/// that meets OpenAI's `subscription_sharing_usage_limit_exceeded` puts the
/// Run in an Outage Wait on the plan's usage limit that checks again in an
/// hour and sends nothing before then. It resumes on the first answer or
/// pauses for a person when the outage reaches the 24-hour bound.
#[rstest::rstest]
#[case::recovers("gpt-allowance-recovers", true)]
#[case::pauses_at_the_bound("gpt-allowance-pauses", false)]
#[tokio::test]
async fn an_exhausted_plan_allowance_waits_hourly_until_recovery_or_pause(
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(journey_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
	#[case] model_id: &str,
	#[case] recovers: bool,
) {
	use aidash_domain::{RunControl, RunPhase, RunState, WaitingState, run_state::OutageCadence};
	use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
	let fixture = Fixture::new(application, parts);
	let (status, dashboard_context) = map(&fixture, "browser-a", "alice").await;
	assert_eq!(status, 200);
	connect(&fixture, "browser-a", &dashboard_context).await;
	// The model id is this test's own, so its redirect reaches no other test.
	let openai = MockServiceWorker::new();
	openai.start().await;
	aidash_integrations::inference::responses::plan_endpoint_for_test::redirect(
		model_id,
		&openai.url(),
	);
	let exhausted = Arc::new(std::sync::atomic::AtomicBool::new(true));
	let limit = exhausted.clone();
	openai.handle(rest::post("/responses").respond_with(move |_| {
		if limit.load(std::sync::atomic::Ordering::SeqCst) {
			return MockResponse::json(json!({"error":{
				"code":"subscription_sharing_usage_limit_exceeded","message":"limit detail"
			}}))
			.with_status(429);
		}
		let completed = json!({"type":"response.completed","response":{"status":"completed",
			"output":[{"type":"message","content":[{"type":"output_text","text":"Allowance restored."}]}],
			"usage":{"input_tokens":10,"output_tokens":3}}});
		MockResponse::text(format!("data: {completed}\n\n"))
			.with_header("content-type", "text/event-stream")
	}));
	let worker = start_plan_worker(&fixture, model_id).await;
	let run_of = async || {
		aidash_server::database::test_root(async |outside| {
			fixture.f.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap()
		.remove(0)
	};

	// The limit is reached: the Run waits on it for an hour, holding no worker.
	let mut run = run_of().await;
	for _ in 0..5 {
		if openai.calls_to("/responses").count() > 0 {
			break;
		}
		worker.worker_once().await.unwrap();
		run = run_of().await;
	}
	assert_eq!(openai.calls_to("/responses").count(), 1, "{run:?}");
	assert_eq!(
		openai.calls_to("/responses").first().unwrap().headers["authorization"],
		"Bearer plan-access-1"
	);
	let RunState::Waiting(wait) = &run.state else {
		panic!("the Run must wait: {run:?}");
	};
	let WaitingState::Outage {
		service,
		started_at,
		wake_at,
		cadence,
		..
	} = wait.as_ref()
	else {
		panic!("the Run must wait out the allowance: {run:?}");
	};
	assert_eq!(service, "ChatGPT plan usage limit");
	assert!(matches!(cadence, OutageCadence::PlanAllowance), "{run:?}");
	let delay = *wake_at - *started_at;
	assert!(
		(chrono::Duration::hours(1)..=chrono::Duration::minutes(72)).contains(&delay),
		"next check after {delay}"
	);
	assert_eq!(run.control.as_str(), "ACTIVE");
	assert!(run.lease_owner.is_none(), "{run:?}");
	let error = run.causes.wait_detail().unwrap_or_default().to_owned();
	assert!(error.contains("usage limit"), "{error}");
	assert!(!error.contains("limit detail"), "{error}");
	worker.worker_once().await.unwrap();
	assert_eq!(
		openai.calls_to("/responses").count(),
		1,
		"nothing is sent before the next check"
	);

	// Advance the persisted wait to its next check. In the second case,
	// advance to the last scheduled check, 24 hours after the first refusal.
	exhausted.store(!recovers, std::sync::atomic::Ordering::SeqCst);
	common::advance_provider_retry(&fixture.f.store, &mut run, !recovers).await;
	for _ in 0..10 {
		run = run_of().await;
		if run.phase() == RunPhase::Completed || run.control == RunControl::Paused {
			break;
		}
		worker.worker_once().await.unwrap();
	}
	if recovers {
		assert_eq!(run.phase(), RunPhase::Completed, "{run:?}");
		assert!(run.recovery.outage.is_none(), "{run:?}");
	} else {
		assert_eq!(run.control, RunControl::Paused, "{run:?}");
		assert!(
			!matches!(run.phase(), RunPhase::Failed | RunPhase::Completed),
			"{run:?}"
		);
		assert!(run.lease_owner.is_none(), "{run:?}");
		let notification_count: i64 = sqlx::query_scalar(
			"SELECT count(*) FROM events WHERE kind = 'execution.plan_allowance_exhausted' AND data->>'run_id' = $1",
		)
		.bind(run.id.to_string())
		.fetch_one(fixture.f.store.pool.fixture_driver())
		.await
		.unwrap();
		assert_eq!(notification_count, 1);
		worker.worker_once().await.unwrap();
	}
	assert_eq!(openai.calls_to("/responses").count(), 2);
	fixture.cleanup().await;
}
