//! A sign-in that a build adds (`config.sign_in`) through the routes the
//! community server owns: `GET /auth/config`, `GET /auth/login` and
//! `POST /auth/login` (Issue #1127). The fixture provider does only what a
//! build's provider must, and delegates to the community helpers in
//! `aidash_server::authorization::sign_in`, whose rules these tests assert:
//! the browser binding of a login, its issuer, the origin check and the
//! return path. The exchange and transaction routes belong to the build
//! (the Enterprise GCIP views) and are not reachable from this server, so the
//! exchange tests call the provider the way such a route does; the login it
//! finishes is begun, and the session it starts is used, over HTTP.
use super::*;
use aidash_application::ports::authorization::dashboard::{AccountStatus, Issuers};
use aidash_server::authorization::sign_in::{self, LoginDiscovery, LoginQuery, SignInProvider};
use aidash_server::config::SessionConfig;

const ISSUER: &str = "https://sign-in.fixture.invalid/pool";
const ORIGIN: &str = "https://127.0.0.1:8080";

struct FixtureIssuers;
impl Issuers for FixtureIssuers {
	fn admitted(&self) -> Vec<String> {
		vec![ISSUER.into(), "https://accounts.google.com".into()]
	}
	fn restriction(&self, _: &str) -> Option<String> {
		None
	}
	fn restricted_issuer(&self, _: &str) -> Option<String> {
		None
	}
}
/// The provider's account status: an account is active unless its subject
/// was disabled at the provider.
#[derive(Clone, Default)]
struct Status {
	disabled: Arc<std::sync::Mutex<Vec<String>>>,
	unavailable: Arc<std::sync::atomic::AtomicBool>,
	lookups: Arc<AtomicUsize>,
}
impl Status {
	fn disable(&self, subject: &str) {
		self.disabled.lock().unwrap().push(subject.to_owned());
	}
}
#[async_trait::async_trait]
impl AccountStatus for Status {
	async fn lookup(
		&self,
		_: &str,
		subject: &str,
	) -> aidash_application::Result<aidash_domain::identity::dashboard::AccountState> {
		self.lookups.fetch_add(1, Ordering::SeqCst);
		if self.unavailable.load(Ordering::SeqCst) {
			return Err(aidash_application::Error::IdentityStatusUnavailable);
		}
		Ok(aidash_domain::identity::dashboard::AccountState {
			disabled: self.disabled.lock().unwrap().iter().any(|s| s == subject),
			valid_since: None,
		})
	}
}

struct FixtureSignIn(OidcConfig, Status);
impl FixtureSignIn {
	fn callback(&self) -> String {
		format!("{}/auth/fixture/callback", self.0.public_origin)
	}
}
#[async_trait::async_trait]
impl SignInProvider for FixtureSignIn {
	fn kind(&self) -> &'static str {
		"fixture"
	}
	fn session(&self) -> SessionConfig<'_> {
		(&self.0).into()
	}
	fn issuers(&self) -> Arc<dyn Issuers> {
		Arc::new(FixtureIssuers)
	}
	fn status(&self) -> Arc<dyn AccountStatus> {
		Arc::new(self.1.clone())
	}
	// A signed-in browser signs in again through its own issuer; anyone else
	// is shown the sign-in page.
	async fn login(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &aidash_server::federation::Federation,
		headers: http::HeaderMap,
		query: LoginQuery,
	) -> aidash_server::Result<reinhardt::Response> {
		let destination = sign_in::return_path(query.return_to.as_deref())?;
		match sign_in::session_issuer(outside, f, &headers).await {
			Some(issuer) => {
				sign_in::begin(outside, f, &headers, destination, issuer, self.callback()).await
			}
			None => sign_in::sign_in_page(&[("return_to", destination)]),
		}
	}
	async fn discover(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &aidash_server::federation::Federation,
		headers: http::HeaderMap,
		input: LoginDiscovery,
	) -> aidash_server::Result<reinhardt::Response> {
		sign_in::require_origin(&headers, &self.0.public_origin)?;
		let destination = sign_in::return_path(input.return_to.as_deref())?;
		sign_in::begin(
			outside,
			f,
			&headers,
			destination,
			ISSUER.into(),
			self.callback(),
		)
		.await
	}
	async fn transaction(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &aidash_server::federation::Federation,
		_: http::HeaderMap,
		_: String,
	) -> aidash_server::Result<reinhardt::Response> {
		Err(aidash_server::Error::Unauthorized)
	}
	// As a build's sign-in page does: the fixture's "ID token" is the subject
	// its provider verified for the pending login's issuer.
	async fn exchange(
		&self,
		outside: &mut aidash_application::OutsideTx,
		f: &aidash_server::federation::Federation,
		headers: http::HeaderMap,
		state: String,
		id_token: String,
	) -> aidash_server::Result<reinhardt::Response> {
		sign_in::require_origin(&headers, &self.0.public_origin)?;
		let pending = sign_in::pending(outside, f, &headers, &state, &self.callback()).await?;
		let signed_in = aidash_domain::identity::dashboard::SignIn {
			issuer: pending.issuer,
			subject: id_token,
			auth_time: chrono::Utc::now(),
			verified_email: None,
			display_name: None,
		};
		let existing = sign_in::existing_identity(outside, f, &signed_in).await?;
		let identity = sign_in::admit(outside, f, &signed_in).await?;
		assert!(existing.is_none_or(|id| id == identity.id));
		sign_in::start_session(outside, f, &headers, &state, &identity, signed_in.auth_time).await
	}
}

