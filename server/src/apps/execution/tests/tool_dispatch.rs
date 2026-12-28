//! Registry tool dispatch over HTTP and MCP against msw tool servers (ADR 0051, 0106).
//!
//! Each call goes through the server's `PluginTool` with the production `HttpTools`
//! transport, a real PostgreSQL Store and the real encrypted Tenant Secret service, inside a
//! leased Run with its invocation row. The fakes record every request, so each test asserts
//! what reached the tool server, what came back to the Run and what was recorded.
#![allow(clippy::disallowed_methods)] // Fixtures and assertions read rows outside a scope.
#[allow(unused_imports)]
use aidash_server_test_support::endpoint as endpoint_fixtures;
#[allow(unused_imports)]
use aidash_server_test_support::native_database;
#[allow(dead_code)] // Only the encrypted Store setup is used here.
#[path = "../../identity/tests/support/personal_credentials.rs"]
mod personal_credentials;

use aidash_application::tenancy::TenancyScope;
use aidash_application::tenant_secrets::{Put, SecretCallGrant, SecretCalls, SecretRoute};
use aidash_domain::agent_result::{AgentResult, AgentStatus, outside_body};
use aidash_server::{
	domain::{NewTask, Run},
	federation::Home,
	tool::{PluginTool, Tool, ToolContext},
};
use endpoint_fixtures::{EndpointFixture, endpoint};
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use rstest::rstest;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;
use uuid::Uuid;

const CANARY: &str = "tool-dispatch-secret-canary-0051";
const MAY_HAVE_STARTED: &str = "The change may have started.";

/// A leased Run of `acme` whose tools dispatch through the production transport.
struct Dispatch {
	fixture: EndpointFixture,
	scope: TenancyScope,
	run: Run,
	worker: Uuid,
	context: ToolContext,
}

impl Dispatch {
	async fn new(fixture: EndpointFixture) -> Self {
		let mut fixture = fixture;
		personal_credentials::configure(&mut fixture.runtime).await;
		endpoint_fixtures::register_fixture_agent(&fixture, "lead").await;
		let f = fixture.runtime.clone();
		let scope = endpoint_fixtures::tenant_scope(&f.store, "acme").await;
		let thread = f
			.store
			.create_thread(&scope, "alice", "Tools")
			.await
			.unwrap();
		let task = f
			.store
			.create_task(
				&scope,
				thread.id,
				&NewTask {
					task_model: None,
					title: "Call tools".into(),
					description: "Dispatch fixture".into(),
					goal: None,
					requirements: json!({}),
					dependencies: vec![],
					parent_id: None,
				},
				"alice",
				None,
			)
			.await
			.unwrap();
		let lead = aidash_server::database::test_root(async |outside| {
			f.registry
				.get(outside, scope.tenant_name().unwrap(), "lead", "1.0.0")
				.await
		})
		.await
		.unwrap();
		endpoint_fixtures::local_run(&f.store, &scope, &task, &lead).await;
		let worker = Uuid::new_v4();
		let run = f.store.lease_run(worker, 600).await.unwrap().unwrap();
		let context = ToolContext {
			home: Home::new(f.clone(), run.clone()),
			store: f.store.clone(),
			run: run.clone(),
			scope: scope.clone(),
		};
		Self {
			fixture,
			scope,
			run,
			worker,
			context,
		}
	}

	/// Stores the shared Tenant Secret `name` for `hosts`.
	async fn secret(&self, name: &str, hosts: &[&str]) {
		aidash_server::database::test_root(async |outside| {
			self.fixture
				.runtime
				.store
				.tenant_secrets
				.as_ref()
				.unwrap()
				.put(
					outside,
					"acme",
					name,
					Put {
						expected_revision: 0,
						value: Some(CANARY.into()),
						hosts: Some(hosts.iter().map(|host| (*host).to_owned()).collect()),
					},
					"alice",
				)
				.await
		})
		.await
		.unwrap();
	}

