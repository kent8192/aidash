//! OAuth Connection lifecycle through the production router and the real MCP
//! OAuth adapter (ADR 0100). One msw worker is both the MCP server and its
//! authorization server: it publishes RFC 9728 and RFC 8414 metadata, accepts
//! dynamic client registration, checks PKCE at the token endpoint, rotates
//! refresh tokens and records RFC 7009 revocations.
use super::common;
use aidash_application::oauth_connections::Owner;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_domain::{agent_plugin::ConnectionCause, oauth_connections::ConnectionState};
use aidash_server::database::test_root;
use aidash_server::{
	federation::{Federation, Home},
	tool::{PluginTool, Tool, ToolContext},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
	collections::BTreeMap,
	sync::{Arc, Mutex},
};

use super::personal_credentials;

/// The single code the fake authorization server issues on consent.
const CODE: &str = "consented-code";
const CLIENT_SECRET: &str = "dynamic-client-secret-canary";

/// What the fake MCP server accepts and what its token endpoint issues.
#[derive(Default)]
struct Issuer {
	/// The bearer the MCP server serves.
	accepted: Option<String>,
	/// A bearer the MCP server refuses with `insufficient_scope`.
	narrow: Option<String>,
	/// The refresh token the token endpoint still honours.
	refresh: Option<String>,
	/// Tokens issued so far; the next pair is numbered one higher.
	issued: usize,
}

fn form(body: Option<&str>) -> BTreeMap<String, String> {
	reqwest::Url::parse(&format!(
		"http://form.invalid/?{}",
		body.unwrap_or_default()
	))
	.unwrap()
	.query_pairs()
	.into_owned()
	.collect()
}

fn issue(state: &mut Issuer) -> MockResponse {
	state.issued += 1;
	let n = state.issued;
	let access = format!("oauth-access-{n}-canary");
	let refresh = format!("oauth-refresh-{n}-canary");
	state.accepted = Some(access.clone());
	state.refresh = Some(refresh.clone());
	MockResponse::json(json!({
		"access_token": access, "refresh_token": refresh, "token_type": "Bearer",
		"expires_in": 3600, "scope": "read"
	}))
}

fn invalid_grant() -> MockResponse {
	MockResponse::json(json!({"error":"invalid_grant"})).with_status(400)
}

#[derive(Clone, Copy)]
enum Discovery {
	Rfc8414,
	OpenIdFallback,
	MismatchedIssuer,
}

/// The MCP server and authorization server on one loopback origin.
async fn issuer(discovery: Discovery) -> (MockServiceWorker, Arc<Mutex<Issuer>>) {
	let server = MockServiceWorker::new();
	server.start().await;
	let origin = server.url();
	let state = Arc::new(Mutex::new(Issuer::default()));
	let metadata = format!("{origin}/.well-known/oauth-protected-resource/mcp");
	let mcp = state.clone();
	let hint = metadata.clone();
	server.handle(rest::post("/mcp").respond_with(move |request| {
		let bearer = request
			.headers
			.get("authorization")
			.and_then(|value| value.strip_prefix("Bearer "))
			.map(str::to_owned);
		let state = mcp.lock().unwrap();
		if bearer.is_some() && bearer == state.narrow {
			return MockResponse::empty().with_status(403).with_header(
				"www-authenticate",
				format!("Bearer error=\"insufficient_scope\", scope=\"read write\", resource_metadata=\"{hint}\""),
			);
		}
		if bearer.is_none() || bearer != state.accepted {
			if matches!(discovery, Discovery::OpenIdFallback) {
				return MockResponse::empty()
					.with_status(401)
					.with_header("www-authenticate", "Bearer");
			}
			return MockResponse::empty().with_status(401).with_header(
				"www-authenticate",
				format!("Bearer resource_metadata=\"{hint}\""),
			);
		}
		let body: Value = request.body_json().unwrap();
		let result = match body["method"].as_str().unwrap_or_default() {
			"server/discover" => json!({"resultType":"complete","supportedVersions":["2026-07-28"],"capabilities":{"tools":{}},"ttlMs":0,"cacheScope":"private"}),
			"initialize" => json!({"protocolVersion":body["params"]["protocolVersion"],"capabilities":{"tools":{}},"serverInfo":{"name":"connected","version":"1"}}),
			"tools/list" => json!({"tools":[{"name":"lookup","inputSchema":{"type":"object"}}]}),
			"tools/call" => json!({"resultType":"complete","content":[{"type":"text","text":"connected call"}]}),
			_ => return MockResponse::empty().with_status(202),
		};
		MockResponse::json(json!({"jsonrpc":"2.0","id":body["id"],"result":result}))
	}));
	let resource = format!("{origin}/mcp");
	let issuer = origin.clone();
	server.handle(
		rest::get("/.well-known/oauth-protected-resource/mcp").respond(MockResponse::json(json!({
			"resource": resource, "authorization_servers": [issuer], "scopes_supported": ["read", "write"]
		}))),
	);
	let authorization_document = |issuer: &str| {
		MockResponse::json(json!({
			"issuer": issuer,
			"authorization_endpoint": format!("{origin}/authorize"),
			"token_endpoint": format!("{origin}/token"),
			"registration_endpoint": format!("{origin}/register"),
			"revocation_endpoint": format!("{origin}/revoke"),
			"scopes_supported": ["read", "write"],
			"code_challenge_methods_supported": ["S256"],
		}))
	};
	let rfc8414 = match discovery {
		Discovery::Rfc8414 => authorization_document(&origin),
		Discovery::OpenIdFallback => MockResponse::empty().with_status(404),
		Discovery::MismatchedIssuer => authorization_document(&format!("{origin}/another-issuer")),
	};
	server.handle(rest::get("/.well-known/oauth-authorization-server").respond(rfc8414));
	server.handle(
		rest::get("/.well-known/openid-configuration").respond(authorization_document(&origin)),
	);
	server.handle(rest::post("/register").respond(MockResponse::json(
		json!({"client_id":"dynamic-client","client_secret":CLIENT_SECRET}),
	)));
	let tokens = state.clone();
	server.handle(rest::post("/token").respond_with(move |request| {
		let form = form(request.body.as_deref());
		let mut state = tokens.lock().unwrap();
		match form.get("grant_type").map(String::as_str) {
			Some("authorization_code") if form.get("code").map(String::as_str) == Some(CODE) => {
				issue(&mut state)
			}
			Some("refresh_token")
				if state.refresh.is_some()
					&& form.get("refresh_token") == state.refresh.as_ref() =>
			{
				issue(&mut state)
			}
			_ => invalid_grant(),
		}
	}));
	server.handle(rest::post("/revoke").respond(MockResponse::empty()));
	(server, state)
}

