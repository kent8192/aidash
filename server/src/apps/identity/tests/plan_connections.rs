//! Plan Connections through the production router and PostgreSQL (#159,
//! ADR 0007, ADR 0031). The lifecycle fixtures also exercise the production
//! OpenAI HTTP adapter against a local provider.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use aidash_application::{
	Error, Result,
	plan_connections::{
		Authorization, ExchangeRequest, Issued, RefreshFailure, Repository, Service,
	},
	provider_access::{Context, KeyMaterialReader, MaintenancePurpose, ProviderAccess, Source},
	provider_credentials::Store,
	tenancy::TenancyScope,
};
use aidash_domain::plan_connections::{Failure, PlanModel, SCOPES};
use aidash_domain::provider_credentials::Provider;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use aidash_server::{
	apps::identity::repositories::{
		plan_connections::{NativeRepository, admit, pinned},
		provider_credentials::AdmittedAccess,
	},
	authorization::{Authorization as Policies, policy::PolicyBundle},
	config::OidcConfig,
	federation::Federation,
};
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::FutureExt;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use reinhardt::test::TestResponse;
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
	collections::BTreeMap,
	sync::{Arc, Mutex},
};
use uuid::Uuid;

const ORIGIN: &str = "https://127.0.0.1:8080";
const PLAN: &str = "/api/tenants/alpha/plan-connections/chatgpt";

/// One consent: the challenge and nonce its code is bound to.
struct Consent {
	challenge: String,
	nonce: String,
	client: String,
}
#[derive(Default)]
struct Calls {
	exchange_requests: usize,
	exchanges: usize,
	refreshes: usize,
	spent: Vec<String>,
	revoked: Vec<String>,
}
#[derive(Default)]
struct ExchangeGate {
	entered: tokio::sync::Notify,
	resume: tokio::sync::Notify,
}
#[derive(Clone, Default)]
struct FakeOpenAi {
	delay: Arc<Mutex<Option<Arc<ExchangeGate>>>>,
	codes: Arc<Mutex<BTreeMap<String, Consent>>>,
	/// The nonce each issued ID token carries.
	id_tokens: Arc<Mutex<BTreeMap<String, String>>>,
	calls: Arc<Mutex<Calls>>,
	revoke_unavailable: Arc<std::sync::atomic::AtomicBool>,
}
impl FakeOpenAi {
	/// What OpenAI does after consent: bind a fresh code to the request.
	fn consent(&self, authorization_url: &str) -> (String, String, String) {
		let url = reqwest::Url::parse(authorization_url).unwrap();
		let query: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
		let client = if query["client_id"] == "dynamic_agent_client" {
			format!("oaiapp_{}", Uuid::new_v4().simple())
		} else {
			query["client_id"].clone()
		};
		let code = format!("code-{}", Uuid::new_v4().simple());
		self.codes.lock().unwrap().insert(
			code.clone(),
			Consent {
				challenge: query["code_challenge"].clone(),
				nonce: query["nonce"].clone(),
				client: client.clone(),
			},
		);
		(code, query["state"].clone(), client)
	}
}
fn tokens(n: usize, id_token: Option<String>) -> Issued {
	Issued {
		access_token: format!("plan-access-{n}").into(),
		refresh_token: format!("plan-refresh-{n}").into(),
		id_token: id_token.map(SecretString::from),
		expires_in: 3600,
		scope: Some(SCOPES.into()),
		earliest_refresh_at: None,
	}
}
#[async_trait]
impl Authorization for FakeOpenAi {
	async fn exchange(&self, request: ExchangeRequest<'_>) -> Result<Issued> {
		self.calls.lock().unwrap().exchange_requests += 1;
		let gate = self.delay.lock().unwrap().take();
		if let Some(gate) = gate {
			gate.entered.notify_one();
			gate.resume.notified().await;
		}
		let rejected = || Error::Invalid("Sign in with ChatGPT rejected the authorization".into());
		// Codes are single-use whether or not the exchange succeeds.
		let consent = self
			.codes
			.lock()
			.unwrap()
			.remove(request.code)
			.ok_or_else(rejected)?;
		if URL_SAFE_NO_PAD.encode(Sha256::digest(request.verifier.expose_secret().as_bytes()))
			!= consent.challenge
			|| request.client_id != consent.client
		{
			return Err(rejected());
		}
		let mut calls = self.calls.lock().unwrap();
		calls.exchanges += 1;
		let id_token = format!("id-token-{}", calls.exchanges);
		self.id_tokens
			.lock()
			.unwrap()
			.insert(id_token.clone(), consent.nonce);
		Ok(tokens(calls.exchanges, Some(id_token)))
	}
	async fn verify_id_token(
		&self,
		id_token: &SecretString,
		_: &str,
		nonce: &str,
	) -> Result<String> {
		match self.id_tokens.lock().unwrap().get(id_token.expose_secret()) {
			Some(expected) if expected == nonce => Ok("chatgpt-account-1".into()),
			_ => Err(Error::Invalid("invalid ID token".into())),
		}
	}
	async fn refresh(
		&self,
		_: &str,
		refresh_token: &SecretString,
	) -> std::result::Result<Issued, RefreshFailure> {
		let mut calls = self.calls.lock().unwrap();
		if calls
			.revoked
			.contains(&refresh_token.expose_secret().to_owned())
		{
			return Err(RefreshFailure::Terminal);
		}
		calls.refreshes += 1;
		if calls
			.spent
			.contains(&refresh_token.expose_secret().to_owned())
		{
			return Err(RefreshFailure::Terminal);
		}
		calls.spent.push(refresh_token.expose_secret().to_owned());
		Ok(tokens(100 + calls.refreshes, None))
	}
	async fn revoke(&self, _: &str, refresh_token: &SecretString) -> Result<()> {
		if self
			.revoke_unavailable
			.load(std::sync::atomic::Ordering::SeqCst)
		{
			return Err(Error::upstream(
				aidash_application::upstream::Service::OAuth,
				"revoke token",
				"fixture revocation unavailable",
			));
		}
		self.calls
			.lock()
			.unwrap()
			.revoked
			.push(refresh_token.expose_secret().to_owned());
		Ok(())
	}
	async fn models(&self, access_token: &SecretString) -> Result<Vec<PlanModel>> {
		assert!(access_token.expose_secret().starts_with("plan-access-"));
		Ok(vec![PlanModel {
			slug: "gpt-5.5".into(),
			display_name: "GPT-5.5".into(),
			context_window: 400_000,
			max_context_window: None,
			max_output_tokens: 128_000,
			defaulted: false,
		}])
	}
}

/// A Store that keeps Plan Tokens in memory, so the test can prove they
/// never reach PostgreSQL.
#[derive(Default)]
struct MemoryStore {
	versions: Mutex<BTreeMap<String, Vec<Option<String>>>>,
}
#[async_trait]
impl Store for MemoryStore {
	fn resource(&self, id: Uuid) -> String {
		format!("memory/{id}")
	}
	async fn create(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &str,
		id: Uuid,
	) -> Result<()> {
		self.versions
			.lock()
			.unwrap()
			.insert(self.resource(id), vec![]);
		Ok(())
	}
	async fn create_plan(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &str,
		id: Uuid,
	) -> Result<()> {
		self.versions
			.lock()
			.unwrap()
			.insert(self.plan_resource(id), vec![]);
		Ok(())
	}
	async fn add_version(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &str,
		resource: &str,
		key: &SecretString,
	) -> Result<String> {
		let mut versions = self.versions.lock().unwrap();
		let entry = versions
			.get_mut(resource)
			.ok_or_else(|| Error::NotFound("resource".into()))?;
		entry.push(Some(key.expose_secret().to_owned()));
		Ok(format!("{resource}/versions/{}", entry.len()))
	}
	async fn versions(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &str,
		resource: &str,
	) -> Result<Vec<String>> {
		let versions = self.versions.lock().unwrap();
		let entry = versions
			.get(resource)
			.ok_or_else(|| Error::NotFound("resource".into()))?;
		Ok(entry
			.iter()
			.enumerate()
			.filter(|(_, value)| value.is_some())
			.map(|(n, _)| format!("{resource}/versions/{}", n + 1))
			.collect())
	}
	async fn disable(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &str,
		_: &str,
	) -> Result<()> {
		Ok(())
	}
	async fn destroy(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &str,
		version: &str,
	) -> Result<()> {
		let (resource, n) = version.rsplit_once("/versions/").unwrap();
		let n: usize = n.parse().unwrap();
		if let Some(entry) = self.versions.lock().unwrap().get_mut(resource) {
			entry[n - 1] = None;
		}
		Ok(())
	}
	async fn delete(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &str,
		resource: &str,
	) -> Result<()> {
		self.versions.lock().unwrap().remove(resource);
		Ok(())
	}
}
#[async_trait]
impl KeyMaterialReader for MemoryStore {
	async fn read(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		resource: &str,
		version: &str,
	) -> Result<SecretString> {
		self.read_isolated(tenant, resource, version).await
	}
	async fn read_isolated(&self, _: &str, resource: &str, version: &str) -> Result<SecretString> {
		let (pinned, n) = version.rsplit_once("/versions/").unwrap();
		assert_eq!(pinned, resource);
		let n: usize = n.parse().unwrap();
		self.versions
			.lock()
			.unwrap()
			.get(resource)
			.and_then(|entry| entry.get(n - 1).cloned().flatten())
			.map(SecretString::from)
			.ok_or_else(|| Error::NotFound("version".into()))
	}
}
impl MemoryStore {
	/// Every stored plaintext, to prove which Plan Tokens are kept.
	fn plaintexts(&self) -> Vec<String> {
		self.versions
			.lock()
			.unwrap()
			.values()
			.flatten()
			.flatten()
			.cloned()
			.collect()
	}
}

/// The fake OpenAI and Store the test observes; shared with the runtime.
#[derive(Clone)]
struct Parts {
	openai: FakeOpenAi,
	store: Arc<MemoryStore>,
	deployment_forbids: bool,
	postgres: bool,
	authorization: Option<Arc<dyn Authorization>>,
}
impl Default for Parts {
	fn default() -> Self {
		Self {
			openai: FakeOpenAi::default(),
			store: Arc::default(),
			deployment_forbids: false,
			postgres: true,
			authorization: None,
		}
	}
}
#[rstest::fixture]
fn parts() -> Parts {
	Parts::default()
}
#[rstest::fixture]
fn storeless_parts() -> Parts {
	Parts {
		postgres: false,
		..Parts::default()
	}
}
#[rstest::fixture]
fn disabled_parts() -> Parts {
	Parts {
		deployment_forbids: true,
		..Parts::default()
	}
}

