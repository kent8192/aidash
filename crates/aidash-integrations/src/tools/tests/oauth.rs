//! Protocol proof at the real HTTP boundary, shared by Registry and Agent Plugin MCP.
use super::*;
use aidash_application::ports::tools::{PluginServer, PluginSessions};
use aidash_application::tenant_secrets::{BearerSource, ConnectionRecord};
use aidash_domain::agent_plugin::{RemoteServer, schema_digest};
use reinhardt_test::msw::{MockResponse, MockServiceWorker, UrlMatcher, rest};
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

#[derive(Default)]
struct Tokens {
	generation: AtomicUsize,
	invalidations: AtomicUsize,
}
#[async_trait]
impl BearerSource for Tokens {
	async fn bearer(&self) -> Result<SecretString> {
		Ok(format!("token-{}", self.generation.load(SeqCst)).into())
	}
	async fn invalidate(&self) {
		self.invalidations.fetch_add(1, SeqCst);
		self.generation.fetch_add(1, SeqCst);
	}
}
fn connection(endpoint: &str, source: Arc<Tokens>) -> CallSecret {
	CallSecret::Connection {
		record: ConnectionRecord {
			id: uuid::Uuid::now_v7(),
			resource: endpoint.into(),
			host: "127.0.0.1".into(),
		},
		source,
	}
}
fn config(endpoint: String) -> ToolConfig {
	ToolConfig::Mcp {
		endpoint,
		tool_name: "lookup".into(),
		replay: "idempotent".into(),
		idempotency_argument: Some("request_id".into()),
		secret: None,
		scopes: None,
		secret_owner: Default::default(),
	}
}
async fn upstream(
	refuse_at: &'static str,
	status: u16,
	permanent: bool,
	modern: bool,
) -> MockServiceWorker {
	upstream_auth(refuse_at, status, permanent, modern, false).await
}
/// The path of a recorded request URL, without its query.
fn path_of(url: &str) -> &str {
	url.split('?').next().unwrap_or(url)
}

/// The loopback port of a started worker, for URLs that must name `localhost`.
fn port_of(worker: &MockServiceWorker) -> String {
	let url = worker.url();
	url.rsplit_once(':')
		.expect("worker URL has a port")
		.1
		.to_owned()
}

