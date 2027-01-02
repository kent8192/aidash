use super::*;
use aidash_domain::{agent_plugin::Header, keyless::PermittedOrigins};
use axum::{
	Json, Router,
	extract::State,
	http::{HeaderMap, StatusCode},
	response::{IntoResponse, Response},
	routing::post,
};
use serde_json::json;
use std::{
	collections::HashSet,
	sync::atomic::{AtomicUsize, Ordering::SeqCst},
};

#[derive(Clone, Copy, Default)]
enum Mode {
	#[default]
	Normal,
	Modern,
	/// A modern server that answers `tools/call` with this result.
	Answers(&'static str),
	Callbacks,
	/// During `tools/call` the server makes this request of its own.
	Asks(&'static str),
	/// `tools/call` is answered only once `released` is notified.
	HoldCall,
	UnsupportedRevision,
	/// Every page lists one tool and offers another page.
	Endless {
		schema_bytes: usize,
	},
	/// `initialize` answers with a JSON-RPC error.
	RejectInitialize,
	/// `initialize` answers with HTTP 500.
	BreakInitialize,
	/// `tools/list` answers with something that is not MCP.
	GarbageList,
	/// `tools/list` answers with a JSON-RPC error.
	RejectList,
	/// The connection ends without an answer to `tools/list`.
	DropList,
	/// `tools/call` fails after the server received it.
	BreakCall,
	RateCall,
	UnreadableCall,
	OversizedCall,
	OversizedResult,
	OversizedEvent,
	OversizedFinalEvent,
	TruncatedFinalEvent,
	RejectCall,
	/// Every request is refused at the authorization layer: `401`, or a `403` with
	/// `insufficient_scope` when `scope` is set.
	RejectCredential {
		scope: bool,
	},
}

struct Seen {
	method: String,
	session: Option<String>,
	headers: HeaderMap,
	params: Value,
}

/// A stateful streamable-HTTP MCP server: sessions are issued by `initialize`, answered with 404
/// once forgotten, and ended by `DELETE`.
#[derive(Default)]
struct Fake {
	live: Mutex<HashSet<String>>,
	issued: AtomicUsize,
	lost_calls: AtomicUsize,
	input_replies: Mutex<Vec<Value>>,
	input_reply: tokio::sync::Notify,
	held: tokio::sync::Notify,
	released: tokio::sync::Notify,
	seen: Mutex<Vec<Seen>>,
	deleted: Mutex<Vec<String>>,
	tools: Mutex<Vec<Value>>,
	mode: Mutex<Mode>,
}

fn alpha() -> Value {
	json!({
		"name": "alpha",
		"description": "Alpha tool",
		"inputSchema": {"type": "object", "properties": {"q": {"type": "string"}}}
	})
}

fn beta() -> Value {
	json!({"name": "beta", "inputSchema": {"type": "object"}})
}

fn reply(id: Value, result: Value) -> Response {
	Json(json!({"jsonrpc": "2.0", "id": id, "result": result})).into_response()
}

impl Fake {
	fn new(tools: Vec<Value>) -> Arc<Self> {
		Arc::new(Self {
			tools: Mutex::new(tools),
			..Self::default()
		})
	}

	fn set_mode(&self, mode: Mode) {
		*self.mode.lock().unwrap() = mode;
	}

	fn set_tools(&self, tools: Vec<Value>) {
		*self.tools.lock().unwrap() = tools;
	}

	fn count(&self, method: &str) -> usize {
		self.seen
			.lock()
			.unwrap()
			.iter()
			.filter(|seen| seen.method == method)
			.count()
	}

	fn requests(&self) -> usize {
		self.seen.lock().unwrap().len()
	}

	/// The session ids that requests other than `initialize` carried.
	fn sessions_used(&self) -> HashSet<Option<String>> {
		self.seen
			.lock()
			.unwrap()
			.iter()
			.filter(|seen| !matches!(seen.method.as_str(), "initialize" | "server/discover"))
			.map(|seen| seen.session.clone())
			.collect()
	}

	fn call_params(&self) -> Vec<Value> {
		self.seen
			.lock()
			.unwrap()
			.iter()
			.filter(|seen| seen.method == "tools/call")
			.map(|seen| seen.params.clone())
			.collect()
	}

	fn deleted(&self) -> Vec<String> {
		self.deleted.lock().unwrap().clone()
	}

	fn page(&self, cursor: &Value) -> Value {
		let mode = *self.mode.lock().unwrap();
		if let Mode::Endless { schema_bytes } = mode {
			let n: usize = cursor.as_str().map_or(0, |cursor| cursor.parse().unwrap());
			return json!({
				"tools": [{
					"name": format!("tool{n}"),
					"inputSchema": {"type": "object", "description": "x".repeat(schema_bytes)}
				}],
				"nextCursor": (n + 1).to_string()
			});
		}
		let tools = self.tools.lock().unwrap().clone();
		if cursor.is_null() {
			json!({"tools": tools[..1], "nextCursor": "second"})
		} else {
			json!({"tools": tools[1..]})
		}
	}

	fn initialize(&self, id: Value, body: &Value) -> Response {
		match *self.mode.lock().unwrap() {
			Mode::RejectInitialize => Json(json!({
				"jsonrpc": "2.0",
				"id": id,
				"error": {"code": -32603, "message": "initialize refused"}
			}))
			.into_response(),
			Mode::BreakInitialize => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
			_ => {
				let session = format!("s{}", self.issued.fetch_add(1, SeqCst) + 1);
				self.live.lock().unwrap().insert(session.clone());
				let result = json!({
					"protocolVersion": body["params"]["protocolVersion"],
					"capabilities": {"tools": {}},
					"serverInfo": {"name": "fake", "version": "1.0.0"}
				});
				([("mcp-session-id", session)], reply(id, result)).into_response()
			}
		}
	}
}

async fn rpc(
	State(fake): State<Arc<Fake>>,
	headers: HeaderMap,
	Json(body): Json<Value>,
) -> Response {
	let method = body["method"].as_str().unwrap_or_default().to_owned();
	let session = headers
		.get("mcp-session-id")
		.and_then(|value| value.to_str().ok())
		.map(str::to_owned);
	fake.seen.lock().unwrap().push(Seen {
		method: method.clone(),
		session: session.clone(),
		headers,
		params: body["params"].clone(),
	});
	let id = body.get("id").cloned();
	if let Mode::RejectCredential { scope } = *fake.mode.lock().unwrap() {
		return if scope {
			(
				StatusCode::FORBIDDEN,
				[(
					"www-authenticate",
					r#"Bearer error="insufficient_scope", scope="files.write""#,
				)],
			)
				.into_response()
		} else {
			(
				StatusCode::UNAUTHORIZED,
				[("www-authenticate", r#"Bearer realm="fake""#)],
			)
				.into_response()
		};
	}
	let modern = matches!(
		*fake.mode.lock().unwrap(),
		Mode::Modern | Mode::Answers(_) | Mode::UnsupportedRevision
	);
	if method == "server/discover" && modern {
		let version = if matches!(*fake.mode.lock().unwrap(), Mode::UnsupportedRevision) {
			"2099-01-01"
		} else {
			"2026-07-28"
		};
		return reply(
			id.unwrap(),
			json!({"resultType":"complete","supportedVersions":[version],"capabilities":{"tools":{}},"ttlMs":0,"cacheScope":"private"}),
		);
	}
	if modern {
		assert!(session.is_none(), "modern HTTP carries no protocol session");
		assert_eq!(
			body["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"],
			"2026-07-28"
		);
		if method == "tools/list" {
			return reply(id.unwrap(), json!({"tools":[alpha(), beta()]}));
		}
		if method == "tools/call" {
			if let Mode::Answers(result) = *fake.mode.lock().unwrap() {
				return reply(id.unwrap(), serde_json::from_str(result).unwrap());
			}
			if body["params"].get("requestState").is_none() {
				return reply(
					id.unwrap(),
					json!({"resultType":"input_required","requestState":"opaque:do-not-parse/λ","inputRequests":{
						"sample":{"method":"sampling/createMessage","params":{"messages":[{"role":"user","content":{"type":"text","text":"sample"}}],"maxTokens":32}},
						"form":{"method":"elicitation/create","params":{"mode":"form","message":"choose","requestedSchema":{"type":"object","properties":{"ok":{"type":"boolean"}}}}}
					}}),
				);
			}
			return reply(
				id.unwrap(),
				json!({"resultType":"complete","content":[{"type":"text","text":"continued"}]}),
			);
		}
		panic!("unexpected modern method {method}");
	}

	if method == "initialize" {
		return fake.initialize(id.unwrap(), &body);
	}
	match session {
		Some(session) if fake.live.lock().unwrap().contains(&session) => {}
		Some(_) => return StatusCode::NOT_FOUND.into_response(),
		None => return StatusCode::BAD_REQUEST.into_response(),
	}
	if method.is_empty() && (body.get("result").is_some() || body.get("error").is_some()) {
		fake.input_replies.lock().unwrap().push(body);
		fake.input_reply.notify_one();
		return StatusCode::ACCEPTED.into_response();
	}

	let Some(id) = id else {
		return StatusCode::ACCEPTED.into_response();
	};
	let asked: Vec<Value> = match *fake.mode.lock().unwrap() {
		Mode::Callbacks => vec![
			json!({"method":"sampling/createMessage","params":{"messages":[{"role":"user","content":{"type":"text","text":"sample"}}],"maxTokens":32}});
			2
		],
		Mode::Asks(request) => vec![serde_json::from_str(request).unwrap()],
		_ => Vec::new(),
	};
	if method == "tools/call" && !asked.is_empty() {
		let bytes = async_stream::stream! {
			let expected = asked.len();
			for (n, mut message) in asked.into_iter().enumerate() {
				message["jsonrpc"] = json!("2.0");
				message["id"] = json!(format!("ask-{n}"));
				yield Ok::<_, std::io::Error>(format!("data: {message}\n\n"));
			}
			loop {
				let notified = fake.input_reply.notified();
				if fake.input_replies.lock().unwrap().len() == expected { break; }
				notified.await;
			}
			let message = json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":"outer call continued"}]}});
			yield Ok::<_, std::io::Error>(format!("data: {message}\n\n"));
		};
		return (
			[("content-type", "text/event-stream")],
			axum::body::Body::from_stream(bytes),
		)
			.into_response();
	}

	let hold = matches!(*fake.mode.lock().unwrap(), Mode::HoldCall);
	if method == "tools/call" && hold {
		fake.held.notify_one();
		fake.released.notified().await;
		return reply(
			id,
			json!({"content":[{"type":"text","text":"held call ended"}]}),
		);
	}

	match method.as_str() {
		"tools/list" if matches!(*fake.mode.lock().unwrap(), Mode::RejectList) => {
			Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32603,"message":"list rejected"}}))
				.into_response()
		}
		// Ends the task of this connection, without a panic message.
		"tools/list" if matches!(*fake.mode.lock().unwrap(), Mode::DropList) => {
			std::panic::resume_unwind(Box::new("connection dropped"))
		}
		"tools/list" if matches!(*fake.mode.lock().unwrap(), Mode::GarbageList) => {
			([("content-type", "text/plain")], "not MCP").into_response()
		}
		"tools/list" => reply(id, fake.page(&body["params"]["cursor"])),
		"tools/call" if matches!(*fake.mode.lock().unwrap(), Mode::BreakCall) => {
			StatusCode::INTERNAL_SERVER_ERROR.into_response()
		}
		"tools/call" if matches!(*fake.mode.lock().unwrap(), Mode::RateCall) => (
			StatusCode::TOO_MANY_REQUESTS,
			[("retry-after", "60")],
			"busy",
		)
			.into_response(),
		"tools/call" if matches!(*fake.mode.lock().unwrap(), Mode::UnreadableCall) => {
			([("content-type", "application/json")], "broken").into_response()
		}
		"tools/call" if matches!(*fake.mode.lock().unwrap(), Mode::OversizedCall) => {
			([("content-type", "application/json")], "x".repeat(256_001)).into_response()
		}
		"tools/call" if matches!(*fake.mode.lock().unwrap(), Mode::OversizedResult) => {
			Json(json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":"x".repeat(256_001)}]}})).into_response()
		}
		"tools/call" if matches!(*fake.mode.lock().unwrap(), Mode::OversizedEvent) => {
			([("content-type", "text/event-stream")], format!("data: {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{{\"detail\":\"{}\"}}}}\n\n", "x".repeat(256_001))).into_response()
		}
		"tools/call" if matches!(*fake.mode.lock().unwrap(), Mode::OversizedFinalEvent) => {
			let event = json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":"x".repeat(256_001)}]}});
			([("content-type", "text/event-stream")], format!("data: {event}\n\n")).into_response()
		}
		"tools/call" if matches!(*fake.mode.lock().unwrap(), Mode::TruncatedFinalEvent) => {
			let event = json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":"x".repeat(256_001)}]}});
			([("content-type", "text/event-stream")], format!("data: {event}")).into_response()
		}
		"tools/call" if matches!(*fake.mode.lock().unwrap(), Mode::RejectCall) => {
			Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32603,"message":"call rejected"}}))
				.into_response()
		}
		"tools/call" => {
			if fake
				.lost_calls
				.fetch_update(SeqCst, SeqCst, |left| left.checked_sub(1))
				.is_ok()
			{
				return StatusCode::NOT_FOUND.into_response();
			}
			let arguments = &body["params"]["arguments"];
			let failed = arguments["fail"] == json!(true);
			let text = if failed {
				"boom".to_owned()
			} else {
				arguments.to_string()
			};
			reply(
				id,
				json!({"content": [{"type": "text", "text": text}], "isError": failed}),
			)
		}
		other => panic!("unexpected MCP method {other:?}"),
	}
}