async fn execute(f: &Federation, query: String) {
	sqlx::query(&query)
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
}
async fn insert_identity(f: &Federation, subject: &str, deployment_administrator: bool) -> Uuid {
	let identity = Uuid::new_v4();
	execute(
		f,
		Query::insert()
			.into_table(Alias::new("dashboard_identities"))
			.columns(["id", "issuer", "subject", "last_valid_at"].map(Alias::new))
			.from_subquery(
				Query::select()
					.expr(Expr::val(identity))
					.expr(Expr::val("https://accounts.google.com"))
					.expr(Expr::val(subject))
					.expr(Expr::cust("clock_timestamp()"))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.await;
	if deployment_administrator {
		execute(
			f,
			Query::insert()
				.into_table(Alias::new("dashboard_deployment_administrator_grants"))
				.columns([Alias::new("identity_id")])
				.from_subquery(Query::select().expr(Expr::val(identity)).to_owned())
				.to_string(PostgresQueryBuilder),
		)
		.await;
	}
	identity
}
async fn insert_session(f: &Federation, identity: Uuid, token: &str, csrf: &str) {
	execute(
		f,
		Query::insert()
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
					.expr(Expr::val(common::browser_session_digest(token.as_bytes())))
					.expr(Expr::val(Sha256::digest(csrf.as_bytes()).to_vec()))
					.expr(Expr::cust("clock_timestamp()"))
					.expr(Expr::cust("clock_timestamp()"))
					.expr(Expr::cust("clock_timestamp()+interval '12 hours'"))
					.to_owned(),
			)
			.to_string(PostgresQueryBuilder),
	)
	.await;
}

/// Alice's identity with two dashboard sessions, Bob's with one, and a
/// Secret Store whose Sign in with ChatGPT is the fake OpenAI.
#[rstest::fixture]
fn plan_runtime(
	#[default(Parts::default())] parts: Parts,
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) -> common::RuntimeFuture {
	async move {
		let mut owner = runtime.await;
		let f = &mut owner.federation;
		f.config.oidc = Some(OidcConfig {
			issuer: "https://accounts.google.com".into(),
			client_id: "fixture".into(),
			client_secret: "server-only-fixture".into(),
			public_origin: ORIGIN.into(),
			session_absolute_seconds: 43_200,
			session_idle_seconds: 1_800,
		});
		let alice = insert_identity(f, "plan-connection-alice", true).await;
		insert_session(f, alice, "browser-a", "csrf-a").await;
		insert_session(f, alice, "browser-b", "csrf-b").await;
		let bob = insert_identity(f, "plan-connection-bob", false).await;
		insert_session(f, bob, "browser-c", "csrf-c").await;
		// A Tenant's first policy needs its root record (#304).
		common::tenant_root(f, "alpha").await;
		let policy: PolicyBundle = serde_json::from_value(json!({
			"tenant":"alpha","subjects":{"alice":{"kind":"user"},"carol":{"kind":"user"}},"policies":[]
		}))
		.unwrap();
		Policies {
			pool: f.store.pool.clone(),
		}
		.replace("alpha", 0, policy, "deployment_administrator")
		.await
		.unwrap();
		f.store.plan_connections = parts.postgres.then(|| {
			Arc::new(Service {
				repository: Arc::new(NativeRepository {
					pool: f.store.control_pool.clone(),
					node: f.store.deployment.to_string(),
				}),
				store: parts.store.clone(),
				reader: parts.store.clone(),
				authorization: parts
					.authorization
					.unwrap_or_else(|| Arc::new(parts.openai.clone())),
			})
		});
		f.store.data_protection_floor.forbid_plan_connections = parts.deployment_forbids;
		f.registry = f.registry.clone().with_plan_connections(parts.postgres);
		owner
	}
	.boxed()
	.shared()
}
#[rstest::fixture]
fn plan_application(
	#[default(Parts::default())] _parts: Parts,
	#[from(plan_runtime)]
	#[with(_parts.clone())]
	_runtime: common::RuntimeFuture,
	#[from(common::direct_application)]
	#[with(aidash_server::http::Settings { auth_burst: 10000, ..Default::default() }, aidash_server::sse::Service::new(Default::default()), std::sync::Arc::new(|r| r), _runtime.clone())]
	application: common::ApplicationFuture,
) -> common::ApplicationFuture {
	application
}

struct Fixture {
	f: Federation,
	app: common::TestApplication,
	openai: FakeOpenAi,
	store: Arc<MemoryStore>,
	url: String,
	schema: String,
}
impl Fixture {
	fn new(application: common::ApplicationFixture, parts: Parts) -> Self {
		let (f, url, schema) = application.runtime.parts();
		Self {
			f,
			app: application.application,
			openai: parts.openai,
			store: parts.store,
			url,
			schema,
		}
	}
	async fn cleanup(self) {
		common::cleanup(self.f, &self.url, &self.schema).await;
	}
}

fn csrf(session: &str) -> &'static str {
	match session {
		"browser-a" => "csrf-a",
		"browser-b" => "csrf-b",
		_ => "csrf-c",
	}
}
async fn send(
	fixture: &Fixture,
	session: &str,
	context: &str,
	method: &str,
	path: &str,
	body: Value,
) -> TestResponse {
	send_to(&fixture.app, session, context, method, path, body).await
}
/// [`send`] as a `POST` from a task of its own, as a server handles each
/// connection. A task has one `OutsideTx` root, so requests that are open at the
/// same time cannot share one.
fn post_elsewhere(
	fixture: &Fixture,
	session: &'static str,
	context: &str,
	path: &str,
	body: Value,
) -> tokio::task::JoinHandle<TestResponse> {
	let (app, context, path) = (fixture.app.clone(), context.to_owned(), path.to_owned());
	tokio::spawn(async move { send_to(&app, session, &context, "POST", &path, body).await })
}
async fn send_to(
	app: &common::TestApplication,
	session: &str,
	context: &str,
	method: &str,
	path: &str,
	body: Value,
) -> TestResponse {
	let cookie = format!("__Host-aidash-session={session}");
	let body = if body.is_null() {
		Vec::new()
	} else {
		body.to_string().into_bytes()
	};
	common::http_response(
		app,
		method,
		path,
		&[
			("content-type", "application/json"),
			("cookie", &cookie),
			("origin", ORIGIN),
			("x-aidash-csrf", csrf(session)),
			("x-aidash-context", context),
		],
		&body,
	)
	.await
}
fn json_body(response: &TestResponse) -> Value {
	serde_json::from_slice(response.body()).unwrap_or(Value::Null)
}
/// Maps the session's identity to `subject` through the normal registration
/// and Deployment Administrator approval, and returns its dashboard context.
async fn map(fixture: &Fixture, session: &str, subject: &str) -> (u16, String) {
	let registration = common::http_response(
		&fixture.app,
		"POST",
		"/auth/registration",
		&[
			("cookie", &format!("__Host-aidash-session={session}")),
			("origin", ORIGIN),
			("x-aidash-csrf", csrf(session)),
		],
		&[],
	)
	.await;
	let registration = json_body(&registration);
	let (status, mapping) = common::request(
		&fixture.app,
		&common::administrator_token(&fixture.f.store.pool).await,
		"POST",
		&format!(
			"/api/dashboard/registrations/{}/approve",
			registration["id"].as_str().unwrap()
		),
		json!({"tenant":"alpha","subject":subject}),
	)
	.await;
	let context = mapping["id"]
		.as_str()
		.map(|id| format!("mapping:alpha:{id}"))
		.unwrap_or_default();
	(status, context)
}
struct Attempt {
	id: String,
	callback: String,
}

