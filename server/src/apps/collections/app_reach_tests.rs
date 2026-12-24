//! The Nodes and people of an app's Catalog Approvals bound everything the app
//! does (#1654 decision 7, #1658 decisions 9, 27 and 28, #1866 decision 16):
//! its Placements, tickets, pages, events and what its token reads. They are
//! read on every use, so a withdrawal reaches whoever has the app open.
#![allow(clippy::disallowed_methods)] // Fixtures inspect rows outside a tenancy scope.

use super::scope_token;
use super::tests::{BrowserPerson, TestEnv, full_policy};
use crate::apps::execution::{
	repositories::previews::Gateway,
	serializers::preview::{DEFAULT_POD_PORT, PreviewConfig},
	test_database::{DatabaseFuture, database},
};
use aidash_domain::app_api::{
	AppCallerKind, AppTokenClaims, DeclaredEffect, DeclaredEffects, PlacementScope,
};
use aidash_domain::registry::EntityRef;
use reqwest::Method;
use rstest::rstest;
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use uuid::Uuid;

const TENANT: &str = "acme";
const APP: &str = "acme.board";
const DOMAIN: &str = "preview.test";
const ORIGIN: &str = "https://127.0.0.1:8080";

async fn call(
	env: &TestEnv,
	person: &BrowserPerson,
	method: Method,
	path: &str,
	body: Value,
) -> (u16, Value) {
	let mut request = env
		.http
		.request(method.clone(), format!("{}{path}", env.server.url))
		.header("cookie", format!("__Host-aidash-session={}", person.secret))
		.header("origin", ORIGIN)
		.header("x-aidash-csrf", person.secret.as_str())
		.header("x-aidash-context", person.context.as_str());
	if method != Method::GET {
		request = request.json(&body);
	}
	let response = request.send().await.unwrap();
	let status = response.status().as_u16();
	(status, response.json().await.unwrap_or(Value::Null))
}

/// Approves the app on `node` for `subjects` (everyone when empty), or withdraws it.
async fn approve(
	env: &TestEnv,
	person: &BrowserPerson,
	node: &str,
	enabled: bool,
	subjects: &[&str],
) {
	let revision: i64 = sqlx::query_scalar(
		"SELECT COALESCE(MAX(revision), 0) FROM authorization_catalog \
		 WHERE tenant = $1 AND node = $2 AND entry_id = $3",
	)
	.bind(TENANT)
	.bind(node)
	.bind(APP)
	.fetch_one(env.driver())
	.await
	.unwrap();
	let (status, body) = call(
		env,
		person,
		Method::POST,
		&format!("/api/authorization/{TENANT}/catalog"),
		json!({
			"node": node, "entry": { "id": APP, "version": "1.0.0" },
			"expected_revision": revision, "enabled": enabled, "scope": "node",
			"restriction": { "subjects": subjects, "groups": [] },
		}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
}

async fn place(env: &TestEnv, person: &BrowserPerson, body: Value) -> (u16, Value) {
	call(env, person, Method::POST, "/api/app-placements", body).await
}

/// The preview gateway as a browser meets it.
struct Pages {
	address: std::net::SocketAddr,
	http: reqwest::Client,
	_stop: tokio::sync::watch::Sender<bool>,
}

impl Pages {
	async fn start(env: &TestEnv) -> Self {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let address = listener.local_addr().unwrap();
		let gateway = Arc::new(Gateway {
			store: env.federation.store.clone(),
			domain: DOMAIN.into(),
			runtime: Some(env.federation.clone()),
		});
		let (stop, stopping) = tokio::sync::watch::channel(false);
		tokio::spawn(aidash_integrations::preview::serve(
			listener, gateway, stopping,
		));
		Self {
			address,
			http: reqwest::Client::builder()
				.redirect(reqwest::redirect::Policy::none())
				.build()
				.unwrap(),
			_stop: stop,
		}
	}

	async fn send(&self, method: Method, url: &str, cookie: Option<&str>) -> reqwest::Response {
		let url = reqwest::Url::parse(url).unwrap();
		let query = url.query().map(|q| format!("?{q}")).unwrap_or_default();
		let mut request = self
			.http
			.request(
				method,
				format!("http://{}{}{query}", self.address, url.path()),
			)
			.header("host", url.host_str().unwrap())
			.header("origin", format!("https://{}", url.host_str().unwrap()));
		if let Some(cookie) = cookie {
			request = request.header("cookie", cookie);
		}
		request.send().await.unwrap()
	}

	/// Follows a ticket and keeps the cookie it gives.
	async fn open(&self, ticket: &Value) -> Page<'_> {
		let answer = self
			.send(Method::GET, ticket["url"].as_str().unwrap(), None)
			.await;
		assert_eq!(answer.status(), 303);
		let cookie = answer.headers()["set-cookie"].to_str().unwrap();
		Page {
			pages: self,
			origin: ticket["origin"].as_str().unwrap().to_owned(),
			cookie: cookie.split(';').next().unwrap().to_owned(),
		}
	}
}

struct Page<'a> {
	pages: &'a Pages,
	origin: String,
	cookie: String,
}