async fn upstream_auth(
	refuse_at: &'static str,
	status: u16,
	permanent: bool,
	modern: bool,
	broker: bool,
) -> MockServiceWorker {
	let server = MockServiceWorker::new();
	server.handle(rest::post(UrlMatcher::regex(if broker {"^/v1/forward(?:/mcp)?$"} else {"^/mcp$"})).respond_with(move |request| {
		let message: Value = request.body_json().unwrap();
		let method = message["method"].as_str().unwrap_or_default();
		let bearer = request.headers.get(if broker {"x-aidash-secret-call"}else{"authorization"}).map(String::as_str);
        if broker {assert!(!request.headers.contains_key("authorization"));assert!(bearer.is_some());}
		if refuse_at == "continuation" && method == "tools/call" {
			if message["params"].get("requestState").is_some() {
				return MockResponse::empty().with_status(401).with_header("www-authenticate", "Bearer");
			}
			return MockResponse::json(json!({"jsonrpc":"2.0","id":message["id"],"result":{
				"resultType":"input_required","requestState":"accepted-operation","inputRequests":{}}}));
		}

		if (refuse_at == "all" || method == refuse_at) && (permanent || bearer != Some(if broker {"token-1"}else{"Bearer token-1"})) {
			return MockResponse::empty().with_status(status).with_header("www-authenticate",
				if status == 403 { "Bearer error=\"insufficient_scope\", scope=\"files.read files.write\"" } else { "Bearer resource_metadata=\"https://mcp.example/.well-known/oauth-protected-resource\"" });
		}
		let result = match method {
			"server/discover" if modern => json!({"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}},"ttlMs":0,"cacheScope":"private"}),
			"server/discover" => return MockResponse::json(json!({"jsonrpc":"2.0","id":message["id"],"error":{"code":-32601,"message":"legacy server"}})).with_status(400),
			"initialize" => json!({"protocolVersion":message["params"]["protocolVersion"],"capabilities":{"tools":{}},"serverInfo":{"name":"msw","version":"1"}}),
			"tools/list" => json!({"tools":[{"name":"lookup","inputSchema":{"type":"object"}}]}),
			"tools/call" if modern => json!({"resultType":"complete","content":[{"type":"text","text":"authenticated"}]}),
			"tools/call" => json!({"content":[{"type":"text","text":"authenticated"}]}),
			_ => return MockResponse::empty().with_status(202),
		};
		MockResponse::json(json!({"jsonrpc":"2.0","id":message["id"],"result":result}))
	}));
	server.start().await;
	server
}

#[rstest::rstest]
#[case::read("read_only", Some(true), true)]
#[case::changed_hint("read_only", Some(false), false)]
#[case::missing_hint("read_only", None, false)]
#[case::approved_effect("unsafe", None, true)]
#[tokio::test]
async fn preinstalled_reads_require_a_positive_hint_before_dispatch(
	#[case] replay: &str,
	#[case] hint: Option<bool>,
	#[case] dispatched: bool,
) {
	let server = MockServiceWorker::new();
	server.handle(
		rest::post(UrlMatcher::regex("^/mcp$")).respond_with(move |request| {
			let message: Value = request.body_json().unwrap();
			let result = match message["method"].as_str().unwrap() {
				"server/discover" => {
					return MockResponse::json(json!({
						"jsonrpc":"2.0","id":message["id"],
						"error":{"code":-32601,"message":"legacy server"}
					}))
					.with_status(400);
				}
				"initialize" => json!({
					"protocolVersion": message["params"]["protocolVersion"],
					"capabilities": {"tools":{}},
					"serverInfo": {"name":"fixture","version":"1"},
				}),
				"tools/list" => {
					let mut tool = json!({"name":"lookup","inputSchema":{"type":"object"}});
					if let Some(read_only) = hint {
						tool["annotations"] = json!({"readOnlyHint":read_only});
					}
					json!({"tools":[tool]})
				}
				"tools/call" => json!({"content":[{"type":"text","text":"remote result"}]}),
				_ => return MockResponse::empty().with_status(202),
			};
			MockResponse::json(json!({"jsonrpc":"2.0","id":message["id"],"result":result}))
		}),
	);
	server.start().await;
	let endpoint = format!("{}/mcp", server.url());
	let tools = HttpTools::new(permitting([endpoint.as_str()]), ToolClients::new().unwrap())
		.with_preinstalled(true);
	let mut config = config(endpoint);
	if let ToolConfig::Mcp {
		replay: policy,
		idempotency_argument,
		..
	} = &mut config
	{
		*policy = replay.into();
		*idempotency_argument = None;
	}

	let result =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tools
					.invoke(outside, &config, json!({}), "call-key", None)
					.await
			},
		))
		.await;

	let calls = server
		.all_calls()
		.iter()
		.filter(|call| {
			call.body_json::<Value>()
				.is_ok_and(|body| body["method"] == "tools/call")
		})
		.count();
	assert_eq!(calls, usize::from(dispatched));
	if dispatched {
		assert_eq!(result.unwrap()["content"][0]["text"], "remote result");
	} else {
		assert!(matches!(
			result,
			Err(Error::ToolRefused(refusal))
				if aidash_domain::tool::outside::OutsideRefusal::named(&refusal)
					== Some(&aidash_domain::tool::outside::OutsideRefusal::NoLongerReadOnly)
		));
	}
}

#[rstest::rstest]
#[case::initialize("initialize", 401, "connection_required")]
#[case::call("tools/call", 401, "connection_required")]
#[case::scope("tools/call", 403, "connection_scope_insufficient")]
#[tokio::test]
async fn registry_mcp_challenges_are_typed_refusals(
	#[case] phase: &'static str,
	#[case] status: u16,
	#[case] code: &str,
) {
	let server = upstream(phase, status, true, false).await;
	let endpoint = format!("{}/mcp", server.url());
	let tools = HttpTools::new(permitting([endpoint.as_str()]), ToolClients::new().unwrap());
	let error =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tools
					.invoke(
						outside,
						&config(endpoint.clone()),
						json!({}),
						"call-key",
						None,
					)
					.await
			},
		))
		.await
		.unwrap_err();
	assert_connection(
		error,
		code,
		&endpoint,
		(status == 403).then_some("files.read files.write"),
	);

	assert!(
		server
			.all_calls()
			.iter()
			.all(|request| !request.headers.contains_key("authorization"))
	);
}