async fn start(fixture: &Fixture, session: &str, context: &str) -> Attempt {
	let response = send(
		fixture,
		session,
		context,
		"POST",
		&format!("{PLAN}/authorizations"),
		json!({}),
	)
	.await;
	let started = json_body(&response);
	assert_eq!(response.status(), 200, "{started}");
	assert_eq!(response.headers()["cache-control"], "no-store");
	let redirect = started["redirect_uri"].as_str().unwrap();
	let parsed = reqwest::Url::parse(redirect).unwrap();
	assert_eq!(parsed.scheme(), "http");
	assert_eq!(parsed.host_str(), Some("127.0.0.1"));
	assert_eq!(parsed.path(), "/auth/callback");
	assert!(parsed.port().is_some());
	if started["listening"] == false {
		assert_eq!(parsed.port(), Some(1457));
	}
	let url = started["authorization_url"].as_str().unwrap();
	let query: BTreeMap<_, _> = reqwest::Url::parse(url)
		.unwrap()
		.query_pairs()
		.into_owned()
		.collect();
	assert!(query["ext_agent_host_id"].starts_with("urn:uuid:"));
	assert_eq!(query["redirect_uri"], started["redirect_uri"]);
	let (code, state, client) = fixture.openai.consent(url);
	Attempt {
		id: started["attempt_id"].as_str().unwrap().to_owned(),
		callback: format!("{redirect}?code={code}&state={state}&client_id={client}"),
	}
}
async fn consent(fixture: &Fixture, session: &str, context: &str) -> String {
	start(fixture, session, context).await.callback
}
async fn receive(
	fixture: &Fixture,
	session: &str,
	context: &str,
	attempt: &Attempt,
	receipt: Option<&str>,
) -> TestResponse {
	send(
		fixture,
		session,
		context,
		"POST",
		&format!("{PLAN}/authorizations/received"),
		json!({"attempt_id":attempt.id, "receipt":receipt}),
	)
	.await
}
async fn visit_callback(attempt: &Attempt) -> String {
	let response = reqwest::Client::builder()
		.no_proxy()
		.build()
		.unwrap()
		.get(&attempt.callback)
		.send()
		.await
		.unwrap();
	assert_eq!(response.status(), 200);
	assert_eq!(response.headers()["cache-control"], "no-store");
	let page = response.text().await.unwrap();
	assert!(!page.contains("code-"));
	assert!(page.contains(&format!(r#","{ORIGIN}");"#)));
	let message = page
		.split_once("postMessage(")
		.unwrap()
		.1
		.split_once("},")
		.unwrap()
		.0;
	let message: Value = serde_json::from_str(&format!("{message}}}")).unwrap();
	assert_eq!(message["attempt_id"], attempt.id);
	assert_eq!(message["type"], "aidash.plan");
	message["receipt"].as_str().unwrap().to_owned()
}
async fn assert_closed(callback: &str) {
	let uri = reqwest::Url::parse(callback).unwrap();
	tokio::time::timeout(std::time::Duration::from_secs(10), async {
		while tokio::net::TcpStream::connect(("127.0.0.1", uri.port().unwrap()))
			.await
			.is_ok()
		{
			tokio::time::sleep(std::time::Duration::from_millis(25)).await;
		}
	})
	.await
	.expect("the retired listener was still accepting callbacks");
}
async fn complete(fixture: &Fixture, session: &str, context: &str, callback: &str) -> TestResponse {
	send(
		fixture,
		session,
		context,
		"POST",
		&format!("{PLAN}/authorizations/complete"),
		json!({"callback_url": callback}),
	)
	.await
}
async fn connect(fixture: &Fixture, session: &str, context: &str) -> Value {
	let callback = consent(fixture, session, context).await;
	let response = complete(fixture, session, context, &callback).await;
	let completed = json_body(&response);
	assert_eq!(response.status(), 200, "{completed}");
	completed
}
async fn table_text(f: &Federation, table: &str) -> String {
	let query = Query::select()
		.expr_as(
			Expr::cust("coalesce(string_agg(t::text, ''), '')"),
			Alias::new("dump"),
		)
		.from_as(Alias::new(table), Alias::new("t"))
		.to_string(PostgresQueryBuilder);
	sqlx::query_scalar(&query)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap()
}

#[rstest::rstest]
#[tokio::test]
async fn loopback_requires_both_the_callback_receipt_and_the_starting_session(
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(plan_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	let fixture = Fixture::new(application, parts);
	let (_, context) = map(&fixture, "browser-a", "alice").await;
	let attempt = start(&fixture, "browser-a", &context).await;
	// Browser B follows the shared consent link. Only B sees this response.
	let proof = visit_callback(&attempt).await;
	assert_closed(&attempt.callback).await;
	for candidate in [None, Some(attempt.id.as_str()), Some("invalid")] {
		let poll = receive(&fixture, "browser-a", &context, &attempt, candidate).await;
		assert_eq!(poll.status(), 200);
		assert_eq!(json_body(&poll), json!({"completed": null}));
	}
	assert_eq!(
		receive(&fixture, "browser-b", &context, &attempt, Some(&proof))
			.await
			.status(),
		409
	);
	assert_eq!(fixture.openai.calls.lock().unwrap().exchange_requests, 0);
	assert!(fixture.store.plaintexts().is_empty());
	assert_eq!(table_text(&fixture.f, "plan_connections").await, "");

	// A new attempt in the original browser can redeem its own receipt once.
	let own = start(&fixture, "browser-a", &context).await;
	assert_ne!(attempt.id, own.id);
	let receipt = visit_callback(&own).await;
	assert_ne!(receipt, proof);
	let stale = receive(&fixture, "browser-a", &context, &attempt, Some(&proof)).await;
	assert_eq!(stale.status(), 409);
	let wrong = receive(&fixture, "browser-a", &context, &own, Some(&proof)).await;
	assert_eq!(json_body(&wrong), json!({"completed": null}));
	let malformed = complete(&fixture, "browser-a", &context, "invalid").await;
	assert_eq!(malformed.status(), 400);
	let result = receive(&fixture, "browser-a", &context, &own, Some(&receipt)).await;
	assert_eq!(result.status(), 200);
	assert_eq!(json_body(&result)["completed"]["outcome"], "connected");
	assert_eq!(fixture.store.plaintexts().len(), 1);
	assert_eq!(
		receive(&fixture, "browser-a", &context, &own, Some(&receipt))
			.await
			.status(),
		409
	);
	assert_eq!(
		complete(&fixture, "browser-a", &context, &own.callback)
			.await
			.status(),
		409
	);
	assert_eq!(fixture.openai.calls.lock().unwrap().exchange_requests, 1);
	fixture.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn loopback_survives_an_earlier_exchange_completing_after_replacement(
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(plan_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	let fixture = Fixture::new(application, parts);
	let (_, context) = map(&fixture, "browser-a", "alice").await;
	// Both reconnects must use the same issued client.
	connect(&fixture, "browser-a", &context).await;
	let first = start(&fixture, "browser-a", &context).await;
	let gate = Arc::new(ExchangeGate::default());
	*fixture.openai.delay.lock().unwrap() = Some(gate.clone());
	let (earlier, next) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
		let earlier = post_elsewhere(
			&fixture,
			"browser-a",
			&context,
			&format!("{PLAN}/authorizations/complete"),
			json!({"callback_url": first.callback}),
		);
		gate.entered.notified().await;
		let next = start(&fixture, "browser-a", &context).await;
		gate.resume.notify_one();
		(earlier.await.unwrap(), next)
	})
	.await
	.unwrap();
	assert_eq!(earlier.status(), 200);
	let wrong = send(
		&fixture,
		"browser-a",
		&context,
		"POST",
		&format!("{PLAN}/authorizations/complete"),
		json!({"callback_url": next.callback, "attempt_id":first.id}),
	)
	.await;
	assert_eq!(wrong.status(), 400);
	let proof = visit_callback(&next).await;
	assert_eq!(
		receive(&fixture, "browser-a", &context, &first, Some(&proof))
			.await
			.status(),
		409
	);
	let response = receive(&fixture, "browser-a", &context, &next, Some(&proof)).await;
	assert_eq!(response.status(), 200, "{}", json_body(&response));
	assert_eq!(fixture.openai.calls.lock().unwrap().exchange_requests, 3);
	fixture.cleanup().await;
}

#[rstest::rstest]
#[case::paste_first(false)]
#[case::receipt_first(true)]
#[tokio::test]
async fn loopback_competing_completion_returns_conflict_without_a_second_exchange(
	#[case] redeem_first: bool,
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(plan_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	let fixture = Fixture::new(application, parts);
	let (_, context) = map(&fixture, "browser-a", "alice").await;
	let attempt = start(&fixture, "browser-a", &context).await;
	let proof = visit_callback(&attempt).await;
	let gate = Arc::new(ExchangeGate::default());
	*fixture.openai.delay.lock().unwrap() = Some(gate.clone());
	let submit = |redeem: bool| {
		let (action, body) = if redeem {
			(
				"received",
				json!({"attempt_id": attempt.id, "receipt": proof}),
			)
		} else {
			("complete", json!({"callback_url": attempt.callback}))
		};
		post_elsewhere(
			&fixture,
			"browser-a",
			&context,
			&format!("{PLAN}/authorizations/{action}"),
			body,
		)
	};
	let (winner, loser) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
		let winner = submit(redeem_first);
		gate.entered.notified().await;
		let loser = submit(!redeem_first).await.unwrap();
		gate.resume.notify_one();
		(winner.await.unwrap(), loser)
	})
	.await
	.unwrap();
	assert_eq!(winner.status(), 200);
	assert_eq!(loser.status(), 409);
	assert_eq!(fixture.openai.calls.lock().unwrap().exchange_requests, 1);
	assert_eq!(fixture.store.plaintexts().len(), 1);
	let status = send(&fixture, "browser-a", &context, "GET", PLAN, Value::Null).await;
	assert_eq!(json_body(&status)["connection"]["state"], "active");
	fixture.cleanup().await;
}

/// A disconnect ends every pending attempt, whether it would reconnect or
/// connect for the first time, so a callback that arrives afterwards
/// connects nothing.
#[rstest::rstest]
#[tokio::test]
async fn a_disconnect_ends_the_pending_attempts_of_its_owner(
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(plan_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	let fixture = Fixture::new(application, parts);
	let (status, context) = map(&fixture, "browser-a", "alice").await;
	assert_eq!(status, 200);
	// A first-time attempt is pending when the owner disconnects; there is
	// nothing to disconnect yet, but the attempt still ends.
	let first = consent(&fixture, "browser-a", &context).await;
	let other = consent(&fixture, "browser-b", &context).await;
	let none = send(
		&fixture,
		"browser-a",
		&context,
		"DELETE",
		PLAN,
		json!({"expected_revision": 1}),
	)
	.await;
	assert_eq!(none.status(), 404);
	assert_closed(&first).await;
	assert_closed(&other).await;
	assert_eq!(
		complete(&fixture, "browser-a", &context, &first)
			.await
			.status(),
		409
	);
	// A reconnect attempt is pending when the owner disconnects.
	let connected = connect(&fixture, "browser-a", &context).await;
	let late = consent(&fixture, "browser-a", &context).await;
	let second = start(&fixture, "browser-b", &context).await;
	let stale = send(
		&fixture,
		"browser-a",
		&context,
		"DELETE",
		PLAN,
		json!({"expected_revision": -1}),
	)
	.await;
	assert_eq!(stale.status(), 409);
	let proof = visit_callback(&second).await;
	let disconnected = send(
		&fixture,
		"browser-a",
		&context,
		"DELETE",
		PLAN,
		json!({"expected_revision": connected["connection"]["revision"]}),
	)
	.await;
	assert_eq!(disconnected.status(), 200);
	assert_closed(&late).await;
	assert_eq!(
		receive(&fixture, "browser-b", &context, &second, Some(&proof))
			.await
			.status(),
		409
	);
	assert_eq!(
		complete(&fixture, "browser-a", &context, &late)
			.await
			.status(),
		409
	);
	let status = send(&fixture, "browser-a", &context, "GET", PLAN, Value::Null).await;
	assert_eq!(json_body(&status)["connection"], Value::Null);
	fixture.cleanup().await;
}

/// A different HTTP replica shares PostgreSQL but cannot see this process's sockets.
#[tokio::test]
async fn loopback_disconnect_in_another_process_retires_the_listeners() {
	const CHILD_DB: &str = "AIDASH_TEST_PLAN_DISCONNECT_DB";
	const CHILD_DONE_MARKER: &str = "AIDASH_PLAN_DISCONNECT_CHILD_COMPLETED";
	if let Ok(url) = std::env::var(CHILD_DB) {
		let pool = sqlx::PgPool::connect(&url).await.unwrap();
		let store = Arc::new(MemoryStore::default());
		let service = Service {
			repository: Arc::new(NativeRepository {
				pool: pool.clone().into(),
				node: "aidash://execution-test".into(),
			}),
			store: store.clone(),
			reader: store,
			authorization: Arc::new(FakeOpenAi::default()),
		};
		let owner = aidash_application::plan_connections::Owner {
			tenant: "alpha".into(),
			subject: "alice".into(),
		};
		assert!(matches!(
			test_root(async |outside| service.disconnect(outside, &owner, 1, "fixture").await)
				.await,
			Err(Error::NotFound(_))
		));
		pool.close().await;
		println!("{CHILD_DONE_MARKER}");
		return;
	}

	let parts = Parts::default();
	let application = plan_application::partial_1(parts.clone()).await;
	let fixture = Fixture::new(application.clone(), parts);
	let (_, context) = map(&fixture, "browser-a", "alice").await;
	let idle = start(&fixture, "browser-a", &context).await;
	let late = start(&fixture, "browser-b", &context).await;
	let rows = table_text(&fixture.f, "plan_authorizations").await;
	for attempt in [&idle, &late] {
		assert!(rows.contains(&attempt.id));
		let port = reqwest::Url::parse(&attempt.callback)
			.unwrap()
			.port()
			.unwrap();
		drop(
			tokio::net::TcpStream::connect(("127.0.0.1", port))
				.await
				.unwrap(),
		);
	}
	let test_name = std::thread::current()
		.name()
		.expect("libtest names its test thread")
		.to_owned();
	assert!(
		test_name.ends_with("loopback_disconnect_in_another_process_retires_the_listeners"),
		"unexpected libtest thread name: {test_name}"
	);
	let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
	child
		.args(["--exact", &test_name, "--nocapture"])
		.env(CHILD_DB, &fixture.url)
		.kill_on_drop(true);
	let output = tokio::time::timeout(std::time::Duration::from_secs(30), child.output())
		.await
		.unwrap()
		.unwrap();
	let stdout = String::from_utf8_lossy(&output.stdout);
	let stderr = String::from_utf8_lossy(&output.stderr);
	assert!(
		output.status.success()
			&& stdout.contains("1 passed; 0 failed; 0 ignored")
			&& stdout.contains(CHILD_DONE_MARKER),
		"child disconnect process did not execute its test case:\n{stdout}\n{stderr}"
	);
	assert_eq!(table_text(&fixture.f, "plan_authorizations").await, "");

	// Race a callback against propagation, without polling either attempt.
	let response = reqwest::Client::builder()
		.no_proxy()
		.timeout(std::time::Duration::from_secs(10))
		.build()
		.unwrap()
		.get(&late.callback)
		.send()
		.await;
	match response {
		Ok(response) => {
			assert_eq!(response.status(), 410);
			assert!(!response.text().await.unwrap().contains("postMessage"));
		}
		Err(error) => assert!(!error.is_timeout(), "listener hung after disconnect"),
	}
	assert_closed(&idle.callback).await;
	assert_closed(&late.callback).await;
	assert_eq!(fixture.openai.calls.lock().unwrap().exchange_requests, 0);
	fixture.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn owners_connect_by_pasting_the_callback_and_plan_tokens_stay_in_the_store(
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(plan_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	let fixture = Fixture::new(application, parts);
	let (status, context) = map(&fixture, "browser-a", "alice").await;
	assert_eq!(status, 200);
	let before = json_body(&send(&fixture, "browser-a", &context, "GET", PLAN, Value::Null).await);
	assert_eq!(before, json!({"enabled": true, "connection": null}));

	let completed = connect(&fixture, "browser-a", &context).await;
	assert_eq!(completed["outcome"], "connected");
	let connection = &completed["connection"];
	assert_eq!(connection["state"], "active");
	assert_eq!(connection["subject"], "alice");
	// Only the access and refresh tokens are stored; the ID token is discarded.
	let stored = fixture.store.plaintexts();
	assert_eq!(stored.len(), 1);
	assert!(stored[0].contains("plan-access-1") && !stored[0].contains("id-token"));
	// Neither Plan Tokens nor the issued client reach a response or PostgreSQL.
	let status = send(&fixture, "browser-a", &context, "GET", PLAN, Value::Null).await;
	assert_eq!(status.headers()["cache-control"], "no-store");
	let text = String::from_utf8_lossy(status.body()).to_string();
	assert!(
		!text.contains("plan-access") && !text.contains("oaiapp_"),
		"{text}"
	);
	for table in ["plan_connections", "plan_authorizations", "events"] {
		let dump = table_text(&fixture.f, table).await;
		assert!(
			!dump.contains("plan-access") && !dump.contains("plan-refresh"),
			"{table}"
		);
	}

	// The owner's model list is read with their own connection.
	let models = send(
		&fixture,
		"browser-a",
		&context,
		"GET",
		&format!("{PLAN}/models"),
		Value::Null,
	)
	.await;
	assert_eq!(models.status(), 200);
	assert_eq!(models.headers()["cache-control"], "no-store");
	assert_eq!(json_body(&models)["models"][0]["slug"], "gpt-5.5");

	// Reconnecting keeps the connection and its issued client.
	let reconnected = connect(&fixture, "browser-a", &context).await;
	assert_eq!(reconnected["outcome"], "reconnected");
	assert_eq!(reconnected["connection"]["id"], connection["id"]);

	// Disconnecting revokes the grant at OpenAI and deletes every copy.
	let revision = reconnected["connection"]["revision"].clone();
	let disconnected = send(
		&fixture,
		"browser-a",
		&context,
		"DELETE",
		PLAN,
		json!({"expected_revision": revision}),
	)
	.await;
	assert_eq!(disconnected.status(), 200);
	assert_eq!(disconnected.headers()["cache-control"], "no-store");
	assert_eq!(json_body(&disconnected), json!({"revoked": true}));
	assert!(fixture.store.plaintexts().is_empty());
	assert!(
		fixture
			.openai
			.calls
			.lock()
			.unwrap()
			.revoked
			.contains(&"plan-refresh-2".to_owned())
	);
	let after = json_body(&send(&fixture, "browser-a", &context, "GET", PLAN, Value::Null).await);
	assert_eq!(after["connection"], Value::Null);
	fixture.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn callbacks_complete_only_in_the_starting_session_and_only_once(
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(plan_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	let fixture = Fixture::new(application, parts);
	let (_, context) = map(&fixture, "browser-a", "alice").await;
	let callback = consent(&fixture, "browser-a", &context).await;
	// Another session of the same person cannot complete it, and the
	// attempt is consumed.
	let other = complete(&fixture, "browser-b", &context, &callback).await;
	assert_eq!(other.status(), 409);
	let replay = complete(&fixture, "browser-a", &context, &callback).await;
	assert_eq!(replay.status(), 409);
	assert_eq!(fixture.openai.calls.lock().unwrap().exchanges, 0);

	// A URL for another redirect target is refused before any exchange.
	let callback = consent(&fixture, "browser-a", &context).await;
	let mut moved = reqwest::Url::parse(&callback).unwrap();
	let port = moved.port().unwrap();
	moved
		.set_port(Some(if port == 1458 { 1457 } else { 1458 }))
		.unwrap();
	let refused = complete(&fixture, "browser-a", &context, moved.as_str()).await;
	assert_eq!(refused.status(), 400);
	assert_eq!(fixture.openai.calls.lock().unwrap().exchanges, 0);

	// A declined consent stores nothing.
	let callback = consent(&fixture, "browser-a", &context).await;
	let mut denial = reqwest::Url::parse(&callback).unwrap();
	let state = denial
		.query_pairs()
		.find(|(name, _)| name == "state")
		.unwrap()
		.1
		.into_owned();
	denial
		.query_pairs_mut()
		.clear()
		.append_pair("error", "access_denied")
		.append_pair("state", &state);
	let declined = complete(&fixture, "browser-a", &context, denial.as_str()).await;
	assert_eq!(declined.status(), 200);
	assert_eq!(json_body(&declined)["outcome"], "denied");
	assert!(fixture.store.plaintexts().is_empty());
	fixture.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn only_the_owners_own_session_reaches_plan_connections(
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(plan_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	let fixture = Fixture::new(application, parts);
	let (_, context) = map(&fixture, "browser-a", "alice").await;
	// The Deployment Administrator context holds no Plan Connection.
	let deployment_administrator = send(
		&fixture,
		"browser-a",
		"deployment_administrator",
		"GET",
		PLAN,
		Value::Null,
	)
	.await;
	assert_eq!(deployment_administrator.status(), 403);
	// A bearer caller has no dashboard or desktop session.
	let (status, _) = common::request(
		&fixture.app,
		&common::administrator_token(&fixture.f.store.pool).await,
		"POST",
		&format!("{PLAN}/authorizations"),
		json!({}),
	)
	.await;
	assert_eq!(status, 403);
	// Another Tenant's path is never the owner's.
	let other = send(
		&fixture,
		"browser-a",
		&context,
		"GET",
		"/api/tenants/beta/plan-connections/chatgpt",
		Value::Null,
	)
	.await;
	assert_eq!(other.status(), 403);
	// OpenRouter is served by Provider Credentials, never a Plan Connection.
	let openrouter = send(
		&fixture,
		"browser-a",
		&context,
		"GET",
		"/api/tenants/alpha/plan-connections/openrouter",
		Value::Null,
	)
	.await;
	assert_eq!(openrouter.status(), 404);
	fixture.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn turning_plan_connections_off_keeps_status_and_disconnect(
	#[from(disabled_parts)] parts: Parts,
	#[future(awt)]
	#[from(plan_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	let fixture = Fixture::new(application, parts);
	let (_, context) = map(&fixture, "browser-a", "alice").await;
	// A connection made while the capability was on.
	let service = fixture.f.store.plan_connections.clone().unwrap();
	let owner = aidash_application::plan_connections::Owner {
		tenant: "alpha".into(),
		subject: "alice".into(),
	};
	let request = aidash_application::plan_connections::begin(
		"urn:uuid:00000000-0000-4000-8000-000000000000",
		1457,
		None,
	)
	.unwrap();
	let (code, state, client) = fixture.openai.consent(&request.url);
	aidash_server::database::test_root(async |outside| {
		service
			.complete(
				outside,
				&owner,
				identity_of(&fixture.f, "plan-connection-alice").await,
				aidash_application::plan_connections::Pending {
					state: request.state.expose_secret(),
					verifier: &request.verifier,
					nonce: request.nonce.expose_secret(),
					redirect_uri: &request.redirect_uri,
					saved_client: None,
				},
				&aidash_domain::plan_connections::Callback {
					state,
					result: aidash_domain::plan_connections::CallbackResult::Code {
						code,
						client_id: Some(client),
					},
				},
				"fixture",
			)
			.await
	})
	.await
	.unwrap();
	let status = json_body(&send(&fixture, "browser-a", &context, "GET", PLAN, Value::Null).await);
	assert_eq!(status["enabled"], false);
	assert_eq!(status["unavailable"], "forbidden_by_deployment");
	assert_eq!(status["connection"]["state"], "active");
	for (method, path) in [
		("POST", format!("{PLAN}/authorizations")),
		("GET", format!("{PLAN}/models")),
	] {
		let response = send(&fixture, "browser-a", &context, method, &path, json!({})).await;
		assert_eq!(response.status(), 409, "{method} {path}");
		assert_eq!(json_body(&response)["code"], "forbidden_by_deployment");
	}
	// Owners can still end their grant here.
	let disconnected = send(
		&fixture,
		"browser-a",
		&context,
		"DELETE",
		PLAN,
		json!({"expected_revision": status["connection"]["revision"]}),
	)
	.await;
	assert_eq!(disconnected.status(), 200);
	assert_eq!(json_body(&disconnected), json!({"revoked": true}));
	assert!(fixture.store.plaintexts().is_empty());
	fixture.cleanup().await;
}

#[rstest::rstest]
#[tokio::test]
async fn disabling_the_owners_mapping_retires_the_connection(
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(plan_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	let fixture = Fixture::new(application, parts);
	let (_, context) = map(&fixture, "browser-a", "alice").await;
	connect(&fixture, "browser-a", &context).await;
	// A second person cannot be mapped to a subject that holds a Plan
	// Connection.
	let (status, _) = map(&fixture, "browser-c", "alice").await;
	assert_eq!(status, 409);
	let mapping = context.strip_prefix("mapping:alpha:").unwrap();
	let (status, _) = common::request(
		&fixture.app,
		&common::administrator_token(&fixture.f.store.pool).await,
		"POST",
		&format!("/api/dashboard/mappings/{mapping}/disable"),
		json!({"expected_revision": 1}),
	)
	.await;
	assert_eq!(status, 204);
	// The grant is revoked at OpenAI and Aidash's copy is gone.
	assert!(
		fixture
			.openai
			.calls
			.lock()
			.unwrap()
			.revoked
			.contains(&"plan-refresh-1".to_owned())
	);
	assert!(fixture.store.plaintexts().is_empty());
	assert_eq!(table_text(&fixture.f, "plan_connections").await, "");
	// Now another person may be mapped to the subject.
	let (status, _) = map(&fixture, "browser-c", "alice").await;
	assert_eq!(status, 200);
	fixture.cleanup().await;
}

/// A connection no enabled Mapping reaches, such as one whose retirement
/// failed, is retired before the subject is mapped again.
#[rstest::rstest]
#[tokio::test]
async fn approvals_retire_a_connection_left_without_a_mapping(
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(plan_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	let fixture = Fixture::new(application, parts);
	let (_, context) = map(&fixture, "browser-a", "alice").await;
	connect(&fixture, "browser-a", &context).await;
	let mapping = context.strip_prefix("mapping:alpha:").unwrap();
	// Disable the Mapping behind the service's back, as a failed retirement
	// would leave it.
	execute(
		&fixture.f,
		Query::update()
			.table(Alias::new("dashboard_mappings"))
			.value(Alias::new("enabled"), Expr::value(false))
			.and_where(
				Expr::col(Alias::new("id")).eq(Expr::value(Uuid::parse_str(mapping).unwrap())),
			)
			.to_string(PostgresQueryBuilder),
	)
	.await;
	assert!(
		table_text(&fixture.f, "plan_connections")
			.await
			.contains("alice")
	);
	let owner = aidash_application::plan_connections::Owner {
		tenant: "alpha".into(),
		subject: "alice".into(),
	};
	assert_eq!(
		aidash_server::database::test_root(async |outside| fixture
			.f
			.store
			.plan_connections
			.as_ref()
			.unwrap()
			.status(outside, &owner)
			.await)
		.await
		.unwrap()
		.unwrap()
		.state,
		aidash_domain::plan_connections::State::Ineligible
	);
	let (status, _) = map(&fixture, "browser-c", "alice").await;
	assert_eq!(status, 200);
	assert_eq!(table_text(&fixture.f, "plan_connections").await, "");
	assert!(fixture.store.plaintexts().is_empty());
	fixture.cleanup().await;
}

/// A refused restore, here of a Tenant that is not deleted, by a member who
/// may not restore it, never reaches OpenAI: the Tenant's live Plan
/// Connections survive it (ADR 0060).
#[rstest::rstest]
#[tokio::test]
async fn a_refused_restore_keeps_an_active_tenants_connections(
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(plan_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	// Arrange
	let fixture = Fixture::new(application, parts);
	let (_, context) = map(&fixture, "browser-a", "alice").await;
	connect(&fixture, "browser-a", &context).await;
	// Act
	let response = send(
		&fixture,
		"browser-a",
		&context,
		"POST",
		"/api/tenants/alpha/restore",
		Value::Null,
	)
	.await;
	// Assert
	assert_ne!(response.status(), 200, "{}", json_body(&response));
	assert!(fixture.openai.calls.lock().unwrap().revoked.is_empty());
	assert!(
		table_text(&fixture.f, "plan_connections")
			.await
			.contains("alice")
	);
	fixture.cleanup().await;
}

/// The identity whose External Identity subject is `subject`.
async fn identity_of(f: &Federation, subject: &str) -> Uuid {
	let query = Query::select()
		.column(Alias::new("id"))
		.from(Alias::new("dashboard_identities"))
		.and_where(Expr::col(Alias::new("subject")).eq(subject))
		.to_string(PostgresQueryBuilder);
	sqlx::query_scalar(&query)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap()
}

/// Sets or clears the Identity Disablement of the identity whose External
/// Identity subject is `subject`.
async fn set_disabled(f: &Federation, subject: &str, disabled: bool) {
	let value = if disabled {
		"clock_timestamp()"
	} else {
		"NULL"
	};
	execute(
		f,
		format!(
			"UPDATE dashboard_identities SET disabled_at = {value} WHERE subject = '{subject}'"
		),
	)
	.await;
}

/// Materialize the Run before its first provider send, as production admission does.
async fn materialize_plan_run(f: &Federation, run: Uuid) {
	let scope = TenancyScope::tenant("alpha").unwrap();
	let thread = f
		.store
		.create_thread(&scope, "alice", "Plan Run")
		.await
		.unwrap();
	let task = f
		.store
		.create_task(
			&scope,
			thread.id,
			&aidash_domain::NewTask {
				task_model: None,
				title: "Plan call".into(),
				description: "Record the named exemption".into(),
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
	let node = common::default_node(&f.store, "alpha").await;
	let mut tx = f.store.control_pool.begin(&scope).await.unwrap();
	aidash_server::database::lock_order::execute_insert_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run)],
		aidash_server::database::lock_order::LockMode::Update,
		true,
		|insert| {
			insert
				.columns(
					[
						"id",
						"task_id",
						"thread_id",
						"home_node",
						"node",
						"agent_id",
						"agent_version",
						"context",
						"tenant",
					]
					.map(Alias::new),
				)
				.from_subquery(
					Query::select()
						.expr(Expr::value(run))
						.expr(Expr::value(task.id))
						.expr(Expr::value(thread.id))
						.expr(Expr::value(node.to_string()))
						.expr(Expr::value(node.node.as_str()))
						.expr(Expr::value("plan-agent"))
						.expr(Expr::value("1.0.0"))
						.expr(Expr::value(json!(
							aidash_server::context::Context::default()
						)))
						.expr(Expr::value("alpha"))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}

/// Admits `run` as a Run whose delegation chain starts at alice.
async fn admit_alice(
	f: &Federation,
	snapshot: &aidash_domain::registry::bindings::BindingSnapshot,
	run: Uuid,
) -> aidash_server::Result<()> {
	let grant = aidash_domain::identity::execution::ExecutionGrant {
		run_id: run,
		task_id: Uuid::new_v4(),
		thread_id: Uuid::new_v4(),
		tenant: "alpha".into(),
		credential_id: Uuid::new_v4(),
		root_subject: "alice".into(),
		subject_chain: vec!["alice".into()],
	};
	let mut tx = f
		.store
		.control_pool
		.begin(&TenancyScope::tenant("alpha").unwrap())
		.await
		.unwrap();
	let result = admit(tx.as_mut(), &f.store, &grant, snapshot, false).await;
	if result.is_ok() {
		tx.commit().await.unwrap();
		materialize_plan_run(f, run).await;
	}
	result
}

/// Identities A (alice's) and B (bob's) are both mapped to the subject alice
/// while B is disabled, so A connects. Disabling A and restoring B leaves B
/// the only active identity mapped there, yet B's Runs never use A's Plan
/// Tokens; once A's Mapping is disabled the connection is retired although
/// B's remains (#315).
#[rstest::rstest]
#[tokio::test]
async fn connections_serve_only_the_identity_that_connected_them(
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(plan_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	let fixture = Fixture::new(application, parts);
	let f = fixture.f.clone();
	let snapshot = snapshot(&f).await;
	let admit_once = |run: Uuid| admit_alice(&f, &snapshot, run);
	let (_, owners) = map(&fixture, "browser-a", "alice").await;
	let (status, _) = map(&fixture, "browser-c", "alice").await;
	assert_eq!(status, 200);
	set_disabled(&f, "plan-connection-bob", true).await;
	connect(&fixture, "browser-a", &owners).await;
	let owner = aidash_application::plan_connections::Owner {
		tenant: "alpha".into(),
		subject: "alice".into(),
	};
	let plans = f.store.plan_connections.as_ref().unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| plans.status(outside, &owner).await)
			.await
			.unwrap()
			.unwrap()
			.state,
		aidash_domain::plan_connections::State::Active
	);
	set_disabled(&f, "plan-connection-bob", false).await;
	assert_eq!(
		aidash_server::database::test_root(async |outside| plans.status(outside, &owner).await)
			.await
			.unwrap()
			.unwrap()
			.state,
		aidash_domain::plan_connections::State::Ineligible
	);
	set_disabled(&f, "plan-connection-bob", true).await;
	assert_eq!(
		aidash_server::database::test_root(async |outside| plans.status(outside, &owner).await)
			.await
			.unwrap()
			.unwrap()
			.state,
		aidash_domain::plan_connections::State::Active
	);

	let admitted = Uuid::new_v4();
	admit_once(admitted).await.unwrap();
	let access = AdmittedAccess {
		store: f.store.clone(),
	};
	let context = Context {
		tenant: "alpha".into(),
		run: Some(admitted),
		..Context::default()
	};
	let source = Source::Plan {
		provider: "chatgpt".into(),
	};
	let endpoint = Provider::Chatgpt.base_url();
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| access.check(outside, &context, endpoint, &source).await,
	))
	.await
	.unwrap();

	set_disabled(&f, "plan-connection-alice", true).await;
	assert_eq!(
		aidash_server::database::test_root(async |outside| plans.status(outside, &owner).await)
			.await
			.unwrap()
			.unwrap()
			.state,
		aidash_domain::plan_connections::State::Ineligible
	);
	set_disabled(&f, "plan-connection-bob", false).await;
	assert_eq!(
		aidash_server::database::test_root(async |outside| plans.status(outside, &owner).await)
			.await
			.unwrap()
			.unwrap()
			.state,
		aidash_domain::plan_connections::State::Ineligible
	);
	assert!(matches!(
		admit_once(Uuid::new_v4()).await,
		Err(aidash_server::Error::Plan(Failure::NotConnected))
	));
	// A Run admitted before is stopped at its next call as well.
	assert!(matches!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| access.resolve(outside, &context, endpoint, &source).await
		))
		.await,
		Err(Error::Plan(Failure::NotConnected))
	));
	// Identity Disablement only paused it.
	assert!(table_text(&f, "plan_connections").await.contains("alice"));

	let mapping = owners.strip_prefix("mapping:alpha:").unwrap();
	let (status, _) = common::request(
		&fixture.app,
		&common::administrator_token(&f.store.pool).await,
		"POST",
		&format!("/api/dashboard/mappings/{mapping}/disable"),
		json!({"expected_revision": 1}),
	)
	.await;
	assert_eq!(status, 204);
	assert_eq!(table_text(&f, "plan_connections").await, "");
	assert!(fixture.store.plaintexts().is_empty());
	assert!(
		fixture
			.openai
			.calls
			.lock()
			.unwrap()
			.revoked
			.contains(&"plan-refresh-1".to_owned())
	);
	fixture.cleanup().await;
}

/// Once B, the only active identity mapped to alice, reconnects A's Plan
/// Connection, a Run admitted for A still fails: its pin names A, which the
/// connection no longer serves, however late the call reads it (#315).
#[rstest::rstest]
#[tokio::test]
async fn runs_admitted_for_another_identity_never_use_a_reconnection(
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(plan_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	let fixture = Fixture::new(application, parts);
	let f = fixture.f.clone();
	let snapshot = snapshot(&f).await;
	let (_, owners) = map(&fixture, "browser-a", "alice").await;
	let (status, others) = map(&fixture, "browser-c", "alice").await;
	assert_eq!(status, 200);
	set_disabled(&f, "plan-connection-bob", true).await;
	connect(&fixture, "browser-a", &owners).await;
	let admitted = Uuid::new_v4();
	admit_alice(&f, &snapshot, admitted).await.unwrap();
	let pin = aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			pinned(
				outside,
				&f.store.control_pool,
				"alpha",
				admitted,
				Provider::Chatgpt,
			)
			.await
		},
	))
	.await
	.unwrap();
	assert_eq!(pin.identity, identity_of(&f, "plan-connection-alice").await);

	set_disabled(&f, "plan-connection-alice", true).await;
	set_disabled(&f, "plan-connection-bob", false).await;
	let reconnected = connect(&fixture, "browser-c", &others).await;
	assert_eq!(reconnected["outcome"], "reconnected", "{reconnected}");
	let access = AdmittedAccess {
		store: f.store.clone(),
	};
	let source = Source::Plan {
		provider: "chatgpt".into(),
	};
	let endpoint = Provider::Chatgpt.base_url();
	let context = |run| Context {
		tenant: "alpha".into(),
		run: Some(run),
		..Context::default()
	};
	// The same connection, now B's: A's Run is refused at every entry.
	assert_eq!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| pinned(
				outside,
				&f.store.control_pool,
				"alpha",
				admitted,
				Provider::Chatgpt
			)
			.await,
		))
		.await
		.unwrap(),
		pin
	);
	assert!(matches!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| access
				.check(outside, &context(admitted), endpoint, &source)
				.await
		))
		.await,
		Err(Error::Plan(Failure::NotConnected))
	));
	assert!(matches!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| access
				.resolve(outside, &context(admitted), endpoint, &source)
				.await
		))
		.await,
		Err(Error::Plan(Failure::NotConnected))
	));
	assert!(matches!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| access
				.plan_rejected(
					outside,
					&context(admitted),
					aidash_domain::plan_connections::Disposition::RefreshThenReconnect,
				)
				.await,
		))
		.await,
		Err(Error::Plan(Failure::NotConnected))
	));
	// A Run admitted for B uses B's tokens.
	let current = Uuid::new_v4();
	admit_alice(&f, &snapshot, current).await.unwrap();
	let resolved =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				access
					.resolve(outside, &context(current), endpoint, &source)
					.await
			},
		))
		.await
		.unwrap();
	assert_eq!(resolved.bearer.expose_secret(), "plan-access-2");
	fixture.cleanup().await;
}