impl Page<'_> {
	async fn send(&self, method: Method, path: &str) -> reqwest::Response {
		self.pages
			.send(
				method,
				&format!("{}{path}", self.origin),
				Some(&self.cookie),
			)
			.await
	}

	/// The statuses of a file, a write and the live notices.
	async fn statuses(&self) -> [u16; 3] {
		[
			self.send(Method::GET, "/static/app.css").await.status(),
			self.send(Method::POST, "/invoices").await.status(),
			self.send(Method::GET, "/_aidash/events").await.status(),
		]
		.map(|status| status.as_u16())
	}
}

/// What the app's own server reads of `node`, holding a token as wide as an
/// earlier approval allowed.
async fn records(env: &TestEnv, subject: &str, node: &str) -> Result<u64, String> {
	let token = scope_token::mint(
		&env.federation,
		&AppTokenClaims {
			tenant: TENANT.into(),
			subject: subject.into(),
			caller_kind: AppCallerKind::ViewerToken,
			app_version_id: Some(Uuid::now_v7()),
			app: Some(EntityRef {
				id: APP.into(),
				version: "1.0.0".into(),
			}),
			placement: Some(PlacementScope::Tenant {
				placement_id: Some(Uuid::now_v7()),
				allowed_nodes: None,
			}),
			placement_settings: json!({}),
			node: None,
			declared_effects: DeclaredEffects::new([DeclaredEffect::RecordsRead]),
			run_id: None,
			run_task_id: None,
			duty_id: None,
			script_tool_version: None,
			invocation_id: None,
			exp: (chrono::Utc::now() + chrono::Duration::minutes(10)).timestamp(),
		},
	)
	.unwrap();
	let response = env
		.http
		.post(format!("{}/api/app", env.server.url))
		.bearer_auth(token)
		.json(&json!({
			"query": "query($node: String!) { records(node: $node, collectionName: \"invoices\") { total } }",
			"variables": { "node": node },
		}))
		.send()
		.await
		.unwrap();
	let status = response.status();
	let answer: Value = response.json().await.unwrap_or(Value::Null);
	answer["data"]["records"]["total"]
		.as_u64()
		.ok_or_else(|| format!("{status} {answer}"))
}

