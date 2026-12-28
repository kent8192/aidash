#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use aidash_server::config::OidcConfig;
use aidash_server::database::fixture::PoolFixture as _;
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;
use common::upstream_fixtures;
use futures_util::{FutureExt, future::BoxFuture};
use http::StatusCode;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use uuid::Uuid;

const COOKIE: &str = "__Host-aidash-session=desktop-browser-fixture; aidash-csrf=desktop-csrf";
const ORIGIN: &str = "https://127.0.0.1:8080";

#[path = "desktop_auth/common_auth.rs"]
mod common_auth;
#[path = "desktop_auth/mcp_oauth.rs"]
mod mcp_oauth;

#[rstest::rstest]
#[tokio::test]
#[ignore = "requires web npm dependencies and Chromium; run scripts/test-desktop-browser.sh"]
async fn desktop_consent_in_chromium(
	#[future(awt)]
	#[from(browser_fixture)]
	fixture: (
		common::ApplicationFixture,
		upstream_fixtures::FixedServerGuard,
		String,
	),
) {
	let (fixture, server, origin) = fixture;
	let (f, url, schema) = fixture.runtime.parts();
	let output = tokio::time::timeout(
		std::time::Duration::from_secs(90),
		tokio::process::Command::new("node")
			.arg(
				std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
					.join("../web/desktop-tests/consent-browser.mjs"),
			)
			.arg(origin)
			.kill_on_drop(true)
			.output(),
	)
	.await
	.expect("Chromium consent regression must finish")
	.expect("Node must be installed");
	drop(server);
	common::cleanup(f, &url, &schema).await;
	assert!(
		output.status.success(),
		"{}\n{}",
		String::from_utf8_lossy(&output.stdout),
		String::from_utf8_lossy(&output.stderr)
	);
}

