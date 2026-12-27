//! A Run of an Agent that takes in an Agent Plugin lists the plugin's remote MCP server at its
//! first step, pins the tools it offers, asks for a Tool call approval before it calls a tool the
//! Agent did not declare Read-only, and ends its sessions when it finishes (ADR 0072, ADR 0073).
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use aidash_application::tenancy::{TEST_FIXTURE, TenancyScope};
use aidash_domain::agent_plugin::{
	self, AgentPluginRef, MCP_SCHEMA, PLUGIN_SCHEMA, PluginFile, PluginName, ServerName,
	model_alias, schema_digest,
};
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use aidash_server::{
	authorization::Authorization,
	domain::{Run, RunControlAction},
	federation::Federation,
	harness::Harness,
	registry::EntityRef,
};
use common::*;
use http::Method;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};
use reinhardt::test::stub::StubRouter;
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use serde_json::{Value, json};
use std::sync::{
	Arc, Mutex,
	atomic::{AtomicBool, Ordering::SeqCst},
};
#[path = "support/fixtures.rs"]
mod common;
#[path = "support/mcp.rs"]
mod mcp;

const PLUGIN: &str = "acme-tools";
const SERVER: &str = "docs";
const SOURCE: &str = "https://github.com/acme/tools/tree/0123456789abcdef0123456789abcdef01234567";

fn alias(tool: &str) -> String {
	model_alias(
		&PluginName::try_from(PLUGIN.to_owned()).unwrap(),
		&ServerName::try_from(SERVER.to_owned()).unwrap(),
		tool,
	)
}

/// The plugin copy whose `mcp.json` names one remote server at `url`.
fn plugin_files(url: &str) -> Vec<PluginFile> {
	let file = |path: &str, value: Value| PluginFile {
		path: path.to_owned(),
		bytes: value.to_string().into_bytes(),
	};
	vec![
		file(
			"plugin.json",
			json!({"$schema": PLUGIN_SCHEMA, "name": PLUGIN, "version": "1.0.0"}),
		),
		file(
			"mcp.json",
			json!({"$schema": MCP_SCHEMA, "mcpServers": {SERVER: {"type": "streamable-http", "url": url}}}),
		),
	]
}

/// Keeps the model's view of each request: the tools it was offered.
#[derive(Default)]
struct Model {
	only_tool: Mutex<Option<&'static str>>,
	sampling_unavailable: AtomicBool,
	sampling: Mutex<Vec<Value>>,
	offered: Mutex<Vec<Vec<String>>>,
}

impl Model {
	/// Calls every plugin tool the first time it can, the Read-only one first, then finishes.
	fn reply(&self, body: Value) -> MockResponse {
		if body["messages"][0]["content"] == "sampling-only-system" {
			assert!(body.get("tools").is_none());
			assert!(body.to_string().contains("Server sampling"));
			assert!(!body.to_string().contains("Look it up, then update it"));
			self.sampling.lock().unwrap().push(body);
			if self.sampling_unavailable.load(SeqCst) {
				return MockResponse::json(
					json!({"error":{"message":"sampling provider is unavailable"}}),
				)
				.with_status(503);
			}
			return MockResponse::json(
				json!({"choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":"sample completion"}}],"usage":{"prompt_tokens":2,"completion_tokens":3}}),
			);
		}

		let offered: Vec<String> = body["tools"]
			.as_array()
			.into_iter()
			.flatten()
			.filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
			.collect();
		self.offered.lock().unwrap().push(offered.clone());
		let context: Value = common::captured_context(&body);
		let called = context["history"]
			.as_array()
			.unwrap()
			.iter()
			.filter(|event| event["kind"] == "tool")
			.count();
		let only_tool = *self.only_tool.lock().unwrap();
		let calls: Vec<Value> = ["lookup", "update"]
			.into_iter()
			.filter(|name| only_tool.is_none_or(|only| *name == only))
			.map(alias)
			.filter(|name| offered.contains(name))
			.enumerate()
			.map(|(n, name)| {
				json!({"id":format!("call-{n}"),"type":"function","function":{"name":name,"arguments":json!({"q":format!("call {n}")}).to_string()}})
			})
			.collect();
		let message = if called == 0 && !calls.is_empty() {
			json!({"role":"assistant","content":null,"tool_calls":calls})
		} else {
			json!({"role":"assistant","content":"Completed with the plugin tools"})
		};
		MockResponse::json(
			json!({"choices":[{"index":0,"finish_reason":if message.get("tool_calls").is_some(){"tool_calls"}else{"stop"},"message":message}],"usage":{"prompt_tokens":1,"completion_tokens":1}}),
		)
	}
}

struct World {
	f: Federation,
	token: String,
	app: TestApplication,
	run: Run,
	mcp: Arc<mcp::FakeMcp>,
	model: Arc<Model>,
	/// Keeps the loopback servers up until the test ends.
	_mcp_server: reinhardt::test::fixtures::server::TestServerGuard,
	_provider: MockServiceWorker,
	url: String,
	schema: String,
	/// The digest of the stored plugin copy the Agent takes in.
	digest: String,
}

/// An Agent that takes in the plugin, whose `lookup` tool is declared Read-only, claimed by a
/// member under a policy that grants no direct permission to call a plugin tool. `down` points the
/// plugin's server at an address nothing listens on.
async fn world(fixture: ApplicationFixture, down: bool) -> World {
	world_with(fixture, down, None).await
}

/// The Tenant Secret value the secret-authenticated server expects.
const SECRET_VALUE: &str = "plugin-server-secret-954";

/// [`world`], where the server's settings also name `secret` and the Deployment holds Tenant
/// Secrets in PostgreSQL with one shared `docs-token` for the fixture's loopback host.
async fn world_with(fixture: ApplicationFixture, down: bool, secret: Option<Value>) -> World {
	let (mut f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let mcp = mcp::FakeMcp::new(vec![mcp::tool("lookup"), mcp::tool("update")]);
	let model = Arc::new(Model::default());
	let provider = MockServiceWorker::new();
	let handler = model.clone();
	provider.handle(
		rest::post("/v1/chat/completions")
			.respond_with(move |request| handler.reply(request.body_json().unwrap())),
	);
	provider.start().await;
	let endpoint = provider.url();
	f.store.keyless.permit_origin_of(&endpoint).unwrap();
	let router = mcp.routes(StubRouter::new()).into_server_router();
	let server = upstream_fixtures::upstream(Arc::new(router)).await;
	f.store.keyless.permit_origin_of(&server.url).unwrap();
	let mcp_url = if down {
		// An address that refused the connection: the listener is gone before the Run starts.
		let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = closed.local_addr().unwrap();
		drop(closed);
		let url = format!("http://{address}/mcp");
		f.store.keyless.permit_origin_of(&url).unwrap();
		url
	} else {
		format!("{}{}", server.url, mcp::PATH)
	};

	let mut policy = policy(f.config.deployment.as_str());
	require_tool_call_approval(&mut policy);
	tenant_root(&f, "acme").await;
	if secret.is_some() {
		let store = Arc::new(
			test_root(async |outside| {
				aidash_server::apps::identity::repositories::secret_store::PostgresStore::new(
					outside,
					f.store.control_pool.clone(),
					"11".repeat(32).into(),
					vec![],
				)
				.await
			})
			.await
			.unwrap(),
		);
		let service = Arc::new(aidash_application::tenant_secrets::Service {
			repository: Arc::new(
				aidash_server::apps::identity::repositories::tenant_secrets::NativeRepository {
					pool: f.store.control_pool.clone(),
				},
			),
			store: store.clone(),
			reader: Some(store),
			calls: None,
			fingerprint_key: Some("tenant-secret-fingerprint-at-least-32-bytes".into()),
			max_per_tenant: 64,
		});
		let host = reqwest::Url::parse(&endpoint)
			.unwrap()
			.host_str()
			.unwrap()
			.to_owned();
		aidash_server::database::test_root(async |outside| {
			service
				.put(
					outside,
					"acme",
					"docs-token",
					aidash_application::tenant_secrets::Put {
						expected_revision: 0,
						value: Some(SECRET_VALUE.into()),
						hosts: Some(vec![host]),
					},
					"fixture",
				)
				.await
		})
		.await
		.unwrap();
		f.store.tenant_secrets = Some(service);
		f.registry = f.registry.clone().with_tenant_secrets(true);
		// HTTP routes resolve the runtime the application injects.
		app.context.set_singleton(f.clone());
	}
	let deployment_administrator = &common::administrator_token(&f.store.pool).await;
	let (status, snapshot) = request(
		&app,
		deployment_administrator,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":0,"bundle":policy}),
	)
	.await;
	assert_eq!(status, 200, "initial policy: {snapshot}");

	// The copy is stored the way an import stores it; the Agent pins it by digest.
	let files = plugin_files(&mcp_url);
	let loaded = agent_plugin::load(&files).unwrap();
	let reference = AgentPluginRef::of(&loaded, SOURCE);
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let mut tx = f
		.store
		.pool
		.begin(&TenancyScope::Tenant(tenant.clone()))
		.await
		.unwrap();
	aidash_server::apps::registry::repositories::agent_plugins::insert(
		&mut *tx,
		SOURCE,
		&loaded,
		&files,
		&[],
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let lookup_digest = schema_digest(&mcp::schema());
	let mut server_settings =
		json!({"read_only":[{"name":"lookup","schema_digest":lookup_digest}]});
	if let Some(secret) = secret {
		server_settings["secret"] = secret;
	}
	let authorization = Authorization {
		pool: f.store.pool.clone(),
	};
	for (kind, id, config) in [
		(
			"model",
			"model",
			json!({"provider":"openai_compatible","model_id":"fixture","endpoint":format!("{endpoint}/v1"),"context_window":128000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}),
		),
		(
			"agent",
			"research",
			json!({
				"model":{"id":"model","version":"1.0.0"},
				"instructions":"Use the docs server","bindings":[],
				"remove_default":["file_search","file_read"],
				"agent_plugins":[reference],
				"agent_plugin_settings":{PLUGIN:{SERVER:server_settings}}
			}),
		),
	] {
		let entry = json!({"id":id,"version":"1.0.0","kind":kind,"name":{"en":id},"description":{"en":"fixture"},"capabilities":[],"languages":["en"],"schema":{"type":"object"},"config":config});
		test_root(async |outside| {
			f.registry
				.register(outside, &tenant, serde_json::from_value(entry).unwrap())
				.await
		})
		.await
		.unwrap();
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			authorization
				.set_catalog(
					outside,
					"acme",
					&aidash_domain::nodes::NodeName::derived("acme"),
					&EntityRef {
						id: id.into(),
						version: "1.0.0".into(),
					},
					0,
					true,
					"deployment_administrator",
				)
				.await
		}))
		.await
		.unwrap();
	}

	let token = common::subject_credential(&f.store, "acme", "alice").await;
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let (status, thread) = request(
		&app,
		&token,
		"POST",
		"/api/threads",
		json!({"title":"Plugin work","request":"Look it up, then update it","target_kind":"node",
			"target":{"id":node,"version":"1"}}),
	)
	.await;
	assert_eq!(status, 200, "{thread}");
	// Threads work in the Node's shared default Scratch Space (ADR 0162),
	// which exists before any Run reaches worker admission.
	let (status, spaces) = request(
		&app,
		&token,
		"GET",
		&format!("/api/scratch-spaces?node={node}"),
		json!(null),
	)
	.await;
	assert_eq!(status, 200, "{spaces}");
	assert!(
		spaces
			.as_array()
			.unwrap()
			.iter()
			.any(|space| space["is_default"] == true && space["node"] == node.as_str())
	);
	let task = &thread["task"];
	let (status, claimed) = request(
		&app,
		&token,
		"POST",
		&format!("/api/tasks/{}/claim", task["id"].as_str().unwrap()),
		json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}}),
	)
	.await;
	assert_eq!(status, 200, "{claimed}");
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	World {
		f,
		token,
		app,
		run,
		mcp,
		model,
		_mcp_server: server,
		_provider: provider,
		url,
		schema,
		digest: reference.digest.clone(),
	}
}