async fn end_session(State(fake): State<Arc<Fake>>, headers: HeaderMap) -> StatusCode {
	let session = headers["mcp-session-id"].to_str().unwrap().to_owned();
	fake.live.lock().unwrap().remove(&session);
	fake.deleted.lock().unwrap().push(session);
	StatusCode::OK
}

fn router(fake: Arc<Fake>) -> Router {
	Router::new()
		.route(
			"/mcp",
			post(rpc)
				.get(|| async { StatusCode::METHOD_NOT_ALLOWED })
				.delete(end_session),
		)
		.with_state(fake)
}

fn server(name: &str) -> PluginServer {
	PluginServer {
		plugin: PluginName::try_from(name.to_owned()).unwrap(),
		digest: "sha256:copy".into(),
		server: ServerName::try_from("docs".to_owned()).unwrap(),
	}
}

fn remote(origin: &str, headers: &[(&str, &str)]) -> RemoteServer {
	RemoteServer {
		url: format!("{origin}/mcp").parse().unwrap(),
		headers: headers
			.iter()
			.map(|(name, value)| Header {
				name: (*name).to_owned(),
				value: (*value).to_owned(),
			})
			.collect(),
	}
}

const TENANT: TenantId = TenantId::new(Uuid::from_u128(9));
const WORKSPACE: WorkspaceId = WorkspaceId::new(Uuid::from_u128(1));