async fn request(
	app: &common::TestApplication,
	method: &str,
	path: &str,
	headers: &[(&str, &str)],
	body: String,
) -> reinhardt::test::TestResponse {
	common::http_response(app, method, path, headers, body.as_bytes()).await
}
async fn json_response(response: reinhardt::test::TestResponse, expected: u16) -> Value {
	let status = response.status().as_u16();
	let bytes = response.body();
	assert_eq!(status, expected, "{}", String::from_utf8_lossy(bytes));
	serde_json::from_slice(bytes).unwrap()
}
async fn post(
	app: &common::TestApplication,
	path: &str,
	body: Value,
) -> reinhardt::test::TestResponse {
	request(
		app,
		"POST",
		path,
		&[("content-type", "application/json")],
		body.to_string(),
	)
	.await
}
type OriginFuture = futures_util::future::Shared<BoxFuture<'static, String>>;
#[rstest::fixture]
fn desktop_runtime(
	#[default(async { ORIGIN.to_owned() }.boxed().shared())] origin: OriginFuture,
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) -> common::RuntimeFuture {
	async move {
		let origin = origin.await;
		let mut owner = runtime.await;
		let f = &mut owner.federation;
		f.config.oidc = Some(OidcConfig {
			issuer: "https://accounts.google.com".into(),
			client_id: "fixture".into(),
			client_secret: "server-only-fixture".into(),
			public_origin: origin.clone(),
			session_absolute_seconds: 43_200,
			session_idle_seconds: 1_800,
		});
		let identity = Uuid::new_v4();
		let query = Query::insert()
			.into_table(Alias::new("dashboard_identities"))
			.columns(["id", "issuer", "subject", "last_valid_at"].map(Alias::new))
			.from_subquery(
				Query::select()
					.expr(Expr::val(identity))
					.expr(Expr::val("https://accounts.google.com"))
					.expr(Expr::val("desktop-fixture"))
					.expr(Expr::cust("clock_timestamp()"))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder);
		sqlx::query(&query)
			.execute(f.store.pool.driver())
			.await
			.unwrap();
		let query = Query::insert()
			.into_table(Alias::new("dashboard_deployment_administrator_grants"))
			.columns([Alias::new("identity_id")])
			.from_subquery(Query::select().expr(Expr::val(identity)).to_owned())
			.to_string(PostgresQueryBuilder);
		sqlx::query(&query)
			.execute(f.store.pool.driver())
			.await
			.unwrap();
		let query = Query::insert()
			.into_table(Alias::new("dashboard_sessions"))
			.columns(
				[
					"id",
					"identity_id",
					"token_hash",
					"csrf_hash",
					"created_at",
					"last_activity_at",
					"expires_at",
				]
				.map(Alias::new),
			)
			.from_subquery(
				Query::select()
					.expr(Expr::val(Uuid::new_v4()))
					.expr(Expr::val(identity))
					.expr(Expr::val(common::browser_session_digest(
						b"desktop-browser-fixture",
					)))
					.expr(Expr::val(Sha256::digest(b"desktop-csrf").to_vec()))
					.expr(Expr::cust("clock_timestamp()"))
					.expr(Expr::cust("clock_timestamp()"))
					.expr(Expr::cust("clock_timestamp()+interval '12 hours'"))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder);
		sqlx::query(&query)
			.execute(f.store.pool.driver())
			.await
			.unwrap();
		let update = Query::update()
			.table(Alias::new("dashboard_sessions"))
			.value_expr(Alias::new("provider_sid"), "fixture-provider-session")
			.to_string(PostgresQueryBuilder);
		sqlx::query(&update)
			.execute(f.store.pool.driver())
			.await
			.unwrap();

		owner
	}
	.boxed()
	.shared()
}
#[rstest::fixture]
fn desktop_fixture(
	#[default(async { ORIGIN.to_owned() }.boxed().shared())] _origin: OriginFuture,
	#[from(desktop_runtime)]
	#[with(_origin.clone())]
	_runtime: common::RuntimeFuture,
	#[from(common::direct_application)]
	#[with(aidash_server::http::Settings { auth_burst:10000,..Default::default() }, aidash_server::sse::Service::new(Default::default()), std::sync::Arc::new(|r|r),_runtime.clone())]
	application: common::ApplicationFuture,
) -> common::ApplicationFuture {
	application
}
#[rstest::fixture]
fn browser_origin(
	#[from(upstream_fixtures::fixed_listener)] listener: upstream_fixtures::ListenerFuture,
) -> OriginFuture {
	async move { format!("http://{}", listener.await.local_addr().unwrap()) }
		.boxed()
		.shared()
}
#[rstest::fixture]
fn browser_router(desktop_fixture: common::ApplicationFuture) -> upstream_fixtures::RouterFuture {
	async move { desktop_fixture.await.application.native_router() }
		.boxed()
		.shared()
}
#[rstest::fixture]
async fn browser_fixture(
	#[from(upstream_fixtures::fixed_listener)] _listener: upstream_fixtures::ListenerFuture,
	#[from(browser_origin)]
	#[with(_listener.clone())]
	_origin: OriginFuture,
	#[from(desktop_fixture)]
	#[with(_origin.clone())]
	_application: common::ApplicationFuture,
	#[from(browser_router)]
	#[with(_application.clone())]
	_router: upstream_fixtures::RouterFuture,
	#[future(awt)]
	#[from(upstream_fixtures::fixed_upstream)]
	#[with(None,_listener.clone(),_router.clone())]
	server: upstream_fixtures::FixedServerGuard,
) -> (
	common::ApplicationFixture,
	upstream_fixtures::FixedServerGuard,
	String,
) {
	(_application.await, server, _origin.await)
}