/// A Deployment whose sign-in a build adds, composed as `bootstrap` does.
struct Build {
	app: common::TestApplication,
	federation: aidash_server::federation::Federation,
	status: Status,
}

async fn build(fixture: &GoogleBrowser) -> Build {
	let mut federation = fixture.federation.clone();
	let session = federation.config.oidc.take().unwrap();
	let status = Status::default();
	federation.config.sign_in = Some(Arc::new(FixtureSignIn(
		OidcConfig {
			public_origin: ORIGIN.into(),
			..session
		},
		status.clone(),
	)));
	federation.store = federation
		.store
		.clone()
		.with_dashboard_policy(federation.config.dashboard_policy());
	let mut app = common::application(federation.clone()).await;
	app.api_http = Arc::new(browser_client().base_url(&app.server.url).build());
	Build {
		app,
		federation,
		status,
	}
}

async fn with_sign_in(fixture: &GoogleBrowser) -> common::TestApplication {
	build(fixture).await.app
}

/// The issuer and return path of the one pending login.
async fn pending(fixture: &GoogleBrowser) -> Vec<(Option<String>, String, String)> {
	sqlx::query_as("SELECT issuer, return_to, callback_uri FROM dashboard_login_transactions")
		.fetch_all(fixture.federation.store.pool.fixture_driver())
		.await
		.unwrap()
}

fn location(response: &reinhardt::test::TestResponse) -> String {
	response.headers()["location"].to_str().unwrap().to_owned()
}

// `GET /auth/login` without a session shows the sign-in page and begins no
// login; with a session it begins a login bound to that browser for the
// session's own issuer, never another.
#[rstest::rstest]
#[tokio::test]
async fn a_build_sign_in_signs_a_browser_in_again_only_through_its_own_issuer(
	#[future(awt)]
	#[from(google_browser)]
	fixture: GoogleBrowser,
) {
	let app = with_sign_in(&fixture).await;
	let response = app
		.api_http
		.request(Method::GET, &app.url("/auth/config"))
		.send()
		.await
		.unwrap();
	assert_eq!(response.status(), 200);
	let config: Value = serde_json::from_slice(response.body()).unwrap();
	assert_eq!(config["provider"], "fixture");

	let anonymous = app
		.api_http
		.request(Method::GET, &app.url("/auth/login?return_to=/threads"))
		.send()
		.await
		.unwrap();
	assert_eq!(anonymous.status(), 303);
	assert_eq!(location(&anonymous), "/sign-in?return_to=%2Fthreads");
	assert!(pending(&fixture).await.is_empty());

	let refused = app
		.api_http
		.request(Method::GET, &app.url("/auth/login?return_to=//elsewhere"))
		.send()
		.await
		.unwrap();
	assert_eq!(refused.status(), 400);

	let again = app
		.api_http
		.request(Method::GET, &app.url("/auth/login?return_to=/threads"))
		.header("cookie", "__Host-aidash-session=fixture-session")
		.send()
		.await
		.unwrap();
	assert_eq!(again.status(), 303);
	assert!(
		location(&again).starts_with("/sign-in?state="),
		"{}",
		location(&again)
	);
	assert!(
		again
			.headers()
			.get_all("set-cookie")
			.iter()
			.any(|value| value.to_str().unwrap().contains("aidash-login=")),
		"the login is bound to the browser"
	);
	assert_eq!(
		pending(&fixture).await,
		vec![(
			Some("https://accounts.google.com".to_owned()),
			"/threads".to_owned(),
			format!("{ORIGIN}/auth/fixture/callback"),
		)]
	);
}