async fn bind() -> (tokio::net::TcpListener, String) {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let origin = format!("http://{}", listener.local_addr().unwrap());
	(listener, origin)
}

fn sessions(permitted: &[&str], idle: Duration) -> McpPluginSessions {
	McpPluginSessions::with_idle(
		KeylessAccess::permitting(PermittedOrigins::parse(permitted).unwrap()),
		ToolClients::new().unwrap(),
		idle,
	)
	.scoped(TENANT, WORKSPACE)
}

/// A fake MCP server at a permitted loopback origin, and the sessions that reach it.
struct Fixture {
	fake: Arc<Fake>,
	config: RemoteServer,
	sessions: McpPluginSessions,
	run: Uuid,
	server: tokio::task::JoinHandle<()>,
}

impl Fixture {
	async fn start() -> Self {
		Self::start_with(&[], IDLE_LIMIT).await
	}

	async fn start_with(headers: &[(&str, &str)], idle: Duration) -> Self {
		let fake = Fake::new(vec![alpha(), beta()]);
		let (listener, origin) = bind().await;
		let app = router(fake.clone());
		Self {
			config: remote(&origin, headers),
			sessions: sessions(&[&origin], idle),
			fake,
			run: Uuid::new_v4(),
			server: tokio::spawn(async move { axum::serve(listener, app).await.unwrap() }),
		}
	}

	async fn list(&self) -> Result<Vec<ListedTool>> {
		self.list_for(self.run).await
	}

	async fn list_for(&self, run: Uuid) -> Result<Vec<ListedTool>> {
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				self.sessions
					.list(outside, run, &server("demo"), &self.config, None)
					.await
			},
		))
		.await
	}

	async fn call(&self, tool: &str, digest: &str, arguments: Value) -> Result<Value> {
		self.call_for(self.run, tool, digest, arguments).await
	}

	async fn call_for(
		&self,
		run: Uuid,
		tool: &str,
		digest: &str,
		arguments: Value,
	) -> Result<Value> {
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				self.sessions
					.call(
						outside,
						run,
						&server("demo"),
						&self.config,
						tool,
						digest,
						false,
						arguments,
						"key-1",
						None,
					)
					.await
			},
		))
		.await
	}
}

impl Drop for Fixture {
	fn drop(&mut self) {
		self.server.abort();
	}
}

async fn until(condition: impl Fn() -> bool) {
	for _ in 0..500 {
		if condition() {
			return;
		}
		tokio::time::sleep(Duration::from_millis(10)).await;
	}
	panic!("the condition never held");
}

fn digest(tool: &Value) -> String {
	schema_digest(&tool["inputSchema"])
}

fn failure(error: Error) -> Option<ListFailure> {
	match error {
		Error::Port(source) => source.downcast_ref::<ListFailure>().copied(),
		_ => None,
	}
}

#[tokio::test]
async fn list_returns_the_tools_of_every_page() {
	let fixture = Fixture::start().await;

	let tools = fixture.list().await.unwrap();

	assert_eq!(
		tools,
		vec![
			ListedTool {
				name: "alpha".into(),
				description: Some("Alpha tool".into()),
				input_schema: alpha()["inputSchema"].clone(),
			},
			ListedTool {
				name: "beta".into(),
				description: None,
				input_schema: beta()["inputSchema"].clone(),
			},
		]
	);
}

#[tokio::test]
async fn one_session_serves_listing_and_calling() {
	let fixture = Fixture::start().await;
	let arguments = json!({"q": "rust"});

	fixture.list().await.unwrap();
	fixture.list().await.unwrap();
	let result = fixture
		.call("alpha", &digest(&alpha()), arguments.clone())
		.await
		.unwrap();

	assert_eq!(result["content"][0]["text"], arguments.to_string());
	assert_eq!(fixture.fake.count("initialize"), 1);
	assert_eq!(
		fixture.fake.sessions_used(),
		HashSet::from([Some("s1".to_owned())])
	);
	let sent = fixture.fake.call_params();
	assert_eq!(sent.len(), 1);
	assert_eq!(sent[0]["name"], "alpha");
	assert_eq!(sent[0]["arguments"], arguments);
}

#[tokio::test]
async fn closing_the_run_ends_the_session_and_the_next_call_starts_another() {
	let fixture = Fixture::start().await;
	fixture.list().await.unwrap();

	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| fixture.sessions.close(outside, fixture.run).await,
	))
	.await;

	assert_eq!(fixture.fake.deleted(), ["s1"]);
	fixture
		.call("alpha", &digest(&alpha()), json!({}))
		.await
		.unwrap();
	assert_eq!(fixture.fake.count("initialize"), 2);
}