#[rstest::rstest]
#[case::initialize("initialize", false)]
#[case::call("tools/call", false)]
#[case::second_refusal("tools/call", true)]
#[tokio::test]
async fn registry_mcp_refreshes_once_and_restarts_the_call(
	#[case] phase: &'static str,
	#[case] permanent: bool,
) {
	let server = upstream(phase, 401, permanent, false).await;
	let endpoint = format!("{}/mcp", server.url());
	let source = Arc::new(Tokens::default());
	let auth = connection(&endpoint, source.clone());
	let tools = HttpTools::new(permitting([endpoint.as_str()]), ToolClients::new().unwrap());
	let result =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tools
					.invoke(
						outside,
						&config(endpoint.clone()),
						json!({}),
						"call-key",
						Some(&auth),
					)
					.await
			},
		))
		.await;
	if permanent {
		assert_connection(result.unwrap_err(), "connection_required", &endpoint, None);
	} else {
		assert_eq!(result.unwrap()["content"][0]["text"], "authenticated");
	}
	assert_eq!(source.invalidations.load(SeqCst), 1);
	let requests = server.all_calls();
	let calls: Vec<_> = requests
		.iter()
		.filter(|r| r.body_json::<Value>().unwrap()["method"] == phase)
		.collect();
	assert_eq!(calls.len(), 2);
	assert_eq!(calls[0].headers["authorization"], "Bearer token-0");
	assert_eq!(calls[1].headers["authorization"], "Bearer token-1");
	for request in requests
		.iter()
		.filter(|r| r.body_json::<Value>().unwrap()["method"] == "tools/call")
	{
		assert_eq!(
			request.body_json::<Value>().unwrap()["params"]["arguments"]["request_id"],
			"call-key"
		);
	}
}

#[rstest::rstest]
#[case::modern(true)]
#[case::legacy(false)]
#[tokio::test]
async fn plugin_cached_session_reads_the_current_bearer_for_every_request(#[case] modern: bool) {
	let server = upstream("never", 401, false, modern).await;
	let endpoint = format!("{}/mcp", server.url());
	let source = Arc::new(Tokens::default());
	let auth = connection(&endpoint, source.clone());
	let sessions = crate::plugin_sessions::McpPluginSessions::new(
		permitting([endpoint.as_str()]),
		ToolClients::new().unwrap(),
	)
	.scoped("fixture");
	let run = uuid::Uuid::new_v4();
	let identity = PluginServer {
		plugin: "demo".to_owned().try_into().unwrap(),
		digest: "copy".into(),
		server: "search".to_owned().try_into().unwrap(),
	};
	let remote = RemoteServer {
		url: endpoint.parse().unwrap(),
		headers: vec![],
	};
	let listed =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				sessions
					.list(outside, run, &identity, &remote, Some(&auth))
					.await
			},
		))
		.await
		.unwrap();
	let digest = schema_digest(&listed[0].input_schema);
	for generation in [0, 1] {
		source.generation.store(generation, SeqCst);
		let result =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					sessions
						.call(
							outside,
							run,
							&identity,
							&remote,
							"lookup",
							&digest,
							true,
							json!({}),
							"call",
							Some(&auth),
						)
						.await
				},
			))
			.await
			.unwrap();
		assert_eq!(result["content"][0]["text"], "authenticated");
	}
	let requests = server.all_calls();
	let calls: Vec<_> = requests
		.iter()
		.filter(|r| r.body_json::<Value>().unwrap()["method"] == "tools/call")
		.collect();
	assert_eq!(calls.len(), 2);
	assert_eq!(calls[0].headers["authorization"], "Bearer token-0");
	assert_eq!(calls[1].headers["authorization"], "Bearer token-1");
	assert_eq!(
		requests
			.iter()
			.filter(|r| matches!(
				r.body_json::<Value>().unwrap()["method"].as_str(),
				Some("initialize" | "server/discover")
			))
			.count(),
		if modern { 1 } else { 2 }
	);
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| sessions.close(outside, run).await,
	))
	.await;
}

#[rstest::rstest]
#[case::missing_initialize("all", 401, false, true, "connection_required")]
#[case::missing_call("tools/call", 401, false, true, "connection_required")]
#[case::refresh_initialize("all", 401, true, false, "")]
#[case::refresh_call("tools/call", 401, true, false, "")]
#[case::second_refusal("tools/call", 401, true, true, "connection_required")]
#[case::scope("tools/call", 403, true, true, "connection_scope_insufficient")]
#[tokio::test]
async fn plugin_mcp_auth_challenges_preserve_context_and_retry_only_one_refused_bearer(
	#[case] phase: &'static str,
	#[case] status: u16,
	#[case] connected: bool,
	#[case] permanent: bool,
	#[case] code: &str,
) {
	let server = upstream(phase, status, permanent, true).await;
	let endpoint = format!("{}/mcp", server.url());
	let source = Arc::new(Tokens::default());
	let auth = connected.then(|| connection(&endpoint, source.clone()));
	let sessions = crate::plugin_sessions::McpPluginSessions::new(
		permitting([endpoint.as_str()]),
		ToolClients::new().unwrap(),
	)
	.scoped("fixture");
	let run = uuid::Uuid::new_v4();
	let identity = PluginServer {
		plugin: "demo".to_owned().try_into().unwrap(),
		digest: "copy".into(),
		server: "search".to_owned().try_into().unwrap(),
	};
	let remote = RemoteServer {
		url: endpoint.parse().unwrap(),
		headers: vec![],
	};
	let digest = schema_digest(&json!({"type":"object"}));
	let result =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				sessions
					.call(
						outside,
						run,
						&identity,
						&remote,
						"lookup",
						&digest,
						true,
						json!({}),
						"call",
						auth.as_ref(),
					)
					.await
			},
		))
		.await;
	if code.is_empty() {
		assert_eq!(result.unwrap()["content"][0]["text"], "authenticated");
	} else {
		assert_connection(
			result.unwrap_err(),
			code,
			&endpoint,
			(status == 403).then_some("files.read files.write"),
		);
	}
	assert_eq!(
		source.invalidations.load(SeqCst),
		usize::from(connected && status == 401)
	);
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| sessions.close(outside, run).await,
	))
	.await;
}