	/// A registry tool `id` whose transport is `transport`; its origin is permitted.
	fn tool(&self, id: &str, transport: Value) -> PluginTool {
		let f = &self.fixture.runtime;
		let endpoint = transport["endpoint"].as_str().unwrap();
		f.store.keyless.permit_origin_of(endpoint).unwrap();
		let provider = format!("integration.{}@1", transport["transport"].as_str().unwrap());
		let entry = json!({"id":id,"version":"1.0.0","kind":"tool","name":{"en":id},"description":{"en":"Dispatch fixture"},
			"schema":{"type":"object"},
			"config":{"registry_deployment":f.store.deployment.to_string(),"provider":provider,"operation":"invoke","default_alias":id,"tier":"integration","transport":transport}});
		PluginTool {
			entry: serde_json::from_value(entry).unwrap(),
			alias: id.into(),
			config: serde_json::from_value(transport).unwrap(),
			transport: aidash_integrations::tools::HttpTools::new(
				f.store.keyless.clone(),
				f.store.tool_clients.clone(),
			),
		}
	}

	/// Admits the call as the Run's invocation, then dispatches it.
	async fn call(
		&self,
		tool: &PluginTool,
		input: Value,
		key: &str,
	) -> aidash_server::Result<Value> {
		self.fixture
			.runtime
			.store
			.invocation_start(
				&self.scope,
				&self.run,
				self.worker,
				key,
				&tool.alias,
				&input,
				tool.replay_safe(),
			)
			.await
			.unwrap();
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| tool.invoke(outside, &self.context, input, key).await,
		))
		.await
	}

	/// The invocation row of `key`, as JSON.
	async fn invocation(&self, key: &str) -> Value {
		sqlx::query_scalar(
			"SELECT to_jsonb(invocations) FROM invocations WHERE run_id = $1 AND idempotency_key = $2",
		)
		.bind(self.run.id)
		.bind(key)
		.fetch_one(self.fixture.runtime.store.pool.fixture_driver())
		.await
		.unwrap()
	}
}

fn http(endpoint: String, replay: &str) -> Value {
	json!({"transport":"http","endpoint":endpoint,"replay":replay})
}

fn calls_to(worker: &MockServiceWorker, path: &str) -> usize {
	worker
		.all_calls()
		.iter()
		.filter(|call| call.url.split('?').next() == Some(path))
		.count()
}

/// A Failed call: the Run goes on and the model reads this value.
fn failed_status(result: aidash_server::Result<Value>, status: u16) -> Value {
	let value = result.unwrap_or_else(|error| panic!("expected a Failed call, got {error:?}"));
	assert_eq!(value["error"]["kind"], "http_status", "{value}");
	assert_eq!(value["error"]["status"], status, "{value}");
	value
}

/// What the model is told for a transport's receipt: its status and its code (#2199).
fn told(value: &Value) -> (AgentStatus, String) {
	let result = AgentResult::from_transport(value.clone());
	let code = result
		.explanation()
		.map(|explanation| explanation.code().as_str().to_owned());
	(result.status(), code.unwrap_or_default())
}

/// Not delivered: the harness retries the call under the same key.
fn not_delivered(result: aidash_server::Result<Value>) -> Option<Duration> {
	match result {
		Err(aidash_server::Error::ToolNotDelivered { retry_after, .. }) => retry_after,
		other => panic!("expected a call that was not delivered, got {other:?}"),
	}
}

/// Uncertain: the request may have taken effect and no answer arrived.
fn uncertain(result: aidash_server::Result<Value>) {
	match result {
		Err(aidash_server::Error::Upstream(_)) => {}
		other => panic!("expected an Uncertain call, got {other:?}"),
	}
}