#[tokio::test]
async fn closing_a_run_that_never_opened_a_session_changes_nothing() {
	let fixture = Fixture::start().await;
	fixture.list().await.unwrap();

	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| fixture.sessions.close(outside, Uuid::new_v4()).await,
	))
	.await;

	fixture.list().await.unwrap();
	assert_eq!(fixture.fake.count("initialize"), 1);
	assert!(fixture.fake.deleted().is_empty());
}

#[tokio::test]
async fn a_sent_call_is_never_replayed_on_session_loss_and_a_later_call_reopens_explicitly() {
	let fixture = Fixture::start().await;
	fixture.list().await.unwrap();
	// Lose the session at tools/call, after the pre-call listing succeeded.
	fixture.fake.lost_calls.store(1, SeqCst);
	let result = fixture
		.call("alpha", &digest(&alpha()), json!({"q":"first"}))
		.await;
	assert_eq!(result.unwrap()["error"]["status"], 404);
	assert_eq!(fixture.fake.count("tools/call"), 1);
	assert_eq!(fixture.fake.count("initialize"), 1);
	let result = fixture
		.call("alpha", &digest(&alpha()), json!({"q":"second"}))
		.await
		.unwrap();
	assert_eq!(result["isError"], false);
	assert_eq!(fixture.fake.count("initialize"), 2);
	assert_eq!(
		fixture.fake.call_params()[1]["arguments"],
		json!({"q":"second"})
	);
}

#[tokio::test]
async fn plugin_call_definitive_and_retryable_results_are_classified() {
	let fixture = Fixture::start().await;
	fixture.list().await.unwrap();
	fixture.fake.set_mode(Mode::RateCall);
	let limited = fixture.call("alpha", &digest(&alpha()), json!({})).await;
	assert!(
		matches!(limited, Err(Error::ToolNotDelivered { retry_after: Some(delay), .. }) if delay == Duration::from_secs(60))
	);
	fixture.fake.set_mode(Mode::UnreadableCall);
	assert!(matches!(
		fixture.call("alpha", &digest(&alpha()), json!({})).await,
		Err(Error::Upstream(_))
	));
	fixture.fake.set_mode(Mode::OversizedCall);
	assert!(matches!(
		fixture.call("alpha", &digest(&alpha()), json!({})).await,
		Err(Error::Upstream(_))
	));
	fixture.fake.set_mode(Mode::OversizedResult);
	let success = fixture
		.call("alpha", &digest(&alpha()), json!({}))
		.await
		.unwrap();
	assert_eq!(
		success,
		json!({"message":"The call succeeded but its result could not be read."})
	);
	fixture.fake.set_mode(Mode::OversizedEvent);
	let event = tokio::time::timeout(
		Duration::from_secs(3),
		fixture.call("alpha", &digest(&alpha()), json!({})),
	)
	.await
	.unwrap();
	assert!(matches!(event, Err(Error::Upstream(_))));
	fixture.fake.set_mode(Mode::OversizedFinalEvent);
	let final_event = tokio::time::timeout(
		Duration::from_secs(3),
		fixture.call("alpha", &digest(&alpha()), json!({})),
	)
	.await
	.unwrap()
	.unwrap();
	assert_eq!(final_event, success);
	fixture.fake.set_mode(Mode::TruncatedFinalEvent);
	let truncated = tokio::time::timeout(
		Duration::from_secs(10),
		fixture.call("alpha", &digest(&alpha()), json!({})),
	)
	.await
	.unwrap();
	assert!(matches!(truncated, Err(Error::Upstream(_))));
	fixture.fake.set_mode(Mode::RejectCall);
	let rejected = fixture
		.call("alpha", &digest(&alpha()), json!({}))
		.await
		.unwrap();
	assert_eq!(
		rejected,
		crate::tools::mcp_protocol_failure(-32603, "call rejected", false)
	);
}

#[tokio::test]
async fn a_call_that_failed_after_the_server_got_it_is_not_sent_again() {
	let fixture = Fixture::start().await;
	fixture.list().await.unwrap();
	fixture.fake.set_mode(Mode::BreakCall);

	let result = fixture
		.call("alpha", &digest(&alpha()), json!({"q": "x"}))
		.await;

	let result = result.unwrap();
	assert_eq!(result["error"]["status"], 500);
	assert!(
		result["error"]["message"]
			.as_str()
			.unwrap()
			.contains("may have started")
	);
	assert_eq!(fixture.fake.count("tools/call"), 1);
	let idempotent =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				fixture
					.sessions
					.call(
						outside,
						fixture.run,
						&server("demo"),
						&fixture.config,
						"alpha",
						&digest(&alpha()),
						true,
						json!({"q": "x"}),
						"read-only-key",
						None,
					)
					.await
			},
		))
		.await;
	// Idempotency cannot turn a lost result into proof of non-delivery.
	let receipt = idempotent.unwrap();
	assert_eq!(receipt["error"]["status"], 500);
	assert!(
		receipt["error"]["message"]
			.as_str()
			.unwrap()
			.contains("may have started")
	);
	assert_eq!(fixture.fake.count("tools/call"), 2);
}

#[tokio::test]
async fn retained_and_reopened_sessions_refuse_a_tool_whose_schema_changed_or_disappeared() {
	for reopen in [false, true] {
		for remove in [false, true] {
			let fixture = Fixture::start().await;
			let pinned = digest(&alpha());
			fixture.list().await.unwrap();
			if reopen {
				aidash_application::OutsideTx::with_owner(
					aidash_application::OutsideTx::with_root(
						|_| {},
						async |outside| fixture.sessions.close(outside, fixture.run).await,
					),
				)
				.await;
			}
			let changed = json!({
				"name": "alpha",
				"description": "Alpha tool",
				"inputSchema": {"type": "object", "properties": {"q": {"type": "integer"}}}
			});
			fixture.fake.set_tools(if remove {
				vec![beta()]
			} else {
				vec![changed.clone(), beta()]
			});

			for _ in 0..2 {
				let refused = fixture.call("alpha", &pinned, json!({"q": "x"})).await;
				assert!(changed_capability(&refused, "alpha"), "{refused:?}");
			}
			let gone = fixture.call("gamma", &pinned, json!({})).await;
			assert!(changed_capability(&gone, "gamma"), "{gone:?}");
			assert_eq!(fixture.fake.count("tools/call"), 0);

			fixture.fake.set_tools(vec![changed.clone(), beta()]);
			fixture
				.call("alpha", &digest(&changed), json!({"q": 1}))
				.await
				.unwrap();
			assert_eq!(fixture.fake.count("tools/call"), 1);
		}
	}
}