struct Lifecycle {
	_fixture: common::ApplicationFixture,
	f: Federation,
	url: String,
	schema: String,
	/// Alice in her browser, acting through a Mapping.
	browser: common::BrowserMapping,
	/// Alice's Subject Credential.
	token: String,
	issuer: MockServiceWorker,
	state: Arc<Mutex<Issuer>>,
	resource: String,
}

impl Lifecycle {
	async fn new(fixture: common::ApplicationFixture, model: Option<&str>) -> Self {
		Self::with_discovery(fixture, model, Discovery::Rfc8414).await
	}

	async fn with_discovery(
		fixture: common::ApplicationFixture,
		model: Option<&str>,
		discovery: Discovery,
	) -> Self {
		let (mut f, url, schema) = fixture.runtime.parts();
		let (issuer, state) = issuer(discovery).await;
		let resource = format!("{}/mcp", issuer.url());
		let endpoint = model.map_or_else(|| "http://127.0.0.1:9".to_owned(), str::to_owned);
		let (_, token, _) = common::bootstrap(&f, &fixture.application, &endpoint).await;
		f.store.keyless.permit_origin_of(&resource).unwrap();
		personal_credentials::configure(&mut f).await;
		let adapter = Arc::new(aidash_integrations::oauth::McpOAuth::for_test().unwrap());
		// Self-hosted: no broker, so Connections read their own Store.
		let settings: aidash_server::apps::identity::serializers::provider_credentials::Settings =
			serde_json::from_value(json!({})).unwrap();
		aidash_server::bootstrap::configure_oauth_connections(
			&mut f.store,
			Some((adapter.clone(), adapter)),
			&settings,
			aidash_server::bootstrap::ProcessRole::Server,
		)
		.unwrap();
		fixture.application.context.set_singleton(f.clone());
		let browser = common::BrowserMapping::new(&f, "acme", "alice").await;
		Self {
			_fixture: fixture,
			f,
			url,
			schema,
			browser,
			token,
			issuer,
			state,
			resource,
		}
	}

	fn header(&self, name: &str) -> String {
		self.browser
			.headers()
			.into_iter()
			.find(|(key, _)| *key == name)
			.map(|(_, value)| value)
			.unwrap()
	}

	/// Starts an authorization in Alice's browser. Returns the authorization
	/// URL's query and the connection-authorization cookie it set.
	async fn start(&self) -> (BTreeMap<String, String>, String) {
		let headers = self.browser.headers();
		let mut sent: Vec<(&str, &str)> = headers
			.iter()
			.map(|(name, value)| (*name, value.as_str()))
			.collect();
		sent.push(("content-type", "application/json"));
		let body = json!({"resource": self.resource, "scopes": ["read"]}).to_string();
		let response = common::http_response(
			&self.browser.app,
			"POST",
			"/api/tenants/acme/connections/authorizations",
			&sent,
			body.as_bytes(),
		)
		.await;
		let started: Value = serde_json::from_slice(response.body()).unwrap_or(Value::Null);
		assert_eq!(response.status(), 200, "{started}");
		assert_eq!(response.headers()["cache-control"], "no-store");
		let cookie = response.headers()["set-cookie"]
			.to_str()
			.unwrap()
			.split(';')
			.next()
			.unwrap()
			.to_owned();
		let query = reqwest::Url::parse(started["authorization_url"].as_str().unwrap())
			.unwrap()
			.query_pairs()
			.into_owned()
			.collect();
		(query, cookie)
	}

	/// The browser returning from the authorization server.
	async fn callback(&self, cookie: Option<&str>, query: &str) -> reinhardt::test::TestResponse {
		let session = self.header("cookie");
		let cookies = match cookie {
			Some(cookie) => format!("{session}; {cookie}"),
			None => session,
		};
		common::http_response(
			&self.browser.app,
			"GET",
			&format!("/auth/connections/callback?{query}"),
			&[("cookie", cookies.as_str())],
			&[],
		)
		.await
	}

	/// A whole consent: start, consent at the fake, callback.
	async fn connect(&self) -> Value {
		let (query, cookie) = self.start().await;
		let response = self
			.callback(
				Some(&cookie),
				&format!("state={}&code={CODE}", query["state"]),
			)
			.await;
		assert_eq!(response.status(), 200);
		let page = String::from_utf8_lossy(response.body()).into_owned();
		assert!(page.contains("connection=connected"), "{page}");
		let (status, listed) = self
			.browser
			.send("GET", "/api/tenants/acme/connections", Value::Null)
			.await;
		assert_eq!(status, 200, "{listed}");
		listed
			.as_array()
			.unwrap()
			.iter()
			.find(|row| row["resource"] == json!(self.canonical()))
			.cloned()
			.unwrap()
	}

	fn canonical(&self) -> String {
		aidash_domain::oauth_connections::canonical_resource(&self.resource).unwrap()
	}

	/// Every recorded request to `path`, as its form fields.
	fn forms(&self, path: &str) -> Vec<BTreeMap<String, String>> {
		self.issuer
			.calls_to(path)
			.all()
			.iter()
			.map(|call| form(call.body.as_deref()))
			.collect()
	}