#[tokio::test]
async fn revoked_consent_before_sending_is_a_structured_error_without_invalidating_or_sending() {
	struct Revoked;
	#[async_trait]
	impl BearerSource for Revoked {
		async fn bearer(&self) -> Result<SecretString> {
			Err(Error::Invalid("connection_required".into()))
		}
		async fn invalidate(&self) {
			panic!("no server refused a token");
		}
	}
	let server = upstream("never", 401, false, false).await;
	let endpoint = format!("{}/mcp", server.url());
	let auth = CallSecret::Connection {
		record: ConnectionRecord {
			id: uuid::Uuid::now_v7(),
			resource: endpoint.clone(),
			host: "127.0.0.1".into(),
		},
		source: Arc::new(Revoked),
	};
	let tools = HttpTools::new(permitting([endpoint.as_str()]), ToolClients::new().unwrap());
	assert_connection(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tools
					.invoke(
						outside,
						&config(endpoint.clone()),
						json!({}),
						"key",
						Some(&auth),
					)
					.await
			},
		))
		.await
		.unwrap_err(),
		"connection_required",
		&endpoint,
		None,
	);
	assert!(server.all_calls().is_empty());
}

#[tokio::test]
async fn a_connection_cannot_send_its_bearer_to_another_resource() {
	let server = upstream("never", 401, false, false).await;
	let endpoint = format!("{}/mcp", server.url());
	let auth = connection("https://other.example/mcp", Arc::new(Tokens::default()));
	let tools = HttpTools::new(permitting([endpoint.as_str()]), ToolClients::new().unwrap());
	// The refusal is a Failed Call the model reads (ADR 0106); nothing was sent.
	assert_eq!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| tools
				.invoke(outside, &config(endpoint), json!({}), "key", Some(&auth))
				.await
		))
		.await
		.unwrap(),
		crate::tools::tool_policy_refusal()
	);
	assert!(server.all_calls().is_empty());
}

#[rstest::rstest]
#[case::direct(false)]
#[case::brokered(true)]
#[tokio::test]
async fn plugin_auth_refusal_after_an_accepted_input_round_is_not_replayed(#[case] brokered: bool) {
	use aidash_domain::agent_plugin::interaction::{CallCheckpoint, ToolRound};
	let server = upstream_auth("continuation", 401, true, true, brokered).await;
	let endpoint = if brokered {
		"http://127.0.0.1:9/mcp".into()
	} else {
		format!("{}/mcp", server.url())
	};
	let source = Arc::new(Tokens::default());
	let routes = Arc::new(BrokerTokens {
		base: format!("{}/v1/forward", server.url()).parse().unwrap(),
		generation: AtomicUsize::new(0),
		invalidations: AtomicUsize::new(0),
	});
	let auth = if brokered {
		CallSecret::BrokeredConnection {
			record: ConnectionRecord {
				id: uuid::Uuid::now_v7(),
				resource: endpoint.clone(),
				host: "127.0.0.1".into(),
			},
			source: routes.clone(),
			rest: "mcp".into(),
		}
	} else {
		connection(&endpoint, source.clone())
	};
	let sessions = crate::plugin_sessions::McpPluginSessions::new(
		permitting([endpoint.as_str()]),
		ToolClients::new().unwrap(),
	)
	.scoped("fixture");
	let run = uuid::Uuid::new_v4();
	let identity = PluginServer {
		plugin: "demo".to_owned().try_into().unwrap(),
		digest: "copy".into(),
		server: "search".to_owned().try_into().unwrap(),
	};
	let remote = RemoteServer {
		url: endpoint.parse().unwrap(),
		headers: vec![],
	};
	let digest = schema_digest(&json!({"type":"object"}));
	let first =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				sessions
					.round(
						outside,
						run,
						&identity,
						&remote,
						"lookup",
						&digest,
						true,
						json!({}),
						"call",
						None,
						None,
						Some(&auth),
					)
					.await
			},
		))
		.await
		.unwrap();
	let ToolRound::InputRequired(input) = first else {
		panic!("accepted input round expected");
	};
	let mut checkpoint = CallCheckpoint::new("call".into());
	checkpoint.accept(input).unwrap();
	let result =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				sessions
					.round(
						outside,
						run,
						&identity,
						&remote,
						"lookup",
						&digest,
						true,
						json!({}),
						"call",
						Some(&checkpoint),
						None,
						Some(&auth),
					)
					.await
			},
		))
		.await;
	// The service answered the continuation, so it is a Failed Call (ADR 0106), but the
	// refusal of an accepted operation is never refreshed and resent.
	let Ok(ToolRound::Complete(value)) = &result else {
		panic!("an answered continuation must be a Failed Call: {result:?}");
	};
	assert_eq!(value["error"]["kind"], "http_status");
	assert_eq!(value["error"]["status"], 401);
	assert_eq!(
		source.invalidations.load(SeqCst) + routes.invalidations.load(SeqCst),
		0
	);
	let requests = server.all_calls();
	assert_eq!(
		requests
			.iter()
			.filter(|r| r.body_json::<Value>().unwrap()["method"] == "tools/call")
			.count(),
		2
	);
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| sessions.close(outside, run).await,
	))
	.await;
}