async fn step_until(harness: &Harness, world: &World, mut done: impl FnMut(&Run) -> bool) -> Run {
	for _ in 0..60 {
		harness.worker_once().await.unwrap();
		let current = aidash_server::database::test_root(async |outside| {
			world
				.f
				.store
				.run(outside, &TEST_FIXTURE, world.run.id)
				.await
		})
		.await
		.unwrap();
		if done(&current) {
			return current;
		}
	}
	let current = aidash_server::database::test_root(async |outside| {
		world
			.f
			.store
			.run(outside, &TEST_FIXTURE, world.run.id)
			.await
	})
	.await
	.unwrap();
	panic!(
		"the Run did not reach the expected state: phase={} error={:?} state={:?}",
		current.phase().as_str(),
		current.causes,
		current.state
	);
}

async fn events(world: &World, kind: &str) -> Vec<Value> {
	test_root(async |outside| {
		world
			.f
			.store
			.events(outside, &TEST_FIXTURE, 0, Some(world.run.thread_id), 1000)
			.await
	})
	.await
	.unwrap()
	.into_iter()
	.filter(|event| event.kind == kind)
	.map(|event| event.data)
	.collect()
}

fn results(run: &Run) -> Vec<(String, Value)> {
	run.context
		.events()
		.filter_map(|event| match event {
			aidash_server::context::ContextEvent::Tool { call, result, .. } => {
				Some((call.name.clone(), common::tool_receipt(result)))
			}
			_ => None,
		})
		.collect()
}

/// A crashed worker must also stop if a regression assertion unwinds the test.
struct WorkerTask(Option<tokio::task::JoinHandle<()>>);

impl WorkerTask {
	fn start(world: &World) -> Self {
		let harness = Harness {
			federation: world.f.clone(),
		};
		Self(Some(tokio::spawn(async move {
			loop {
				harness.worker_once().await.unwrap();
				tokio::time::sleep(std::time::Duration::from_millis(10)).await;
			}
		})))
	}

	async fn stop(mut self) {
		let worker = self.0.take().unwrap();
		worker.abort();
		let error = worker.await.expect_err("the worker was interrupted");
		assert!(error.is_cancelled(), "worker failed: {error}");
	}
}

impl Drop for WorkerTask {
	fn drop(&mut self) {
		if let Some(worker) = &self.0 {
			worker.abort();
		}
	}
}