	/// Makes Alice's stored access token expire, as time would.
	async fn expire(&self) {
		let service = self.f.store.oauth_connections.as_ref().unwrap();
		let owner = Owner {
			tenant: "acme".into(),
			subject: "alice".into(),
		};
		let mut row = service
			.repository
			.list(&owner)
			.await
			.unwrap()
			.pop()
			.unwrap();
		let expected = row.revision;
		row.access_expires_at = Some(chrono::Utc::now() - chrono::Duration::seconds(120));
		row.revision += 1;
		service
			.repository
			.save_if_revision(&owner, expected, &row)
			.await
			.unwrap();
	}

	async fn table_text(&self, table: &str) -> String {
		let query = Query::select()
			.expr_as(
				Expr::cust("coalesce(string_agg(t::text, ''), '')"),
				Alias::new("dump"),
			)
			.from_as(Alias::new(table), Alias::new("t"))
			.to_string(PostgresQueryBuilder);
		sqlx::query_scalar(&query)
			.fetch_one(self.f.store.pool.fixture_driver())
			.await
			.unwrap()
	}

	async fn cleanup(self) {
		common::cleanup(self.f, &self.url, &self.schema).await;
	}
}

/// The callback completes only the authorization its own browser started:
/// the server keeps `state` and the PKCE verifier, the code is exchanged once
/// with a verifier matching the challenge it sent, and the tokens land in the
/// Secret Store, never in an API response or a plaintext column.
#[rstest::rstest]
#[tokio::test]
async fn oauth_callback_exchanges_one_pkce_bound_code_and_never_returns_tokens(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let t = Lifecycle::new(fixture, None).await;
	let probe = format!(
		"/api/tenants/acme/connections/probe?resource={}",
		url_escape(&t.resource)
	);
	let (status, probed) = t.browser.send("GET", &probe, Value::Null).await;
	assert_eq!(status, 200, "{probed}");
	assert_eq!(probed["oauth"], true);
	assert_eq!(probed["issuer"], json!(t.issuer.url()));
	assert_eq!(probed["scopes_supported"], json!(["read", "write"]));

	let (query, cookie) = t.start().await;
	assert_eq!(query["response_type"], "code");
	assert_eq!(query["client_id"], "dynamic-client");
	assert_eq!(query["code_challenge_method"], "S256");
	assert_eq!(query["resource"], t.canonical());
	assert_eq!(
		query["redirect_uri"],
		"https://localhost:8080/auth/connections/callback"
	);
	// Dynamic registration named the server's own callback.
	let registration = t.issuer.calls_to("/register").first().unwrap();
	assert_eq!(
		registration.body_json::<Value>().unwrap()["redirect_uris"],
		json!([query["redirect_uri"]])
	);

	// Neither a forged state nor a missing browser binding reaches the issuer.
	let forged = t
		.callback(Some(&cookie), &format!("state=forged&code={CODE}"))
		.await;
	assert_ne!(forged.status(), 200);
	let unbound = t
		.callback(None, &format!("state={}&code={CODE}", query["state"]))
		.await;
	assert_eq!(unbound.status(), 401);
	assert!(t.forms("/token").is_empty());

	let response = t
		.callback(
			Some(&cookie),
			&format!("state={}&code={CODE}", query["state"]),
		)
		.await;
	assert_eq!(response.status(), 200);
	assert_eq!(response.headers()["cache-control"], "no-store");
	assert!(
		response.headers()["content-security-policy"]
			.to_str()
			.unwrap()
			.starts_with("default-src 'none'")
	);
	let page = String::from_utf8_lossy(response.body()).into_owned();
	assert!(page.contains("connection=connected"), "{page}");
	let exchanges = t.forms("/token");
	assert_eq!(exchanges.len(), 1);
	let exchange = &exchanges[0];
	assert_eq!(exchange["grant_type"], "authorization_code");
	assert_eq!(exchange["code"], CODE);
	assert_eq!(exchange["resource"], t.canonical());
	assert_eq!(exchange["redirect_uri"], query["redirect_uri"]);
	assert_eq!(exchange["client_secret"], CLIENT_SECRET);
	assert_eq!(
		URL_SAFE_NO_PAD.encode(Sha256::digest(exchange["code_verifier"].as_bytes())),
		query["code_challenge"],
		"the verifier the server kept matches the challenge it sent"
	);

	// The state is single-use: replaying the callback exchanges nothing more.
	let replayed = t
		.callback(
			Some(&cookie),
			&format!("state={}&code={CODE}", query["state"]),
		)
		.await;
	assert_ne!(replayed.status(), 200);
	assert_eq!(t.forms("/token").len(), 1);

	let (status, listed) = t
		.browser
		.send("GET", "/api/tenants/acme/connections", Value::Null)
		.await;
	assert_eq!(status, 200, "{listed}");
	assert_eq!(listed.as_array().unwrap().len(), 1, "{listed}");
	assert_eq!(listed[0]["state"], "active");
	assert_eq!(listed[0]["resource"], t.canonical());
	assert_eq!(listed[0]["scopes"], json!(["read"]));
	let (status, members) = common::get(
		&t.browser.app,
		&t.token,
		"/api/tenants/acme/members/alice/connections",
	)
	.await;
	assert_eq!(status, 200, "{members}");
	for text in [listed.to_string(), members.to_string()] {
		assert!(!text.contains("canary"), "{text}");
		assert!(!text.contains("access_token"), "{text}");
	}
	for table in [
		"oauth_connections",
		"oauth_authorizations",
		"oauth_dynamic_clients",
		"credential_store_resources",
		"human_requests",
		"events",
	] {
		let dump = t.table_text(table).await;
		assert!(!dump.contains("canary"), "{table} holds a plaintext secret");
		assert!(!dump.contains(CODE), "{table} holds the authorization code");
	}
	t.cleanup().await;
}