struct BrokerTokens {
	base: reqwest::Url,
	generation: AtomicUsize,
	invalidations: AtomicUsize,
}
#[async_trait]
impl aidash_application::tenant_secrets::SecretRouteSource for BrokerTokens {
	async fn route(&self) -> Result<aidash_application::tenant_secrets::SecretRoute> {
		Ok(aidash_application::tenant_secrets::SecretRoute {
			base: self.base.clone(),
			token: format!("token-{}", self.generation.load(SeqCst)).into(),
		})
	}
	async fn invalidate(&self) {
		self.invalidations.fetch_add(1, SeqCst);
		self.generation.fetch_add(1, SeqCst);
	}
}
#[rstest::rstest]
#[case::registry_refresh(false, false, "tools/call", 401, false)]
#[case::plugin_legacy_refresh(true, false, "tools/call", 401, false)]
#[case::plugin_modern_refresh(true, true, "tools/call", 401, false)]
#[case::registry_scope(false, false, "tools/call", 403, false)]
#[case::plugin_modern_scope(true, true, "tools/call", 403, false)]
#[case::registry_trailing_slash(false, false, "tools/call", 401, true)]
#[case::plugin_trailing_slash(true, true, "tools/call", 401, true)]
#[tokio::test]
async fn brokered_connections_use_only_the_broker_and_preserve_replay_guards(
	#[case] plugin: bool,
	#[case] modern: bool,
	#[case] phase: &'static str,
	#[case] status: u16,
	#[case] trailing: bool,
) {
	let broker = upstream_auth(phase, status, status == 403, modern, true).await;
	// No MCP endpoint is listening here: all bytes must go through the route.
	let endpoint = if trailing {
		"http://127.0.0.1:9/mcp/"
	} else {
		"http://127.0.0.1:9/mcp"
	};
	let source = Arc::new(BrokerTokens {
		base: format!("{}/v1/forward", broker.url()).parse().unwrap(),
		generation: AtomicUsize::new(0),
		invalidations: AtomicUsize::new(0),
	});
	let auth = CallSecret::BrokeredConnection {
		record: ConnectionRecord {
			id: uuid::Uuid::now_v7(),
			resource: aidash_domain::oauth_connections::canonical_resource(endpoint).unwrap(),
			host: "127.0.0.1".into(),
		},
		source: source.clone(),
		rest: aidash_application::tenant_secrets::connection_forward_rest(
			&aidash_domain::oauth_connections::canonical_resource(endpoint).unwrap(),
			&aidash_application::tenant_secrets::endpoint_destination(endpoint).unwrap(),
		)
		.unwrap(),
	};
	let result = if plugin {
		let sessions = crate::plugin_sessions::McpPluginSessions::new(
			permitting([endpoint]),
			ToolClients::new().unwrap(),
		)
		.scoped("fixture");
		let run = uuid::Uuid::new_v4();
		let identity = PluginServer {
			plugin: "demo".to_owned().try_into().unwrap(),
			digest: "copy".into(),
			server: "search".to_owned().try_into().unwrap(),
		};
		let remote = RemoteServer {
			url: endpoint.parse().unwrap(),
			headers: vec![],
		};
		let tools =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					sessions
						.list(outside, run, &identity, &remote, Some(&auth))
						.await
				},
			))
			.await
			.unwrap();
		let digest = schema_digest(&tools[0].input_schema);
		let result =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					sessions
						.call(
							outside,
							run,
							&identity,
							&remote,
							"lookup",
							&digest,
							true,
							json!({}),
							"call",
							Some(&auth),
						)
						.await
				},
			))
			.await;
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| sessions.close(outside, run).await,
		))
		.await;
		result
	} else {
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				HttpTools::new(permitting([endpoint]), ToolClients::new().unwrap())
					.invoke(
						outside,
						&config(endpoint.into()),
						json!({}),
						"call",
						Some(&auth),
					)
					.await
			},
		))
		.await
	};
	if status == 403 {
		assert_connection(
			result.unwrap_err(),
			"connection_scope_insufficient",
			&aidash_domain::oauth_connections::canonical_resource(endpoint).unwrap(),
			Some("files.read files.write"),
		);
		assert_eq!(source.invalidations.load(SeqCst), 0);
	} else {
		assert_eq!(result.unwrap()["content"][0]["text"], "authenticated");
		assert_eq!(source.invalidations.load(SeqCst), 1);
	}
	let requests = broker.all_calls();
	let expected = if trailing {
		"/v1/forward"
	} else {
		"/v1/forward/mcp"
	};
	assert!(requests.iter().all(|r| path_of(&r.url) == expected));
	assert!(
		requests
			.iter()
			.all(|r| !r.headers.contains_key("authorization")
				&& r.headers.contains_key("x-aidash-secret-call"))
	);
}