fn handoff_input() -> Value {
	json!({
		"state": "b".repeat(64),
		"code_challenge": URL_SAFE_NO_PAD.encode(Sha256::digest("a".repeat(64))),
		"redirect_uri": "http://127.0.0.1:43217/callback",
	})
}
async fn start_handoff(app: &common::TestApplication) -> (Uuid, String) {
	let start = json_response(post(app, "/auth/desktop/start", handoff_input()).await, 200).await;
	let authorize = start["authorization_url"]
		.as_str()
		.unwrap()
		.strip_prefix(ORIGIN)
		.unwrap()
		.to_owned();
	let id = Uuid::parse_str(authorize.split("request=").nth(1).unwrap()).unwrap();
	(id, authorize)
}
async fn approved_handoff(app: &common::TestApplication) -> Value {
	let verifier = "a".repeat(64);
	let state = "b".repeat(64);
	let redirect = "http://127.0.0.1:43217/callback";
	let (id, authorize) = start_handoff(app).await;
	let without_cookie = request(app, "GET", &authorize, &[], String::new()).await;
	assert_eq!(without_cookie.status(), StatusCode::SEE_OTHER);
	assert!(
		without_cookie.headers()["location"]
			.to_str()
			.unwrap()
			.starts_with("/auth/login?return_to=")
	);
	let consent = request(app, "GET", &authorize, &[("cookie", COOKIE)], String::new()).await;
	assert_eq!(consent.status(), StatusCode::OK);
	assert_eq!(consent.headers()["cache-control"], "no-store");
	assert_eq!(
		consent.headers()["content-security-policy"],
		"default-src 'none'; form-action 'self' http://127.0.0.1:43217; frame-ancestors 'none'; base-uri 'none'"
	);
	let body = format!("request={id}&csrf=desktop-csrf");
	for origin in ["https://evil.example", "null"] {
		let denied = request(
			app,
			"POST",
			"/auth/desktop/authorize",
			&[
				("cookie", COOKIE),
				("content-type", "application/x-www-form-urlencoded"),
				("origin", origin),
			],
			body.clone(),
		)
		.await;
		assert_eq!(denied.status(), StatusCode::FORBIDDEN);
	}
	let approved = request(
		app,
		"POST",
		"/auth/desktop/authorize",
		&[
			("cookie", COOKIE),
			("content-type", "application/x-www-form-urlencoded"),
			("origin", ORIGIN),
		],
		body,
	)
	.await;
	assert_eq!(approved.status(), StatusCode::SEE_OTHER);
	let callback = reqwest::Url::parse(approved.headers()["location"].to_str().unwrap()).unwrap();
	let pairs = callback
		.query_pairs()
		.collect::<std::collections::HashMap<_, _>>();
	assert_eq!(pairs.len(), 2, "callback must contain only code and state");
	assert_eq!(pairs["state"], state);
	json!({"code":pairs["code"],"state":state,"verifier":verifier,"redirect_uri":redirect})
}
async fn login(app: &common::TestApplication) -> Value {
	let body = approved_handoff(app).await;
	let mut wrong = body.clone();
	wrong["verifier"] = json!("c".repeat(64));
	assert_eq!(
		post(app, "/auth/desktop/exchange", wrong).await.status(),
		StatusCode::UNAUTHORIZED
	);
	let result = json_response(post(app, "/auth/desktop/exchange", body.clone()).await, 200).await;
	assert_eq!(
		post(app, "/auth/desktop/exchange", body).await.status(),
		StatusCode::UNAUTHORIZED,
		"handoff is single-use"
	);
	assert_eq!(result["expires_in"], 300);
	result
}
async fn bearer(
	app: &common::TestApplication,
	method: &str,
	path: &str,
	token: &Value,
) -> reinhardt::test::TestResponse {
	request(
		app,
		method,
		path,
		&[
			(
				"authorization",
				&format!("Bearer {}", token.as_str().unwrap()),
			),
			("x-aidash-context", "deployment_administrator"),
		],
		String::new(),
	)
	.await
}
#[rstest::rstest]
#[tokio::test]
async fn desktop_handoff_rotation_recovery_and_revocation_preserve_web_sessions(
	#[future(awt)]
	#[from(desktop_fixture)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let tokens = login(&app).await;
	let session = json_response(
		bearer(&app, "GET", "/auth/session", &tokens["access_token"]).await,
		200,
	)
	.await;
	assert_eq!(session["deployment_administrator"], true);
	let sid_query = Query::select()
		.column(Alias::new("provider_sid"))
		.from(Alias::new("dashboard_sessions"))
		.and_where(Expr::col(Alias::new("id")).eq(Expr::value(
			Uuid::parse_str(session["id"].as_str().unwrap()).unwrap(),
		)))
		.to_string(PostgresQueryBuilder);
	let sid: Option<String> = sqlx::query_scalar(&sid_query)
		.fetch_one(f.store.pool.driver())
		.await
		.unwrap();
	assert_eq!(
		sid.as_deref(),
		Some("fixture-provider-session"),
		"provider backchannel revocation retains its session binding"
	);
	assert_eq!(
		bearer(&app, "GET", "/api/state", &tokens["access_token"])
			.await
			.status(),
		StatusCode::OK
	);
	// A desktop access token is never accepted as a cookie session.
	assert_eq!(
		request(
			&app,
			"GET",
			"/auth/session",
			&[(
				"cookie",
				&format!(
					"__Host-aidash-session={}",
					tokens["access_token"].as_str().unwrap()
				)
			)],
			String::new()
		)
		.await
		.status(),
		StatusCode::UNAUTHORIZED
	);
	assert_eq!(
		request(
			&app,
			"POST",
			"/auth/activity",
			&[("cookie", COOKIE)],
			String::new()
		)
		.await
		.status(),
		StatusCode::FORBIDDEN
	);
	assert_eq!(
		bearer(&app, "POST", "/auth/activity", &tokens["access_token"])
			.await
			.status(),
		StatusCode::NO_CONTENT
	);
	let activity = Query::select()
		.column(Alias::new("last_activity_at"))
		.from(Alias::new("dashboard_sessions"))
		.and_where(Expr::col(Alias::new("id")).eq(Expr::value(
			Uuid::parse_str(session["id"].as_str().unwrap()).unwrap(),
		)))
		.to_string(PostgresQueryBuilder);
	let before: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(&activity)
		.fetch_one(f.store.pool.driver())
		.await
		.unwrap();
	let next = format!("aidash_refresh_{}", "d".repeat(64));
	let renewal = json!({"refresh_token":tokens["refresh_token"],"next_token":next});
	let rotated = json_response(
		post(&app, "/auth/desktop/refresh", renewal.clone()).await,
		200,
	)
	.await;
	let recovered = json_response(
		post(&app, "/auth/desktop/refresh", renewal.clone()).await,
		200,
	)
	.await;
	assert_eq!(
		rotated["refresh_token"], recovered["refresh_token"],
		"lost response recovery uses the prepared successor"
	);
	assert_eq!(
		bearer(&app, "GET", "/auth/session", &tokens["access_token"])
			.await
			.status(),
		StatusCode::UNAUTHORIZED
	);
	assert_eq!(
		bearer(&app, "GET", "/auth/session", &recovered["access_token"])
			.await
			.status(),
		StatusCode::OK
	);
	let after: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(&activity)
		.fetch_one(f.store.pool.driver())
		.await
		.unwrap();
	assert_eq!(before, after, "refresh does not manufacture user activity");
	let mut replay = renewal;
	replay["next_token"] = json!(format!("aidash_refresh_{}", "e".repeat(64)));
	assert_eq!(
		post(&app, "/auth/desktop/refresh", replay).await.status(),
		StatusCode::UNAUTHORIZED
	);
	assert_eq!(
		bearer(&app, "GET", "/auth/session", &recovered["access_token"])
			.await
			.status(),
		StatusCode::UNAUTHORIZED,
		"reuse revokes the family"
	);
	assert_eq!(
		request(
			&app,
			"GET",
			"/auth/session",
			&[("cookie", COOKIE)],
			String::new()
		)
		.await
		.status(),
		StatusCode::OK,
		"desktop revocation preserves the browser session"
	);
	let current = login(&app).await;
	assert_eq!(
		post(
			&app,
			"/auth/desktop/revoke",
			json!({"refresh_token":current["refresh_token"]})
		)
		.await
		.status(),
		StatusCode::NO_CONTENT
	);
	assert_eq!(
		bearer(&app, "GET", "/auth/session", &current["access_token"])
			.await
			.status(),
		StatusCode::UNAUTHORIZED
	);
	let all = login(&app).await;
	assert_eq!(
		bearer(&app, "POST", "/auth/logout-all", &all["access_token"])
			.await
			.status(),
		StatusCode::NO_CONTENT
	);
	assert_eq!(
		request(
			&app,
			"GET",
			"/auth/session",
			&[("cookie", COOKIE)],
			String::new()
		)
		.await
		.status(),
		StatusCode::UNAUTHORIZED
	);
	assert_eq!(post(&app,"/auth/desktop/refresh",json!({"refresh_token":all["refresh_token"],"next_token":format!("aidash_refresh_{}","f".repeat(64))})).await.status(),StatusCode::UNAUTHORIZED);
	common::cleanup(f, &url, &schema).await;
}
#[rstest::rstest]
#[tokio::test]
async fn desktop_expiry_and_cors_boundaries(
	#[future(awt)]
	#[from(desktop_fixture)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	for origin in [
		"tauri://localhost",
		"http://tauri.localhost",
		"https://evil.example",
	] {
		let response = request(
			&app,
			"OPTIONS",
			"/api/state",
			&[
				("origin", origin),
				("access-control-request-method", "GET"),
				(
					"access-control-request-headers",
					"authorization,x-aidash-context,last-event-id",
				),
			],
			String::new(),
		)
		.await;
		if origin.ends_with("localhost") {
			assert_eq!(response.headers()["access-control-allow-origin"], origin);
		} else {
			assert!(
				response
					.headers()
					.get("access-control-allow-origin")
					.is_none()
			);
		}
		assert!(
			response
				.headers()
				.get("access-control-allow-credentials")
				.is_none()
		);
	}
	assert_eq!(post(&app,"/auth/desktop/start",json!({"state":"s".repeat(64),"code_challenge":URL_SAFE_NO_PAD.encode(Sha256::digest("v".repeat(64))),"redirect_uri":"https://evil.example/callback"})).await.status(),StatusCode::BAD_REQUEST);
	for (column, value) in [
		("access_expires_at", "clock_timestamp()-interval '1 second'"),
		("last_activity_at", "clock_timestamp()-interval '31 days'"),
		("expires_at", "clock_timestamp()-interval '1 second'"),
	] {
		let tokens = login(&app).await;
		let update = Query::update()
			.table(Alias::new("dashboard_sessions"))
			.value_expr(Alias::new(column), Expr::cust(value))
			.and_where(Expr::col(Alias::new("token_hash")).eq(Expr::value(
				Sha256::digest(tokens["access_token"].as_str().unwrap()).to_vec(),
			)))
			.to_string(PostgresQueryBuilder);
		sqlx::query(&update)
			.execute(f.store.pool.driver())
			.await
			.unwrap();
		assert_eq!(
			bearer(&app, "GET", "/auth/session", &tokens["access_token"])
				.await
				.status(),
			StatusCode::UNAUTHORIZED
		);
		let refresh = post(&app,"/auth/desktop/refresh",json!({"refresh_token":tokens["refresh_token"],"next_token":format!("aidash_refresh_{}",Uuid::new_v4().simple().to_string().repeat(2))})).await;
		assert_eq!(
			refresh.status(),
			if column == "access_expires_at" {
				StatusCode::OK
			} else {
				StatusCode::UNAUTHORIZED
			}
		);
	}
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn desktop_invalid_inputs_preserve_handoffs_and_sessions(
	#[future(awt)]
	#[from(desktop_fixture)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	for (field, value) in [
		("state", "short".to_owned()),
		("state", "!".repeat(64)),
		("code_challenge", "short".to_owned()),
		("code_challenge", "!".repeat(43)),
	] {
		let mut input = handoff_input();
		input[field] = json!(value);
		json_response(post(&app, "/auth/desktop/start", input).await, 400).await;
	}
	let exchange = approved_handoff(&app).await;
	for field in ["code", "verifier"] {
		let mut invalid = exchange.clone();
		invalid[field] = json!("short");
		json_response(post(&app, "/auth/desktop/exchange", invalid).await, 401).await;
	}
	let tokens = json_response(post(&app, "/auth/desktop/exchange", exchange).await, 200).await;
	let next = format!("aidash_refresh_{}", "d".repeat(64));
	for (refresh, successor) in [
		("wrong-prefix".to_owned(), next.clone()),
		(
			tokens["refresh_token"].as_str().unwrap().into(),
			"wrong-prefix".into(),
		),
		(
			tokens["refresh_token"].as_str().unwrap().into(),
			"aidash_refresh_short".into(),
		),
		("aidash_refresh_short".into(), next.clone()),
		(
			tokens["refresh_token"].as_str().unwrap().into(),
			tokens["refresh_token"].as_str().unwrap().into(),
		),
	] {
		json_response(
			post(
				&app,
				"/auth/desktop/refresh",
				json!({"refresh_token": refresh, "next_token": successor}),
			)
			.await,
			401,
		)
		.await;
	}
	for _ in 0..2 {
		assert_eq!(
			post(
				&app,
				"/auth/desktop/revoke",
				json!({"refresh_token": "unknown-credential"})
			)
			.await
			.status(),
			StatusCode::NO_CONTENT
		);
	}
	assert_eq!(
		bearer(&app, "GET", "/auth/session", &tokens["access_token"])
			.await
			.status(),
		StatusCode::OK
	);
	json_response(
		post(
			&app,
			"/auth/desktop/refresh",
			json!({"refresh_token": tokens["refresh_token"], "next_token": next}),
		)
		.await,
		200,
	)
	.await;
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[case("expires_at", Expr::cust("clock_timestamp()-interval '1 second'").into())]
#[case("origin", Expr::val("https://other.example").into())]
#[case("code_hash", Expr::val(Sha256::digest(b"issued-code").to_vec()).into())]
#[tokio::test]
async fn desktop_authorization_rejects_expired_foreign_and_issued_handoffs(
	#[future(awt)]
	#[from(desktop_fixture)]
	fixture: common::ApplicationFixture,
	#[case] column: &str,
	#[case] value: reinhardt::query::SimpleExpr,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (id, authorize) = start_handoff(&app).await;
	let update = Query::update()
		.table(Alias::new("desktop_handoffs"))
		.value_expr(Alias::new(column), value)
		.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)))
		.to_string(PostgresQueryBuilder);
	sqlx::query(&update)
		.execute(f.store.pool.driver())
		.await
		.unwrap();
	json_response(
		request(
			&app,
			"GET",
			&authorize,
			&[("cookie", COOKIE)],
			String::new(),
		)
		.await,
		401,
	)
	.await;
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn desktop_authorization_rejects_mismatched_csrf_session_and_disabled_identity(
	#[future(awt)]
	#[from(desktop_fixture)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, authorize) = start_handoff(&app).await;
	json_response(
		request(
			&app,
			"GET",
			&authorize,
			&[(
				"cookie",
				"__Host-aidash-session=desktop-browser-fixture; aidash-csrf=wrong",
			)],
			String::new(),
		)
		.await,
		401,
	)
	.await;
	assert_eq!(
		request(
			&app,
			"GET",
			&authorize,
			&[("cookie", COOKIE)],
			String::new()
		)
		.await
		.status(),
		StatusCode::OK
	);
	let select = Query::select()
		.expr(Expr::val(Uuid::new_v4()))
		.column(Alias::new("identity_id"))
		.expr(Expr::val(common::browser_session_digest(
			b"other-browser-fixture",
		)))
		.columns(["csrf_hash", "created_at", "last_activity_at", "expires_at"].map(Alias::new))
		.from(Alias::new("dashboard_sessions"))
		.to_owned();
	let insert = Query::insert()
		.into_table(Alias::new("dashboard_sessions"))
		.columns(
			[
				"id",
				"identity_id",
				"token_hash",
				"csrf_hash",
				"created_at",
				"last_activity_at",
				"expires_at",
			]
			.map(Alias::new),
		)
		.from_subquery(select)
		.to_string(PostgresQueryBuilder);
	sqlx::query(&insert)
		.execute(f.store.pool.driver())
		.await
		.unwrap();
	json_response(
		request(
			&app,
			"GET",
			&authorize,
			&[(
				"cookie",
				"__Host-aidash-session=other-browser-fixture; aidash-csrf=desktop-csrf",
			)],
			String::new(),
		)
		.await,
		401,
	)
	.await;
	// A failed rebinding must not displace the original browser's consent.
	assert_eq!(
		request(
			&app,
			"GET",
			&authorize,
			&[("cookie", COOKIE)],
			String::new()
		)
		.await
		.status(),
		StatusCode::OK
	);
	let disable = Query::update()
		.table(Alias::new("dashboard_identities"))
		.value_expr(Alias::new("disabled_at"), Expr::cust("clock_timestamp()"))
		.to_string(PostgresQueryBuilder);
	sqlx::query(&disable)
		.execute(f.store.pool.driver())
		.await
		.unwrap();
	json_response(
		request(
			&app,
			"GET",
			&authorize,
			&[("cookie", COOKIE)],
			String::new(),
		)
		.await,
		403,
	)
	.await;
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn desktop_start_limits_pending_handoffs_and_prunes_expired_requests(
	#[future(awt)]
	#[from(desktop_fixture)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let input = handoff_input();
	let mut insert = Query::insert();
	insert.into_table(Alias::new("desktop_handoffs")).columns(
		[
			"id",
			"state",
			"challenge",
			"redirect_uri",
			"origin",
			"expires_at",
		]
		.map(Alias::new),
	);
	for _ in 0..10_000 {
		insert.values_panic([
			Expr::val(Uuid::new_v4()),
			Expr::val(input["state"].as_str().unwrap()),
			Expr::val(input["code_challenge"].as_str().unwrap()),
			Expr::val(input["redirect_uri"].as_str().unwrap()),
			Expr::val(ORIGIN),
			Expr::value(chrono::Utc::now() + chrono::Duration::minutes(5)),
		]);
	}
	sqlx::query(&insert.to_string(PostgresQueryBuilder))
		.execute(f.store.pool.driver())
		.await
		.unwrap();
	let limited = post(&app, "/auth/desktop/start", input.clone()).await;
	assert_eq!(limited.headers()["retry-after"], "1");
	json_response(limited, 429).await;
	let expire = Query::update()
		.table(Alias::new("desktop_handoffs"))
		.value_expr(
			Alias::new("expires_at"),
			Expr::cust("clock_timestamp()-interval '1 second'"),
		)
		.to_string(PostgresQueryBuilder);
	sqlx::query(&expire)
		.execute(f.store.pool.driver())
		.await
		.unwrap();
	start_handoff(&app).await;
	let count = Query::select()
		.expr(Expr::cust("count(*)"))
		.from(Alias::new("desktop_handoffs"))
		.to_string(PostgresQueryBuilder);
	assert_eq!(
		sqlx::query_scalar::<_, i64>(&count)
			.fetch_one(f.store.pool.driver())
			.await
			.unwrap(),
		1,
		"expired handoffs release admission capacity"
	);
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[case("desktop", Expr::val(true).into())]
#[case("revoked_at", Expr::cust("clock_timestamp()").into())]
#[case("expires_at", Expr::cust("clock_timestamp()-interval '1 second'").into())]
#[case(
	"last_activity_at",
	Expr::cust("clock_timestamp()-interval '31 minutes'").into()
)]
#[tokio::test]
async fn desktop_exchange_rejects_invalid_browser_sessions(
	#[future(awt)]
	#[from(desktop_fixture)]
	fixture: common::ApplicationFixture,
	#[case] column: &str,
	#[case] value: reinhardt::query::SimpleExpr,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let exchange = approved_handoff(&app).await;
	let update = Query::update()
		.table(Alias::new("dashboard_sessions"))
		.value_expr(Alias::new(column), value)
		.to_string(PostgresQueryBuilder);
	sqlx::query(&update)
		.execute(f.store.pool.driver())
		.await
		.unwrap();
	json_response(post(&app, "/auth/desktop/exchange", exchange).await, 401).await;
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn desktop_exchange_rechecks_revocation_after_waiting_for_identity(
	#[future(awt)]
	#[from(desktop_fixture)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let exchange = approved_handoff(&app).await;
	let mut tx = f
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::lock_order::scalar_one::<uuid::Uuid>(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::DashboardIdentities,
		vec![aidash_server::database::lock_order::LockKey::All],
		aidash_server::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("dashboard_identities"))
			.to_owned(),
	)
	.await
	.unwrap();
	let pending = tokio::spawn({
		let app = app.clone();
		let exchange = exchange.clone();
		async move { post(&app, "/auth/desktop/exchange", exchange).await }
	});
	let waiters = Query::select()
		.expr(Expr::cust("count(*)"))
		.from(Alias::new("pg_stat_activity"))
		.and_where(Expr::col(Alias::new("application_name")).eq(Expr::value(&schema)))
		.and_where(Expr::col(Alias::new("wait_event_type")).eq(Expr::value("Lock")))
		.and_where(Expr::col(Alias::new("query")).like("%dashboard_identities%"))
		.to_string(PostgresQueryBuilder);
	tokio::time::timeout(std::time::Duration::from_secs(10), async {
		while sqlx::query_scalar::<_, i64>(&waiters)
			.fetch_one(f.store.pool.driver())
			.await
			.unwrap() == 0
		{
			tokio::time::sleep(std::time::Duration::from_millis(10)).await;
		}
	})
	.await
	.expect("exchange must reach the identity lock before revocation");
	let revoke = Query::update()
		.table(Alias::new("dashboard_sessions"))
		.value_expr(Alias::new("revoked_at"), Expr::cust("clock_timestamp()"))
		.to_string(PostgresQueryBuilder);
	aidash_server::database::native::query(&revoke)
		.execute(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	json_response(
		tokio::time::timeout(std::time::Duration::from_secs(10), pending)
			.await
			.unwrap()
			.unwrap(),
		401,
	)
	.await;
	let restore = Query::update()
		.table(Alias::new("dashboard_sessions"))
		.value_expr(
			Alias::new("revoked_at"),
			Expr::val(Option::<chrono::DateTime<chrono::Utc>>::None),
		)
		.to_string(PostgresQueryBuilder);
	sqlx::query(&restore)
		.execute(f.store.pool.driver())
		.await
		.unwrap();
	// Rejection rolls back consumption of the handoff instead of losing it.
	json_response(post(&app, "/auth/desktop/exchange", exchange).await, 200).await;
	common::cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn desktop_logout_is_scoped_and_browser_logout_all_revokes_desktop_sessions(
	#[future(awt)]
	#[from(desktop_fixture)]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let first = login(&app).await;
	let second = login(&app).await;
	assert_eq!(
		bearer(&app, "POST", "/auth/logout", &first["access_token"])
			.await
			.status(),
		StatusCode::NO_CONTENT
	);
	assert_eq!(
		bearer(&app, "GET", "/auth/session", &first["access_token"])
			.await
			.status(),
		StatusCode::UNAUTHORIZED
	);
	json_response(post(&app, "/auth/desktop/refresh", json!({"refresh_token": first["refresh_token"], "next_token": format!("aidash_refresh_{}", "d".repeat(64))})).await, 401).await;
	assert_eq!(
		bearer(&app, "GET", "/auth/session", &second["access_token"])
			.await
			.status(),
		StatusCode::OK
	);
	assert_eq!(
		request(
			&app,
			"GET",
			"/auth/session",
			&[("cookie", COOKIE)],
			String::new()
		)
		.await
		.status(),
		StatusCode::OK
	);
	assert_eq!(
		request(
			&app,
			"POST",
			"/auth/logout-all",
			&[
				("cookie", COOKIE),
				("origin", ORIGIN),
				("x-aidash-csrf", "desktop-csrf")
			],
			String::new()
		)
		.await
		.status(),
		StatusCode::NO_CONTENT
	);
	assert_eq!(
		bearer(&app, "GET", "/auth/session", &second["access_token"])
			.await
			.status(),
		StatusCode::UNAUTHORIZED
	);
	json_response(post(&app, "/auth/desktop/refresh", json!({"refresh_token": second["refresh_token"], "next_token": format!("aidash_refresh_{}", "e".repeat(64))})).await, 401).await;
	assert_eq!(
		request(
			&app,
			"GET",
			"/auth/session",
			&[("cookie", COOKIE)],
			String::new()
		)
		.await
		.status(),
		StatusCode::UNAUTHORIZED
	);
	common::cleanup(f, &url, &schema).await;
}