#[rstest::rstest]
#[case::openid_when_rfc8414_is_missing(Discovery::OpenIdFallback, true)]
#[case::reject_rfc8414_for_another_issuer(Discovery::MismatchedIssuer, false)]
#[tokio::test]
async fn oauth_discovery_falls_back_only_when_metadata_is_absent(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
	#[case] discovery: Discovery,
	#[case] can_use_openid: bool,
) {
	let t = Lifecycle::with_discovery(fixture, None, discovery).await;

	let (status, started) = t
		.browser
		.send(
			"POST",
			"/api/tenants/acme/connections/authorizations",
			json!({"resource":t.resource,"scopes":["read"]}),
		)
		.await;

	assert_eq!(
		t.issuer
			.calls_to("/.well-known/oauth-protected-resource/mcp")
			.count(),
		1
	);
	assert_eq!(
		t.issuer
			.calls_to("/.well-known/oauth-authorization-server")
			.count(),
		1
	);
	assert_eq!(
		t.issuer
			.calls_to("/.well-known/openid-configuration")
			.count(),
		usize::from(can_use_openid)
	);
	if can_use_openid {
		assert_eq!(status, 200, "{started}");
		let authorization =
			reqwest::Url::parse(started["authorization_url"].as_str().unwrap()).unwrap();
		assert_eq!(authorization.origin().ascii_serialization(), t.issuer.url());
		assert_eq!(authorization.path(), "/authorize");
		assert_eq!(t.issuer.calls_to("/register").count(), 1);
	} else {
		assert_eq!(status, 400, "{started}");
		assert!(
			started
				.to_string()
				.contains("metadata names another issuer"),
			"{started}"
		);
		assert_eq!(t.issuer.calls_to("/register").count(), 0);
		assert_eq!(t.issuer.calls_to("/token").count(), 0);
	}
	t.cleanup().await;
}

/// Disconnecting revokes the grant at the issuer (RFC 7009): a forced
/// disconnect by a Tenant Administrator, and the owner losing her last
/// Mapping, both send the refresh token to the revocation endpoint and drop
/// Aidash's copy.
#[rstest::rstest]
#[tokio::test]
async fn forced_disconnect_and_losing_the_mapping_revoke_the_grant_at_the_issuer(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let t = Lifecycle::new(fixture, None).await;
	let connected = t.connect().await;
	let id = connected["id"].as_str().unwrap();
	let (status, disconnected) = common::request(
		&t.browser.app,
		&t.token,
		"DELETE",
		&format!("/api/tenants/acme/members/alice/connections/{id}"),
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{disconnected}");
	assert_eq!(disconnected["revoked"], true, "{disconnected}");
	let revoked = t.forms("/revoke");
	assert_eq!(revoked.len(), 1);
	assert_eq!(revoked[0]["token"], "oauth-refresh-1-canary");
	assert_eq!(revoked[0]["client_id"], "dynamic-client");
	let (_, listed) = t
		.browser
		.send("GET", "/api/tenants/acme/connections", Value::Null)
		.await;
	assert_eq!(listed, json!([]));

	// Reconnect, then the owner leaves: her last Mapping is disabled.
	t.connect().await;
	let context = t.header("x-aidash-context");
	let mapping = context.rsplit(':').next().unwrap();
	let (status, body) = common::request(
		&t.browser.app,
		&common::administrator_token(&t.f.store.pool).await,
		"POST",
		&format!("/api/dashboard/mappings/{mapping}/disable"),
		json!({"expected_revision": 1}),
	)
	.await;
	assert_eq!(status, 204, "{body}");
	let revoked = t.forms("/revoke");
	assert_eq!(revoked.len(), 2, "{revoked:?}");
	assert_eq!(revoked[1]["token"], "oauth-refresh-2-canary");
	assert_eq!(t.table_text("oauth_connections").await, "");
	t.cleanup().await;
}

/// A call dispatched with an expired access token refreshes it first and
/// sends the new bearer; a 403 `insufficient_scope` asks for consent again;
/// a refresh the issuer refuses as `invalid_grant` needs a reconnection.
#[rstest::rstest]
#[tokio::test]
async fn dispatch_refreshes_expired_tokens_and_types_scope_and_grant_refusals(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let t = Lifecycle::new(fixture, None).await;
	common::start_agent_on_node(
		&t.browser.app,
		&t.token,
		"acme",
		"Connected MCP",
		"Use the connected server",
		None,
		"research",
	)
	.await;
	let run = aidash_server::database::test_root(async |outside| {
		t.f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.pop()
	.unwrap();
	let entry = json!({"id":"personal-mcp","version":"1.0.0","kind":"tool","name":{"en":"personal MCP"},"description":{"en":"owner connection"},"schema":{"type":"object"},"config":{"registry_deployment":t.f.config.deployment,"provider":"integration.mcp@1","operation":"invoke","default_alias":"personal_mcp","tier":"integration","transport":{"transport":"mcp","endpoint":t.resource,"tool_name":"lookup","replay":"idempotent","idempotency_argument":"request_id"}}});
	let context = ToolContext {
		home: Home::new(t.f.clone(), run.clone()),
		store: t.f.store.clone(),
		run,
		scope: aidash_application::tenancy::TenancyScope::tenant("acme").unwrap(),
	};
	let tool = PluginTool {
		entry: serde_json::from_value(entry.clone()).unwrap(),
		alias: "personal_mcp".into(),
		config: serde_json::from_value(entry["config"]["transport"].clone()).unwrap(),
		transport: aidash_integrations::tools::HttpTools::new(
			t.f.store.keyless.clone(),
			t.f.store.tool_clients.clone(),
		),
	};
	let calls = |t: &Lifecycle| {
		t.issuer
			.calls_to("/mcp")
			.all()
			.into_iter()
			.filter(|call| {
				call.body_json::<Value>()
					.is_ok_and(|body| body["method"] == "tools/call")
			})
			.map(|call| call.headers["authorization"].clone())
			.collect::<Vec<_>>()
	};

	// Not connected yet: the call is refused before anything is sent.
	let refused =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tool.invoke(outside, &context, json!({"q":"a"}), "before-consent")
					.await
			},
		))
		.await;
	assert!(
		matches!(
			&refused,
			Err(aidash_server::Error::Connection(ConnectionCause::ConnectionRequired { resource }))
				if *resource == t.canonical()
		),
		"{refused:?}"
	);
	assert!(calls(&t).is_empty());

	t.connect().await;
	let called =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tool.invoke(outside, &context, json!({"q":"a"}), "current-token")
					.await
			},
		))
		.await
		.unwrap();
	assert_eq!(called["content"][0]["text"], "connected call");
	assert_eq!(calls(&t), ["Bearer oauth-access-1-canary"]);

	// An expired token is refreshed at dispatch, once, before the call.
	t.expire().await;
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			tool.invoke(outside, &context, json!({"q":"b"}), "refreshed-token")
				.await
		},
	))
	.await
	.unwrap();
	let refreshes: Vec<_> = t
		.forms("/token")
		.into_iter()
		.filter(|form| form["grant_type"] == "refresh_token")
		.collect();
	assert_eq!(refreshes.len(), 1);
	assert_eq!(refreshes[0]["refresh_token"], "oauth-refresh-1-canary");
	assert_eq!(refreshes[0]["resource"], t.canonical());
	assert_eq!(calls(&t).last().unwrap(), "Bearer oauth-access-2-canary");

	// The server wants more scope: a typed cause naming what to consent to.
	t.state.lock().unwrap().narrow = Some("oauth-access-2-canary".into());
	let narrow =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tool.invoke(outside, &context, json!({"q":"c"}), "narrow-token")
					.await
			},
		))
		.await;
	assert!(
		matches!(
			&narrow,
			Err(aidash_server::Error::Connection(ConnectionCause::ConnectionScopeInsufficient { resource, scope }))
				if *resource == t.canonical() && scope.as_deref() == Some("read write")
		),
		"{narrow:?}"
	);

	// The issuer ended the grant: the connection needs a reconnection.
	t.state.lock().unwrap().refresh = None;
	t.expire().await;
	let sent = t.issuer.calls_to("/mcp").count();
	let ended =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tool.invoke(outside, &context, json!({"q":"d"}), "ended-grant")
					.await
			},
		))
		.await;
	assert!(
		matches!(
			&ended,
			Err(aidash_server::Error::Connection(
				ConnectionCause::ConnectionRequired { .. }
			))
		),
		"{ended:?}"
	);
	let (_, listed) = t
		.browser
		.send("GET", "/api/tenants/acme/connections", Value::Null)
		.await;
	assert_eq!(
		listed[0]["state"],
		serde_json::to_value(ConnectionState::NeedsReconnection).unwrap()
	);
	// Only the unauthenticated discovery probe may reach the server: no
	// operation and no bearer go out without a usable grant.
	let after: Vec<_> = t
		.issuer
		.calls_to("/mcp")
		.all()
		.into_iter()
		.skip(sent)
		.collect();
	for call in &after {
		assert!(!call.headers.contains_key("authorization"), "{call:?}");
		assert_ne!(
			call.body_json::<Value>().unwrap()["method"],
			"tools/call",
			"{call:?}"
		);
	}
	t.cleanup().await;
}