// `POST /auth/login` begins a browser sign-in for the dashboard's own origin.
// A request from another origin leaves no pending login.
#[rstest::rstest]
#[tokio::test]
async fn a_build_sign_in_begins_a_login_only_for_the_dashboards_own_origin(
	#[future(awt)]
	#[from(google_browser)]
	fixture: GoogleBrowser,
) {
	let app = with_sign_in(&fixture).await;
	let discover = |origin: &'static str| {
		let app = &app;
		async move {
			app.api_http
				.request(Method::POST, &app.url("/auth/login"))
				.header("content-type", "application/x-www-form-urlencoded")
				.header("origin", origin)
				.body("email=person%40fixture.test&return_to=%2Fthreads")
				.send()
				.await
				.unwrap()
		}
	};
	let foreign = discover("https://elsewhere.invalid").await;
	assert_eq!(
		foreign.status(),
		403,
		"{}",
		String::from_utf8_lossy(foreign.body())
	);
	assert!(pending(&fixture).await.is_empty());

	let own = discover(ORIGIN).await;
	assert_eq!(own.status(), 303);
	assert!(location(&own).starts_with("/sign-in?state="));
	assert_eq!(
		pending(&fixture).await,
		vec![(
			Some(ISSUER.to_owned()),
			"/threads".to_owned(),
			format!("{ORIGIN}/auth/fixture/callback"),
		)]
	);
}