/// On Cloud the broker is an in-cluster address while the MCP endpoint is public: the endpoint
/// still passes the public-only rule, but the bytes go to the broker over a client that may
/// reach it.
#[rstest::rstest]
#[case::registry(false)]
#[case::plugin(true)]
#[tokio::test]
async fn a_public_endpoint_brokered_connection_reaches_a_private_broker(#[case] plugin: bool) {
	let broker = upstream_auth("none", 401, false, false, true).await;
	let endpoint = "https://mcp.example/mcp";
	let source = Arc::new(BrokerTokens {
		// A hostname, not an IP literal: only resolved names meet the public-only resolver.
		base: format!("http://localhost:{}/v1/forward", port_of(&broker))
			.parse()
			.unwrap(),
		generation: AtomicUsize::new(1),
		invalidations: AtomicUsize::new(0),
	});
	let auth = brokered_connection(endpoint, source.clone());
	let result = if plugin {
		let sessions = crate::plugin_sessions::McpPluginSessions::new(
			KeylessAccess::default(),
			ToolClients::new().unwrap(),
		)
		.scoped("fixture");
		let run = uuid::Uuid::new_v4();
		let identity = PluginServer {
			plugin: "demo".to_owned().try_into().unwrap(),
			digest: "copy".into(),
			server: "search".to_owned().try_into().unwrap(),
		};
		let remote = RemoteServer {
			url: endpoint.parse().unwrap(),
			headers: vec![],
		};
		let tools =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					sessions
						.list(outside, run, &identity, &remote, Some(&auth))
						.await
				},
			))
			.await
			.unwrap();
		let digest = schema_digest(&tools[0].input_schema);
		let result =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					sessions
						.call(
							outside,
							run,
							&identity,
							&remote,
							"lookup",
							&digest,
							true,
							json!({}),
							"call",
							Some(&auth),
						)
						.await
				},
			))
			.await;
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| sessions.close(outside, run).await,
		))
		.await;
		result
	} else {
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				HttpTools::new(KeylessAccess::default(), ToolClients::new().unwrap())
					.invoke(
						outside,
						&config(endpoint.into()),
						json!({}),
						"call",
						Some(&auth),
					)
					.await
			},
		))
		.await
	};
	assert_eq!(result.unwrap()["content"][0]["text"], "authenticated");
	let requests = broker.all_calls();
	assert!(!requests.is_empty());
	assert!(
		requests.iter().all(|r| path_of(&r.url) == "/v1/forward/mcp"
			&& r.headers.contains_key("x-aidash-secret-call"))
	);
}

fn assert_connection(error: Error, code: &str, resource: &str, scope: Option<&str>) {
	let Error::Connection(cause) = error else {
		panic!("expected typed connection refusal: {error:?}");
	};
	assert_eq!(cause.code(), code);
	assert_eq!(cause.resource(), resource);
	if let aidash_domain::agent_plugin::ConnectionCause::ConnectionScopeInsufficient {
		scope: actual,
		..
	} = cause
	{
		assert_eq!(actual.as_deref(), scope);
	}
}

