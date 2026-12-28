//! The generic OIDC browser sign-in, end to end against an msw OpenID
//! Provider (Issue #1127): `/auth/login` binds a login to the browser and
//! sends it to the provider, and `/auth/callback` redeems the code, verifies
//! the ID token and starts a session only for a token the provider signed for
//! this client, this login and this moment.
use super::oidc_provider::{self, Answer, Provider};
use super::*;
use reinhardt::test::TestResponse;

const ORIGIN: &str = "https://127.0.0.1:8080";

struct Rig {
	provider: Provider,
	app: common::TestApplication,
	federation: aidash_server::federation::Federation,
	_runtime: common::RuntimeFixture,
}

#[rstest::fixture]
async fn rig(#[from(common::runtime)] runtime: common::RuntimeFuture) -> Rig {
	let runtime = runtime.await;
	let (mut federation, _, _) = runtime.parts();
	let provider = Provider::start().await;
	federation.config.oidc = Some(OidcConfig {
		issuer: provider.issuer(),
		client_id: oidc_provider::CLIENT_ID.into(),
		client_secret: oidc_provider::CLIENT_SECRET.into(),
		public_origin: ORIGIN.into(),
		session_absolute_seconds: 43_200,
		session_idle_seconds: 1_800,
	});
	let mut app = common::application(federation.clone()).await;
	// The browser follows nothing: each redirect is the assertion.
	app.api_http = Arc::new(browser_client().base_url(&app.server.url).build());
	Rig {
		provider,
		app,
		federation,
		_runtime: runtime,
	}
}

/// A login the dashboard began, as the browser holds it.
struct Login {
	cookie: String,
	params: std::collections::HashMap<String, String>,
}

impl Rig {
	async fn begin(&self) -> Login {
		let response = self
			.app
			.api_http
			.request(Method::GET, &self.app.url("/auth/login?return_to=/threads"))
			.send()
			.await
			.unwrap();
		assert_eq!(response.status(), 307);
		let location = response.headers()["location"].to_str().unwrap();
		assert!(
			location.starts_with(&format!("{}/authorize?", self.provider.issuer())),
			"{location}"
		);
		Login {
			cookie: cookie(&response, "aidash-login").expect("the login is bound to the browser"),
			params: oidc_provider::authorization(location),
		}
	}

	async fn callback(&self, cookie: Option<&str>, state: &str, code: &str) -> TestResponse {
		let mut request = self.app.api_http.request(
			Method::GET,
			&self
				.app
				.url(format!("/auth/callback?code={code}&state={state}")),
		);
		if let Some(cookie) = cookie {
			request = request.header("cookie", cookie);
		}
		request.send().await.unwrap()
	}

	/// Finish `login` with the provider answering `answer`.
	async fn finish(&self, login: &Login, answer: Answer) -> TestResponse {
		self.provider.answer(answer, &login.params["nonce"]);
		self.callback(Some(&login.cookie), &login.params["state"], "fixture-code")
			.await
	}

	async fn count(&self, table: &str) -> i64 {
		let query = Query::select()
			.expr(Expr::cust("count(*)"))
			.from(Alias::new(table))
			.to_string(PostgresQueryBuilder);
		sqlx::query_scalar(&query)
			.fetch_one(self.federation.store.pool.fixture_driver())
			.await
			.unwrap()
	}

	async fn session(&self, cookie: &str) -> (u16, Value) {
		let response = self
			.app
			.api_http
			.request(Method::GET, &self.app.url("/auth/session"))
			.header("cookie", cookie)
			.send()
			.await
			.unwrap();
		let status = response.status().as_u16();
		(
			status,
			serde_json::from_slice(response.body()).unwrap_or(Value::Null),
		)
	}
}

/// The `name=value` of the cookie whose name ends with `suffix`.
fn cookie(response: &TestResponse, suffix: &str) -> Option<String> {
	response
		.headers()
		.get_all("set-cookie")
		.iter()
		.filter_map(|value| value.to_str().ok())
		.map(|value| value.split(';').next().unwrap().to_owned())
		.find(|pair| {
			pair.split('=')
				.next()
				.is_some_and(|name| name.ends_with(suffix))
				&& !pair.ends_with('=')
		})
}