/// #1823, ADR 0224: a Plan call records its disclosure without waiting for a
/// transaction that reads the Run row, as a memory job's evidence check did,
/// and two calls that race on one Run record it once.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn plan_disclosure_skips_run_readers_and_is_recorded_once_under_a_race(
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(plan_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	use aidash_server::apps::execution::models::Event;
	use reinhardt::db::orm::Model;
	let fixture = Fixture::new(application, parts);
	let f = fixture.f.clone();
	let snapshot = snapshot(&f).await;
	let (_, context) = map(&fixture, "browser-a", "alice").await;
	connect(&fixture, "browser-a", &context).await;
	let run = Uuid::new_v4();
	admit_alice(&f, &snapshot, run).await.unwrap();
	let mut reader = f
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	let read: Option<i32> = aidash_server::database::lock_order::scalar_optional(
		reader.as_mut(),
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run)],
		aidash_server::database::lock_order::LockMode::KeyShare,
		None,
		Query::select()
			.expr(Expr::value(1_i32))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col(Alias::new("id")).eq(Expr::value(run)))
			.to_owned(),
	)
	.await
	.unwrap();
	assert!(read.is_some(), "the reader holds the Run row");
	let access = AdmittedAccess {
		store: f.store.clone(),
	};
	let call = Context {
		tenant: "alpha".into(),
		run: Some(run),
		..Context::default()
	};
	let source = Source::Plan {
		provider: "chatgpt".into(),
	};
	let endpoint = Provider::Chatgpt.base_url();
	let first_access = AdmittedAccess {
		store: f.store.clone(),
	};
	let first_call = call.clone();
	let first_source = source.clone();
	let first_task = tokio::spawn(aidash_application::OutsideTx::with_owner(
		aidash_application::OutsideTx::with_root(
			|_| {},
			async move |outside| {
				first_access
					.resolve(outside, &first_call, endpoint, &first_source)
					.await
			},
		),
	));
	let second_task = tokio::spawn(aidash_application::OutsideTx::with_owner(
		aidash_application::OutsideTx::with_root(
			|_| {},
			async move |outside| access.resolve(outside, &call, endpoint, &source).await,
		),
	));
	let (first, second) = tokio::time::timeout(std::time::Duration::from_secs(20), async {
		(first_task.await.unwrap(), second_task.await.unwrap())
	})
	.await
	.expect("a Plan call does not wait for a reader of its Run");
	assert_eq!(first.unwrap().bearer.expose_secret(), "plan-access-1");
	assert_eq!(second.unwrap().bearer.expose_secret(), "plan-access-1");
	reader.rollback().await.unwrap();
	let recorded = f
		.store
		.pool
		.atomic(&TenancyScope::tenant("alpha").unwrap(), async |tx| {
			let events = Event::objects()
				.filter(Event::field_kind().eq("execution.plan_connection_used".to_owned()))
				.all_with_executor(tx)
				.await
				.map_err(reinhardt::core::exception::Error::from)?;
			Ok(events
				.iter()
				.filter(|event| event.data.0["run_id"] == json!(run))
				.count())
		})
		.await
		.unwrap();
	assert_eq!(recorded, 1, "one disclosure record per Run");
	fixture.cleanup().await;
}