#[tokio::test]
async fn an_mcp_error_result_is_returned_as_data() {
	let fixture = Fixture::start().await;
	fixture.list().await.unwrap();

	let result = fixture
		.call("alpha", &digest(&alpha()), json!({"fail": true}))
		.await
		.unwrap();

	assert_eq!(
		result,
		json!({"is_error": true, "content": [{"type": "text", "text": "boom"}]})
	);
}

#[tokio::test]
async fn arguments_must_be_an_object() {
	let fixture = Fixture::start().await;

	let result = fixture
		.call("alpha", &digest(&alpha()), json!("not an object"))
		.await;

	assert!(matches!(result, Err(Error::ToolRefused(_))));
	assert_eq!(fixture.fake.requests(), 0);
}

#[tokio::test]
async fn the_servers_headers_accompany_every_request() {
	let fixture =
		Fixture::start_with(&[("x-plugin", "demo"), ("X-Region", "eu")], IDLE_LIMIT).await;

	fixture.list().await.unwrap();
	fixture
		.call("alpha", &digest(&alpha()), json!({}))
		.await
		.unwrap();

	let seen = fixture.fake.seen.lock().unwrap();
	for seen in seen.iter() {
		assert_eq!(seen.headers["x-plugin"], "demo", "{}", seen.method);
		assert_eq!(seen.headers["x-region"], "eu", "{}", seen.method);
	}
}

fn pasted(value: &str, attach: aidash_capability::workspace_secret::Attach) -> CallSecret {
	CallSecret::Value {
		record: aidash_application::workspace_secrets::SecretRecord {
			id: Uuid::new_v4(),
			version: "1".into(),
			host: "127.0.0.1".into(),
		},
		value: secrecy::SecretString::from(value.to_owned()),
		attach,
	}
}

#[rstest::rstest]
#[case::authorization_carries_bearer(
	aidash_capability::workspace_secret::Attach::Bearer,
	"authorization",
	"Bearer s3cret"
)]
#[case::another_header_carries_the_raw_value(
	aidash_capability::workspace_secret::Attach::Header { name: "X-Api-Key".into() },
	"x-api-key",
	"s3cret"
)]
#[case::raw_authorization(
	aidash_capability::workspace_secret::Attach::Header { name: "Authorization".into() },
	"authorization",
	"s3cret"
)]
#[tokio::test]
async fn a_pasted_secret_accompanies_every_request_in_its_header(
	#[case] attach: aidash_capability::workspace_secret::Attach,
	#[case] header: &str,
	#[case] value: &str,
) {
	let fixture = Fixture::start_with(&[("X-Region", "eu")], IDLE_LIMIT).await;
	let secret = pasted("s3cret", attach);

	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			fixture
				.sessions
				.list(
					outside,
					fixture.run,
					&server("demo"),
					&fixture.config,
					Some(&secret),
				)
				.await
		},
	))
	.await
	.unwrap();
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			fixture
				.sessions
				.call(
					outside,
					fixture.run,
					&server("demo"),
					&fixture.config,
					"alpha",
					&digest(&alpha()),
					false,
					json!({}),
					"key-1",
					Some(&secret),
				)
				.await
		},
	))
	.await
	.unwrap();

	let seen = fixture.fake.seen.lock().unwrap();
	assert!(!seen.is_empty());
	for seen in seen.iter() {
		let values: Vec<_> = seen.headers.get_all(header).iter().collect();
		assert_eq!(values, [value], "{}", seen.method);
		assert_eq!(seen.headers["x-region"], "eu", "{}", seen.method);
	}
}

#[tokio::test]
async fn a_session_requires_the_same_secret_version_and_attachment() {
	let fixture = Fixture::start().await;
	let first = pasted("first", aidash_capability::workspace_secret::Attach::Bearer);
	let CallSecret::Value { record, .. } = &first else {
		unreachable!()
	};
	let mut rotated_record = record.clone();
	rotated_record.version = "2".into();
	let rotated = CallSecret::Value {
		record: rotated_record,
		value: secrecy::SecretString::from("second".to_owned()),
		attach: aidash_capability::workspace_secret::Attach::Bearer,
	};

	let changed_header = CallSecret::Value {
		record: record.clone(),
		value: secrecy::SecretString::from("first".to_owned()),
		attach: aidash_capability::workspace_secret::Attach::Header {
			name: "X-Api-Key".into(),
		},
	};
	for secret in [&first, &changed_header, &rotated] {
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				fixture
					.sessions
					.list(
						outside,
						fixture.run,
						&server("demo"),
						&fixture.config,
						Some(secret),
					)
					.await
			},
		))
		.await
		.unwrap();
	}

	let seen = fixture.fake.seen.lock().unwrap();
	let last = seen.last().unwrap();
	assert!(seen.iter().any(|request| {
		request
			.headers
			.get("x-api-key")
			.is_some_and(|value| value == "first")
	}));
	assert_eq!(last.headers["authorization"], "Bearer second");
	assert_eq!(fixture.fake.issued.load(SeqCst), 3);
}

/// The Credential Broker's route for one call: every request goes to `base` with `token`.
struct StubRoute {
	base: reqwest::Url,
	token: &'static str,
}

#[async_trait::async_trait]
impl aidash_application::workspace_secrets::SecretRouteSource for StubRoute {
	fn tenant_id(&self) -> TenantId {
		TENANT
	}
	async fn route(&self) -> Result<aidash_application::workspace_secrets::SecretRoute> {
		Ok(aidash_application::workspace_secrets::SecretRoute {
			tenant_id: self.tenant_id(),
			base: self.base.clone(),
			token: secrecy::SecretString::from(self.token.to_owned()),
		})
	}
}