fn url_escape(value: &str) -> String {
	reqwest::Url::parse_with_params("http://escape.invalid/", [("v", value)])
		.unwrap()
		.query()
		.unwrap()
		.trim_start_matches("v=")
		.to_owned()
}

/// A model that calls `personal_mcp` once and then answers.
async fn calling_model() -> MockServiceWorker {
	let server = MockServiceWorker::new();
	server.handle(rest::post("/v1/chat/completions").respond_with(|request| {
		let body: Value = request.body_json().unwrap();
		let answered = body["messages"]
			.as_array()
			.is_some_and(|messages| messages.iter().any(|message| message["role"] == "tool"));
		let message = if answered {
			json!({"content":"Done"})
		} else {
			json!({"content":null,"tool_calls":[{"id":"call-mcp","type":"function",
				"function":{"name":"personal_mcp","arguments":"{\"q\":\"x\"}"}}]})
		};
		let finish = if answered { "stop" } else { "tool_calls" };
		MockResponse::json(
			json!({"choices":[{"finish_reason":finish,"message":message}],
			"usage":{"prompt_tokens":2,"completion_tokens":1}}),
		)
	}));
	server.start().await;
	server
}

/// A missing MCP connection opens a consent wait in Manual mode, then the
/// same call uses the owner's new token. In Don't Ask mode the refusal goes
/// straight back to the model as a tool result (ADR 0100).
#[rstest::rstest]
#[case::manual_waits_and_redispatches(true)]
#[case::dont_ask_returns_a_tool_refusal(false)]
#[tokio::test]
async fn a_run_handles_missing_consent_according_to_its_approval_mode(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
	#[case] waits_for_consent: bool,
) {
	use aidash_server::domain::{RunPhase, RunState, WaitingState};
	let model = calling_model().await;
	let t = Lifecycle::new(fixture, Some(&model.url())).await;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let tool: aidash_server::registry::Entry = serde_json::from_value(json!({"id":"personal-mcp","version":"1.0.0","kind":"tool","name":{"en":"personal MCP"},"description":{"en":"owner connection"},"schema":{"type":"object"},"config":{"registry_deployment":t.f.config.deployment,"provider":"integration.mcp@1","operation":"invoke","default_alias":"personal_mcp","tier":"integration","transport":{"transport":"mcp","endpoint":t.resource,"tool_name":"lookup","replay":"idempotent","idempotency_argument":"request_id"}}})).unwrap();
	let agent: aidash_server::registry::Entry = serde_json::from_value(json!({
		"id":"research-mcp","version":"1.0.0","kind":"agent",
		"name":{"en":"MCP agent"},"description":{"en":"connection fixture"},
		"config":{"model":{"id":"model","version":"1.0.0"},"instructions":"Use the MCP server",
			"bindings":[{"kind":"tool","target":{"registry_deployment":t.f.config.deployment,"id":"personal-mcp","version":"1.0.0"},"alias":"personal_mcp","narrow":{}}],
			"remove_default":["file_search","file_read"]}
	}))
	.unwrap();
	test_root(async |outside| t.f.registry.register(outside, &tenant, tool).await)
		.await
		.unwrap();
	test_root(async |outside| t.f.registry.register(outside, &tenant, agent.clone()).await)
		.await
		.unwrap();
	common::approve_agent(&t.f, "acme", &agent).await;
	common::start_agent_on_node(
		&t.browser.app,
		&t.token,
		"acme",
		"Consent",
		"Look it up",
		None,
		"research-mcp",
	)
	.await;
	let worker = aidash_server::harness::Harness {
		federation: t.f.for_workers().await.unwrap(),
	};
	let run_of = async || {
		aidash_server::database::test_root(async |outside| {
			t.f.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap()
		.remove(0)
	};
	let tools_called = |t: &Lifecycle| {
		t.issuer
			.calls_to("/mcp")
			.all()
			.into_iter()
			.filter(|call| {
				call.body_json::<Value>()
					.is_ok_and(|body| body["method"] == "tools/call")
			})
			.collect::<Vec<_>>()
	};
	let mut run = run_of().await;
	if !waits_for_consent {
		let (status, mode) = t
			.browser
			.send(
				"PUT",
				&format!("/api/threads/{}/approval-mode", run.thread_id),
				json!({"mode":"dont_ask"}),
			)
			.await;
		assert_eq!(status, 200, "{mode}");
		assert_eq!(mode["mode"], "dont_ask");
	}
	for _ in 0..10 {
		if run.recovery.connection_wait.is_some()
			|| matches!(run.phase(), RunPhase::Completed | RunPhase::Failed)
		{
			break;
		}
		worker.worker_once().await.unwrap();
		run = run_of().await;
	}
	if !waits_for_consent {
		assert_eq!(run.phase(), RunPhase::Completed, "{run:?}");
		assert!(run.recovery.connection_wait.is_none(), "{run:?}");
		assert!(
			tools_called(&t).is_empty(),
			"the unconsented call must not run"
		);
		let requests: i64 =
			sqlx::query_scalar("SELECT count(*) FROM human_requests WHERE kind = $1")
				.bind(aidash_domain::oauth_connections::CONNECTION_REQUEST_KIND)
				.fetch_one(t.f.store.pool.fixture_driver())
				.await
				.unwrap();
		assert_eq!(requests, 0);
		let turns = model.calls_to("/v1/chat/completions");
		assert_eq!(turns.count(), 2);
		let last: Value = turns.last().unwrap().body_json().unwrap();
		let refusal = last["messages"]
			.as_array()
			.unwrap()
			.iter()
			.find(|message| message["role"] == "tool" && message["tool_call_id"] == "call-mcp")
			.unwrap_or_else(|| panic!("no result for call-mcp: {last}"));
		assert!(
			refusal["content"]
				.as_str()
				.unwrap()
				.contains("connection_required"),
			"{refusal}"
		);
		t.cleanup().await;
		return;
	}
	let wait = run
		.recovery
		.connection_wait
		.clone()
		.unwrap_or_else(|| panic!("the Run must wait for a connection: {run:?}"));
	assert_eq!(wait.resource, t.canonical());
	assert!(
		matches!(&run.state, RunState::Waiting(waiting)
			if matches!(waiting.as_ref(), WaitingState::Human { request_id, .. } if *request_id == wait.request_id)),
		"{run:?}"
	);
	assert!(
		run.lease_owner.is_none(),
		"the wait holds no worker: {run:?}"
	);
	let request: (String, String, Option<Value>) =
		sqlx::query_as("SELECT kind, prompt, response FROM human_requests WHERE id = $1")
			.bind(wait.request_id)
			.fetch_one(t.f.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(
		request.0,
		aidash_domain::oauth_connections::CONNECTION_REQUEST_KIND
	);
	assert!(request.1.contains(&t.canonical()), "{}", request.1);
	assert!(request.2.is_none());
	assert!(tools_called(&t).is_empty(), "nothing ran before consent");
	worker.worker_once().await.unwrap();
	assert_eq!(model.calls_to("/v1/chat/completions").count(), 1);

	// Her consent answers the request; the same call runs with her token.
	t.connect().await;
	let request: (Option<Value>,) =
		sqlx::query_as("SELECT response FROM human_requests WHERE id = $1")
			.bind(wait.request_id)
			.fetch_one(t.f.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(request.0, Some(json!({"connected":true})));
	for _ in 0..10 {
		run = run_of().await;
		if matches!(run.phase(), RunPhase::Completed | RunPhase::Failed) {
			break;
		}
		worker.worker_once().await.unwrap();
	}
	assert_eq!(run.phase(), RunPhase::Completed, "{run:?}");
	let called = tools_called(&t);
	assert_eq!(called.len(), 1, "the checkpointed call ran once");
	assert_eq!(
		called[0].headers["authorization"],
		"Bearer oauth-access-1-canary"
	);
	assert_eq!(
		model.calls_to("/v1/chat/completions").count(),
		2,
		"the model saw the call's result, not a refusal"
	);
	let last: Value = model
		.calls_to("/v1/chat/completions")
		.last()
		.unwrap()
		.body_json()
		.unwrap();
	assert!(last.to_string().contains("connected call"), "{last}");
	assert!(!last.to_string().contains("canary"), "{last}");
	t.cleanup().await;
}

/// A consent the person refuses, or that the issuer refuses to exchange, is
/// reported in the popup and stores no token; authorizing an already active
/// Connection says it reconnected and keeps one row with the new revision.
#[rstest::rstest]
#[tokio::test]
async fn a_denied_or_failed_consent_stores_nothing_and_reauthorization_reconnects(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let t = Lifecycle::new(fixture, None).await;
	// The person declines at the authorization server.
	let (query, cookie) = t.start().await;
	let denied = t
		.callback(
			Some(&cookie),
			&format!("state={}&error=access_denied", query["state"]),
		)
		.await;
	assert_eq!(denied.status(), 200);
	assert_eq!(denied.headers()["cache-control"], "no-store");
	let page = String::from_utf8_lossy(denied.body()).into_owned();
	assert!(page.contains("connection=denied"), "{page}");
	assert!(t.forms("/token").is_empty(), "a refusal exchanges nothing");
	let (status, listed) = t
		.browser
		.send("GET", "/api/tenants/acme/connections", Value::Null)
		.await;
	assert_eq!(status, 200, "{listed}");
	assert_eq!(listed.as_array().unwrap().len(), 1, "{listed}");
	assert_eq!(listed[0]["state"], "pending");
	assert_eq!(listed[0]["revision"], 1);
	let id: uuid::Uuid = listed[0]["id"].as_str().unwrap().parse().unwrap();
	let service = t.f.store.oauth_connections.as_ref().unwrap();
	assert!(
		aidash_server::database::test_root(async |outside| service
			.store
			.versions(outside, "acme", &service.store.connection_resource(id))
			.await)
		.await
		.unwrap()
		.is_empty(),
		"a refused consent stores no token version"
	);

	// The issuer refuses the code the browser returns.
	let (query, cookie) = t.start().await;
	let failed = t
		.callback(
			Some(&cookie),
			&format!("state={}&code=refused-code", query["state"]),
		)
		.await;
	assert_eq!(failed.status(), 200);
	let page = String::from_utf8_lossy(failed.body()).into_owned();
	assert!(page.contains("connection=failed"), "{page}");
	assert_eq!(t.forms("/token").len(), 1, "one exchange was attempted");
	let (_, listed) = t
		.browser
		.send("GET", "/api/tenants/acme/connections", Value::Null)
		.await;
	assert_eq!(listed.as_array().unwrap().len(), 1, "{listed}");
	assert_eq!(listed[0]["state"], "pending");
	assert_eq!(listed[0]["revision"], 1, "a failure keeps the pending row");
	assert!(
		aidash_server::database::test_root(async |outside| service
			.store
			.versions(outside, "acme", &service.store.connection_resource(id))
			.await)
		.await
		.unwrap()
		.is_empty(),
		"a failed exchange stores no token version"
	);

	// A later consent succeeds, and repeating it reconnects the same row.
	let connected = t.connect().await;
	assert_eq!(connected["state"], "active");
	assert_eq!(connected["revision"], 2);
	let (query, cookie) = t.start().await;
	let reconnected = t
		.callback(
			Some(&cookie),
			&format!("state={}&code={CODE}", query["state"]),
		)
		.await;
	assert_eq!(reconnected.status(), 200);
	let page = String::from_utf8_lossy(reconnected.body()).into_owned();
	assert!(page.contains("connection=reconnected"), "{page}");
	let (_, listed) = t
		.browser
		.send("GET", "/api/tenants/acme/connections", Value::Null)
		.await;
	assert_eq!(
		listed.as_array().unwrap().len(),
		1,
		"reauthorizing reuses the Connection"
	);
	assert_eq!(listed[0]["state"], "active");
	assert_eq!(listed[0]["revision"], 3);
	t.cleanup().await;
}

/// Starting from an MCP tool is bounded by that tool: its kind, its exact
/// resource and the scopes it declares. A refused start registers no client;
/// a permitted one sends only the declared scope to the authorization server.
#[rstest::rstest]
#[tokio::test]
async fn a_tool_scoped_start_is_bounded_by_the_tool_and_registers_only_when_permitted(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let t = Lifecycle::new(fixture, None).await;
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let tool = |id: &str, transport: Value| -> aidash_server::registry::Entry {
		serde_json::from_value(json!({
			"id":id,"version":"1.0.0","kind":"tool",
			"name":{"en":"Tool-scoped MCP"},"description":{"en":"tool-scoped connection fixture"},
			"config":{"registry_deployment":t.f.config.deployment,"provider":"integration.mcp@1",
				"operation":"invoke","default_alias":"lookup","tier":"integration","transport":transport}
		}))
		.unwrap()
	};
	let model: aidash_server::registry::Entry = serde_json::from_value(json!({
		"id":"not-a-tool","version":"1.0.0","kind":"model",
		"name":{"en":"Model"},"description":{"en":"not a tool"},
		"config":{"provider":"openai_compatible","model_id":"fixture","endpoint":"http://127.0.0.1:9/v1",
			"context_window":8192,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}
	}))
	.unwrap();
	test_root(async |outside| t.f.registry.register(outside, &tenant, model).await)
		.await
		.unwrap();
	test_root(async |outside| {
		t.f.registry
			.register(
				outside,
				&tenant,
				tool(
					"other-resource",
					json!({"transport":"mcp","endpoint":format!("{}/not-this-mcp", t.issuer.url()),
					"tool_name":"lookup","replay":"read_only","idempotency_argument":null,
					"scopes":["read"]}),
				),
			)
			.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		t.f.registry
			.register(
				outside,
				&tenant,
				tool(
					"this-resource",
					json!({"transport":"mcp","endpoint":t.resource,"tool_name":"lookup",
					"replay":"read_only","idempotency_argument":null,"scopes":["read"]}),
				),
			)
			.await
	})
	.await
	.unwrap();
	let start = async |body: Value| {
		t.browser
			.send("POST", "/api/tenants/acme/connections/authorizations", body)
			.await
	};

	for (id, expected) in [
		("not-a-tool", "must name an MCP tool"),
		("other-resource", "does not name this MCP resource"),
	] {
		let (code, refused) = start(json!({
			"resource": t.resource, "scopes": ["read"],
			"tool": {"id": id, "version": "1.0.0"}
		}))
		.await;
		assert_eq!(code, 400, "{refused}");
		assert!(refused.to_string().contains(expected), "{refused}");
	}
	let (code, refused) = start(json!({
		"resource": t.resource, "scopes": ["read"],
		"tool": {"id": "unknown-tool", "version": "1.0.0"}
	}))
	.await;
	assert_eq!(code, 404, "an unknown tool is not found: {refused}");
	let (code, refused) = start(json!({
		"resource": t.resource, "scopes": ["write"],
		"tool": {"id": "this-resource", "version": "1.0.0"}
	}))
	.await;
	assert_eq!(code, 400, "{refused}");
	assert!(
		refused.to_string().contains("is not permitted by the tool"),
		"{refused}"
	);
	assert_eq!(
		t.issuer.calls_to("/register").count(),
		0,
		"a refused start registers no client"
	);

	let (code, started) = start(json!({
		"resource": t.resource, "scopes": ["read"],
		"tool": {"id": "this-resource", "version": "1.0.0"}
	}))
	.await;
	assert_eq!(code, 200, "{started}");
	let authorization =
		reqwest::Url::parse(started["authorization_url"].as_str().unwrap()).unwrap();
	assert_eq!(
		authorization
			.query_pairs()
			.find(|(key, _)| key == "scope")
			.map(|(_, value)| value.into_owned()),
		Some("read".to_owned())
	);
	assert_eq!(t.issuer.calls_to("/register").count(), 1);
	t.cleanup().await;
}

/// A start refuses an ambiguous client choice, an unregistered Scratch Space
/// Client and an unsafe return destination before it probes the MCP server;
/// a Subject Credential has no browser session to bind the consent to.
#[rstest::rstest]
#[tokio::test]
async fn a_start_refuses_ambiguous_clients_and_unsafe_return_destinations(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let t = Lifecycle::new(fixture, None).await;
	let path = "/api/tenants/acme/connections/authorizations";
	let (status, body) = t
		.browser
		.send(
			"POST",
			path,
			json!({"resource":t.resource,"issuer":"https://issuer.example",
				"tool":{"id":"lookup","version":"1.0.0"}}),
		)
		.await;
	assert_eq!(status, 400, "{body}");
	assert!(body.to_string().contains("issuer or an MCP tool"), "{body}");
	let (status, body) = t
		.browser
		.send(
			"POST",
			path,
			json!({"resource":t.resource,"scratch_space":uuid::Uuid::now_v7()}),
		)
		.await;
	assert_eq!(status, 400, "{body}");
	assert!(
		body.to_string().contains("registered OAuth Client"),
		"{body}"
	);
	for return_to in [
		"//evil.example/settings",
		"/settings\nx",
		"https://evil.example/",
	] {
		let (status, body) = t
			.browser
			.send(
				"POST",
				path,
				json!({"resource":t.resource,"scopes":["read"],"return_to":return_to}),
			)
			.await;
		assert_eq!(status, 400, "{body}");
		assert!(
			body.to_string().contains("invalid return destination"),
			"{body}"
		);
	}
	let (status, body) = common::post(
		&t.browser.app,
		&t.token,
		path,
		json!({"resource":t.resource,"scopes":["read"]}),
	)
	.await;
	assert_eq!(
		status, 403,
		"a Subject Credential cannot start the browser flow: {body}"
	);
	assert_eq!(
		t.issuer
			.calls_to("/.well-known/oauth-protected-resource/mcp")
			.count(),
		0,
		"every refusal happened before discovery"
	);
	t.cleanup().await;
}

/// A probe needs authority to create definitions or use Tenant Secrets, and
/// its resource must be a canonical absolute URL; neither a refusal nor an
/// invalid URL reaches the MCP server (ADR 0100).
#[rstest::rstest]
#[tokio::test]
async fn a_probe_requires_registry_or_secret_authority_and_a_canonical_resource(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let t = Lifecycle::new(fixture, None).await;
	let invalid = format!(
		"/api/tenants/acme/connections/probe?resource={}",
		url_escape("not-a-url")
	);
	let (status, body) = t.browser.send("GET", &invalid, Value::Null).await;
	assert_eq!(status, 400, "{body}");
	assert!(body.to_string().contains("OAuth resource URL"), "{body}");
	assert_eq!(
		t.issuer
			.calls_to("/.well-known/oauth-protected-resource/mcp")
			.count(),
		0,
		"an invalid resource is never probed"
	);

	// With only a read permission, neither registry.create nor secret.use
	// admits a probe.
	let auth = aidash_server::authorization::Authorization {
		pool: t.f.store.pool.clone(),
	};
	let snapshot =
		aidash_server::database::test_root(async |outside| auth.snapshot(outside, "acme").await)
			.await
			.unwrap();
	let mut bundle = serde_json::to_value(snapshot.bundle).unwrap();
	bundle["policies"] = json!([{"id":"read-only","effect":"allow",
		"subjects":{"any":true},"actions":["thread.read"],"resources":{"kinds":["thread"]}}]);
	auth.replace(
		"acme",
		snapshot.revision,
		serde_json::from_value(bundle).unwrap(),
		"deployment_administrator",
	)
	.await
	.unwrap();
	let valid = format!(
		"/api/tenants/acme/connections/probe?resource={}",
		url_escape(&t.resource)
	);
	let (status, body) = t.browser.send("GET", &valid, Value::Null).await;
	assert_eq!(
		status, 403,
		"a probe needs registry.create or secret.use: {body}"
	);
	assert_eq!(
		t.issuer
			.calls_to("/.well-known/oauth-protected-resource/mcp")
			.count(),
		0,
		"a refused probe never reaches the MCP server"
	);
	t.cleanup().await;
}