/// The Binding snapshot of an Agent whose model is served by Plan Connections.
async fn snapshot(f: &Federation) -> aidash_domain::registry::bindings::BindingSnapshot {
	let model: aidash_server::registry::Entry = serde_json::from_value(json!({"id":"plan-model","version":"1.0.0","kind":"model","name":{"en":"Plan model"},"description":{"en":"Plan model"},"config":{"provider":"chatgpt","model_id":"gpt-5.5","endpoint":"https://api.openai.com/v1","plan_connection":"chatgpt","context_window":128000,"provider_max_output_tokens":1024,"modalities":["text"],"cost":{}}})).unwrap();
	let agent: aidash_server::registry::Entry = serde_json::from_value(json!({"id":"plan-agent","version":"1.0.0","kind":"agent","name":{"en":"Plan agent"},"description":{"en":"Plan agent"},"config":{"bindings":[],"model":{"id":"plan-model","version":"1.0.0"},"instructions":"Test admission","exposure":{"version":"deferred@1"}}})).unwrap();
	crate::common::register_entry(
		&f.registry,
		&aidash_domain::tenancy::TenantName::new("alpha").unwrap(),
		model,
	)
	.await;
	struct Lookup<'a>(&'a aidash_server::registry::Registry);
	#[async_trait]
	impl aidash_application::ports::registry::DefinitionLookup for Lookup<'_> {
		async fn definition(
			&mut self,
			id: &str,
			version: &str,
		) -> Result<aidash_domain::registry::Entry> {
			aidash_server::database::test_root(async |outside| {
				self.0
					.get(
						outside,
						&aidash_domain::tenancy::TenantName::new("alpha").unwrap(),
						id,
						version,
					)
					.await
			})
			.await
			.map_err(Into::into)
		}
	}
	aidash_application::registry::bindings::resolve(
		&mut aidash_application::registry::bindings::catalog::LocalCatalog(
			aidash_application::registry::bindings::catalog::LookupCatalog {
				definitions: &mut Lookup(&f.registry),
				node: f.config.deployment.as_str(),
			},
		),
		&aidash_server::bootstrap::registry_validation().with_plan_connections(true),
		aidash_domain::registry::bindings::QualifiedRef {
			registry_deployment: f.config.deployment.to_string(),
			id: agent.id.clone(),
			version: agent.version.clone(),
		},
		&agent,
		false,
	)
	.await
	.unwrap()
}