#[rstest]
#[tokio::test]
async fn an_app_is_used_only_where_and_by_whom_it_is_approved(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::with_preview(
		database.await,
		Some(PreviewConfig {
			domain: DOMAIN.into(),
			listen: "127.0.0.1:0".parse().unwrap(),
			in_process: false,
			public_port: None,
			pod_port: DEFAULT_POD_PORT,
			handover_port: 6080,
			federation_hold_days: 1,
		}),
	)
	.await;
	let (a, auth) = env
		.seed_tenant_with_policy(TENANT, full_policy(TENANT, &["alice", "bob", "carol"]))
		.await;
	let b = env.create_node(TENANT, "Sales").await;
	let alice = env.browser_person(&auth, TENANT, "alice").await;
	let bob = env.browser_person(&auth, TENANT, "bob").await;
	let carol = env.browser_person(&auth, TENANT, "carol").await;
	// Alice administers the Tenant. Bob and Carol only read, Carol both Nodes.
	let mut policy = full_policy(TENANT, &["alice", "bob", "carol"]);
	policy["policies"] = json!([
		{ "id": "alice", "effect": "allow", "subjects": { "ids": ["alice"] },
			"actions": ["*"], "resources": { "kinds": ["*"] } },
		{ "id": "bob", "effect": "allow", "subjects": { "ids": ["bob"] },
			"actions": ["node.read"], "resources": { "kinds": ["node"], "ids": [b] } },
		{ "id": "carol", "effect": "allow", "subjects": { "ids": ["carol"] },
			"actions": ["node.read"], "resources": { "kinds": ["node"] } },
	]);
	env.replace_policy(&auth, TENANT, policy).await;
	for node in [&a, &b] {
		for query in [
			"mutation($node: String!) { createCollection(node: $node, name: \"invoices\") { id } }",
			"mutation($node: String!) { insertRecord(node: $node, collectionName: \"invoices\", data: { paid: true }) { version } }",
		] {
			let answer = env.graphql(&alice, query, json!({ "node": node })).await;
			assert!(answer["errors"].is_null(), "{answer}");
		}
	}

	let files: BTreeMap<_, _> = [
		("app.json", "{}"),
		("server.ts", "export default {};"),
		("static/app.css", "body {}"),
	]
	.into();
	let (status, body) = call(
		&env,
		&alice,
		Method::POST,
		"/api/tenant-apps/install",
		json!({
			"manifest": {
				"schema_version": 1, "id": APP, "version": "1.0.0", "name": "Board",
				"source": "marketplace", "entry": "server.ts",
				"declared_effects": ["records:read"],
				"settings_schema": {
					"$schema": "https://json-schema.org/draft/2020-12/schema",
					"type": "object", "additionalProperties": false, "properties": {}
				}
			},
			"files": files,
		}),
	)
	.await;
	assert_eq!(status, 201, "{body}");
	approve(&env, &alice, &a, true, &[]).await;
	let (status, body) = call(
		&env,
		&alice,
		Method::POST,
		&format!("/api/tenant-apps/{APP}/serving-version"),
		json!({ "version": "1.0.0" }),
	)
	.await;
	assert_eq!(status, 200, "{body}");

	// Only Node A approves the app: nothing places it in B or opens it there.
	let in_node = |node: &str| json!({ "app_id": APP, "scope": "node", "node": node, "name": "Board", "settings": {} });
	let (status, body) = place(&env, &alice, in_node(&b)).await;
	assert_eq!(
		(status, &body["code"]),
		(409, &json!("APP_NOT_APPROVED")),
		"{body}"
	);
	let (status, body) = place(
		&env,
		&alice,
		json!({ "app_id": APP, "scope": "tenant", "allowed_nodes": [a, b], "name": "Both", "settings": {} }),
	)
	.await;
	assert_eq!(
		(status, &body["code"]),
		(400, &json!("NODE_NOT_APPROVED")),
		"{body}"
	);
	let (status, everywhere) = place(
		&env,
		&alice,
		json!({ "app_id": APP, "scope": "tenant", "name": "Everywhere", "settings": {} }),
	)
	.await;
	assert_eq!(status, 201, "{everywhere}");
	let (status, in_a) = place(&env, &alice, in_node(&a)).await;
	assert_eq!(status, 201, "{in_a}");

	let pages = Pages::start(&env).await;
	let ticket = async |person: &BrowserPerson, placement: &Value| {
		let id = placement["id"].as_str().unwrap();
		call(
			&env,
			person,
			Method::POST,
			&format!("/api/app-placements/{id}/ticket"),
			json!({ "path": "/" }),
		)
		.await
	};
	let listed = async |person: &BrowserPerson| {
		let (status, body) = call(
			&env,
			person,
			Method::GET,
			"/api/app-placements",
			Value::Null,
		)
		.await;
		assert_eq!(status, 200, "{body}");
		body.as_array().unwrap().len()
	};
	// Bob reads B alone, so the app is not there for him.
	assert_eq!(ticket(&bob, &everywhere).await.0, 403);
	assert_eq!(listed(&bob).await, 0);
	records(&env, "bob", &b).await.unwrap_err();
	records(&env, "carol", &b).await.unwrap_err();
	assert_eq!(records(&env, "carol", &a).await, Ok(1));

	// Carol opens A, and leaves another ticket for later.
	let (status, opened) = ticket(&carol, &in_a).await;
	assert_eq!(status, 200, "{opened}");
	let in_a_page = pages.open(&opened).await;
	let [file, write, notices] = in_a_page.statuses().await;
	assert_eq!((file, notices), (200, 200));
	assert_ne!(write, 403, "a reader's request reaches the app");
	let mut live = in_a_page.send(Method::GET, "/_aidash/events").await;
	let (status, unused) = ticket(&carol, &in_a).await;
	assert_eq!(status, 200, "{unused}");

	// B is approved and A withdrawn: whoever has A open loses it, and B works.
	approve(&env, &alice, &b, true, &[]).await;
	approve(&env, &alice, &a, false, &[]).await;
	assert_eq!(in_a_page.statuses().await, [403; 3]);
	assert_eq!(pages.open(&unused).await.statuses().await, [403; 3]);
	assert_eq!(ticket(&carol, &in_a).await.0, 403);
	records(&env, "carol", &a).await.unwrap_err();
	tokio::time::timeout(Duration::from_secs(60), async {
		while let Ok(Some(_)) = live.chunk().await {}
	})
	.await
	.expect("the open page is told nothing more");

	assert_eq!(records(&env, "bob", &b).await, Ok(1));
	let (status, in_b) = place(&env, &alice, in_node(&b)).await;
	assert_eq!(status, 201, "{in_b}");
	let mut open = Vec::new();
	for placement in [&everywhere, &in_b] {
		let (status, opened) = ticket(&bob, placement).await;
		assert_eq!(status, 200, "{opened}");
		let page = pages.open(&opened).await;
		let [file, write, notices] = page.statuses().await;
		assert_eq!((file, notices), (200, 200));
		assert_ne!(write, 403);
		open.push(page);
	}
	// Alice still sees the Placement she manages in A, to remove or repair it.
	assert_eq!((listed(&bob).await, listed(&alice).await), (2, 3));

	// The approval of B is narrowed to Carol: Bob loses his pages at once.
	approve(&env, &alice, &b, true, &["carol"]).await;
	for page in &open {
		assert_eq!(page.statuses().await, [403; 3]);
	}
	assert_eq!(ticket(&bob, &in_b).await.0, 403);
	records(&env, "bob", &b).await.unwrap_err();
	assert_eq!(records(&env, "carol", &b).await, Ok(1));
	assert_eq!(ticket(&carol, &in_b).await.0, 200);
	// Nor may a Placement name anybody the approval does not.
	let mut wider = in_node(&b);
	wider["viewer_restriction"] = json!({ "subjects": ["bob"], "groups": [] });
	let (status, body) = place(&env, &alice, wider).await;
	assert_eq!(
		(status, &body["code"]),
		(400, &json!("VIEWERS_NOT_APPROVED")),
		"{body}"
	);
}