#[rstest]
#[tokio::test]
async fn an_http_tool_sends_its_tenant_secret_as_a_bearer_only_to_its_endpoint(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let d = Dispatch::new(endpoint.await).await;
	d.secret("tool-key", &["127.0.0.1"]).await;
	let server = MockServiceWorker::new();
	server.handle(rest::post("/effect").respond(MockResponse::json(json!({"done":true}))));
	server.handle(
		rest::post("/moved").respond(
			MockResponse::empty()
				.with_status(302)
				.with_header("location", "/stolen"),
		),
	);
	server.handle(rest::post("/stolen").respond(MockResponse::json(json!({"leaked":true}))));
	server.start().await;
	let base = server.url();
	let mut transport = http(format!("{base}/effect"), "unsafe");
	transport["secret"] = json!("tool-key");
	let tool = d.tool("secret_effect", transport.clone());
	transport["endpoint"] = json!(format!("{base}/moved"));
	let moved = d.tool("secret_moved", transport);
	// Act
	let result = d
		.call(&tool, json!({"order":"o-1"}), "secret-call-1")
		.await
		.unwrap();
	let redirected = d
		.call(&moved, json!({"order":"o-2"}), "secret-call-2")
		.await;
	// Assert
	assert_eq!(result, outside_body(json!({"done":true})));
	let call = &server.calls_to("/effect").all()[0];
	assert_eq!(call.headers["authorization"], format!("Bearer {CANARY}"));
	assert_eq!(call.headers["idempotency-key"], "secret-call-1");
	assert_eq!(call.body_json::<Value>().unwrap(), json!({"order":"o-1"}));
	assert!(
		redirected.is_err(),
		"a redirect is not a result: {redirected:?}"
	);
	assert_eq!(
		calls_to(&server, "/stolen"),
		0,
		"a redirect is never followed, so the bearer cannot reach another URL"
	);
	let row = d.invocation("secret-call-1").await;
	assert_eq!(row["tenant_secret_host"], "127.0.0.1", "{row}");
	assert!(row["tenant_secret_version"].is_string(), "{row}");
	assert!(
		!row.to_string().contains(CANARY),
		"the invocation records which secret it carried, never its value"
	);
}

#[rstest]
#[tokio::test]
async fn an_unavailable_tenant_secret_fails_the_call_before_any_request(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange: one secret bound to another host, one name that was never stored, one deleted.
	let d = Dispatch::new(endpoint.await).await;
	d.secret("elsewhere", &["api.example.test"]).await;
	d.secret("deleted", &["127.0.0.1"]).await;
	let secrets = d.fixture.runtime.store.tenant_secrets.clone().unwrap();
	let metadata = secrets.get("acme", "deleted").await.unwrap();
	aidash_server::database::test_root(async |outside| {
		secrets
			.delete(outside, "acme", "deleted", metadata.revision, "alice")
			.await
	})
	.await
	.unwrap();
	let server = MockServiceWorker::new();
	server.handle(rest::post("/effect").respond(MockResponse::json(json!({"done":true}))));
	server.start().await;
	let endpoint = format!("{}/effect", server.url());
	// Act + Assert
	for (index, name) in ["elsewhere", "never-stored", "deleted"].iter().enumerate() {
		let mut transport = http(endpoint.clone(), "idempotent");
		transport["secret"] = json!(name);
		let tool = d.tool(&format!("tool_{index}"), transport);
		let result = d
			.call(&tool, json!({}), &format!("unavailable-{index}"))
			.await;
		assert!(
			format!("{result:?}").contains("secret_unavailable"),
			"{name}: {result:?}"
		);
	}
	let mut transport = http(endpoint, "idempotent");
	transport["secret"] = json!("never-stored");
	transport["secret_owner"] = json!("personal");
	let personal = d.tool("personal_tool", transport);
	let result = d.call(&personal, json!({}), "personal-missing").await;
	assert!(
		format!("{result:?}").contains("secret"),
		"a missing personal secret is named to the Run: {result:?}"
	);
	assert_eq!(
		server.all_calls().len(),
		0,
		"no request leaves before the secret resolves"
	);
}

struct BrokerRoute(reqwest::Url);