#[rstest::rstest]
#[tokio::test]
async fn admission_pins_the_roots_connection_and_refuses_everything_else(
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(plan_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	let fixture = Fixture::new(application, parts);
	let f = fixture.f.clone();
	let snapshot = snapshot(&f).await;
	let grant = |run: Uuid, subject: &str| aidash_domain::identity::execution::ExecutionGrant {
		run_id: run,
		task_id: Uuid::new_v4(),
		thread_id: Uuid::new_v4(),
		tenant: "alpha".into(),
		credential_id: Uuid::new_v4(),
		root_subject: subject.into(),
		subject_chain: vec![subject.into()],
	};
	let admit_once = |run: Uuid, subject: &'static str, federated: bool| {
		let f = f.clone();
		let snapshot = snapshot.clone();
		let grant = grant(run, subject);
		async move {
			let mut tx = f
				.store
				.control_pool
				.begin(&TenancyScope::tenant("alpha").unwrap())
				.await
				.unwrap();
			let result = admit(tx.as_mut(), &f.store, &grant, &snapshot, federated).await;
			if result.is_ok() {
				tx.commit().await.unwrap();
				materialize_plan_run(&f, run).await;
			}
			result
		}
	};
	// Without a connection the Run is refused before it starts.
	let run = Uuid::new_v4();
	assert!(matches!(
		admit_once(run, "alice", false).await,
		Err(aidash_server::Error::Plan(Failure::NotConnected))
	));
	let (_, context) = map(&fixture, "browser-a", "alice").await;
	connect(&fixture, "browser-a", &context).await;
	// A task that arrived through Federation never uses one.
	assert!(matches!(
		admit_once(run, "alice", true).await,
		Err(aidash_server::Error::Plan(Failure::NotAdmitted))
	));
	// A chain that starts at another subject cannot use alice's.
	assert!(matches!(
		admit_once(run, "carol", false).await,
		Err(aidash_server::Error::Plan(Failure::NotConnected))
	));
	// Peer admission refuses Plan Connection models outright.
	{
		let mut tx = f
			.store
			.control_pool
			.begin(&TenancyScope::tenant("alpha").unwrap())
			.await
			.unwrap();
		assert!(matches!(
			aidash_server::apps::identity::repositories::provider_credentials::admit(
				tx.as_mut(),
				run,
				"alpha",
				&snapshot,
				false,
				aidash_domain::data_protection::Floor::default(),
				&Default::default(),
			)
			.await,
			Err(aidash_server::Error::Plan(Failure::NotAdmitted))
		));
	}
	admit_once(run, "alice", false).await.unwrap();
	let pin = aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			pinned(
				outside,
				&f.store.control_pool,
				"alpha",
				run,
				Provider::Chatgpt,
			)
			.await
		},
	))
	.await
	.unwrap();

	// The Run's calls use the owner's access token.
	let access = AdmittedAccess {
		store: f.store.clone(),
	};
	let context = Context {
		tenant: "alpha".into(),
		run: Some(run),
		..Context::default()
	};
	let source = Source::Plan {
		provider: "chatgpt".into(),
	};
	let endpoint = Provider::Chatgpt.base_url();
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| access.check(outside, &context, endpoint, &source).await,
	))
	.await
	.unwrap();
	let resolved =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| access.resolve(outside, &context, endpoint, &source).await,
		))
		.await
		.unwrap();
	assert_eq!(resolved.bearer.expose_secret(), "plan-access-1");
	// The same pinned Run after a restart with a different Deployment policy or Store.
	for (has_store, reason) in [
		(
			true,
			aidash_domain::plan_connections::Unavailable::ForbiddenByDeployment,
		),
		(
			false,
			aidash_domain::plan_connections::Unavailable::NeedsPostgresSecretStore,
		),
	] {
		let mut store = f.store.clone();
		store.data_protection_floor.forbid_plan_connections = has_store;
		if !has_store {
			store.plan_connections = None;
		}
		let mut tx = store
			.control_pool
			.begin(&TenancyScope::tenant("alpha").unwrap())
			.await
			.unwrap();
		let result = admit(
			tx.as_mut(),
			&store,
			&grant(Uuid::new_v4(), "alice"),
			&snapshot,
			false,
		)
		.await;
		assert!(
			matches!(result, Err(aidash_server::Error::Plan(Failure::Unavailable(actual))) if actual == reason)
		);
		drop(tx);
		let access = AdmittedAccess { store };
		assert!(
			matches!(aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(|_| {}, async |outside| access.resolve(outside, &context, endpoint, &source).await)).await, Err(Error::Plan(Failure::Unavailable(actual))) if actual == reason)
		);
	}
	// A rejected access token forces one refresh.
	assert!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| access
				.plan_rejected(
					outside,
					&context,
					aidash_domain::plan_connections::Disposition::RefreshThenReconnect,
				)
				.await,
		))
		.await
		.unwrap()
	);
	let resolved =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| access.resolve(outside, &context, endpoint, &source).await,
		))
		.await
		.unwrap();
	assert_eq!(resolved.bearer.expose_secret(), "plan-access-101");
	{
		use aidash_server::apps::execution::models::Event;
		use reinhardt::db::orm::Model;
		let mut audit = f
			.store
			.control_pool
			.begin(&TenancyScope::tenant("alpha").unwrap())
			.await
			.unwrap()
			.into_executor()
			.await
			.unwrap();
		let events = Event::objects()
			.filter(Event::field_kind().eq("execution.plan_connection_used".to_owned()))
			.all_with_executor(audit.as_mut())
			.await
			.unwrap();
		assert_eq!(
			events.len(),
			1,
			"repeated plan calls retain one Run/Thread record"
		);
		assert_eq!(events[0].data.0["run_id"], json!(run));
		audit.commit().await.unwrap();
	}
	// No level governs Plan Connections; the Tenant switch alone forbids
	// them, and every Run they carry is recorded (#962).
	{
		use aidash_server::apps::{
			execution::models::Event, identity::models::TenantDataProtection,
		};
		use reinhardt::db::orm::Model;
		let other_run = Uuid::new_v4();
		admit_once(other_run, "alice", false).await.unwrap();
		let other = Context {
			run: Some(other_run),
			..context.clone()
		};
		for (level, forbid) in [
			("no_restriction", false),
			("zero_data_retention", false),
			("no_training", true),
		] {
			f.store
				.pool
				.atomic(&TenancyScope::tenant("alpha").unwrap(), async |tx| {
					TenantDataProtection::objects()
						.delete_with_executor(tx, "alpha".to_owned())
						.await
						.map_err(reinhardt::core::exception::Error::from)?;
					let policy = TenantDataProtection::build()
						.tenant("alpha".to_owned())
						.level(level.to_owned())
						.forbid_plan_connections(forbid)
						.forbid_keyless_endpoints(false)
						.updated_at(chrono::Utc::now())
						.updated_by("fixture".to_owned())
						.finish();
					TenantDataProtection::objects()
						.insert_with_executor(tx, &policy)
						.await
						.map_err(reinhardt::core::exception::Error::from)?;
					Ok(())
				})
				.await
				.unwrap();
			let result = aidash_application::OutsideTx::with_owner(
				aidash_application::OutsideTx::with_root(
					|_| {},
					async |outside| access.resolve(outside, &other, endpoint, &source).await,
				),
			)
			.await;
			if forbid {
				assert!(
					result
						.unwrap_err()
						.to_string()
						.contains("forbids ChatGPT subscriptions")
				);
			} else {
				assert_eq!(result.unwrap().bearer.expose_secret(), "plan-access-101");
			}
		}
		f.store
			.pool
			.atomic(&TenancyScope::tenant("alpha").unwrap(), async |tx| {
				let events = Event::objects()
					.filter(Event::field_kind().eq("execution.plan_connection_used".to_owned()))
					.all_with_executor(tx)
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
				let mut runs = events
					.iter()
					.map(|event| event.data.0["run_id"].clone())
					.collect::<Vec<_>>();
				runs.sort_by_key(ToString::to_string);
				let mut expected = vec![json!(run), json!(other_run)];
				expected.sort_by_key(ToString::to_string);
				assert_eq!(
					runs, expected,
					"one record per Run a Plan Connection carried"
				);
				TenantDataProtection::objects()
					.delete_with_executor(tx, "alpha".to_owned())
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
				Ok(())
			})
			.await
			.unwrap();
	}
	// Maintenance and other Runs never reach the connection.
	let maintenance = Context {
		tenant: "alpha".into(),
		maintenance: Some(aidash_application::provider_access::MaintenancePurpose::MemoryIndexing),
		..Context::default()
	};
	assert!(matches!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| access
				.resolve(outside, &maintenance, endpoint, &source)
				.await
		))
		.await,
		Err(Error::Plan(Failure::NotAdmitted))
	));
	let unpinned = Context {
		run: Some(Uuid::new_v4()),
		..context.clone()
	};
	assert!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| access.resolve(outside, &unpinned, endpoint, &source).await
		))
		.await
		.is_err()
	);

	// Disconnecting deletes the pin, so the admitted Run fails at its next call.
	let status = json_body(
		&send(
			&fixture,
			"browser-a",
			&context_header(&fixture, "alice").await,
			"GET",
			PLAN,
			Value::Null,
		)
		.await,
	);
	assert_eq!(status["connection"]["id"], pin.connection.to_string());
	let revision = status["connection"]["revision"].clone();
	let disconnected = send(
		&fixture,
		"browser-a",
		&context_header(&fixture, "alice").await,
		"DELETE",
		PLAN,
		json!({"expected_revision": revision}),
	)
	.await;
	assert_eq!(disconnected.status(), 200);
	assert!(matches!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| access.resolve(outside, &context, endpoint, &source).await
		))
		.await,
		Err(Error::Plan(Failure::NotConnected))
	));
	// A remote admission contributes the strictest policy instead of refusing the Run.
	{
		use aidash_server::apps::federation::peer::models::AuthorizationRemoteAdmission;
		use reinhardt::db::orm::{Json, Model};
		let node = common::default_node(&f.store, "alpha").await;
		let receipt = AuthorizationRemoteAdmission::build()
			.cancelled(false)
			.id(run)
			.node(node.node)
			.source_node("aidash://remote/alpha/default".to_owned())
			.grant_id(Uuid::new_v4())
			.task_id(Uuid::new_v4())
			.tenant("alpha".to_owned())
			.credential_id(Uuid::new_v4())
			.subject_chain(vec!["alice".to_owned()])
			.description(Json(json!({})))
			.created_at(chrono::Utc::now())
			.run_tool_allowance(None)
			.finish();
		f.store
			.pool
			.atomic(&TenancyScope::tenant("alpha").unwrap(), async |tx| {
				AuthorizationRemoteAdmission::objects()
					.insert_with_executor(tx, &receipt)
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
				Ok(())
			})
			.await
			.unwrap();
		let strict = aidash_domain::data_protection::DataProtection::strictest();
		assert_eq!(
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| access.data_protection(outside, &context).await
			))
			.await
			.unwrap(),
			strict
		);
		// A question a Script asks from the Run is bound by the same chain.
		let question = Context {
			tenant: context.tenant.clone(),
			maintenance: Some(MaintenancePurpose::ScriptTool),
			asked_by: context.run,
			..Default::default()
		};
		assert_eq!(
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| access.data_protection(outside, &question).await
			))
			.await
			.unwrap(),
			strict
		);
		assert!(
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| access.check(outside, &context, endpoint, &source).await
			))
			.await
			.unwrap_err()
			.to_string()
			.contains("forbids ChatGPT subscriptions")
		);
		// A task materialized as a remote output has the same unknown source
		// policy, independently of an incoming Run admission receipt.
		use aidash_server::apps::identity::models::AuthorizationRemoteOutputs;
		let (task, thread): (Uuid, Uuid) = {
			let mut tx = f
				.store
				.pool
				.begin(&TenancyScope::tenant("alpha").unwrap())
				.await
				.unwrap()
				.into_executor()
				.await
				.unwrap();
			let (sql, values) = Query::select()
				.columns(["task_id", "thread_id"].map(Alias::new))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(run)))
				.build(PostgresQueryBuilder);
			let row = tx
				.fetch_optional(&sql, reinhardt::db::orm::execution::convert_values(values))
				.await
				.unwrap()
				.unwrap();
			let result = (row.get("task_id").unwrap(), row.get("thread_id").unwrap());
			tx.commit().await.unwrap();
			result
		};
		f.store
			.pool
			.atomic(&TenancyScope::tenant("alpha").unwrap(), async |tx| {
				AuthorizationRemoteAdmission::objects()
					.delete_with_executor(tx, run)
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
				let output = AuthorizationRemoteOutputs::build()
					.grant_id(Uuid::new_v4())
					.tenant("alpha".to_owned())
					.thread_id(thread)
					.resource_kind("task".to_owned())
					.resource_id(task)
					.finish();
				AuthorizationRemoteOutputs::objects()
					.insert_with_executor(tx, &output)
					.await
					.map_err(reinhardt::core::exception::Error::from)?;
				Ok(())
			})
			.await
			.unwrap();
		assert_eq!(
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| access.data_protection(outside, &context).await
			))
			.await
			.unwrap(),
			strict
		);
	}
	fixture.cleanup().await;
}