#[tokio::test]
async fn a_brokered_secret_sends_every_request_to_the_broker_with_its_token_and_no_value() {
	// The fake plays the broker; the server itself is public and never reached directly.
	let fixture = Fixture::start().await;
	let broker = fixture.config.url.clone();
	let sessions = sessions(&[], IDLE_LIMIT);
	let config = remote("https://docs.example.com", &[]);
	let record = aidash_application::workspace_secrets::SecretRecord {
		id: Uuid::new_v4(),
		version: "1".into(),
		host: "docs.example.com".into(),
	};
	aidash_application::OutsideTx::test_root(async |outside| {
		let other = sessions.scoped(TenantId::new(Uuid::from_u128(2)), WORKSPACE);
		let server = server("demo");
		for token in ["capability-token", "another-call"] {
			let secret = CallSecret::Brokered {
				record: record.clone(),
				source: Arc::new(StubRoute {
					base: broker.clone(),
					token,
				}),
				rest: String::new(),
			};
			let before = fixture.fake.seen.lock().unwrap().len();
			assert!(matches!(
				other
					.list(outside, fixture.run, &server, &config, Some(&secret))
					.await,
				Err(Error::ForbiddenBecause(ForbiddenReason::WrongScope))
			));
			assert_eq!(fixture.fake.seen.lock().unwrap().len(), before);
			sessions
				.list(outside, fixture.run, &server, &config, Some(&secret))
				.await
				.unwrap();
			let seen = fixture.fake.seen.lock().unwrap();
			assert!(seen.len() > before);
			for request in &seen[before..] {
				assert_eq!(
					request.headers["x-aidash-secret-call"], token,
					"{}",
					request.method
				);
				assert!(
					!request.headers.contains_key("authorization"),
					"{}",
					request.method
				);
			}
		}
		sessions.close(outside, fixture.run).await;
	})
	.await;
	assert_eq!(fixture.fake.count("initialize"), 2);
}

#[rstest::rstest]
#[case::unauthorized(false)]
#[case::insufficient_scope(true)]
#[tokio::test]
async fn a_server_that_refuses_a_pasted_secret_answers_secret_rejected_not_a_connection(
	#[case] scope: bool,
) {
	let fixture = Fixture::start().await;
	fixture.fake.set_mode(Mode::RejectCredential { scope });
	let secret = pasted("wrong", aidash_capability::workspace_secret::Attach::Bearer);

	let listed =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				fixture
					.sessions
					.list(
						outside,
						fixture.run,
						&server("demo"),
						&fixture.config,
						Some(&secret),
					)
					.await
			},
		))
		.await;
	let called =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				fixture
					.sessions
					.call(
						outside,
						Uuid::new_v4(),
						&server("demo"),
						&fixture.config,
						"alpha",
						&digest(&alpha()),
						false,
						json!({}),
						"key-1",
						Some(&secret),
					)
					.await
			},
		))
		.await;

	// Listing: a typed failure the Run-start pin reports as `secret_rejected`, not a connection.
	let error = listed.unwrap_err();
	assert!(!matches!(error, Error::Connection(_)), "{error:?}");
	assert!(
		matches!(
			&error,
			Error::ToolRefused(refusal)
				if aidash_domain::tool::outside::OutsideRefusal::named(refusal)
					== Some(&aidash_domain::tool::outside::OutsideRefusal::SecretRejected)
		),
		"{error:?}"
	);
	// Calling: an ordinary tool failure the model reads; nothing was executed.
	assert_eq!(called.unwrap()["error"], "secret_rejected");
	assert_eq!(fixture.fake.count("tools/call"), 0);
}

#[tokio::test]
async fn a_refused_oauth_connection_still_reads_as_connection_required() {
	let fixture = Fixture::start().await;
	fixture
		.fake
		.set_mode(Mode::RejectCredential { scope: false });

	let listed =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				fixture
					.sessions
					.list(outside, fixture.run, &server("demo"), &fixture.config, None)
					.await
			},
		))
		.await;

	assert!(matches!(listed, Err(Error::Connection(_))), "{listed:?}");
}

#[tokio::test]
async fn a_secret_that_cannot_be_a_header_value_is_refused_before_any_request() {
	let fixture = Fixture::start().await;
	let secret = pasted(
		"line\nbreak",
		aidash_capability::workspace_secret::Attach::Header {
			name: "X-Api-Key".into(),
		},
	);

	let listed =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				fixture
					.sessions
					.list(
						outside,
						fixture.run,
						&server("demo"),
						&fixture.config,
						Some(&secret),
					)
					.await
			},
		))
		.await;

	assert!(listed.is_err());
	assert_eq!(fixture.fake.requests(), 0);
}

#[tokio::test]
async fn an_origin_the_deployment_did_not_permit_is_refused_before_any_connection() {
	let (listener, origin) = bind().await;
	let sessions = sessions(&[], IDLE_LIMIT);
	let config = remote(&origin, &[]);

	let listed =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				sessions
					.list(outside, Uuid::new_v4(), &server("demo"), &config, None)
					.await
			},
		))
		.await;
	let called =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				sessions
					.call(
						outside,
						Uuid::new_v4(),
						&server("demo"),
						&config,
						"alpha",
						"digest",
						false,
						json!({}),
						"key-1",
						None,
					)
					.await
			},
		))
		.await;

	assert!(matches!(
		listed,
		Err(Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::NotGranted
		))
	));
	assert_eq!(called.unwrap()["error"]["kind"], "outbound_policy");
	assert!(
		tokio::time::timeout(Duration::from_millis(200), listener.accept())
			.await
			.is_err(),
		"no connection may reach the listener"
	);
}

#[tokio::test]
async fn a_server_that_rejects_initialization_is_reported_as_initialize_failed() {
	for mode in [Mode::RejectInitialize, Mode::BreakInitialize] {
		let fixture = Fixture::start().await;
		fixture.fake.set_mode(mode);

		let listed = fixture.list().await;
		let called = fixture.call("alpha", &digest(&alpha()), json!({})).await;

		assert_eq!(
			failure(listed.unwrap_err()),
			Some(ListFailure::InitializeFailed)
		);
		assert!(matches!(called, Err(Error::ToolNotDelivered { .. })));
		assert_eq!(fixture.fake.count("tools/call"), 0);
	}
}

#[tokio::test]
async fn a_server_nobody_answers_for_is_reported_as_unreachable() {
	// Keep a client's ephemeral port allocated without a listener. Releasing a
	// listener first lets another fixture receive these requests instead.
	// A bound, unconnected socket drops SYNs on Darwin instead of refusing them.
	let (listener, _) = bind().await;
	let reservation = tokio::net::TcpStream::connect(listener.local_addr().unwrap())
		.await
		.unwrap();
	let (_peer, _) = listener.accept().await.unwrap();
	let address = reservation.local_addr().unwrap();
	let origin = format!("http://{address}");
	let sessions = sessions(&[&origin], IDLE_LIMIT);

	let listed =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				sessions
					.list(
						outside,
						Uuid::new_v4(),
						&server("demo"),
						&remote(&origin, &[]),
						None,
					)
					.await
			},
		))
		.await;

	assert_eq!(failure(listed.unwrap_err()), Some(ListFailure::Unreachable));
	let called =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				sessions
					.call(
						outside,
						Uuid::new_v4(),
						&server("demo"),
						&remote(&origin, &[]),
						"alpha",
						&digest(&alpha()),
						false,
						json!({}),
						"key",
						None,
					)
					.await
			},
		))
		.await;
	assert!(matches!(called, Err(Error::ToolNotDelivered { .. })));
}