const ROUTE_TOKEN: &str = "broker-route-token-test-only";

#[async_trait::async_trait]
impl SecretCalls for BrokerRoute {
	async fn route(&self, _: SecretCallGrant) -> aidash_application::Result<SecretRoute> {
		Ok(SecretRoute {
			base: self.0.clone(),
			token: ROUTE_TOKEN.into(),
		})
	}
}

/// ADR 0095 keeps broker refusals separate from a tool's response.
#[rstest]
#[tokio::test]
async fn brokered_run_calls_never_fall_back_and_only_expose_public_error_details(
	#[future] endpoint: EndpointFixture,
) {
	let mut d = Dispatch::new(endpoint.await).await;
	d.secret("tool-key", &["127.0.0.1"]).await;
	let upstream = MockServiceWorker::new();
	upstream.start().await;
	let cases = [
		(
			"secret-refusal",
			"secret_destination_refused",
			403,
			"secret_destination_refused",
		),
		(
			"secret-unavailable",
			"secret_unavailable",
			404,
			"secret_unavailable",
		),
		(
			"admin-refusal",
			"broker_rejected",
			401,
			"Tenant Secret calls were refused because of a Deployment Administrator issue (correlation: broker-fixture)",
		),
		(
			"admin-outage",
			"broker_unavailable",
			503,
			"Tenant Secret calls are unavailable because of a Deployment Administrator issue (correlation: broker-fixture)",
		),
		(
			"unknown",
			"private-new-broker-code",
			500,
			"Tenant Secret calls are unavailable because of a Deployment Administrator issue (correlation: broker-fixture)",
		),
		(
			"tool-outage",
			"upstream_unreachable",
			502,
			"Tenant Secret broker could not reach the tool endpoint",
		),
		(
			"throttled",
			"rate_limited",
			429,
			"Tenant Secret broker rate limited the call",
		),
	];
	for (path, code, status, _) in cases {
		upstream.handle(
			rest::post(format!("/v1/forward/{path}")).once().respond(
				MockResponse::text("private broker body")
					.with_status(status)
					.with_header("x-aidash-broker-error", code)
					.with_header("x-aidash-correlation", "broker-fixture"),
			),
		);
	}
	upstream.handle(
		rest::post("/v1/forward/tool-refusal")
			.once()
			.respond(MockResponse::json(json!({"message":"order missing"})).with_status(422)),
	);
	let secrets = d.context.store.tenant_secrets.as_ref().unwrap();
	d.context.store.tenant_secrets = Some(Arc::new(aidash_application::tenant_secrets::Service {
		repository: secrets.repository.clone(),
		store: secrets.store.clone(),
		reader: secrets.reader.clone(),
		calls: Some(Arc::new(BrokerRoute(
			format!("{}/v1/forward", upstream.url()).parse().unwrap(),
		))),
		fingerprint_key: secrets.fingerprint_key.clone(),
		max_per_tenant: secrets.max_per_tenant,
	}));

	for (path, _, _, expected) in cases {
		let mut transport = http(format!("{}/tool/{path}", upstream.url()), "idempotent");
		transport["secret"] = json!("tool-key");
		let tool = d.tool("brokered_tool", transport);
		let error = d.call(&tool, json!({}), path).await.unwrap_err();
		match error {
			aidash_server::Error::Invalid(message) => {
				assert_eq!(message.as_str(), expected);
			}
			aidash_server::Error::Upstream(failure) => {
				assert_eq!(failure.to_string(), expected);
			}
			other => panic!("unexpected refusal for {path}: {other:?}"),
		}
		let row = d.invocation(path).await;
		assert_eq!(row["tenant_secret_host"], "127.0.0.1");
		assert!(row["tenant_secret_version"].is_string());
		for private in [ROUTE_TOKEN, CANARY, "private broker body"] {
			assert!(!row.to_string().contains(private), "{row}");
		}
	}
	let mut transport = http(
		format!("{}/tool/tool-refusal", upstream.url()),
		"idempotent",
	);
	transport["secret"] = json!("tool-key");
	let tool = d.tool("brokered_tool", transport);
	failed_status(d.call(&tool, json!({}), "tool-refusal").await, 422);
	let calls = upstream.all_calls();
	assert_eq!(calls.len(), cases.len() + 1);
	for call in calls {
		assert!(call.url.starts_with("/v1/forward/"), "{}", call.url);
		assert_eq!(call.headers["x-aidash-secret-call"], ROUTE_TOKEN);
		assert!(!call.headers.contains_key("authorization"));
	}
	upstream.verify();
	upstream.stop().await;
}