/// The dashboard context of the enabled Mapping of `subject` in alpha.
async fn context_header(fixture: &Fixture, subject: &str) -> String {
	let query = Query::select()
		.expr(Expr::cust("id::text"))
		.from(Alias::new("dashboard_mappings"))
		.and_where(Expr::cust(format!(
			"tenant = 'alpha' AND subject = '{subject}' AND enabled"
		)))
		.to_string(PostgresQueryBuilder);
	let id: String = sqlx::query_scalar(&query)
		.fetch_one(fixture.f.store.pool.fixture_driver())
		.await
		.unwrap();
	format!("mapping:alpha:{id}")
}

#[rstest::rstest]
#[tokio::test]
async fn without_a_postgres_store_plan_status_explains_the_refusal(
	#[from(storeless_parts)] parts: Parts,
	#[future(awt)]
	#[from(plan_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	let fixture = Fixture::new(application, parts);
	let (_, context) = map(&fixture, "browser-a", "alice").await;
	let response = send(&fixture, "browser-a", &context, "GET", PLAN, Value::Null).await;
	assert_eq!(response.status(), 200);
	assert_eq!(
		json_body(&response),
		json!({"enabled":false, "connection":null,"unavailable":"needs_postgres_secret_store"})
	);
	for (method, path) in [
		("POST", format!("{PLAN}/authorizations")),
		("GET", format!("{PLAN}/models")),
	] {
		let response = send(&fixture, "browser-a", &context, method, &path, json!({})).await;
		assert_eq!(response.status(), 409);
		assert_eq!(json_body(&response)["code"], "needs_postgres_secret_store");
	}
	fixture.cleanup().await;
}