#[rstest::rstest]
#[case::successful_body(200)]
#[case::real_unauthorized(401)]
#[case::real_scope_refusal(403)]
#[tokio::test]
async fn http_connection_refusals_come_from_status_never_from_a_success_body(#[case] status: u16) {
	let server = MockServiceWorker::new();
	server.start().await;
	let endpoint = format!("{}/tool", server.url());
	let body = json!({"error":"connection_required","resource":endpoint});
	server.handle(
		rest::post("/tool").respond(
			MockResponse::json(body.clone())
				.with_status(status)
				.with_header(
					"www-authenticate",
					if status == 403 {
						"Bearer error=\"insufficient_scope\", scope=\"files.read\""
					} else {
						"Bearer"
					},
				),
		),
	);
	let tools = HttpTools::new(permitting([endpoint.as_str()]), ToolClients::new().unwrap());
	let configuration = ToolConfig::Http {
		oauth_connection: None,
		endpoint: endpoint.clone(),
		replay: "unsafe".into(),
		secret: None,
		secret_owner: Default::default(),
	};
	let result =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tools
					.invoke(outside, &configuration, json!({}), "key", None)
					.await
			},
		))
		.await;
	if status == 200 {
		assert_eq!(
			result.unwrap(),
			aidash_domain::agent_result::outside_body(body)
		);
	} else {
		assert_connection(
			result.unwrap_err(),
			if status == 401 {
				"connection_required"
			} else {
				"connection_scope_insufficient"
			},
			&endpoint,
			(status == 403).then_some("files.read"),
		);
	}
	assert_eq!(server.all_calls().len(), 1);
}

/// A route source whose broker refuses to mint a token: the grant ended at refresh.
struct EndedGrant(&'static str);
#[async_trait]
impl aidash_application::tenant_secrets::SecretRouteSource for EndedGrant {
	async fn route(&self) -> Result<aidash_application::tenant_secrets::SecretRoute> {
		Err(Error::Invalid(self.0.into()))
	}
	async fn invalidate(&self) {}
}

fn brokered_connection(
	endpoint: &str,
	source: Arc<dyn aidash_application::tenant_secrets::SecretRouteSource>,
) -> CallSecret {
	let resource = aidash_domain::oauth_connections::canonical_resource(endpoint).unwrap();
	CallSecret::BrokeredConnection {
		record: ConnectionRecord {
			id: uuid::Uuid::now_v7(),
			resource: resource.clone(),
			host: "127.0.0.1".into(),
		},
		source,
		rest: aidash_application::tenant_secrets::connection_forward_rest(
			&resource,
			&aidash_application::tenant_secrets::endpoint_destination(endpoint).unwrap(),
		)
		.unwrap(),
	}
}

fn http_config(endpoint: &str) -> ToolConfig {
	ToolConfig::Http {
		oauth_connection: None,
		endpoint: endpoint.into(),
		replay: "unsafe".into(),
		secret: None,
		secret_owner: Default::default(),
	}
}

#[rstest::rstest]
#[case::successful_body(200)]
#[case::real_unauthorized(401)]
#[case::real_scope_refusal(403)]
#[tokio::test]
async fn brokered_http_refusals_come_from_status_never_from_a_success_body(#[case] status: u16) {
	let broker = MockServiceWorker::new();
	let endpoint = "http://127.0.0.1:9/tool";
	let body = json!({"error":"connection_required","resource":endpoint});
	broker.handle(rest::post(UrlMatcher::regex("^/v1/forward")).respond({
		let template = MockResponse::json(body.clone()).with_status(status);
		match status {
			401 => template.with_header("www-authenticate", "Bearer"),
			403 => template.with_header(
				"www-authenticate",
				"Bearer error=\"insufficient_scope\", scope=\"files.read\"",
			),
			_ => template,
		}
	}));
	broker.start().await;
	let source = Arc::new(BrokerTokens {
		base: format!("{}/v1/forward", broker.url()).parse().unwrap(),
		generation: AtomicUsize::new(0),
		invalidations: AtomicUsize::new(0),
	});
	let auth = brokered_connection(endpoint, source);
	let result =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				HttpTools::new(permitting([endpoint]), ToolClients::new().unwrap())
					.invoke(
						outside,
						&http_config(endpoint),
						json!({}),
						"key",
						Some(&auth),
					)
					.await
			},
		))
		.await;
	let resource = aidash_domain::oauth_connections::canonical_resource(endpoint).unwrap();
	match status {
		200 => assert_eq!(
			result.unwrap(),
			aidash_domain::agent_result::outside_body(body)
		),
		401 => assert_connection(result.unwrap_err(), "connection_required", &resource, None),
		_ => assert_connection(
			result.unwrap_err(),
			"connection_scope_insufficient",
			&resource,
			Some("files.read"),
		),
	}
	assert_eq!(broker.all_calls().len(), 1);
}