#[rstest]
#[tokio::test]
async fn http_outcomes_split_failed_not_delivered_and_uncertain_calls(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let d = Dispatch::new(endpoint.await).await;
	let server = MockServiceWorker::new();
	server.handle(
		rest::post("/invalid").respond(
			MockResponse::json(json!({"message":"order id is required"})).with_status(422),
		),
	);
	server.handle(
		rest::post("/busy").respond(
			MockResponse::empty()
				.with_status(429)
				.with_header("retry-after", "7"),
		),
	);
	server.handle(
		rest::post("/patient").respond(
			MockResponse::empty()
				.with_status(503)
				.with_header("retry-after", "3600"),
		),
	);
	server.handle(rest::post("/broken").respond(MockResponse::text("boom").with_status(500)));
	server.handle(rest::post("/lost").network_error());
	server.handle(rest::post("/unreadable").respond(MockResponse::text("not json")));
	server.start().await;
	let base = server.url();
	let refused = {
		let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
		let address = listener.local_addr().unwrap();
		drop(listener);
		format!("http://{address}/closed")
	};
	let dispatch = &d;
	let call = move |path: &str, replay: &str, key: &str| {
		let tool = dispatch.tool(&format!("t_{key}"), http(format!("{base}{path}"), replay));
		let key = key.to_owned();
		async move { dispatch.call(&tool, json!({"k":key}), &key).await }
	};
	// Act + Assert
	let value = failed_status(call("/invalid", "unsafe", "invalid").await, 422);
	assert!(
		value["error"]["body"]
			.as_str()
			.unwrap()
			.contains("order id is required"),
		"the model reads the tool's own refusal: {value}"
	);
	assert_eq!(
		told(&value),
		(AgentStatus::Failed, "tool_http_status".into())
	);
	assert_eq!(
		not_delivered(call("/busy", "unsafe", "busy").await),
		Some(Duration::from_secs(7)),
		"429 is retried at the time the tool asks for"
	);
	assert_eq!(
		not_delivered(call("/patient", "read_only", "patient").await),
		Some(Duration::from_secs(3600)),
		"Retry-After is honoured as the tool sends it; the Run pauses past 24 hours"
	);
	let value = failed_status(call("/broken", "unsafe", "broken-unsafe").await, 500);
	assert_eq!(
		value["error"]["message"], MAY_HAVE_STARTED,
		"a 5xx of an Unsafe tool fails at once and says the change may have started"
	);
	assert_eq!(
		told(&value),
		(AgentStatus::Uncertain, "tool_http_status".into())
	);
	assert_eq!(
		not_delivered(call("/broken", "idempotent", "broken-idempotent").await),
		None,
		"a 5xx of a replay-safe tool is retried"
	);
	uncertain(call("/lost", "unsafe", "lost").await);
	assert_eq!(
		call("/unreadable", "unsafe", "unreadable").await.unwrap(),
		json!({"message":"The call succeeded but its result could not be read."}),
		"a 2xx is completed even when its body cannot be read"
	);
	let closed = d.tool("t_closed", http(refused, "unsafe"));
	not_delivered(d.call(&closed, json!({}), "closed").await);
	let private = d.tool(
		"t_private",
		http("http://127.0.0.1:1/never".into(), "unsafe"),
	);
	// The origin of this tool was permitted by `tool`; a non-public address that is not
	// permitted is refused before any connection.
	let unpermitted = PluginTool {
		config: serde_json::from_value(http("http://10.255.255.1/private".into(), "unsafe"))
			.unwrap(),
		..private
	};
	let value = d.call(&unpermitted, json!({}), "private").await.unwrap();
	assert_eq!(
		value["error"]["kind"], "outbound_policy",
		"a non-public address the Deployment does not permit is a Failed call"
	);
	assert_eq!(
		told(&value),
		(AgentStatus::Rejected, "outbound_policy".into())
	);
	assert_eq!(
		calls_to(&server, "/busy"),
		1,
		"dispatch itself never retries"
	);
	assert_eq!(calls_to(&server, "/lost"), 1);
}