#[tokio::test]
async fn a_listing_that_is_not_mcp_is_an_invalid_response() {
	let fixture = Fixture::start().await;
	fixture.fake.set_mode(Mode::GarbageList);

	let listed = fixture.list().await;

	assert_eq!(
		failure(listed.unwrap_err()),
		Some(ListFailure::InvalidResponse)
	);
}

#[tokio::test]
async fn a_large_listing_reports_the_shared_byte_limit() {
	let fixture = Fixture::start().await;
	fixture.fake.set_mode(Mode::Endless {
		schema_bytes: 200_000,
	});

	let error = fixture.list().await.unwrap_err();
	assert!(error.to_string().contains("1 MiB"));
	assert_eq!(failure(error), Some(ListFailure::ListingTooLarge));
	assert_eq!(fixture.fake.count("tools/list"), 6);
}

#[tokio::test]
async fn a_session_idle_for_too_long_is_closed_and_opened_again() {
	let fixture = Fixture::start_with(&[], Duration::from_millis(100)).await;
	fixture.list().await.unwrap();

	// No subsequent session operation may be needed to close a quiet session.
	until(|| fixture.fake.deleted() == ["s1"]).await;
	fixture.list().await.unwrap();

	assert_eq!(fixture.fake.count("initialize"), 2);
}

#[tokio::test]
async fn memory_shortage_refuses_only_new_sessions_for_an_over_share_workspace() {
	use std::sync::atomic::{AtomicBool, Ordering};
	struct Pressure(AtomicBool);
	impl McpMemoryShortage for Pressure {
		fn memory_short(&self) -> bool {
			self.0.load(Ordering::Relaxed)
		}
	}
	let mut fixture = Fixture::start().await;
	let pressure = Arc::new(Pressure(AtomicBool::new(false)));
	fixture.sessions = fixture
		.sessions
		.clone()
		.with_memory_shortage(pressure.clone());
	let light = fixture
		.sessions
		.scoped(TENANT, WorkspaceId::new(Uuid::from_u128(2)));
	let identity = server("demo");
	for run in [fixture.run, Uuid::new_v4(), Uuid::new_v4()] {
		fixture.list_for(run).await.unwrap();
	}
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			light
				.list(outside, Uuid::new_v4(), &identity, &fixture.config, None)
				.await
		},
	))
	.await
	.unwrap();

	pressure.0.store(true, Ordering::Relaxed);
	let new_run = Uuid::new_v4();
	let error = fixture.list_for(new_run).await.unwrap_err();
	assert!(matches!(error, Error::Port(source)
		if source.downcast_ref::<McpSessionMemoryShort>().is_some_and(|error| error.share == 2)));
	fixture.list().await.unwrap();
	assert_eq!(
		fixture.fake.count("initialize"),
		4,
		"the refusal started no handshake"
	);
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			light
				.list(outside, Uuid::new_v4(), &identity, &fixture.config, None)
				.await
		},
	))
	.await
	.unwrap();

	pressure.0.store(false, Ordering::Relaxed);
	fixture.list_for(new_run).await.unwrap();
	assert_eq!(fixture.fake.count("initialize"), 6);
}

#[tokio::test]
async fn two_runs_never_share_a_session() {
	let fixture = Fixture::start().await;
	let (first, second) = (Uuid::new_v4(), Uuid::new_v4());

	fixture.list_for(first).await.unwrap();
	fixture.list_for(second).await.unwrap();

	assert_eq!(fixture.fake.count("initialize"), 2);
	assert_eq!(
		fixture.fake.sessions_used(),
		HashSet::from([Some("s1".to_owned()), Some("s2".to_owned())])
	);

	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| fixture.sessions.close(outside, first).await,
	))
	.await;
	assert_eq!(fixture.fake.deleted(), ["s1"]);
	fixture
		.call_for(second, "alpha", &digest(&alpha()), json!({}))
		.await
		.unwrap();
	assert_eq!(
		fixture.fake.count("initialize"),
		2,
		"the other Run keeps its session"
	);
}

#[tokio::test]
async fn modern_http_returns_one_input_batch_and_only_an_explicit_continuation_sends_its_answers() {
	let fixture = Fixture::start().await;
	fixture.fake.set_mode(Mode::Modern);
	fixture.list().await.unwrap();
	let input =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				fixture
					.sessions
					.round(
						outside,
						fixture.run,
						&server("demo"),
						&fixture.config,
						"alpha",
						&digest(&alpha()),
						false,
						json!({"q":"original"}),
						"call",
						None,
						None,
						None,
					)
					.await
			},
		))
		.await
		.unwrap();
	let ToolRound::InputRequired(input) = input else {
		panic!("input batch expected");
	};
	assert_eq!(fixture.fake.count("tools/call"), 1);
	assert_eq!(fixture.fake.count("initialize"), 0);
	let mut checkpoint = CallCheckpoint::new("call".into());
	checkpoint.accept(input).unwrap();
	let now = chrono::Utc::now();
	checkpoint
		.answer("form", json!({"action":"decline"}), now)
		.unwrap();
	checkpoint.answer("sample", json!({"role":"assistant","model":"run-model","content":{"type":"text","text":"approved answer"}}), now).unwrap();
	let result =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				fixture
					.sessions
					.round(
						outside,
						fixture.run,
						&server("demo"),
						&fixture.config,
						"alpha",
						&digest(&alpha()),
						false,
						json!({"q":"original"}),
						"call",
						Some(&checkpoint),
						None,
						None,
					)
					.await
			},
		))
		.await
		.unwrap();
	assert!(
		matches!(result, ToolRound::Complete(value) if value["content"][0]["text"] == "continued")
	);
	let params = fixture.fake.call_params();
	assert_eq!(params.len(), 2);
	assert_eq!(params[1]["name"], params[0]["name"]);
	assert_eq!(params[1]["arguments"], params[0]["arguments"]);
	assert_eq!(params[1]["requestState"], "opaque:do-not-parse/λ");
	assert_eq!(params[1]["inputResponses"]["form"]["action"], "decline");
	assert_eq!(
		params[1]["inputResponses"]["sample"]["content"]["text"],
		"approved answer"
	);
}