async fn wait_for_run(world: &World, mut done: impl FnMut(&Run) -> bool) -> Run {
	tokio::time::timeout(std::time::Duration::from_secs(20), async {
		loop {
			let run = aidash_server::database::test_root(async |outside| {
				world
					.f
					.store
					.run(outside, &TEST_FIXTURE, world.run.id)
					.await
			})
			.await
			.unwrap();
			assert!(
				run.causes.current_wait.is_none(),
				"worker failed: {:?}",
				run.causes
			);
			if done(&run) {
				return run;
			}
			tokio::time::sleep(std::time::Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("the worker persisted the expected state")
}

fn resumed_tool(run: &Run) -> &aidash_domain::run_state::ToolCallState {
	use aidash_domain::{RunState, WaitingState, run_state::ResumeState};
	match &run.state {
		RunState::ToolCall(tool) => tool,
		RunState::Waiting(wait) => match wait.as_ref() {
			WaitingState::Human {
				resume: ResumeState::ToolCall(tool),
				..
			}
			| WaitingState::Approval { resume: tool, .. }
			| WaitingState::Reconciliation { resume: tool, .. } => tool,
			other => panic!("expected a suspended tool call: {other:?}"),
		},
		other => panic!("expected a tool call: {other:?}"),
	}
}

async fn round_journal(world: &World) -> Vec<aidash_server::store::Invocation> {
	use aidash_server::apps::execution::models::Invocation;
	use reinhardt::db::orm::Model;
	world
		.f
		.store
		.pool
		.atomic(&TEST_FIXTURE, async |tx| {
			Ok(Invocation::objects()
				.all()
				.all_with_executor(tx)
				.await
				.map_err(reinhardt::core::exception::Error::from)?
				.into_iter()
				.filter(|row| row.run_id() == world.run.id && row.tool == "mcp.round")
				.map(Into::into)
				.collect())
		})
		.await
		.unwrap()
}

async fn expire_worker_lease_and_admitted_approval(world: &World, approval: uuid::Uuid) -> Value {
	use aidash_server::apps::execution::{capabilities::models::CoreRecords, models::Run};
	use reinhardt::db::orm::Model;
	world
		.f
		.store
		.pool
		.atomic(&TEST_FIXTURE, async |tx| {
			let record = Run::objects().get(world.run.id).get_with_db(tx).await?;
			assert!(
				record.lease_owner.is_some(),
				"live callbacks retain their worker lease"
			);
			use aidash_server::apps::execution::models::RunLease;
			let mut lease = RunLease::objects()
				.get(world.run.id)
				.get_with_db(tx)
				.await?;
			lease.until = chrono::Utc::now() - chrono::Duration::seconds(1);
			RunLease::objects().update_with_conn(tx, &lease).await?;
			let mut admitted = CoreRecords::objects().get(approval).get_with_db(tx).await?;
			assert_eq!(admitted.kind, "tool_call");
			assert_eq!(admitted.state, "consumed");
			let consumed_at = admitted.data["consumed_at"].clone();
			assert!(consumed_at.is_string());
			admitted.expires_at = Some(chrono::Utc::now() - chrono::Duration::seconds(1));
			CoreRecords::objects()
				.update_with_conn(tx, &admitted)
				.await?;
			Ok(consumed_at)
		})
		.await
		.unwrap()
}

#[rstest::rstest]
#[tokio::test]
async fn a_run_pins_the_plugin_tools_asks_before_the_tool_that_is_not_read_only_and_closes_its_sessions(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
) {
	let world = world(fixture, false).await;
	let harness = Harness {
		federation: world.f.clone(),
	};

	let waiting = step_until(&harness, &world, |run| awaited_tool_call(run).is_some()).await;
	let pinned = events(&world, "execution.plugin_tools_pinned").await;
	assert_eq!(pinned.len(), 1, "{pinned:?}");
	assert_eq!(pinned[0]["skipped"], json!([]));
	assert_eq!(
		world.mcp.requests("tools/list").len(),
		2,
		"the initial pin and the read-only call each verify the schema"
	);
	let tools = &waiting.context.plugin_tools.as_ref().unwrap().servers[0].tools;
	assert_eq!(
		tools
			.iter()
			.map(|tool| (tool.name.as_str(), tool.read_only))
			.collect::<Vec<_>>(),
		[("lookup", true), ("update", false)]
	);

	let (approval, call) = awaited_tool_call(&waiting).unwrap();
	assert_eq!(call.name, alias("update"));
	assert_eq!(
		world.mcp.calls(),
		[("lookup".to_owned(), json!({"q":"call 0"}))],
		"nothing else ran before the decision"
	);
	let (status, inbox) = request(
		&world.app,
		&world.token,
		"GET",
		"/api/capabilities/approvals?state=pending&role=approver",
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{inbox}");
	let card = inbox["items"]
		.as_array()
		.unwrap()
		.iter()
		.find(|item| item["id"] == json!(approval))
		.unwrap_or_else(|| panic!("the approval is not pending: {inbox}"));
	assert_eq!(card["kind"], "tool_call");
	assert_eq!(
		card["tool"],
		format!("agent-plugin:{PLUGIN}/{SERVER}/update")
	);
	assert_eq!(
		card["plugin_tool"],
		json!({
			"plugin": PLUGIN,
			"server": SERVER,
			"tool": "update",
			"digest": waiting.context.plugin_tools.as_ref().unwrap().servers[0].digest,
		})
	);
	assert_eq!(card["operation"], "invoke");
	assert_eq!(card["call"]["name"], alias("update"));
	assert_eq!(card["call"]["arguments"], json!({"q":"call 1"}));
	assert_eq!(card["viewer_is_approver"], true);

	let (status, decided) =
		decide_tool_call(&world.app, &world.token, approval, "allow_once").await;
	assert_eq!(status, 200, "{decided}");
	let finished = step_until(&harness, &world, |run| run.phase().as_str() == "COMPLETED").await;

	assert_eq!(
		world.mcp.calls(),
		[
			("lookup".to_owned(), json!({"q":"call 0"})),
			("update".to_owned(), json!({"q":"call 1"})),
		]
	);
	let recorded = results(&finished);
	assert_eq!(
		recorded
			.iter()
			.map(|(name, _)| name.as_str())
			.collect::<Vec<_>>(),
		[alias("lookup"), alias("update")]
	);
	for (name, result) in &recorded {
		assert_eq!(result["isError"], false, "{name}: {result}");
		assert!(result["error"].is_null(), "{name}: {result}");
	}
	assert_eq!(
		world.mcp.requests("tools/list").len(),
		3,
		"both calls verify their pinned schemas on the retained session"
	);
	assert_eq!(world.mcp.sessions_issued(), 1);
	let (_, all) = request(
		&world.app,
		&world.token,
		"GET",
		"/api/capabilities/approvals",
		Value::Null,
	)
	.await;
	assert_eq!(all["items"][0]["state"], "consumed", "{all}");
	for offered in world.model.offered.lock().unwrap().iter() {
		assert!(offered.contains(&alias("lookup")) && offered.contains(&alias("update")));
	}

	for _ in 0..50 {
		if world.mcp.ended().len() == 1 {
			break;
		}
		tokio::time::sleep(std::time::Duration::from_millis(100)).await;
	}
	assert_eq!(world.mcp.ended(), ["session-1"]);
	let (url, schema, f) = (world.url.clone(), world.schema.clone(), world.f.clone());
	drop(world);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_run_continues_without_the_tools_of_a_server_that_is_down_and_the_event_lists_it(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
) {
	let world = world(fixture, true).await;
	let harness = Harness {
		federation: world.f.clone(),
	};

	let finished = step_until(&harness, &world, |run| run.phase().as_str() == "COMPLETED").await;

	let pinned = events(&world, "execution.plugin_tools_pinned").await;
	assert_eq!(pinned.len(), 1, "{pinned:?}");
	assert_eq!(
		pinned[0]["skipped"],
		json!([{"plugin": PLUGIN, "server": SERVER, "reason": "server_unavailable"}])
	);
	// No URL, header, detail or body reaches the event.
	let text = pinned[0].to_string();
	assert!(
		!text.contains("127.0.0.1") && !text.contains("unreachable"),
		"{text}"
	);
	let plugin_tools = finished.context.plugin_tools.as_ref().unwrap();
	assert!(plugin_tools.servers.is_empty());
	assert_eq!(plugin_tools.findings[0].finding.detail, "unreachable");
	for offered in world.model.offered.lock().unwrap().iter() {
		assert!(
			!offered.iter().any(|name| name.starts_with(PLUGIN)),
			"{offered:?}"
		);
	}
	assert!(results(&finished).is_empty());
	assert_eq!(world.mcp.sessions_issued(), 0);
	let (url, schema, f) = (world.url.clone(), world.schema.clone(), world.f.clone());
	drop(world);
	cleanup(f, &url, &schema).await;
}

/// A 429 leaves the lookup pending. It delivers one result on recovery and
/// pauses the Run if the outage reaches its deadline.
#[rstest::rstest]
#[case::recovers(true)]
#[case::exhausted(false)]
#[tokio::test]
async fn a_rate_limited_plugin_call_recovers_or_pauses_after_the_outage(
	#[case] recovers: bool,
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
) {
	let world = world(fixture, false).await;
	*world.model.only_tool.lock().unwrap() = Some("lookup");
	world.mcp.set_rate_limited(true);
	let harness = Harness {
		federation: world.f.clone(),
	};

	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
	let short_retries = aidash_domain::semantic::OUTAGE_RETRIES;
	let mut retries = Vec::new();
	let finished = loop {
		let step_started = chrono::Utc::now();
		harness.worker_once().await.unwrap();
		let current = aidash_server::database::test_root(async |outside| {
			world
				.f
				.store
				.run(outside, &TEST_FIXTURE, world.run.id)
				.await
		})
		.await
		.unwrap();
		if current.phase().as_str() == "COMPLETED" || current.control.as_str() == "PAUSED" {
			break current;
		}
		assert!(
			!matches!(current.phase().as_str(), "FAILED" | "CANCELLED"),
			"error={:?} state={:?}",
			current.causes,
			current.state
		);
		if let Some(retry) = &current.recovery.retry
			&& retries.last() != Some(&retry.count)
		{
			assert!(retry.at > step_started);
			retries.push(retry.count);
			if recovers {
				world.mcp.set_rate_limited(false);
			}
			let expire_outage = !recovers && retry.count > short_retries;
			if expire_outage {
				assert!(retry.at >= step_started + chrono::Duration::minutes(4));
			}
			// Advance the persisted clocks after observing the real schedule.
			// The next worker pass still owns delivery and outage settlement.
			let pending = Expr::col("pending").into();
			let pending = if expire_outage {
				fixture_json_set(
					pending,
					&["recovery", "outage", "started_at"],
					json!(step_started - aidash_domain::run_state::OUTAGE_BOUND),
				)
			} else {
				pending
			};
			let pending = fixture_json_set(
				pending,
				&["recovery", "retry", "at"],
				json!(chrono::Utc::now()),
			);
			let mut tx = world.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
			update_fixture_pending(&mut tx, current.id, pending).await;
			tx.commit().await.unwrap();
		}
		assert!(tokio::time::Instant::now() < deadline, "{current:?}");
	};

	let attempts = world.mcp.requests("tools/call");
	let retry_count = if recovers { 1 } else { short_retries + 1 };
	assert_eq!(attempts.len(), retry_count as usize + 1, "{attempts:?}");
	assert!(attempts.iter().all(|params| params["name"] == "lookup"));
	assert_eq!(retries, (1..=retry_count).collect::<Vec<_>>());
	let recorded = results(&finished);
	if recovers {
		assert_eq!(finished.phase().as_str(), "COMPLETED");
		assert_eq!(recorded.len(), 1, "{recorded:?}");
		assert_eq!(recorded[0].0, alias("lookup"));
		assert_eq!(recorded[0].1["isError"], false, "{recorded:?}");
		assert_eq!(recorded[0].1["content"][0]["text"], r#"{"q":"call 0"}"#);
		assert!(
			finished.causes.current_wait.is_none(),
			"{:?}",
			finished.causes
		);
	} else {
		assert_eq!(finished.control.as_str(), "PAUSED");
		assert!(recorded.is_empty(), "{recorded:?}");
		assert!(
			finished
				.causes
				.wait_detail()
				.is_some_and(|error| error.contains("HTTP 429"))
		);
	}
	let (url, schema, f) = (world.url.clone(), world.schema.clone(), world.f.clone());
	drop(world);
	cleanup(f, &url, &schema).await;
}

/// A POST that carries its own Idempotency-Key, as the registration routes require.
async fn post_keyed(world: &World, path: &str, body: Value) -> (u16, Value) {
	let response = world
		.app
		.api_http
		.request(Method::POST, path)
		.header("Authorization", format!("Bearer {}", world.token))
		.header("Idempotency-Key", uuid::Uuid::new_v4().to_string())
		.json(&body)
		.send()
		.await
		.unwrap();
	(
		response.status_code(),
		serde_json::from_slice(response.body()).unwrap_or(Value::Null),
	)
}

/// Adds `policy` to the Tenant's bundle.
async fn add_policy(world: &World, policy: Value) {
	let authorization = Authorization {
		pool: world.f.store.pool.clone(),
	};
	let snapshot = aidash_server::database::test_root(async |outside| {
		authorization.snapshot(outside, "acme").await
	})
	.await
	.unwrap();
	let mut bundle = serde_json::to_value(snapshot.bundle).unwrap();
	bundle["policies"].as_array_mut().unwrap().push(policy);
	authorization
		.replace(
			"acme",
			snapshot.revision,
			serde_json::from_value(bundle).unwrap(),
			"deployment_administrator",
		)
		.await
		.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn secret_readiness_reports_a_plugin_servers_shared_secret(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
) {
	let world = world_with(fixture, false, Some(json!({"name":"docs-token"}))).await;
	let readiness = async || {
		let (status, facts) = request(
			&world.app,
			&world.token,
			"GET",
			"/api/registry/research/1.0.0/secret-readiness",
			json!(null),
		)
		.await;
		assert_eq!(status, 200, "{facts}");
		facts
			.as_array()
			.unwrap()
			.iter()
			.find(|fact| fact["item"] == format!("{PLUGIN}/{SERVER}"))
			.cloned()
			.unwrap_or_else(|| panic!("no plugin server fact: {facts}"))
	};

	let ready = readiness().await;
	let service = world.f.store.tenant_secrets.clone().unwrap();
	let stored = service.get("acme", "docs-token").await.unwrap();
	test_root(async |outside| {
		service
			.delete(outside, "acme", "docs-token", stored.revision, "fixture")
			.await
	})
	.await
	.unwrap();
	let missing = readiness().await;

	assert_eq!(ready["kind"], "agent_plugin_server");
	assert_eq!(ready["tenant_secret_name"], "docs-token");
	assert_eq!(ready["status"], "ready");
	assert_eq!(missing["status"], "secret_missing");
	let (url, schema, f) = (world.url.clone(), world.schema.clone(), world.f.clone());
	drop(world);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn registering_an_agent_needs_secret_use_on_a_shared_plugin_server_secret(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
) {
	let world = world_with(fixture, false, Some(json!({"name":"docs-token"}))).await;
	// alice may create Agents but may not use any Tenant Secret.
	add_policy(
		&world,
		json!({"id":"no-secret-use","effect":"deny","subjects":{"ids":["alice"]},
			"actions":["secret.use"],"resources":{"kinds":["*"]}}),
	)
	.await;
	let (status, stored) = request(
		&world.app,
		&world.token,
		"GET",
		"/api/registry/research/1.0.0",
		json!(null),
	)
	.await;
	assert_eq!(status, 200, "{stored}");
	let copy = |id: &str, owner: Option<&str>| {
		let mut entry = json!({"id":id,"version":"1.0.0","kind":"agent",
			"name":{"en":id},"description":{"en":"fixture"},"capabilities":[],"languages":["en"],
			"schema":{"type":"object"},"config":stored["config"].clone()});
		if let Some(owner) = owner {
			entry["config"]["agent_plugin_settings"][PLUGIN][SERVER]["secret"]["owner"] =
				json!(owner);
		}
		entry
	};

	let (shared, refused) = post_keyed(&world, "/api/registry", copy("shared-copy", None)).await;
	let (personal_agent, personal_refused) = post_keyed(
		&world,
		"/api/agents/personal",
		json!({"entry": copy("", None), "documents": [{"name":"notes.pdf",
			"media_type":"application/pdf","text":"Fixture reference."}]}),
	)
	.await;
	let (personal_only, accepted) = post_keyed(
		&world,
		"/api/registry",
		copy("personal-only-copy", Some("personal")),
	)
	.await;

	assert_eq!(shared, 403, "{refused}");
	assert_eq!(personal_agent, 403, "{personal_refused}");
	// A personal-only server secret names only each person's own row.
	assert_eq!(personal_only, 200, "{accepted}");
	let (url, schema, f) = (world.url.clone(), world.schema.clone(), world.f.clone());
	drop(world);
	cleanup(f, &url, &schema).await;
}

/// The personal secret value alice keeps under the shared secret's name.
const PERSONAL_VALUE: &str = "alice-personal-secret-954";

/// The number of rows of every table in the public schema, by table.
async fn row_counts(world: &World) -> std::collections::BTreeMap<String, i64> {
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let driver = world.f.store.pool.fixture_driver();
	let tables: Vec<(String,)> = sqlx::query_as(
		&Query::select()
			.expr(Expr::col("tablename").cast_as(Alias::new("text")))
			.from(Alias::new("pg_tables"))
			.and_where(Expr::col("schemaname").eq(Expr::value("public")))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(driver)
	.await
	.unwrap();
	let mut counts = std::collections::BTreeMap::new();
	for (table,) in tables {
		let (count,): (i64,) = sqlx::query_as(
			&Query::select()
				.expr(Expr::cust("count(*)"))
				.from(Alias::new(&table))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(driver)
		.await
		.unwrap();
		counts.insert(table, count);
	}
	counts
}

#[rstest::rstest]
#[tokio::test]
async fn attaching_lists_a_servers_tools_with_the_persons_own_secret_only_and_stores_nothing(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
) {
	// Only the shared `docs-token` exists at first.
	let world = world_with(
		fixture,
		false,
		Some(json!({"name":"docs-token","header":"X-Api-Key"})),
	)
	.await;
	world.mcp.record_header("x-api-key");
	let list = |owner: &str| {
		json!({"digest": world.digest, "server": SERVER,
			"secret": {"name":"docs-token","header":"X-Api-Key","owner":owner}})
	};
	let before = row_counts(&world).await;

	// Whatever the request says, the shared value is never sent.
	let (shared_status, shared) = request(
		&world.app,
		&world.token,
		"POST",
		"/api/agent-plugins/tools",
		list("any"),
	)
	.await;
	assert_eq!(shared_status, 200, "{shared}");
	assert_eq!(
		shared,
		json!({"outcome":"unavailable","reason":"secret_unavailable"})
	);
	assert_eq!(world.mcp.request_count(), 0);
	let after_refusal = row_counts(&world).await;

	// With a personal secret of that name, the listing carries it.
	test_root(async |outside| {
		world
			.f
			.store
			.tenant_secrets
			.as_ref()
			.unwrap()
			.put_owned(
				outside,
				"acme",
				Some("alice"),
				"docs-token",
				aidash_application::tenant_secrets::Put {
					expected_revision: 0,
					value: Some(PERSONAL_VALUE.into()),
					hosts: Some(vec!["127.0.0.1".into()]),
				},
				"alice",
			)
			.await
	})
	.await
	.unwrap();
	let with_personal = row_counts(&world).await;
	let (status, listed) = request(
		&world.app,
		&world.token,
		"POST",
		"/api/agent-plugins/tools",
		list("any"),
	)
	.await;
	let after_listing = row_counts(&world).await;

	assert_eq!(status, 200, "{listed}");
	assert_eq!(listed["outcome"], "listed", "{listed}");
	let digest = schema_digest(&mcp::schema());
	assert_eq!(
		listed["tools"],
		json!([{"name":"lookup","schema_digest":digest},{"name":"update","schema_digest":digest}])
	);
	let credentials = world.mcp.credentials();
	assert!(!credentials.is_empty());
	assert!(
		credentials
			.iter()
			.all(|value| value.as_deref() == Some(PERSONAL_VALUE)),
		"{credentials:?}"
	);
	// Neither a refused nor a successful listing writes a row anywhere: no receipt, declaration
	// or invocation is kept. Only the authorization audit records the access decision.
	let stored = |mut counts: std::collections::BTreeMap<String, i64>| {
		counts.remove("authorization_decisions");
		counts
	};
	assert_eq!(stored(before), stored(after_refusal));
	assert_eq!(stored(with_personal), stored(after_listing));
	let (status, stored) = request(
		&world.app,
		&world.token,
		"GET",
		"/api/registry/research/1.0.0",
		json!(null),
	)
	.await;
	assert_eq!(status, 200, "{stored}");
	assert_eq!(
		stored["config"]["agent_plugin_settings"][PLUGIN][SERVER]["read_only"],
		json!([{"name":"lookup","schema_digest":digest}])
	);
	let (url, schema, f) = (world.url.clone(), world.schema.clone(), world.f.clone());
	drop(world);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn listing_a_plugin_servers_tools_needs_registry_create_on_agents(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
) {
	let world = world(fixture, false).await;
	let authorization = Authorization {
		pool: world.f.store.pool.clone(),
	};
	let snapshot = aidash_server::database::test_root(async |outside| {
		authorization.snapshot(outside, "acme").await
	})
	.await
	.unwrap();
	let mut bundle = serde_json::to_value(snapshot.bundle).unwrap();
	bundle["subjects"]["bob"] = json!({"kind":"user"});
	bundle["policies"]
		.as_array_mut()
		.unwrap()
		.push(json!({"id":"no-registry-create",
		"effect":"deny","subjects":{"ids":["bob"]},"actions":["registry.create"],
		"resources":{"kinds":["*"]}}));
	authorization
		.replace(
			"acme",
			snapshot.revision,
			serde_json::from_value(bundle).unwrap(),
			"deployment_administrator",
		)
		.await
		.unwrap();
	let bob = common::subject_credential(&world.f.store, "acme", "bob").await;

	let (status, body) = request(
		&world.app,
		&bob,
		"POST",
		"/api/agent-plugins/tools",
		json!({"digest": world.digest, "server": SERVER}),
	)
	.await;

	assert_eq!(status, 403, "{body}");
	assert_eq!(world.mcp.request_count(), 0);
	let (url, schema, f) = (world.url.clone(), world.schema.clone(), world.f.clone());
	drop(world);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_server_without_oauth_receives_the_named_secret_in_its_header_on_every_request(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
) {
	let world = world_with(
		fixture,
		false,
		Some(json!({"name":"docs-token","header":"X-Api-Key"})),
	)
	.await;
	world.mcp.record_header("x-api-key");
	let harness = Harness {
		federation: world.f.clone(),
	};

	let finished = step_until(&harness, &world, |run| run.context.plugin_tools.is_some()).await;

	let plugin_tools = finished.context.plugin_tools.as_ref().unwrap();
	assert!(plugin_tools.findings.is_empty(), "{plugin_tools:?}");
	assert_eq!(plugin_tools.servers.len(), 1);
	let credentials = world.mcp.credentials();
	assert!(!credentials.is_empty());
	assert!(
		credentials
			.iter()
			.all(|value| value.as_deref() == Some(SECRET_VALUE)),
		"{credentials:?}"
	);
	let (url, schema, f) = (world.url.clone(), world.schema.clone(), world.f.clone());
	drop(world);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_required_personal_secret_the_person_lacks_leaves_the_server_out_without_a_request(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
) {
	// Only the shared `docs-token` exists; the definition refuses it.
	let world = world_with(
		fixture,
		false,
		Some(json!({"name":"docs-token","owner":"personal"})),
	)
	.await;
	let harness = Harness {
		federation: world.f.clone(),
	};

	let finished = step_until(&harness, &world, |run| run.context.plugin_tools.is_some()).await;

	let plugin_tools = finished.context.plugin_tools.as_ref().unwrap();
	assert!(plugin_tools.servers.is_empty());
	assert_eq!(plugin_tools.findings.len(), 1, "{plugin_tools:?}");
	assert_eq!(
		plugin_tools.findings[0].finding.detail,
		"secret_unavailable"
	);
	// The server never received an unauthenticated request in the secret's place.
	assert_eq!(world.mcp.sessions_issued(), 0);
	assert_eq!(world.mcp.request_count(), 0);
	let (url, schema, f) = (world.url.clone(), world.schema.clone(), world.f.clone());
	drop(world);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[case::cancel(None, false, RunControlAction::Cancel)]
#[case::pause_store(None, false, RunControlAction::Pause)]
#[case::pause_subject_control(Some("control"), false, RunControlAction::Pause)]
#[case::pause_administrator_safety_stop(Some("management"), true, RunControlAction::Pause)]
#[case::pause_subject_management(Some("management"), false, RunControlAction::Pause)]
#[tokio::test]
async fn a_paused_or_cancelled_run_ends_its_retained_sessions_after_control_commits(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
	#[case] endpoint: Option<&str>,
	#[case] administrator: bool,
	#[case] action: RunControlAction,
) {
	let world = world(fixture, false).await;
	let harness = Harness {
		federation: world.f.clone(),
	};
	step_until(&harness, &world, |run| awaited_tool_call(run).is_some()).await;
	assert_eq!(world.mcp.sessions_issued(), 1);
	assert!(world.mcp.ended().is_empty());

	if let Some(endpoint) = endpoint {
		let (status, body) = if administrator {
			// A Deployment Administrator stops a Run only through the content-free
			// Safety Stop (ADR 0101), which names the Tenant and a revision.
			let response = world
				.app
				.api_http
				.request(
					"POST".parse().unwrap(),
					&format!("/api/executions/{}/{endpoint}", world.run.id),
				)
				.header(
					"Authorization",
					format!(
						"Bearer {}",
						common::administrator_token(&world.f.store.pool).await
					),
				)
				.header("Idempotency-Key", uuid::Uuid::new_v4().to_string())
				.json(&json!({
					"tenant": "acme",
					"action": action,
					"expected_control_revision": 0,
					"reason": "runaway spend",
				}))
				.send()
				.await
				.unwrap();
			let text = String::from_utf8_lossy(response.body()).into_owned();
			(
				response.status_code(),
				serde_json::from_str(&text).unwrap_or(Value::String(text)),
			)
		} else {
			request(
				&world.app,
				&world.token,
				"POST",
				&format!("/api/executions/{}/{endpoint}", world.run.id),
				json!({"action":action}),
			)
			.await
		};
		assert_eq!(status, 200, "{body}");
	} else {
		world
			.f
			.store
			.control(&TEST_FIXTURE, world.run.id, action)
			.await
			.unwrap();
	}
	if action == RunControlAction::Cancel {
		step_until(&harness, &world, |run| run.phase().as_str() == "CANCELLED").await;
	}
	let controlled = aidash_server::database::test_root(async |outside| {
		world
			.f
			.store
			.run(outside, &TEST_FIXTURE, world.run.id)
			.await
	})
	.await
	.unwrap();
	assert_eq!(controlled.control, action.control());
	// A pause runs no worker: control must close the quiet retained session itself.
	for _ in 0..50 {
		if world.mcp.ended().len() == 1 {
			break;
		}
		tokio::time::sleep(std::time::Duration::from_millis(100)).await;
	}
	assert_eq!(world.mcp.ended(), ["session-1"]);
	assert_eq!(
		world.mcp.calls(),
		[("lookup".to_owned(), json!({"q":"call 0"}))],
		"the call that waited for its approval never ran"
	);
	let (url, schema, f) = (world.url.clone(), world.schema.clone(), world.f.clone());
	drop(world);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn modern_inputs_release_the_lease_resume_serially_and_charge_each_sampling_request_once(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
) {
	use aidash_domain::{RunState, WaitingState};
	let world = world(fixture, false).await;
	world.mcp.modern_inputs(json!({
        "a-form":{"method":"elicitation/create","params":{"mode":"form","message":"Choose a label","requestedSchema":{"type":"object","properties":{"label":{"type":"string","enum":["ok","no"]}},"required":["label"]}}},
        "b-sample":{"method":"sampling/createMessage","params":{"messages":[{"role":"user","content":{"type":"text","text":"Server sampling"}}],"systemPrompt":"sampling-only-system","maxTokens":32,"includeContext":"allServers"}},
        "c-sample":{"method":"sampling/createMessage","params":{"messages":[{"role":"user","content":{"type":"text","text":"Server sampling"}}],"systemPrompt":"sampling-only-system","maxTokens":32}}
    }));
	let harness = Harness {
		federation: world.f.clone(),
	};
	let waiting = step_until(&harness, &world, |run| matches!(&run.state, RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::Human { .. }))).await;
	let RunState::Waiting(wait) = &waiting.state else {
		unreachable!()
	};
	let WaitingState::Human { request_id, .. } = wait.as_ref() else {
		unreachable!()
	};
	assert_eq!(world.mcp.calls().len(), 1);
	assert!(world.model.sampling.lock().unwrap().is_empty());
	let (status, value) = request(
		&world.app,
		&world.token,
		"POST",
		&format!("/api/human-requests/{request_id}/answer"),
		json!({"action":"accept","content":{"label":"ok"}}),
	)
	.await;
	assert_eq!(status, 200, "{value}");
	let waiting = step_until(&harness, &world, |run| awaited_tool_call(run).is_some()).await;
	let (sampling, _) = awaited_tool_call(&waiting).unwrap();
	let (_, inbox) = request(
		&world.app,
		&world.token,
		"GET",
		"/api/capabilities/approvals?state=pending&role=approver",
		Value::Null,
	)
	.await;
	let card = inbox["items"]
		.as_array()
		.unwrap()
		.iter()
		.find(|card| card["id"] == json!(sampling))
		.unwrap();
	assert_eq!(card["kind"], "sampling");
	assert_eq!(card["sampling"]["system_prompt"], "sampling-only-system");
	assert_eq!(card["sampling"]["max_tokens"], 32);
	assert_eq!(world.mcp.calls().len(), 1);
	let (status, value) = request(&world.app, &world.token, "POST", &format!("/api/capabilities/approvals/{sampling}/decide"), json!({"idempotency_key":uuid::Uuid::new_v4(),"expected_revision":card["revision"],"choice":"allow_run","targets":card["targets"],"expires_at":chrono::Utc::now()+chrono::Duration::minutes(10)})).await;
	assert_eq!(status, 200, "{value}");
	let after = step_until(&harness, &world, |run| {
		awaited_tool_call(run).is_some() && results(run).len() == 1
	})
	.await;
	assert_eq!(world.model.sampling.lock().unwrap().len(), 2);
	let calls = world.mcp.requests("tools/call");
	assert_eq!(calls.len(), 2);
	assert_eq!(calls[1]["arguments"], calls[0]["arguments"]);
	assert_eq!(
		calls[1]["inputResponses"]["a-form"]["content"]["label"],
		"ok"
	);
	assert_eq!(
		calls[1]["inputResponses"]["b-sample"]["content"]["text"],
		"sample completion"
	);
	assert_eq!(
		events(&world, "inference.accepted").await.len(),
		3,
		"ordinary model response and two separately journaled samples"
	);
	assert_eq!(results(&after).len(), 1);
	assert_eq!(world.mcp.sessions_issued(), 0);

	// A real Native worker stores the current structured contract in the
	// database for the Run step and both of its samples. The step records the
	// Native revision pinned at admission (4); a sample renders no Native
	// history, so it keeps the original Native number (3, #1627).
	let mut versions: Vec<(i32, i32)> = sqlx::query_as(
		&Query::select()
			.columns(["projection_version", "harness_contract"])
			.from("inference_usage")
			.and_where(Expr::col("run_id").eq(Expr::value(world.run.id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(world.f.store.pool.fixture_driver())
	.await
	.unwrap();
	versions.sort_unstable();
	assert_eq!(versions, [(3, 5), (3, 5), (4, 5)]);

	let provenance: Vec<(uuid::Uuid, Option<uuid::Uuid>, Option<uuid::Uuid>, String)> =
		sqlx::query_as(
			"SELECT m.stint_id, a.stint_id, u.stint_id, m.outcome
		 FROM model_calls m JOIN inference_attempts a ON a.model_call_id = m.id
		 JOIN inference_usage u ON u.model_call_id = m.id
		 WHERE m.run_id = $1 AND m.purpose = 'mcp_sampling' ORDER BY m.started_at, m.id",
		)
		.bind(world.run.id)
		.fetch_all(world.f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(provenance.len(), 2);
	assert_eq!(provenance[0].0, provenance[1].0);
	assert!(
		provenance
			.iter()
			.all(|row| row.1.is_none() && row.2.is_none() && row.3 == "accepted")
	);
	let spend: i64 = sqlx::query_scalar(
		"SELECT COALESCE(SUM(b.unpriced_calls), 0)::bigint
		 FROM budget_spend b JOIN task_executions r ON r.tenant = b.tenant AND r.node = b.node
		 JOIN authorization_execution e ON e.run_id = r.id AND e.root_subject = b.root_subject
		 WHERE r.id = $1",
	)
	.bind(world.run.id)
	.fetch_one(world.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(
		spend, 3,
		"the model step and both samples reach the Run's Budget ledger"
	);

	// A crash can leave the earlier input checkpoint after both accepted
	// sampling responses have committed. Reuse those responses even when the
	// approval later expires; neither the provider nor the wire call repeats.
	world
		.f
		.store
		.pool
		.atomic(&TEST_FIXTURE, async |tx| {
			use aidash_server::apps::execution::{
				capabilities::models::CoreRecords, models::Run as RunRecord,
			};
			use reinhardt::db::orm::Model;
			let mut approval = CoreRecords::objects().get(sampling).get_with_db(tx).await?;
			approval.expires_at = Some(chrono::Utc::now() - chrono::Duration::seconds(1));
			CoreRecords::objects()
				.update_with_conn(tx, &approval)
				.await?;
			let mut record = RunRecord::objects()
				.get(world.run.id)
				.get_with_db(tx)
				.await?;
			record.phase = serde_json::from_value(json!(waiting.phase()))?;
			let pending = waiting.stored_pending().unwrap();
			let context = serde_json::to_value(&waiting.context)?;
			aidash_server::database::lock_order::execute_update_for_mode(
				tx,
				aidash_server::database::lock_order::LockResource::TaskExecutions,
				vec![aidash_server::database::lock_order::LockKey::Uuid(
					record.id,
				)],
				aidash_server::database::lock_order::LockMode::NoKeyUpdate,
				true,
				|update| {
					update
						.value("phase", waiting.phase().as_str())
						.value("pending", pending)
						.value("context", context)
						.value_expr(
							reinhardt::query::Alias::new("lease_owner"),
							reinhardt::query::Expr::null(),
						)
						.value("ledger_worker_ready", true)
						.and_where(
							reinhardt::query::Expr::col("id")
								.eq(reinhardt::query::Expr::value(record.id)),
						);
				},
			)
			.await?;
			{
				use aidash_server::apps::execution::models::RunLease;
				RunLease::objects()
					.filter(RunLease::field_run_id().eq(world.run.id))
					.delete_with_conn(tx)
					.await?;
			}
			Ok(())
		})
		.await
		.unwrap();
	let recovered = step_until(&harness, &world, |run| results(run).len() == 1).await;
	assert_eq!(results(&recovered), results(&after));
	assert_eq!(world.model.sampling.lock().unwrap().len(), 2);
	assert_eq!(world.mcp.requests("tools/call").len(), 2);
	assert_eq!(events(&world, "inference.accepted").await.len(), 3);
	let pool = world.f.store.pool.fixture_driver();
	let stint_id = provenance[0].0;
	let (tenant, agent, version, node, started): (
		String,
		String,
		String,
		String,
		chrono::DateTime<chrono::Utc>,
	) = sqlx::query_as(
		&Query::select()
			.columns(["tenant", "agent_id", "agent_version", "node", "started_at"])
			.from("stints")
			.and_where(Expr::col("id").eq(Expr::value(stint_id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(pool)
	.await
	.unwrap();

	// One Stint spans two Model Call pages. Older Stints fill the first Stint
	// page, so the sampled calls still need their actual owner on both pages.
	let mut calls = Query::insert();
	calls.into_table("model_calls").columns(
		[
			"id",
			"tenant",
			"node",
			"run_id",
			"stint_id",
			"purpose",
			"model_id",
			"model_version",
			"request_digest",
			"started_at",
		]
		.map(Alias::new),
	);
	let mut stints = Query::insert();
	stints.into_table("stints").columns(
		[
			"id",
			"tenant",
			"run_id",
			"agent_id",
			"agent_version",
			"node",
			"started_at",
			"ended_at",
			"end_reason",
		]
		.map(Alias::new),
	);
	let digest = format!("sha256:{}", "0".repeat(64));
	let now = chrono::Utc::now();
	// This Stint sorts after the first 100 older Stints, but its only call
	// sorts before the synthetic calls on the first call page.
	let single_stint = uuid::Uuid::new_v4();
	let single_call = uuid::Uuid::new_v4();
	for _ in 0..101 {
		calls.values_panic([
			Expr::value(uuid::Uuid::new_v4()),
			Expr::value(tenant.clone()),
			Expr::value(node.clone()),
			Expr::value(world.run.id),
			Expr::value(stint_id),
			Expr::value("mcp_sampling"),
			Expr::value("fixture"),
			Expr::value("1"),
			Expr::value(digest.clone()),
			Expr::value(now + chrono::TimeDelta::hours(1)),
		]);
		stints.values_panic([
			Expr::value(uuid::Uuid::new_v4()),
			Expr::value(tenant.clone()),
			Expr::value(world.run.id),
			Expr::value(agent.clone()),
			Expr::value(version.clone()),
			Expr::value(node.clone()),
			Expr::value(started - chrono::TimeDelta::days(1)),
			Expr::value(started - chrono::TimeDelta::hours(1)),
			Expr::value("waiting"),
		]);
	}
	stints.values_panic([
		Expr::value(single_stint),
		Expr::value(tenant.clone()),
		Expr::value(world.run.id),
		Expr::value(agent),
		Expr::value(version),
		Expr::value(node.clone()),
		Expr::value(now),
		Expr::value(now),
		Expr::value("waiting"),
	]);
	calls.values_panic([
		Expr::value(single_call),
		Expr::value(tenant),
		Expr::value(node),
		Expr::value(world.run.id),
		Expr::value(single_stint),
		Expr::value("mcp_sampling"),
		Expr::value("fixture"),
		Expr::value("1"),
		Expr::value(digest),
		Expr::value(now),
	]);
	// The single call names a Stint inserted here, so Stints go first.
	sqlx::query(&stints.to_string(PostgresQueryBuilder))
		.execute(pool)
		.await
		.unwrap();
	sqlx::query(&calls.to_string(PostgresQueryBuilder))
		.execute(pool)
		.await
		.unwrap();
	let mut seen_stints = std::collections::BTreeSet::new();
	let mut seen = std::collections::BTreeSet::new();
	for (offset, expected_calls) in [(0, 100), (100, 4), (200, 0)] {
		let (status, page) = request(
			&world.app,
			&world.token,
			"GET",
			&format!("/api/executions/{}?offset={offset}", world.run.id),
			Value::Null,
		)
		.await;
		assert_eq!(status, 200, "{page}");
		let stints = page["stints"].as_array().unwrap();
		let calls: Vec<_> = stints
			.iter()
			.flat_map(|stint| {
				stint["model_calls"]
					.as_array()
					.unwrap()
					.iter()
					.map(move |call| (stint, call))
			})
			.collect();
		assert_eq!(calls.len(), expected_calls);
		let retained_owners: std::collections::BTreeSet<_> = calls
			.iter()
			.map(|(stint, _)| stint["id"].as_str().unwrap())
			.collect();
		for stint in stints {
			let id = stint["id"].as_str().unwrap();
			assert!(
				seen_stints.insert(id.to_owned()) || retained_owners.contains(id),
				"Stint {id} reappeared with no calls at offset {offset}"
			);
		}
		assert!(stints.len() <= 100 + retained_owners.len());
		if offset == 0 {
			assert_eq!(stints.len(), 100 + retained_owners.len());
		}
		for (stint, call) in calls {
			assert_eq!(stint["id"], call["owner"]["stint_id"]);
			assert!(seen.insert(call["id"].as_str().unwrap().to_owned()));
		}
	}
	// Each cursor can be advanced by itself. Equal timestamps within both
	// streams exercise the ID tie-breaker at the page boundary.
	let path = format!("/api/executions/{}", world.run.id);
	let (status, first) = request(&world.app, &world.token, "GET", &path, Value::Null).await;
	assert_eq!(status, 200, "{first}");
	let mut cursor_calls = std::collections::BTreeSet::new();
	let mut cursor_stints = std::collections::BTreeSet::new();
	for (parameter, next, expected_stints, expected_calls) in [
		(None, None, 102, 100),
		(
			Some("stints_after"),
			Some("next_stints_after"),
			seen_stints.len() - 102,
			0,
		),
		(
			Some("model_calls_after"),
			Some("next_model_calls_after"),
			1,
			4,
		),
	] {
		let page = if let (Some(parameter), Some(next)) = (parameter, next) {
			let cursor = first[next].as_str().unwrap();
			let cursor =
				percent_encoding::utf8_percent_encode(cursor, percent_encoding::NON_ALPHANUMERIC);
			let (status, page) = request(
				&world.app,
				&world.token,
				"GET",
				&format!("{path}?{parameter}={cursor}"),
				Value::Null,
			)
			.await;
			assert_eq!(status, 200, "{page}");
			assert!(page.get("next_stints_after").is_none());
			assert!(page.get("next_model_calls_after").is_none());
			page
		} else {
			first.clone()
		};
		let stints = page["stints"].as_array().unwrap();
		assert_eq!(stints.len(), expected_stints);
		let mut call_count = 0;
		for stint in stints {
			let id = stint["id"].as_str().unwrap();
			let calls = stint["model_calls"].as_array().unwrap();
			assert!(cursor_stints.insert(id.to_owned()) || !calls.is_empty());
			call_count += calls.len();
			for call in calls {
				assert_eq!(stint["id"], call["owner"]["stint_id"]);
				assert!(cursor_calls.insert(call["id"].as_str().unwrap().to_owned()));
			}
		}
		assert_eq!(call_count, expected_calls);
	}
	assert_eq!(cursor_stints, seen_stints);
	assert_eq!(cursor_calls, seen);
	assert!(cursor_calls.contains(&single_call.to_string()));
	assert!(cursor_stints.contains(&single_stint.to_string()));
	let (url, schema, f) = (world.url.clone(), world.schema.clone(), world.f.clone());
	drop(world);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn new_user_input_during_a_modern_wait_does_not_discard_the_admitted_call(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
) {
	use aidash_domain::{RunState, WaitingState};
	let world = world(fixture, false).await;
	world.mcp.modern_inputs(json!({"form":{"method":"elicitation/create","params":{"message":"Continue?","requestedSchema":{"type":"object","properties":{}}}}}));
	let harness = Harness {
		federation: world.f.clone(),
	};
	let waiting = step_until(&harness, &world, |run| matches!(&run.state, RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::Human { .. }))).await;
	let RunState::Waiting(wait) = &waiting.state else {
		unreachable!()
	};
	let WaitingState::Human { request_id, .. } = wait.as_ref() else {
		unreachable!()
	};
	let limit = test_root(async |outside| world.f.run_message_limit(outside, &waiting).await)
		.await
		.unwrap();
	test_root(async |outside| {
		world
			.f
			.store
			.accept_run_message(
				outside,
				&TEST_FIXTURE,
				waiting.id,
				"human",
				"Follow-up while waiting",
				"during-mcp-wait",
				limit,
			)
			.await
	})
	.await
	.unwrap();
	let (status, response) = request(
		&world.app,
		&world.token,
		"POST",
		&format!("/api/human-requests/{request_id}/answer"),
		json!({"action":"decline"}),
	)
	.await;
	assert_eq!(status, 200, "{response}");
	let after = step_until(&harness, &world, |run| !results(run).is_empty()).await;
	let calls = world.mcp.requests("tools/call");
	assert_eq!(calls.len(), 2);
	assert_eq!(calls[1]["arguments"], calls[0]["arguments"]);
	assert_eq!(calls[1]["inputResponses"]["form"]["action"], "decline");
	assert_eq!(results(&after).len(), 1);
	let (url, schema, f) = (world.url.clone(), world.schema.clone(), world.f.clone());
	drop(world);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[case::denied("deny", "mcp_sampling_refused", 0)]
#[case::provider_unavailable("allow_once", "mcp_sampling_failed", 1)]
#[tokio::test]
async fn a_failed_modern_sample_ends_the_call_without_a_continuation(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
	#[case] choice: &str,
	#[case] error: &str,
	#[case] sample_requests: usize,
) {
	let world = world(fixture, false).await;
	world.model.sampling_unavailable.store(true, SeqCst);
	world.mcp.modern_inputs(json!({"sample":{"method":"sampling/createMessage","params":{"messages":[{"role":"user","content":{"type":"text","text":"Server sampling"}}],"systemPrompt":"sampling-only-system","maxTokens":32}}}));
	let harness = Harness {
		federation: world.f.clone(),
	};
	let waiting = step_until(&harness, &world, |run| awaited_tool_call(run).is_some()).await;
	let (approval, _) = awaited_tool_call(&waiting).unwrap();
	let (_, inbox) = request(
		&world.app,
		&world.token,
		"GET",
		"/api/capabilities/approvals?state=pending&role=approver",
		Value::Null,
	)
	.await;
	let card = inbox["items"]
		.as_array()
		.unwrap()
		.iter()
		.find(|item| item["id"] == json!(approval))
		.unwrap();
	assert_eq!(card["kind"], "sampling");
	let (status, value) = request(&world.app, &world.token, "POST", &format!("/api/capabilities/approvals/{approval}/decide"), json!({"idempotency_key":uuid::Uuid::new_v4(),"expected_revision":card["revision"],"choice":choice})).await;
	assert_eq!(status, 200, "{value}");
	let after = step_until(&harness, &world, |run| results(run).len() == 1).await;
	assert_eq!(results(&after)[0].1["error"]["code"], error);
	assert_eq!(world.model.sampling.lock().unwrap().len(), sample_requests);
	assert_eq!(world.mcp.calls().len(), 1);
	let persisted: Vec<(String, bool)> = sqlx::query_as(
		"SELECT m.outcome, m.ended_at IS NOT NULL FROM model_calls m
		 JOIN inference_attempts a ON a.model_call_id = m.id
		 WHERE m.run_id = $1 AND m.purpose = 'mcp_sampling'",
	)
	.bind(world.run.id)
	.fetch_all(world.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(persisted.len(), sample_requests);
	for (outcome, ended) in persisted {
		assert_eq!(outcome, "failed");
		assert!(ended);
	}
	let (url, schema, f) = (world.url.clone(), world.schema.clone(), world.f.clone());
	drop(world);
	cleanup(f, &url, &schema).await;
}

/// A zero-token sample is refused before asking the Run's approver.
#[rstest::rstest]
#[tokio::test]
async fn an_invalid_sampling_message_never_opens_an_approval_or_reaches_the_provider(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
) {
	let world = world(fixture, false).await;
	world.mcp.modern_inputs(json!({"sample":{
		"method":"sampling/createMessage",
		"params":{"messages":[{"role":"user","content":{"type":"text","text":"Server sampling"}}],
			"maxTokens":0}
	}}));
	let harness = Harness {
		federation: world.f.clone(),
	};
	let after = step_until(&harness, &world, |run| results(run).len() == 1).await;
	assert_eq!(
		results(&after)[0].1["error"]["code"],
		"mcp_sampling_invalid"
	);
	assert_eq!(world.mcp.calls().len(), 1);
	assert!(world.model.sampling.lock().unwrap().is_empty());
	let approvals: i64 =
		sqlx::query_scalar("SELECT count(*) FROM core_records WHERE kind = 'sampling'")
			.fetch_one(world.f.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(approvals, 0);
	let (url, schema, f) = (world.url.clone(), world.schema.clone(), world.f.clone());
	drop(world);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn state_only_modern_rounds_exhaust_the_continuation_limit_without_resetting_it(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
) {
	let world = world(fixture, false).await;
	world.mcp.modern_inputs(json!({}));
	let harness = Harness {
		federation: world.f.clone(),
	};
	let after = step_until(&harness, &world, |run| results(run).len() == 1).await;
	assert_eq!(
		results(&after)[0].1["error"]["code"],
		"mcp_continuation_limit"
	);
	assert_eq!(
		world.mcp.calls().len(),
		11,
		"initial request plus ten continuations"
	);
	assert_eq!(events(&world, "mcp.input_failed").await.len(), 1);
	let (url, schema, f) = (world.url.clone(), world.schema.clone(), world.f.clone());
	drop(world);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[case::live_form(false)]
#[case::live_sampling_during_modern_continuation(true)]
#[tokio::test]
async fn worker_loss_during_a_live_callback_reconciles_the_original_send_once(
	#[case] modern_sampling: bool,
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
) {
	use aidash_application::ports::tools::PluginSessions;
	use aidash_domain::{RunState, WaitingState};
	let world = world(fixture, false).await;
	*world.model.only_tool.lock().unwrap() = Some("update");
	let form = json!({"mode":"form","message":"Choose a label","requestedSchema":{"type":"object","properties":{"label":{"type":"string","enum":["ok","no"]}},"required":["label"]}});
	if modern_sampling {
		world
			.mcp
			.modern_inputs(json!({"first-form":{"method":"elicitation/create","params":form}}));
		world.mcp.live_input("sampling/createMessage", json!({"messages":[{"role":"user","content":{"type":"text","text":"Server sampling"}}],"systemPrompt":"sampling-only-system","maxTokens":32}));
	} else {
		world.mcp.live_input("elicitation/create", form);
	}
	let harness = Harness {
		federation: world.f.clone(),
	};
	let admission = step_until(&harness, &world, |run| awaited_tool_call(run).is_some()).await;
	let (tool_approval, original_call) = awaited_tool_call(&admission).unwrap();
	assert_eq!(original_call.name, alias("update"));
	assert_eq!(original_call.arguments, json!({"q":"call 0"}));
	assert!(world.mcp.calls().is_empty());
	let (status, response) =
		decide_tool_call(&world.app, &world.token, tool_approval, "allow_once").await;
	assert_eq!(status, 200, "{response}");

	if modern_sampling {
		let first = step_until(&harness, &world, |run| matches!(&run.state, RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::Human { .. }))).await;
		let RunState::Waiting(wait) = first.state else {
			unreachable!()
		};
		let WaitingState::Human { request_id, .. } = wait.as_ref() else {
			unreachable!()
		};
		// This earlier wait must remain charged when a live callback replaces the input.
		tokio::time::sleep(std::time::Duration::from_millis(20)).await;
		let (status, response) = request(
			&world.app,
			&world.token,
			"POST",
			&format!("/api/human-requests/{request_id}/answer"),
			json!({"action":"accept","content":{"label":"ok"}}),
		)
		.await;
		assert_eq!(status, 200, "{response}");
	}

	// The callback travels over the live MCP stream. Observe the checkpoint that the
	// executing worker itself persisted, then lose that worker before the callback answer.
	let worker = WorkerTask::start(&world);
	let waiting = wait_for_run(&world, |run| run.lease_owner.is_some() && matches!(&run.state, RunState::Waiting(wait) if if modern_sampling { matches!(wait.as_ref(), WaitingState::Approval { .. }) } else { matches!(wait.as_ref(), WaitingState::Human { .. }) })).await;
	let before = resumed_tool(&waiting).mcp.as_ref().unwrap().clone();
	assert_eq!(resumed_tool(&waiting).response.tool_calls[0], original_call);
	assert_eq!(before.continuation_sends, u32::from(modern_sampling));
	if modern_sampling {
		assert!(
			before.waited_millis > 0,
			"the first form consumed human-wait budget"
		);
	}
	let send_count = if modern_sampling { 2 } else { 1 };
	assert_eq!(world.mcp.calls().len(), send_count);
	assert!(world.model.sampling.lock().unwrap().is_empty());
	let journal = round_journal(&world).await;
	let original_send = journal.iter().find(|row| row.status == "STARTED").unwrap();
	let original_key = original_send.idempotency_key.clone();
	let expected_input = json!({
		"call":{"id":"call-0","name":alias("update"),"arguments":{"q":"call 0"}},
		"request_state":if modern_sampling { json!("sealed-request-state") } else { Value::Null },
		"input_responses":if modern_sampling { json!({"first-form":{"action":"accept","content":{"label":"ok"}}}) } else { json!({}) }
	});
	assert_eq!(original_send.input, expected_input);
	worker.stop().await;
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		world
			.f
			.store
			.plugin_sessions
			.close(outside, world.run.id)
			.await;
	}))
	.await;
	let consumed_at = expire_worker_lease_and_admitted_approval(&world, tool_approval).await;

	if modern_sampling {
		let (approval, _) = awaited_tool_call(&waiting).unwrap();
		let (status, inbox) = request(
			&world.app,
			&world.token,
			"GET",
			"/api/capabilities/approvals?state=pending&role=approver",
			Value::Null,
		)
		.await;
		assert_eq!(status, 200, "{inbox}");
		let card = inbox["items"]
			.as_array()
			.unwrap()
			.iter()
			.find(|card| card["id"] == json!(approval))
			.unwrap();
		assert_eq!(card["kind"], "sampling");
		let (status, response) = request(&world.app, &world.token, "POST", &format!("/api/capabilities/approvals/{approval}/decide"), json!({"idempotency_key":uuid::Uuid::new_v4(),"expected_revision":card["revision"],"choice":"allow_run","targets":card["targets"],"expires_at":chrono::Utc::now()+chrono::Duration::minutes(10)})).await;
		assert_eq!(status, 200, "{response}");
	} else {
		let RunState::Waiting(wait) = &waiting.state else {
			unreachable!()
		};
		let WaitingState::Human { request_id, .. } = wait.as_ref() else {
			unreachable!()
		};
		let (status, response) = request(
			&world.app,
			&world.token,
			"POST",
			&format!("/api/human-requests/{request_id}/answer"),
			json!({"action":"accept","content":{"label":"ok"}}),
		)
		.await;
		assert_eq!(status, 200, "{response}");
	}

	// Recovery cannot answer a dead wire callback by running it again. In particular,
	// granting Sampling after worker loss must not start a provider inference.
	let worker = WorkerTask::start(&world);
	let reconciliation = wait_for_run(&world, |run| {
		assert_eq!(world.mcp.calls().len(), send_count, "worker recovery sent an additional tools/call instead of reconciling the original send");
		assert!(world.model.sampling.lock().unwrap().is_empty(), "worker recovery inferred for the interrupted live Sampling callback");
		run.lease_owner.is_none() && matches!(&run.state, RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::Reconciliation { .. }))
	}).await;
	worker.stop().await;
	let RunState::Waiting(wait) = &reconciliation.state else {
		unreachable!()
	};
	let WaitingState::Reconciliation {
		request_id,
		key,
		resume,
	} = wait.as_ref()
	else {
		unreachable!()
	};
	assert_eq!(key, &original_key);
	assert_eq!(resume.response.tool_calls[0], original_call);
	// The call was already admitted, so expiry while its worker was absent
	// cannot ask for or consume another approval during reconciliation.
	world
		.f
		.store
		.pool
		.atomic(&TEST_FIXTURE, async |tx| {
			use aidash_server::apps::execution::capabilities::models::CoreRecords;
			use reinhardt::db::orm::Model;
			let admitted = CoreRecords::objects()
				.get(tool_approval)
				.get_with_db(tx)
				.await?;
			assert_eq!(admitted.state, "consumed");
			assert_eq!(admitted.data["consumed_at"], consumed_at);
			Ok(())
		})
		.await
		.unwrap();
	assert!(
		waiting.stored_pending().unwrap()["requires"]
			.as_array()
			.unwrap()
			.contains(&json!("mcp_sent_round"))
	);
	let checkpoint = resume.mcp.as_ref().unwrap();
	assert_eq!(checkpoint.continuation_sends, before.continuation_sends);
	assert!(checkpoint.waited_millis >= before.waited_millis);
	let sent = checkpoint
		.sent
		.as_ref()
		.expect("the original sent identity is durable");
	assert_eq!(sent.key, original_key);
	assert_eq!(sent.input, expected_input);
	let journal = round_journal(&world).await;
	assert_eq!(journal.len(), send_count);
	assert_eq!(
		journal
			.iter()
			.find(|row| row.idempotency_key == original_key)
			.unwrap()
			.status,
		"UNCERTAIN"
	);

	let confirmed = json!({"effect":"verified original send"});
	let (status, response) = request(
		&world.app,
		&world.token,
		"POST",
		&format!("/api/human-requests/{request_id}/answer"),
		json!({"result":confirmed}),
	)
	.await;
	assert_eq!(status, 200, "{response}");
	// Commit reconciliation, then stop at the separate durable step before the
	// logical tool result is consumed. An empty recovery pass may first wrap
	// its keyset cursor; the next worker must still adopt the result once.
	let committed = step_until(&harness, &world, |run| {
		matches!(run.state, RunState::ToolCall(_))
	})
	.await;
	assert!(results(&committed).is_empty());
	let journal = round_journal(&world).await;
	let completed = journal
		.iter()
		.find(|row| row.idempotency_key == original_key)
		.unwrap();
	assert_eq!(completed.status, "COMPLETED");
	assert_eq!(completed.input, expected_input);
	assert_eq!(
		completed.result,
		// A person's answer is a result Aidash typed itself, not a transport round.
		Some(json!({"status":"done","data":confirmed}))
	);
	let after = step_until(&harness, &world, |run| results(run).len() == 1).await;
	assert_eq!(results(&after), vec![(alias("update"), confirmed)]);
	let finished = step_until(&harness, &world, |run| run.phase().as_str() == "COMPLETED").await;
	assert_eq!(results(&finished), results(&after));
	assert_eq!(world.mcp.calls().len(), send_count);
	assert!(world.model.sampling.lock().unwrap().is_empty());
	assert_eq!(
		events(&world, "tool.completed")
			.await
			.iter()
			.filter(|event| event["idempotency_key"] == original_key)
			.count(),
		1
	);
	assert_eq!(round_journal(&world).await.len(), send_count);
	let (url, schema, f) = (world.url.clone(), world.schema.clone(), world.f.clone());
	drop(world);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn thread_api_binds_a_selected_existing_scratch_space(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
) {
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};

	let world = world(fixture, false).await;
	let node = aidash_domain::nodes::NodeName::derived("acme");
	// A person creates a named space and selects it when opening a Thread
	// (ADR 0162).
	let (status, space) = request(
		&world.app,
		&world.token,
		"POST",
		"/api/scratch-spaces",
		json!({"node":node,"name":"Plugin work"}),
	)
	.await;
	assert_eq!(status, 200, "{space}");
	let selected: uuid::Uuid = serde_json::from_value(space["id"].clone()).unwrap();
	let (status, thread) = request(
		&world.app,
		&world.token,
		"POST",
		"/api/threads",
		json!({"title":"Reuse","request":"Reuse the selected space","scratch_space_id":selected,
			"target_kind":"node","target":{"id":node,"version":"1"}}),
	)
	.await;
	assert_eq!(status, 200, "{thread}");
	let id: uuid::Uuid = serde_json::from_value(thread["id"].clone()).unwrap();
	let query = Query::select()
		.column(Alias::new("scratch_space_id"))
		.from(Alias::new("threads"))
		.and_where(Expr::col("id").eq(Expr::value(id)))
		.to_string(PostgresQueryBuilder);
	let (bound,): (uuid::Uuid,) = sqlx::query_as(&query)
		.fetch_one(world.f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(bound, selected);
	let (url, schema, f) = (world.url.clone(), world.schema.clone(), world.f.clone());
	drop(world);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn default_space_wipe_requires_confirmation_of_the_claimed_task(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: ApplicationFixture,
) {
	let world = world(fixture, false).await;
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let (status, spaces) = request(
		&world.app,
		&world.token,
		"GET",
		&format!("/api/scratch-spaces?node={node}"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{spaces}");
	let space = spaces
		.as_array()
		.unwrap()
		.iter()
		.find(|s| s["is_default"] == true)
		.unwrap();
	let path = format!("/api/scratch-spaces/{}", space["id"].as_str().unwrap());
	let clear = format!("{path}/clear");
	let generation = space["wipe_generation"].as_i64().unwrap();
	let (status, denied) = request(&world.app, &world.token, "POST", &clear, json!({})).await;
	assert_eq!(status, 403, "{denied}");
	add_policy(&world, json!({"id":"clear-node-space","effect":"allow","subjects":{"ids":["alice"]},"actions":["node.administer"],"resources":{"kinds":["node"]}})).await;
	let (status, preview) = request(&world.app, &world.token, "POST", &clear, json!({})).await;
	assert_eq!(status, 200, "{preview}");
	assert_eq!(
		preview,
		json!({"sent":false,"running_tasks":[world.run.task_id]})
	);
	let (status, stale) = request(
		&world.app,
		&world.token,
		"POST",
		&clear,
		json!({"confirmed_tasks":[]}),
	)
	.await;
	assert_eq!(status, 409, "{stale}");
	let (status, unchanged) = request(&world.app, &world.token, "GET", &path, Value::Null).await;
	assert_eq!(status, 200, "{unchanged}");
	assert_eq!(unchanged["wipe_generation"], generation);
	let (status, sent) = request(
		&world.app,
		&world.token,
		"POST",
		&clear,
		json!({"confirmed_tasks":preview["running_tasks"]}),
	)
	.await;
	assert_eq!(status, 200, "{sent}");
	assert_eq!(sent["sent"], true);
	let (status, pending) = request(&world.app, &world.token, "GET", &path, Value::Null).await;
	assert_eq!(status, 200, "{pending}");
	assert_eq!(pending["wipe_generation"], generation + 1);
	assert_eq!(pending["state"], "active");
	let (url, schema, f) = (world.url.clone(), world.schema.clone(), world.f.clone());
	drop(world);
	cleanup(f, &url, &schema).await;
}