/// A streamable-HTTP MCP server: `server/discover`, `initialize`, `tools/list` and
/// `tools/call`, where `tools/call` answers by the call's `mode` argument.
fn mcp(server: &MockServiceWorker, path: &'static str) {
	server.handle(rest::post(path).respond_with(|request| {
		let body: Value = request.body_json().unwrap_or(Value::Null);
		let result = match body["method"].as_str().unwrap_or_default() {
			"server/discover" => json!({"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}},"ttlMs":0,"cacheScope":"private"}),
			"initialize" => json!({"protocolVersion":body["params"]["protocolVersion"],"capabilities":{"tools":{}},"serverInfo":{"name":"dispatch","version":"1"}}),
			"tools/list" => json!({"tools":[{"name":"lookup","inputSchema":{"type":"object"}}]}),
			"tools/call" => match body["params"]["arguments"]["mode"].as_str().unwrap_or("ok") {
				"rpc_error" => {
					return MockResponse::json(json!({"jsonrpc":"2.0","id":body["id"],"error":{"code":-32000,"message":"lookup refused this query"}}));
				}
				"busy" => {
					return MockResponse::empty().with_status(429).with_header("retry-after", "5");
				}
				"broken" => return MockResponse::text("boom").with_status(500),
				"tool_error" => json!({"content":[{"type":"text","text":"no such record"}],"isError":true}),
				_ => json!({"content":[{"type":"text","text":format!("found {}", body["params"]["arguments"]["q"])}]}),
			},
			_ => return MockResponse::empty().with_status(202),
		};
		MockResponse::json(json!({"jsonrpc":"2.0","id":body["id"],"result":result}))
	}));
}

fn methods(server: &MockServiceWorker) -> Vec<String> {
	server
		.all_calls()
		.iter()
		.filter_map(|call| call.body_json::<Value>().ok())
		.filter_map(|body| body["method"].as_str().map(str::to_owned))
		.collect()
}

#[rstest]
#[tokio::test]
async fn an_mcp_tool_initializes_a_session_and_calls_with_its_idempotency_argument_and_secret(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let d = Dispatch::new(endpoint.await).await;
	d.secret("mcp-key", &["127.0.0.1"]).await;
	let server = MockServiceWorker::new();
	mcp(&server, "/mcp");
	server.start().await;
	let tool = d.tool(
		"lookup_mcp",
		json!({"transport":"mcp","endpoint":format!("{}/mcp", server.url()),"tool_name":"lookup",
			"replay":"idempotent","idempotency_argument":"request_id","secret":"mcp-key"}),
	);
	// Act
	let result = d
		.call(&tool, json!({"q":"aidash"}), "mcp-call-1")
		.await
		.unwrap();
	// Assert
	assert_eq!(result["content"][0]["text"], "found \"aidash\"", "{result}");
	let methods = methods(&server);
	let initialize = methods.iter().position(|m| m == "initialize").unwrap();
	let call = methods.iter().position(|m| m == "tools/call").unwrap();
	assert!(
		initialize < call,
		"a session is initialized before the call: {methods:?}"
	);
	assert_eq!(methods.iter().filter(|m| *m == "tools/call").count(), 1);
	let calls = server.all_calls();
	assert!(
		calls
			.iter()
			.all(|call| call.headers.get("authorization").map(String::as_str)
				== Some(&*format!("Bearer {CANARY}"))),
		"every request of the session carries the Tenant Secret"
	);
	let sent = calls
		.iter()
		.filter_map(|call| call.body_json::<Value>().ok())
		.find(|body| body["method"] == "tools/call")
		.unwrap();
	assert_eq!(sent["params"]["name"], "lookup");
	assert_eq!(
		sent["params"]["arguments"],
		json!({"q":"aidash","request_id":"mcp-call-1"}),
		"the call key travels in the argument the tool names for it"
	);
	assert!(
		!d.invocation("mcp-call-1")
			.await
			.to_string()
			.contains(CANARY)
	);
}

#[rstest]
#[tokio::test]
async fn mcp_outcomes_split_failed_not_delivered_and_uncertain_calls(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let d = Dispatch::new(endpoint.await).await;
	let server = MockServiceWorker::new();
	server.handle(
		rest::post("/lost")
			.body_contains("tools/call")
			.network_error(),
	);
	mcp(&server, "/lost");
	mcp(&server, "/mcp");
	server.start().await;
	let base = server.url();
	let tool = |id: &str, path: &str, replay: &str| {
		d.tool(
			id,
			json!({"transport":"mcp","endpoint":format!("{base}{path}"),"tool_name":"lookup","replay":replay,
				"idempotency_argument":(replay == "idempotent").then_some("request_id")}),
		)
	};
	let unsafe_tool = tool("mcp_unsafe", "/mcp", "unsafe");
	let idempotent = tool("mcp_idempotent", "/mcp", "idempotent");
	let lost = tool("mcp_lost", "/lost", "unsafe");
	let refused = {
		let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
		let address = listener.local_addr().unwrap();
		drop(listener);
		format!("http://{address}/mcp")
	};
	let closed = d.tool(
		"mcp_closed",
		json!({"transport":"mcp","endpoint":refused,"tool_name":"lookup","replay":"unsafe"}),
	);
	// Act + Assert
	let value = d
		.call(&unsafe_tool, json!({"mode":"rpc_error"}), "rpc-error")
		.await
		.unwrap();
	assert_eq!(value["error"]["kind"], "mcp_error", "{value}");
	assert!(
		value["error"]["message"]
			.as_str()
			.unwrap()
			.contains("lookup refused this query")
	);
	// Code -32000 does not say the request was not run, and the tool is unsafe to replay.
	assert_eq!(
		told(&value),
		(AgentStatus::Uncertain, "tool_protocol_error".into())
	);
	let value = d
		.call(&unsafe_tool, json!({"mode":"tool_error"}), "tool-error")
		.await
		.unwrap();
	assert!(
		value.to_string().contains("no such record"),
		"a tool's own error result reaches the model: {value}"
	);
	assert_eq!(
		told(&value),
		(AgentStatus::Failed, "tool_reported_error".into())
	);
	assert_eq!(
		not_delivered(d.call(&unsafe_tool, json!({"mode":"busy"}), "busy").await),
		Some(Duration::from_secs(5))
	);
	let value = failed_status(
		d.call(&unsafe_tool, json!({"mode":"broken"}), "broken-unsafe")
			.await,
		500,
	);
	assert_eq!(value["error"]["message"], MAY_HAVE_STARTED);
	assert_eq!(
		told(&value),
		(AgentStatus::Uncertain, "tool_http_status".into())
	);
	not_delivered(
		d.call(&idempotent, json!({"mode":"broken"}), "broken-idempotent")
			.await,
	);
	uncertain(d.call(&lost, json!({}), "lost").await);
	not_delivered(d.call(&closed, json!({}), "closed").await);
	assert_eq!(
		methods(&server)
			.iter()
			.filter(|method| *method == "tools/call")
			.count(),
		6,
		"each call is sent once; a refused connection never sends one"
	);
}