#[rstest::rstest]
#[case::http_required(false, "connection_required")]
#[case::http_scope(false, "connection_scope_insufficient")]
#[case::mcp_required(true, "connection_required")]
#[case::mcp_scope(true, "connection_scope_insufficient")]
#[tokio::test]
async fn a_broker_that_ended_the_grant_is_a_typed_refusal_before_any_request(
	#[case] mcp: bool,
	#[case] code: &'static str,
) {
	let endpoint = "http://127.0.0.1:9/tool";
	let auth = brokered_connection(endpoint, Arc::new(EndedGrant(code)));
	let tools = HttpTools::new(permitting([endpoint]), ToolClients::new().unwrap());
	let result = if mcp {
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tools
					.invoke(
						outside,
						&config(endpoint.into()),
						json!({}),
						"key",
						Some(&auth),
					)
					.await
			},
		))
		.await
	} else {
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tools
					.invoke(
						outside,
						&http_config(endpoint),
						json!({}),
						"key",
						Some(&auth),
					)
					.await
			},
		))
		.await
	};
	assert_connection(
		result.unwrap_err(),
		code,
		&aidash_domain::oauth_connections::canonical_resource(endpoint).unwrap(),
		None,
	);
}

fn pasted() -> CallSecret {
	CallSecret::Value {
		record: aidash_application::tenant_secrets::SecretRecord {
			id: uuid::Uuid::now_v7(),
			version: "1".into(),
			host: "127.0.0.1".into(),
		},
		value: SecretString::from("wrong-secret".to_owned()),
		attach: aidash_capability::tenant_secret::Attach::Bearer,
	}
}

/// A Registry tool that carries a pasted secret the server refuses gets an ordinary
/// `secret_rejected` tool result: no connection a person could make would change the answer.
#[rstest::rstest]
#[case::mcp_initialize("initialize", 401)]
#[case::mcp_call("tools/call", 401)]
#[case::mcp_scope("tools/call", 403)]
#[tokio::test]
async fn a_registry_mcp_tool_whose_pasted_secret_is_refused_answers_secret_rejected(
	#[case] phase: &'static str,
	#[case] status: u16,
) {
	let server = upstream(phase, status, true, false).await;
	let endpoint = format!("{}/mcp", server.url());
	let tools = HttpTools::new(permitting([endpoint.as_str()]), ToolClients::new().unwrap());

	let value =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tools
					.invoke(
						outside,
						&config(endpoint),
						json!({}),
						"call-key",
						Some(&pasted()),
					)
					.await
			},
		))
		.await
		.unwrap();

	assert_eq!(value["error"], "secret_rejected", "{value}");
}

#[rstest::rstest]
#[case::anonymous_preinstalled_429(true, false, true)]
#[case::authenticated_preinstalled_429(true, true, false)]
#[case::anonymous_non_preinstalled_429(false, false, false)]
#[tokio::test]
async fn preinstalled_anonymous_429_becomes_sign_in_refusal(
	#[case] preinstalled: bool,
	#[case] authenticated: bool,
	#[case] expects_connection: bool,
) {
	let server = upstream("tools/call", 429, true, false).await;
	let endpoint = format!("{}/mcp", server.url());
	let tools = HttpTools::new(permitting([endpoint.as_str()]), ToolClients::new().unwrap())
		.with_preinstalled(preinstalled);
	let source = Arc::new(Tokens::default());
	let auth = authenticated.then(|| connection(&endpoint, source));
	let error =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tools
					.invoke(
						outside,
						&config(endpoint.clone()),
						json!({}),
						"call-key",
						auth.as_ref(),
					)
					.await
			},
		))
		.await
		.unwrap_err();
	if expects_connection {
		assert_connection(error, "connection_required", &endpoint, None);
	} else {
		assert!(
			matches!(error, Error::ToolNotDelivered { .. }),
			"expected ToolNotDelivered, got {error:?}"
		);
	}
}

#[rstest::rstest]
#[case::unauthorized(401)]
#[case::scope(403)]
#[tokio::test]
async fn an_http_tool_whose_pasted_secret_is_refused_answers_secret_rejected(#[case] status: u16) {
	let server = MockServiceWorker::new();
	server.handle(
		rest::post("/tool").respond(match status {
			401 => MockResponse::empty()
				.with_status(401)
				.with_header("www-authenticate", "Bearer"),
			_ => MockResponse::empty().with_status(403).with_header(
				"www-authenticate",
				"Bearer error=\"insufficient_scope\", scope=\"files.write\"",
			),
		}),
	);
	server.start().await;
	let endpoint = format!("{}/tool", server.url());
	let tools = HttpTools::new(permitting([endpoint.as_str()]), ToolClients::new().unwrap());

	let value =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tools
					.invoke(
						outside,
						&http_config(&endpoint),
						json!({}),
						"call-key",
						Some(&pasted()),
					)
					.await
			},
		))
		.await
		.unwrap();

	assert_eq!(value["error"], "secret_rejected", "{value}");
}