/// The `name=value` of the cookie whose name ends with `suffix`, if the
/// response sets it to a value.
fn cookie(response: &reinhardt::test::TestResponse, suffix: &str) -> Option<String> {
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

/// A login begun over HTTP, as the build's sign-in page holds it.
struct BuildLogin {
	state: String,
	cookie: String,
}

impl Build {
	async fn begin(&self) -> BuildLogin {
		let response = self
			.app
			.api_http
			.request(Method::POST, &self.app.url("/auth/login"))
			.header("content-type", "application/x-www-form-urlencoded")
			.header("origin", ORIGIN)
			.body("email=person%40fixture.test&return_to=%2Fthreads")
			.send()
			.await
			.unwrap();
		assert_eq!(response.status(), 303);
		let state = location(&response)
			.strip_prefix("/sign-in?state=")
			.expect("the browser is sent to the sign-in page")
			.to_owned();
		BuildLogin {
			state,
			cookie: cookie(&response, "aidash-login").expect("the login is bound to the browser"),
		}
	}

	async fn exchange(
		&self,
		origin: &str,
		cookie: Option<&str>,
		state: &str,
		subject: &str,
	) -> aidash_server::Result<reinhardt::Response> {
		let mut headers = http::HeaderMap::new();
		headers.insert("origin", origin.parse().unwrap());
		if let Some(cookie) = cookie {
			headers.insert("cookie", cookie.parse().unwrap());
		}
		aidash_server::database::test_root(async |outside| {
			self.federation
				.config
				.sign_in
				.as_ref()
				.unwrap()
				.exchange(
					outside,
					&self.federation,
					headers,
					state.into(),
					subject.into(),
				)
				.await
		})
		.await
	}

	async fn session(&self, cookie: &str) -> u16 {
		self.app
			.api_http
			.request(Method::GET, &self.app.url("/auth/session"))
			.header("cookie", cookie)
			.send()
			.await
			.unwrap()
			.status()
			.as_u16()
	}

	/// The identity of `subject` at the fixture issuer, whether it is
	/// disabled, and how many browser sessions it holds.
	async fn identity(&self, subject: &str) -> Option<(Uuid, bool, i64)> {
		sqlx::query_as(
			"SELECT i.id, i.disabled_at IS NOT NULL, \
			 (SELECT count(*) FROM dashboard_sessions s WHERE s.identity_id = i.id) \
			 FROM dashboard_identities i WHERE i.issuer = $1 AND i.subject = $2",
		)
		.bind(ISSUER)
		.bind(subject)
		.fetch_optional(self.federation.store.pool.fixture_driver())
		.await
		.unwrap()
	}
}

/// The `name=value` of the cookie whose name ends with `suffix` in a
/// response the provider returned directly.
fn set_cookie(response: &reinhardt::Response, suffix: &str) -> Option<String> {
	response
		.headers
		.get_all("set-cookie")
		.iter()
		.filter_map(|value| value.to_str().ok())
		.map(|value| value.split(';').next().unwrap().to_owned())
		.find(|pair| {
			pair.split('=')
				.next()
				.is_some_and(|name| name.ends_with(suffix))
		})
}

// A build finishes only the login this browser began, from the dashboard's
// own origin: another origin, another browser, no browser or an unknown login
// is refused and signs nobody in. The login it finishes admits the External
// Identity through the shared authority, starts a session that `/auth/session`
// accepts, clears the login cookie and is spent: replaying it is refused.
#[rstest::rstest]
#[tokio::test]
async fn a_build_finishes_only_the_login_this_browser_began(
	#[future(awt)]
	#[from(google_browser)]
	fixture: GoogleBrowser,
) {
	let b = build(&fixture).await;
	let login = b.begin().await;
	let other = b.begin().await;
	assert_ne!(
		login.cookie, other.cookie,
		"each browser holds its own login"
	);

	for (origin, cookie, state, expected) in [
		(
			"https://elsewhere.invalid",
			Some(&login.cookie),
			&login.state,
			403,
		),
		(ORIGIN, None, &login.state, 401),
		(ORIGIN, Some(&other.cookie), &login.state, 401),
		(ORIGIN, Some(&login.cookie), &"unknown".to_owned(), 401),
		(ORIGIN, Some(&login.cookie), &"s".repeat(257), 401),
	] {
		let refused = b
			.exchange(origin, cookie.map(String::as_str), state, "build-person")
			.await
			.expect_err("the exchange is refused");
		assert_eq!(
			refused.http_response().status.as_u16(),
			expected,
			"{origin} {cookie:?} {state}"
		);
	}
	assert_eq!(b.identity("build-person").await, None, "nobody signed in");

	let finished = b
		.exchange(ORIGIN, Some(&login.cookie), &login.state, "build-person")
		.await
		.unwrap();
	assert_eq!(finished.status.as_u16(), 200);
	let body: Value = serde_json::from_slice(&finished.body).unwrap();
	assert_eq!(body, json!({"return_to": "/threads"}));
	assert_eq!(
		set_cookie(&finished, "aidash-login").as_deref(),
		Some("__Host-aidash-login="),
		"the login cookie is cleared"
	);
	let session = set_cookie(&finished, "aidash-session").expect("a session cookie is set");
	let (_, disabled, sessions) = b
		.identity("build-person")
		.await
		.expect("the External Identity is recorded");
	assert!(!disabled);
	assert_eq!(sessions, 1);
	assert_eq!(b.session(&session).await, 200);

	let replay = b
		.exchange(ORIGIN, Some(&login.cookie), &login.state, "build-person")
		.await
		.expect_err("a spent login is refused");
	assert_eq!(replay.http_response().status.as_u16(), 401);

	// Signed in, the browser signs in again only through its own issuer.
	let again = b
		.app
		.api_http
		.request(Method::GET, &b.app.url("/auth/login?return_to=/threads"))
		.header("cookie", &session)
		.send()
		.await
		.unwrap();
	assert_eq!(again.status(), 303);
	assert!(location(&again).starts_with("/sign-in?state="));
	assert!(
		pending(&fixture)
			.await
			.iter()
			.all(|(issuer, _, _)| issuer.as_deref() == Some(ISSUER))
	);
}

// An account the provider has disabled signs nobody in. An External Identity
// that already exists is disabled, its sessions end, and its next login is
// refused too.
#[rstest::rstest]
#[tokio::test]
async fn an_account_the_build_provider_disabled_signs_nobody_in(
	#[future(awt)]
	#[from(google_browser)]
	fixture: GoogleBrowser,
) {
	let b = build(&fixture).await;
	b.status.disable("never-signed-in");
	let login = b.begin().await;
	let refused = b
		.exchange(ORIGIN, Some(&login.cookie), &login.state, "never-signed-in")
		.await
		.expect_err("a disabled account is refused");
	assert_eq!(refused.http_response().status.as_u16(), 403);
	assert_eq!(b.identity("never-signed-in").await, None);

	let login = b.begin().await;
	let finished = b
		.exchange(ORIGIN, Some(&login.cookie), &login.state, "later-disabled")
		.await
		.unwrap();
	let session = set_cookie(&finished, "aidash-session").unwrap();
	assert_eq!(b.session(&session).await, 200);

	b.status.disable("later-disabled");
	let login = b.begin().await;
	let refused = b
		.exchange(ORIGIN, Some(&login.cookie), &login.state, "later-disabled")
		.await
		.expect_err("a disabled account is refused");
	assert_eq!(refused.http_response().status.as_u16(), 403);
	let (_, disabled, _) = b.identity("later-disabled").await.unwrap();
	assert!(disabled, "the existing identity is disabled");
	assert_ne!(
		b.session(&session).await,
		200,
		"the disabled identity's session ends"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn browser_status_outage_has_a_bounded_grace_period_and_recovers_in_place(
	#[future(awt)]
	#[from(google_browser)]
	fixture: GoogleBrowser,
) {
	let b = build(&fixture).await;
	let login = b.begin().await;
	let subject = "status-check-person";
	let finished = b
		.exchange(ORIGIN, Some(&login.cookie), &login.state, subject)
		.await
		.unwrap();
	assert_eq!(finished.status.as_u16(), 200);
	let session = set_cookie(&finished, "aidash-session").unwrap();
	let (identity, disabled, sessions) = b.identity(subject).await.unwrap();
	assert!(!disabled);
	assert_eq!(sessions, 1);
	let pool = b.federation.store.pool.fixture_driver();
	let age_status = async |minutes: i64| {
		sqlx::query("UPDATE dashboard_identities SET last_valid_at = clock_timestamp() - ($2::bigint * interval '1 minute') WHERE id = $1")
			.bind(identity)
			.bind(minutes)
			.execute(pool)
			.await
			.unwrap();
	};

	b.status.unavailable.store(true, Ordering::SeqCst);
	let baseline = b.status.lookups.load(Ordering::SeqCst);
	assert_eq!(b.session(&session).await, 200);
	assert_eq!(b.status.lookups.load(Ordering::SeqCst), baseline);
	// Within fifteen minutes the last success can stand in for the provider.
	age_status(8).await;
	assert_eq!(b.session(&session).await, 200);
	assert_eq!(b.status.lookups.load(Ordering::SeqCst), baseline + 1);
	age_status(16).await;
	assert_eq!(b.session(&session).await, 503);
	assert_eq!(b.status.lookups.load(Ordering::SeqCst), baseline + 2);
	assert_eq!(b.identity(subject).await, Some((identity, false, 1)));

	b.status.unavailable.store(false, Ordering::SeqCst);
	assert_eq!(b.session(&session).await, 200);
	assert_eq!(b.status.lookups.load(Ordering::SeqCst), baseline + 3);
	assert_eq!(b.session(&session).await, 200);
	assert_eq!(b.status.lookups.load(Ordering::SeqCst), baseline + 3);

	// A positive disablement signal ends the session even within the outage grace period.
	age_status(8).await;
	b.status.disable(subject);
	assert_eq!(b.session(&session).await, 403);
	assert_eq!(b.identity(subject).await, Some((identity, true, 1)));
	assert_eq!(b.session(&session).await, 401);
}