#[tokio::test]
async fn recognized_modern_discovery_with_an_unsupported_revision_never_downgrades_to_initialize() {
	let fixture = Fixture::start().await;
	fixture.fake.set_mode(Mode::UnsupportedRevision);
	assert!(fixture.list().await.is_err());
	assert_eq!(fixture.fake.count("initialize"), 0);
	assert_eq!(fixture.fake.count("tools/call"), 0);
}

#[tokio::test]
async fn legacy_inputs_are_answered_inside_the_live_call_and_overlaps_are_refused() {
	struct Answered(AtomicUsize);
	#[async_trait]
	impl PluginInputs for Answered {
		async fn request(&self, _id: String, _request: InputRequest) -> Result<Value> {
			self.0.fetch_add(1, SeqCst);
			tokio::time::sleep(Duration::from_millis(50)).await;
			Ok(
				json!({"role":"assistant","content":{"type":"text","text":"sampled"},"model":"run-model"}),
			)
		}
	}
	for allow in [true, false] {
		let fixture = Fixture::start().await;
		fixture.fake.set_mode(Mode::Callbacks);
		fixture.list().await.unwrap();
		let handler = Arc::new(Answered(AtomicUsize::new(0)));
		let input: Option<Arc<dyn PluginInputs>> =
			allow.then(|| handler.clone() as Arc<dyn PluginInputs>);
		let round = tokio::time::timeout(
			Duration::from_secs(3),
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					fixture
						.sessions
						.round(
							outside,
							fixture.run,
							&server("demo"),
							&fixture.config,
							"alpha",
							&digest(&alpha()),
							false,
							json!({}),
							"call",
							None,
							input,
							None,
						)
						.await
				},
			)),
		)
		.await
		.unwrap()
		.unwrap();
		assert!(
			matches!(round, ToolRound::Complete(value) if value["content"][0]["text"] == "outer call continued")
		);
		let replies = fixture.fake.input_replies.lock().unwrap();
		assert_eq!(
			replies
				.iter()
				.filter(|reply| reply.get("error").is_some())
				.count(),
			if allow { 1 } else { 2 }
		);
		assert_eq!(handler.0.load(SeqCst), usize::from(allow));
		assert_eq!(fixture.fake.count("tools/call"), 1);
	}
}

#[tokio::test]
async fn a_live_input_wait_is_not_evicted_when_idle_and_can_still_be_cancelled() {
	struct Waiting {
		entered: tokio::sync::Notify,
		released: tokio::sync::Notify,
	}
	#[async_trait]
	impl PluginInputs for Waiting {
		async fn request(&self, _id: String, _request: InputRequest) -> Result<Value> {
			self.entered.notify_one();
			self.released.notified().await;
			Ok(
				json!({"role":"assistant","content":{"type":"text","text":"sampled"},"model":"run-model"}),
			)
		}
	}
	let fixture = Fixture::start_with(&[], Duration::from_millis(10)).await;
	fixture.fake.set_mode(Mode::Callbacks);
	fixture.list().await.unwrap();
	let input = Arc::new(Waiting {
		entered: Default::default(),
		released: Default::default(),
	});
	let server = server("demo");
	let schema = digest(&alpha());
	let sessions = fixture.sessions.clone();
	let run = fixture.run;
	let config = fixture.config.clone();
	let input_for_task = input.clone();
	let mut round = tokio::spawn(aidash_application::OutsideTx::with_owner(
		aidash_application::OutsideTx::with_root(
			|_| {},
			async move |outside| {
				sessions
					.round(
						outside,
						run,
						&server,
						&config,
						"alpha",
						&schema,
						false,
						json!({}),
						"call",
						None,
						Some(input_for_task),
						None,
					)
					.await
			},
		),
	));
	tokio::select! {
		_ = input.entered.notified() => {},
		result = &mut round => panic!("call ended before its input was answered: {result:?}"),
		_ = tokio::time::sleep(Duration::from_secs(3)) => panic!("no input request"),
	}
	tokio::time::sleep(Duration::from_millis(30)).await;
	fixture.list_for(Uuid::new_v4()).await.unwrap();
	assert!(!fixture.fake.deleted().contains(&"s1".to_owned()));
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| fixture.sessions.close(outside, fixture.run).await,
	))
	.await;
	assert!(
		tokio::time::timeout(Duration::from_secs(3), round)
			.await
			.unwrap()
			.unwrap()
			.is_err()
	);
	until(|| fixture.fake.deleted().contains(&"s1".to_owned())).await;
	input.released.notify_one();
}

/// Whether the call was refused because the server no longer offers `name` as pinned.
fn changed_capability(result: &aidash_application::Result<Value>, name: &str) -> bool {
	use aidash_domain::tool::outside::OutsideRefusal;
	matches!(
		result,
		Err(Error::ToolRefused(refusal))
			if matches!(
				OutsideRefusal::named(refusal),
				Some(OutsideRefusal::CapabilityChanged { tool }) if tool == name
			)
	)
}

mod refusals;
mod trial;

#[tokio::test]
async fn a_close_from_an_old_generation_cannot_cancel_its_successor_or_another_workspace() {
	use aidash_domain::{ExecutionGeneration, RunAuthority};

	let fixture = Fixture::start().await;
	let original = RunAuthority {
		workspace_id: Uuid::new_v4().into(),
		task_id: Uuid::new_v4().into(),
		run_id: fixture.run.into(),
		generation: ExecutionGeneration::FIRST.next().unwrap(),
	};
	let previous = fixture.sessions.bind(TENANT, original);
	let current = fixture.sessions.bind(
		TENANT,
		RunAuthority {
			generation: original.generation.next().unwrap(),
			..original
		},
	);
	let other = fixture.sessions.bind(
		TENANT,
		RunAuthority {
			workspace_id: Uuid::new_v4().into(),
			..original
		},
	);
	aidash_application::OutsideTx::test_root(async |outside| {
		let identity = server("demo");
		for view in [&previous, &current, &other] {
			view.list(outside, fixture.run, &identity, &fixture.config, None)
				.await
				.unwrap();
		}
		assert_eq!(fixture.fake.count("initialize"), 3);
		previous.close(outside, fixture.run).await;
		assert_eq!(fixture.fake.deleted(), ["s1"]);
		for view in [&current, &other] {
			view.list(outside, fixture.run, &identity, &fixture.config, None)
				.await
				.unwrap();
			view.close(outside, fixture.run).await;
		}
		assert_eq!(fixture.fake.count("initialize"), 3);
		assert_eq!(fixture.fake.deleted(), ["s1", "s2", "s3"]);
	})
	.await;
}