#[path = "plan_connections/journey.rs"]
mod journey;

/// Interrupts the caller at the real Store commit boundary, without returning
/// an error to the service (which would exercise its graceful cleanup instead).
struct InterruptedStore {
	after_destroy: bool,
	inner: Arc<aidash_server::apps::identity::repositories::secret_store::PostgresStore>,
	after_commit: bool,
	reached: tokio::sync::Notify,
}
#[async_trait]
impl Store for InterruptedStore {
	fn resource(&self, id: Uuid) -> String {
		self.inner.resource(id)
	}
	async fn create(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		id: Uuid,
	) -> Result<()> {
		self.inner.create(outside, tenant, id).await
	}
	async fn create_plan(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		id: Uuid,
	) -> Result<()> {
		self.inner.create_plan(outside, tenant, id).await
	}
	async fn add_version(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		resource: &str,
		value: &SecretString,
	) -> Result<String> {
		let replacement = value.expose_secret().contains("plan-refresh-101");
		if replacement && !self.after_commit {
			self.reached.notify_one();
			std::future::pending::<()>().await;
		}
		let version = self
			.inner
			.add_version(outside, tenant, resource, value)
			.await?;
		if replacement && self.after_commit {
			self.reached.notify_one();
			std::future::pending::<()>().await;
		}
		Ok(version)
	}
	async fn versions(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		resource: &str,
	) -> Result<Vec<String>> {
		self.inner.versions(outside, tenant, resource).await
	}
	async fn disable(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		version: &str,
	) -> Result<()> {
		self.inner.disable(outside, tenant, version).await
	}
	async fn destroy(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		version: &str,
	) -> Result<()> {
		self.inner.destroy(outside, tenant, version).await?;
		if self.after_destroy {
			self.reached.notify_one();
			std::future::pending::<()>().await;
		}
		Ok(())
	}
	async fn delete(
		&self,
		outside: &mut aidash_application::OutsideTx,
		tenant: &str,
		resource: &str,
	) -> Result<()> {
		self.inner.delete(outside, tenant, resource).await
	}
}

async fn durable_service(f: &Federation, openai: &FakeOpenAi) -> Service {
	let store = Arc::new(
		test_root(async |outside| {
			aidash_server::apps::identity::repositories::secret_store::PostgresStore::new(
				outside,
				f.store.control_pool.clone(),
				"41".repeat(32).into(),
				vec![],
			)
			.await
		})
		.await
		.unwrap(),
	);
	Service {
		repository: Arc::new(NativeRepository {
			pool: f.store.control_pool.clone(),
			node: f.store.deployment.to_string(),
		}),
		store: store.clone(),
		reader: store,
		authorization: Arc::new(openai.clone()),
	}
}

async fn expire_refresh_claim(pool: &aidash_server::database::native::Pool, connection: Uuid) {
	sqlx::query(
		"UPDATE plan_connection_refresh_claims SET lease_until = clock_timestamp() - interval '1 second' WHERE plan_connection_id = $1",
	)
	.bind(connection)
	.execute(pool.fixture_driver())
	.await
	.unwrap();
}

async fn connect_durable(
	fixture: &Fixture,
	service: &Service,
) -> aidash_domain::plan_connections::PlanConnection {
	use aidash_application::plan_connections::{self as plans, Owner, Pending};
	let owner = Owner {
		tenant: "alpha".into(),
		subject: "alice".into(),
	};
	let saved_client = aidash_server::database::test_root(async |outside| {
		service.repository.read_snapshot(outside, &owner).await
	})
	.await
	.unwrap()
	.row
	.map(|row| row.client_id);
	let request = plans::begin(
		"urn:uuid:0d5c0e5e-5d5a-4c4b-9a8e-1b2c3d4e5f60",
		1457,
		saved_client.as_deref(),
	)
	.unwrap();
	let (code, state, client) = fixture.openai.consent(&request.url);
	let callback = aidash_domain::plan_connections::parse_callback(
		&format!(
			"{}?code={code}&state={state}&client_id={client}",
			request.redirect_uri
		),
		&request.redirect_uri,
	)
	.unwrap();
	let before = identity_of(&fixture.f, "plan-connection-alice").await;
	test_root(async |outside| {
		service
			.complete(
				outside,
				&owner,
				before,
				Pending {
					state: request.state.expose_secret(),
					verifier: &request.verifier,
					nonce: request.nonce.expose_secret(),
					redirect_uri: &request.redirect_uri,
					saved_client: saved_client.as_deref(),
				},
				&callback,
				"fixture",
			)
			.await
	})
	.await
	.unwrap();
	let mut row = aidash_server::database::test_root(async |outside| {
		service.repository.read_snapshot(outside, &owner).await
	})
	.await
	.unwrap()
	.row
	.unwrap();
	let expected_revision = row.revision;
	row.access_expires_at = chrono::Utc::now();
	assert!(
		aidash_server::database::test_root(async |outside| service
			.repository
			.save_state(
				outside,
				&owner,
				expected_revision,
				&row,
				"fixture.expired",
				"fixture"
			)
			.await)
		.await
		.unwrap()
	);
	row
}

#[rstest::rstest]
#[case::replacement_durable(true, false, false)]
#[case::upstream_replaced_but_not_durable(false, false, false)]
#[case::disconnect_durable_unpinned(true, true, false)]
#[case::disconnect_unknown_upstream(false, true, false)]
#[case::disconnect_upstream_unavailable(true, true, true)]
#[tokio::test]
async fn interrupted_refresh_recovers_only_a_durable_replacement(
	#[case] after_commit: bool,
	#[case] disconnect_first: bool,
	#[case] revoke_unavailable: bool,
	#[from(parts)] parts: Parts,
	#[future(awt)]
	#[from(plan_application)]
	#[with(parts.clone())]
	application: common::ApplicationFixture,
) {
	let fixture = Fixture::new(application, parts);
	map(&fixture, "browser-a", "alice").await;
	let mut service = durable_service(&fixture.f, &fixture.openai).await;
	let row = connect_durable(&fixture, &service).await;
	let encrypted = Arc::new(
		test_root(async |outside| {
			aidash_server::apps::identity::repositories::secret_store::PostgresStore::new(
				outside,
				fixture.f.store.control_pool.clone(),
				"41".repeat(32).into(),
				vec![],
			)
			.await
		})
		.await
		.unwrap(),
	);
	let interrupted = Arc::new(InterruptedStore {
		after_destroy: false,
		inner: encrypted.clone(),
		after_commit,
		reached: Default::default(),
	});
	service.store = interrupted.clone();
	let pin = row.pin();
	let task =
		tokio::spawn(
			async move { test_root(async |outside| service.bearer(outside, pin).await).await },
		);
	tokio::time::timeout(
		std::time::Duration::from_secs(15),
		interrupted.reached.notified(),
	)
	.await
	.unwrap();
	task.abort();
	assert!(task.await.unwrap_err().is_cancelled());
	// All application state and the transaction owning its advisory lock are
	// gone. Only independent PostgreSQL commits may recover the grant.
	let restarted = durable_service(&fixture.f, &fixture.openai).await;
	let owner = aidash_application::plan_connections::Owner {
		tenant: row.tenant.clone(),
		subject: row.subject.clone(),
	};
	assert_eq!(
		aidash_server::database::test_root(async |outside| restarted
			.repository
			.read_snapshot(outside, &owner)
			.await)
		.await
		.unwrap()
		.row
		.unwrap()
		.pinned_version,
		row.pinned_version
	);
	let mut replacement_is_durable = false;
	for version in aidash_server::database::test_root(async |outside| {
		encrypted
			.versions(outside, &row.tenant, &row.secret_resource)
			.await
	})
	.await
	.unwrap()
	{
		let value = aidash_server::database::test_root(async |outside| {
			encrypted
				.read(outside, &row.tenant, &row.secret_resource, &version)
				.await
		})
		.await
		.unwrap();
		replacement_is_durable |= value.expose_secret().contains("plan-refresh-101");
	}
	assert_eq!(replacement_is_durable, after_commit);
	if disconnect_first {
		fixture
			.openai
			.revoke_unavailable
			.store(revoke_unavailable, std::sync::atomic::Ordering::SeqCst);
		let disconnected = test_root(async |outside| {
			restarted
				.disconnect(outside, &owner, row.revision, "fixture")
				.await
		})
		.await
		.unwrap();
		assert_eq!(disconnected.revoked, after_commit && !revoke_unavailable);
		if after_commit && !revoke_unavailable {
			assert!(
				fixture
					.openai
					.calls
					.lock()
					.unwrap()
					.revoked
					.contains(&"plan-refresh-101".to_owned()),
				"disconnect must revoke the unpinned replacement"
			);
		}
		assert!(
			aidash_server::database::test_root(async |outside| encrypted
				.versions(outside, &row.tenant, &row.secret_resource)
				.await)
			.await
			.unwrap()
			.is_empty()
		);
		assert!(
			aidash_server::database::test_root(async |outside| restarted
				.status(outside, &owner)
				.await)
			.await
			.unwrap()
			.is_none()
		);
		fixture.cleanup().await;
		return;
	}
	expire_refresh_claim(&fixture.f.store.control_pool, row.id).await;
	let recovered = test_root(async |outside| restarted.bearer(outside, pin).await).await;
	if after_commit {
		assert_eq!(recovered.unwrap().expose_secret(), "plan-access-101");
		let status = aidash_server::database::test_root(async |outside| {
			restarted.status(outside, &owner).await
		})
		.await
		.unwrap()
		.unwrap();
		assert_eq!(status.state, aidash_domain::plan_connections::State::Active);
		assert!(status.refreshed_at.is_some());
	} else {
		assert!(matches!(
			recovered,
			Err(Error::Plan(Failure::NeedsReconnection))
		));
		assert!(matches!(
			test_root(async |outside| restarted.bearer(outside, pin).await).await,
			Err(Error::Plan(Failure::NeedsReconnection))
		));
	}
	assert_eq!(
		fixture.openai.calls.lock().unwrap().refreshes,
		1,
		"an interrupted refresh must never replay its spent token"
	);
	let status =
		aidash_server::database::test_root(async |outside| restarted.status(outside, &owner).await)
			.await
			.unwrap()
			.unwrap();
	let metadata = serde_json::to_string(&status).unwrap();
	assert!(
		!metadata.contains("plan-refresh")
			&& !metadata.contains("plan-access")
			&& !metadata.contains("oaiapp_")
			&& !metadata.contains("chatgpt-account")
	);
	let disconnected = test_root(async |outside| {
		restarted
			.disconnect(outside, &owner, status.revision, "fixture")
			.await
	})
	.await
	.unwrap();
	assert_eq!(disconnected.revoked, after_commit);
	assert!(
		aidash_server::database::test_root(async |outside| encrypted
			.versions(outside, &row.tenant, &row.secret_resource)
			.await)
		.await
		.unwrap()
		.is_empty()
	);
	fixture.cleanup().await;
}

#[path = "plan_connections/recovery.rs"]
mod recovery;
#[path = "plan_connections/serialization.rs"]
mod serialization;
#[path = "plan_connections/upstream.rs"]
mod upstream;
