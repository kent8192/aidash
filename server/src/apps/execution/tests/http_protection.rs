#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;

use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::test_root;
use aidash_server::http::Settings;
use bytes::Bytes;
use futures_util::StreamExt;
use http::Request;
use serde_json::json;
use std::{sync::Arc, time::Duration};

#[rstest::rstest]
#[tokio::test]
async fn production_router_enforces_auth_validation_rate_and_sse_resume(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
	#[from(protection_settings)] _state: ProtectionSettings,
	#[future(awt)]
	#[from(common::native_application)]
	#[with(_state._auth_settings.clone(), aidash_server::sse::Service::new(aidash_server::sse::Settings::default()), Arc::new(|router| router), runtime.clone())]
	auth_fixture: common::ApplicationFixture,
	#[future(awt)]
	#[from(common::native_application)]
	#[with(_state._actor_settings.clone(), aidash_server::sse::Service::new(aidash_server::sse::Settings::default()), Arc::new(|router| router), runtime.clone())]
	actor_fixture: common::ApplicationFixture,
	#[future(awt)]
	#[from(common::native_application)]
	#[with(_state._stream_settings.clone(), aidash_server::sse::Service::new(aidash_server::sse::Settings::default()), Arc::new(|router| router), runtime.clone())]
	stream_fixture: common::ApplicationFixture,
	#[from(reinhardt::test::fixtures::http_client)] http_client: reqwest::Client,
) {
	let ProtectionSettings {
		_auth_settings,
		_actor_settings,
		_stream_settings,
	} = _state;
	let (federation, url, schema) = runtime.await.parts();
	let auth = auth_fixture.application;
	// Synthetic socket peers exercise trusted-proxy policy through the native handler.
	for (peer, client, expected) in [
		("127.0.0.1:1", "198.51.100.1", 200),
		("127.0.0.1:2", "198.51.100.1", 429),
		("127.0.0.1:3", "198.51.100.2", 200),
		("[::1]:1", "2001:db8::1", 200),
		("[::1]:2", "2001:db8::1", 429),
		("[::1]:3", "2001:db8::2", 200),
		("10.0.0.1:1", "198.51.100.3", 200),
		("10.0.0.1:2", "198.51.100.4", 429),
		("127.0.0.1:4", "198.51.100.5, 198.51.100.6", 200),
		("127.0.0.1:5", "invalid", 429),
	] {
		let response = auth
			.clone()
			.native_oneshot(
				Request::builder()
					.uri("/auth/config")
					.extension(peer.parse::<std::net::SocketAddr>().unwrap())
					.header("x-real-ip", client)
					.body(Bytes::new())
					.unwrap(),
			)
			.await
			.unwrap();
		assert_eq!(
			response.status.as_u16(),
			expected,
			"peer={peer}, client={client}"
		);
	}
	let repeated_header = auth
		.clone()
		.native_oneshot(
			Request::builder()
				.uri("/auth/config")
				.extension("127.0.0.1:6".parse::<std::net::SocketAddr>().unwrap())
				.header("x-real-ip", "198.51.100.7")
				.header("x-real-ip", "198.51.100.8")
				.body(Bytes::new())
				.unwrap(),
		)
		.await
		.unwrap();
	assert_eq!(
		repeated_header.status, 429,
		"repeated headers must use the exhausted peer budget"
	);
	drop(auth);

	let limited_app = actor_fixture.application;
	let limited = actor_fixture.deployment_administrator;
	let limited_anonymous = actor_fixture.anonymous;
	assert_eq!(
		limited_anonymous
			.get("/api/session")
			.await
			.unwrap()
			.status_code(),
		401
	);
	assert_eq!(
		limited.get("/api/session").await.unwrap().status_code(),
		200
	);
	let limited_response = limited.get("/api/session").await.unwrap();
	assert_eq!(limited_response.status_code(), 429);
	assert!(limited_response.headers().contains_key("x-request-id"));
	assert_eq!(limited_response.headers()["cache-control"], "no-store");
	// Exhausting the authenticated budget must not change unauthenticated errors.
	assert_eq!(
		limited_anonymous
			.get("/api/session")
			.await
			.unwrap()
			.status_code(),
		401
	);

	let app = stream_fixture.application;
	let server = stream_fixture.anonymous;
	let deployment_administrator = stream_fixture.deployment_administrator;
	for (path, status) in [("/api/session", 401), ("/auth/config", 200)] {
		let response = server.get(path).await.unwrap();
		assert_eq!(response.status_code(), status);
		assert_eq!(response.headers()["cache-control"], "no-store");
		assert_eq!(response.headers()["referrer-policy"], "no-referrer");
	}
	let peer_denied = async {
		let client = &(server);
		let mut request = client
			.request(http::Method::POST, "/federation/v0.1/scoped/discover")
			.body(bytes::Bytes::copy_from_slice(b"{}"))
			.header(http::header::CONTENT_TYPE, "application/json");
		request = request.header("x-aidash-protocol", aidash_server::config::PROTOCOL_VERSION);
		request.send().await
	}
	.await
	.unwrap();
	assert_eq!(peer_denied.status_code(), 401);
	assert_eq!(peer_denied.headers()["cache-control"], "no-store");
	assert_eq!(peer_denied.headers()["referrer-policy"], "no-referrer");
	for version in ["0.2", "0.3", "0.4"] {
		let refused = server
			.request(http::Method::POST, "/federation/v0.1/scoped/discover")
			.body(bytes::Bytes::copy_from_slice(b"{}"))
			.header(http::header::CONTENT_TYPE, "application/json")
			.header("authorization", "Bearer not-read-before-the-version")
			.header("x-aidash-protocol", version)
			.send()
			.await
			.unwrap();
		assert_eq!(refused.status_code(), 400, "protocol {version}");
	}
	let public = server.get("/api/openapi.json").await.unwrap();
	assert_eq!(public.status_code(), 200);
	assert!(!public.headers().contains_key("cache-control"));
	let static_response = server.get("/assets/missing.js").await.unwrap();
	assert!(!static_response.headers().contains_key("cache-control"));
	let session = deployment_administrator.get("/api/session").await.unwrap();
	assert_eq!(session.status_code(), 200);
	assert_eq!(session.headers()["cache-control"], "no-store");
	assert_eq!(session.headers()["referrer-policy"], "no-referrer");
	// APIClient buffers request bodies. The raw HTTP
	// fixture checks transport limits before extraction for both encodings.
	for (method, path, limit) in [
		("GET", "/health", 1 << 20),
		("GET", "/assets/missing.js", 1 << 20),
		("GET", "/api/openapi.json", 1 << 20),
		("GET", "/auth/config", 1 << 20),
		("GET", "/api/dashboard/registrations", 1 << 20),
		("POST", "/api/transactions", 1 << 20),
		("POST", "/api/threads", 1 << 20),
	] {
		let response = http_client
			.request(method.parse().unwrap(), app.url(path))
			.header(http::header::CONTENT_LENGTH, (limit + 1).to_string())
			.body(vec![b' '; limit + 1])
			.send()
			.await
			.unwrap();
		assert_eq!(response.status(), 413, "{method} {path}");
		assert!(response.headers().contains_key("x-request-id"));
	}
	// One tus part (ADR 0168) may carry 16 MiB, and no more. This fixture
	// serves without the production admission hook, so the native listener
	// refuses the body before the Gateway sees it.
	let part = http_client
		.patch(app.url("/api/uploads/00000000-0000-0000-0000-000000000001"))
		.header(http::header::CONTENT_LENGTH, ((16 << 20) + 1).to_string())
		.body(vec![b' '; (16 << 20) + 1])
		.send()
		.await
		.unwrap();
	assert_eq!(part.status(), 413);
	for (path, limit) in [("/api/threads", 1 << 20), ("/api/references", 1 << 20)] {
		let body = reqwest::Body::wrap_stream(futures_util::stream::iter([
			Ok::<_, std::io::Error>(Bytes::from(vec![b' '; limit])),
			Ok(Bytes::from_static(b"{}")),
		]));
		let response = http_client
			.post(app.url(path))
			.header("content-type", "application/json")
			.body(body)
			.send()
			.await
			.unwrap();
		assert_eq!(response.status(), 413, "{path}");
		assert!(response.headers().contains_key("x-request-id"));
	}
	// Request validation runs for a Tenant Subject; a Deployment Administrator
	// holds no Tenant content authority and is refused before it (#484).
	let member = reinhardt::test::fixtures::api_client_from_url(&app.server.url);
	member
		.set_header(
			"Authorization",
			&format!(
				"Bearer {}",
				common::tenant_token(&federation.store, "acme").await
			),
		)
		.await
		.unwrap();
	let refused = deployment_administrator
		.post(
			"/api/threads",
			&json!({"title":"Administrator thread"}),
			"json",
		)
		.await
		.unwrap();
	// A Deployment Administrator is refused before the body is read.
	assert_eq!(refused.status_code(), 403);
	let invalid_conversation = member
		.post("/api/threads", &json!({"title":" ", "request":" "}), "json")
		.await
		.unwrap();
	assert_eq!(invalid_conversation.status_code(), 400);
	assert_eq!(
		invalid_conversation.json_value().unwrap()["error"],
		"Thread title is required"
	);
	for (body, content_type, status) in [
		("{", "application/json", 400),
		(r#"{"title":42}"#, "application/json", 422),
		("{}", "text/plain", 415),
	] {
		let response = member
			.post_raw("/api/threads", body.as_bytes(), content_type)
			.await
			.unwrap();
		assert_eq!(response.status_code(), status);
		assert_eq!(
			response.json_value().unwrap()["error"],
			"invalid JSON request"
		);
	}
	// A conducted request can supply its own title (#1272). An empty
	// object now parses, then fails the same check as a blank title.
	for input in [json!({}), json!({"title":"   "})] {
		let invalid = member.post("/api/threads", &input, "json").await.unwrap();
		assert_eq!(invalid.status_code(), 400);
		assert_eq!(
			invalid.json_value().unwrap()["error"],
			"Thread title is required"
		);
	}
	let scope = common::tenant_scope(&federation.store, "acme").await;
	federation
		.store
		.create_thread(&scope, "alice", "first")
		.await
		.unwrap();
	let before = test_root(async |outside| {
		federation
			.store
			.events(outside, &TEST_FIXTURE, 0, None, 500)
			.await
	})
	.await
	.unwrap()
	.last()
	.unwrap()
	.sequence;
	federation
		.store
		.create_thread(&scope, "alice", "second")
		.await
		.unwrap();
	let after = test_root(async |outside| {
		federation
			.store
			.events(outside, &TEST_FIXTURE, before, None, 500)
			.await
	})
	.await
	.unwrap()[0]
		.sequence;
	// Streams are Tenant content: a Tenant Subject opens them (#484).
	let stream_authorization = format!(
		"Bearer {}",
		common::tenant_token(&federation.store, "acme").await
	);
	let stream_request = || {
		Request::builder()
			.uri("/api/events/stream?after=0")
			.header("authorization", stream_authorization.as_str())
			.header("last-event-id", before.to_string())
			.body(Bytes::new())
			.unwrap()
	};
	// Retain the unpolled response to verify stream admission and producer ownership.
	let mut response = app.clone().native_oneshot(stream_request()).await.unwrap();
	assert_eq!(response.status, 200);
	assert_eq!(
		app.clone()
			.native_oneshot(stream_request())
			.await
			.unwrap()
			.status,
		503
	);
	let mut body = response.take_stream_body().unwrap();
	let chunk = tokio::time::timeout(Duration::from_secs(5), body.next())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	let text = std::str::from_utf8(&chunk).unwrap();
	assert!(text.contains(&format!("id: {after}\n")), "{text}");
	assert!(!text.contains(&format!("id: {before}\n")), "{text}");
	drop(body);
	assert_eq!(
		app.clone()
			.native_oneshot(stream_request())
			.await
			.unwrap()
			.status,
		200
	);
	drop(server);
	drop(limited);
	drop(app);
	drop(limited_app);
	common::cleanup(federation, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn without_a_build_sign_in_an_org_query_does_not_open_a_second_login_budget(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
	#[from(discovery_settings)] _settings: Settings,
	#[future(awt)]
	#[from(common::native_application)]
	#[with(_settings.clone(), aidash_server::sse::Service::new(aidash_server::sse::Settings::default()), Arc::new(|router| router), runtime.clone())]
	fixture: common::ApplicationFixture,
) {
	let (federation, url, schema) = runtime.await.parts();
	assert!(federation.config.sign_in.is_none());
	let app = fixture.application;
	let login = |uri: &str| {
		Request::builder()
			.uri(uri)
			.extension("127.0.0.1:1".parse::<std::net::SocketAddr>().unwrap())
			.body(Bytes::new())
			.unwrap()
	};
	for (uri, limited) in [
		("/auth/login", false),
		("/auth/login?org=acme", true),
		("/auth/login?%6Frg=acme", true),
	] {
		let status = app.clone().native_oneshot(login(uri)).await.unwrap().status;
		assert_eq!(status == 429, limited, "{uri}: {status}");
	}
	drop(app);
	common::cleanup(federation, &url, &schema).await;
}
struct MalformedJson;

#[async_trait::async_trait]
impl reinhardt::Handler for MalformedJson {
	async fn handle(&self, _request: reinhardt::Request) -> reinhardt::Result<reinhardt::Response> {
		Ok(reinhardt::Response::ok().with_body(b"not JSON".to_vec()))
	}
}

#[rstest::rstest]
#[tokio::test]
#[should_panic(expected = "JSON endpoint response")]
async fn json_test_helper_does_not_hide_malformed_responses(
	#[from(broken_routes)] _routes: common::RouterTransform,
	#[future(awt)]
	#[from(common::native_application)]
	#[with(Settings::default(), aidash_server::sse::Service::new(aidash_server::sse::Settings::default()), _routes.clone())]
	fixture: common::ApplicationFixture,
) {
	let app = fixture.application;
	common::request(&app, "fixture", "GET", "/broken", serde_json::Value::Null).await;
}

#[rstest::fixture]
fn discovery_settings() -> Settings {
	Settings {
		auth_burst: 1,
		auth_period: Duration::from_secs(60),
		auth_discovery_burst: 100,
		..Default::default()
	}
}
#[rstest::fixture]
fn auth_settings() -> Settings {
	Settings {
		auth_burst: 1,
		auth_period: Duration::from_secs(60),
		auth_trusted_proxy_ips: vec!["127.0.0.1".parse().unwrap(), "::1".parse().unwrap()],
		..Default::default()
	}
}
#[rstest::fixture]
fn actor_settings() -> Settings {
	Settings {
		actor_burst: 1,
		actor_period: Duration::from_secs(60),
		..Default::default()
	}
}
#[rstest::fixture]
fn stream_settings() -> Settings {
	Settings {
		sse_connections: 1,
		..Default::default()
	}
}
#[rstest::fixture]
fn broken_routes() -> common::RouterTransform {
	Arc::new(|router| router.handler("/broken", MalformedJson))
}

#[derive(Clone)]
struct ProtectionSettings {
	_auth_settings: Settings,
	_actor_settings: Settings,
	_stream_settings: Settings,
}
#[rstest::fixture]
fn protection_settings(
	#[from(auth_settings)] _auth_settings: Settings,
	#[from(actor_settings)] _actor_settings: Settings,
	#[from(stream_settings)] _stream_settings: Settings,
) -> ProtectionSettings {
	ProtectionSettings {
		_auth_settings,
		_actor_settings,
		_stream_settings,
	}
}

#[rstest::fixture]
fn malformed_json_router() -> reinhardt::ServerRouter {
	reinhardt::ServerRouter::new().handler("/broken", MalformedJson)
}

#[rstest::fixture]
async fn malformed_json_server(
	malformed_json_router: reinhardt::ServerRouter,
) -> (
	reinhardt::test::fixtures::server::TestServerGuard,
	reinhardt::test::APIClient,
) {
	let server = reinhardt::test::fixtures::server::test_server_guard(malformed_json_router).await;
	let client = reinhardt::test::fixtures::api_client_from_url(&server.url);
	(server, client)
}

#[rstest::rstest]
#[tokio::test]
async fn native_json_fixture_reports_malformed_responses(
	#[future(awt)] malformed_json_server: (
		reinhardt::test::fixtures::server::TestServerGuard,
		reinhardt::test::APIClient,
	),
) {
	let (_server, client) = malformed_json_server;
	assert!(client.get("/broken").await.unwrap().json_value().is_err());
}