// A token the provider signed for this client and this login signs the
// person in: the dashboard redeems the code with its own client secret and
// the login's PKCE verifier, records the External Identity and starts a
// session that `/auth/session` accepts.
#[rstest::rstest]
#[tokio::test]
async fn a_token_the_provider_signed_for_this_login_starts_a_session(#[future(awt)] rig: Rig) {
	let login = rig.begin().await;
	assert_eq!(login.params["client_id"], oidc_provider::CLIENT_ID);
	assert_eq!(login.params["code_challenge_method"], "S256");
	assert_eq!(
		login.params["redirect_uri"],
		format!("{ORIGIN}/auth/callback")
	);

	let response = rig
		.finish(
			&login,
			Answer::Token(json!({
				"sub": "flow-user",
				"sid": "provider-session",
				"email": "flow@example.test",
				"email_verified": true,
				"name": "Flow User",
			})),
		)
		.await;
	assert_eq!(response.status(), 303);
	assert_eq!(response.headers()["location"], "/threads");
	let session = cookie(&response, "aidash-session").expect("a session cookie is set");

	// The code was redeemed once, by this client, with this login's verifier.
	let requests = rig.provider.token_requests();
	assert_eq!(requests.len(), 1);
	let form = oidc_provider::form(&requests[0]);
	assert_eq!(form["grant_type"], "authorization_code");
	assert_eq!(form["code"], "fixture-code");
	assert_eq!(form["redirect_uri"], format!("{ORIGIN}/auth/callback"));
	assert_eq!(
		oidc_provider::challenge(&form["code_verifier"]),
		login.params["code_challenge"]
	);
	let credentials = base64::engine::general_purpose::STANDARD.encode(format!(
		"{}:{}",
		oidc_provider::CLIENT_ID,
		oidc_provider::CLIENT_SECRET
	));
	assert!(
		requests[0].headers.get("authorization") == Some(&format!("Basic {credentials}")),
		"the token endpoint received the configured client credentials"
	);

	let (status, body) = rig.session(&session).await;
	assert_eq!(status, 200, "{body}");
	let query = Query::select()
		.columns(["issuer", "subject", "verified_email", "display_name"].map(Alias::new))
		.from(Alias::new("dashboard_identities"))
		.to_string(PostgresQueryBuilder);
	let identity: (String, String, Option<String>, Option<String>) = sqlx::query_as(&query)
		.fetch_one(rig.federation.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(
		identity,
		(
			rig.provider.issuer(),
			"flow-user".into(),
			Some("flow@example.test".into()),
			Some("Flow User".into()),
		)
	);
	let provider_sid: Option<String> =
		sqlx::query_scalar("SELECT provider_sid FROM dashboard_sessions")
			.fetch_one(rig.federation.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(provider_sid.as_deref(), Some("provider-session"));

	// The login is spent: replaying its state is refused before the provider
	// is asked again.
	let replay = rig
		.callback(Some(&login.cookie), &login.params["state"], "fixture-code")
		.await;
	assert_eq!(replay.status(), 401);
	assert_eq!(rig.provider.token_requests().len(), 1);
}

// Every way a token can fail to be this provider's token for this login is
// refused the same way, and none of them leaves an identity or a session.
#[rstest::rstest]
#[case::wrong_issuer(Answer::Token(json!({"sub": "flow-user", "iss": "https://issuer.invalid"})))]
#[case::wrong_audience(Answer::Token(json!({"sub": "flow-user", "aud": "another-client"})))]
#[case::expired(Answer::Token(json!({"sub": "flow-user", "iat": 1_000_000_000, "exp": 1_000_000_600})))]
#[case::another_logins_nonce(Answer::Token(json!({"sub": "flow-user", "nonce": "another-login"})))]
#[case::changed_after_signing(Answer::Forged(json!({"sub": "flow-user"})))]
#[case::provider_refuses_the_code(Answer::Refuse)]
#[tokio::test]
async fn a_token_that_is_not_this_providers_for_this_login_signs_nobody_in(
	#[case] answer: Answer,
	#[future(awt)] rig: Rig,
) {
	let login = rig.begin().await;
	let response = rig.finish(&login, answer).await;
	assert_eq!(response.status(), 401);
	assert_eq!(cookie(&response, "aidash-session"), None);
	assert_eq!(rig.provider.token_requests().len(), 1);
	assert_eq!(rig.count("dashboard_identities").await, 0);
	assert_eq!(rig.count("dashboard_sessions").await, 0);
}

// A login belongs to the browser that began it: another browser, or none,
// cannot finish it, and the provider is never asked to redeem its code.
#[rstest::rstest]
#[tokio::test]
async fn only_the_browser_that_began_a_login_can_finish_it(#[future(awt)] rig: Rig) {
	let login = rig.begin().await;
	rig.provider.answer(
		Answer::Token(json!({"sub": "flow-user"})),
		&login.params["nonce"],
	);
	let name = login.cookie.split('=').next().unwrap();
	let other = format!("{name}=another-browser");
	for cookie in [None, Some(other.as_str())] {
		let response = rig
			.callback(cookie, &login.params["state"], "fixture-code")
			.await;
		assert_eq!(response.status(), 401);
	}
	assert!(rig.provider.token_requests().is_empty());
	assert_eq!(rig.count("dashboard_sessions").await, 0);
}

// While the provider's token endpoint cannot be reached, the callback
// refuses and signs nobody in; it never falls back to trusting the code.
#[rstest::rstest]
#[tokio::test]
async fn an_unreachable_token_endpoint_signs_nobody_in(#[future(awt)] rig: Rig) {
	let login = rig.begin().await;
	rig.provider.worker.reset_handlers();
	rig.provider
		.worker
		.handle(reinhardt_test::msw::rest::post("/token").network_error());
	let response = rig
		.callback(Some(&login.cookie), &login.params["state"], "fixture-code")
		.await;
	assert_eq!(response.status(), 401);
	assert_eq!(rig.count("dashboard_identities").await, 0);
	assert_eq!(rig.count("dashboard_sessions").await, 0);
}

// An issuer whose discovery document is unavailable begins no login and
// keeps no pending login for the browser.
#[rstest::rstest]
#[tokio::test]
async fn an_unavailable_issuer_begins_no_login(#[future(awt)] rig: Rig) {
	let mut federation = rig.federation.clone();
	let down = Provider::start().await;
	down.worker.reset_handlers();
	federation.config.oidc.as_mut().unwrap().issuer = down.issuer();
	let mut app = common::application(federation).await;
	app.api_http = Arc::new(browser_client().base_url(&app.server.url).build());
	let response = app
		.api_http
		.request(Method::GET, &app.url("/auth/login"))
		.send()
		.await
		.unwrap();
	assert!(response.status().is_server_error(), "{}", response.status());
	assert_eq!(rig.count("dashboard_login_transactions").await, 0);
}

#[rstest::rstest]
#[tokio::test]
async fn provider_logout_ends_only_the_named_browser_session(#[future(awt)] rig: Rig) {
	let sign_in = |sid: &'static str| {
		let rig = &rig;
		async move {
			let login = rig.begin().await;
			let response = rig
				.finish(
					&login,
					Answer::Token(json!({"sub": "one-user", "sid": sid})),
				)
				.await;
			assert_eq!(response.status(), 303);
			cookie(&response, "aidash-session").unwrap()
		}
	};
	let first = sign_in("first").await;
	let second = sign_in("second").await;
	assert_eq!(rig.session(&first).await.0, 200);
	assert_eq!(rig.session(&second).await.0, 200);

	let now = chrono::Utc::now().timestamp();
	let token = oidc_provider::sign(&json!({
		"iss": rig.provider.issuer(), "aud": oidc_provider::CLIENT_ID,
		"sid": "first", "jti": Uuid::new_v4(), "iat": now, "exp": now + 300,
		"events": {"http://schemas.openid.net/event/backchannel-logout": {}}
	}));
	let logout = || {
		rig.app
			.api_http
			.request(Method::POST, &rig.app.url("/auth/backchannel-logout"))
			.header("content-type", "application/x-www-form-urlencoded")
			.body(format!("logout_token={token}"))
			.send()
	};
	assert_eq!(logout().await.unwrap().status(), 200);
	assert_eq!(rig.session(&first).await.0, 401);
	assert_eq!(logout().await.unwrap().status(), 400);
	assert_eq!(rig.session(&second).await.0, 200);
}
