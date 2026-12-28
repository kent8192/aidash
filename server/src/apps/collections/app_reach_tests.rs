//! The Nodes and people of an app's Catalog Approvals bound everything the app
//! does (#1654 decision 7, #1658 decisions 9, 27 and 28, #1866 decision 16):
//! its Placements, tickets, pages, events and what its token reads. They are
//! read on every use, so a withdrawal reaches whoever has the app open.
#![allow(clippy::disallowed_methods)] // Fixtures inspect rows outside a tenancy scope.

use super::scope_token;
use super::service::{self, CallContext, RecordsCaller};
use super::tests::{BrowserPerson, TestEnv, full_policy};
use crate::apps::execution::{
	repositories::previews::Gateway,
	serializers::preview::{DEFAULT_POD_PORT, PreviewConfig},
	test_database::{DatabaseFuture, database},
};
use crate::apps::tenant_apps::reach;
use crate::database::test_root;
use aidash_domain::app_api::{
	AppCallerKind, AppCallerScope, AppTokenClaims, DeclaredEffect, DeclaredEffects, PlacementScope,
};
use aidash_domain::nodes::NodeName;
use aidash_domain::registry::EntityRef;
use reqwest::Method;
use rstest::rstest;
use serde_json::{Value, json};
use std::{collections::BTreeMap, sync::Arc, time::Duration};
use uuid::Uuid;

const TENANT: &str = "acme";
const APP: &str = "acme.board";
const BUILT_IN: &str = "aidash.collection-view";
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
				// The gateway keeps one connection to one app's origin.
				.pool_max_idle_per_host(0)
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
			.header("origin", format!("https://{}", url.host_str().unwrap()))
			.header("sec-fetch-site", "same-origin");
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

/// The token of the app's own server, as wide as an earlier approval allowed.
fn claims(placement: &Value, subject: &str) -> AppTokenClaims {
	AppTokenClaims {
		tenant: TENANT.into(),
		subject: subject.into(),
		caller_kind: AppCallerKind::ViewerToken,
		app_version_id: Some(Uuid::now_v7()),
		app: Some(EntityRef {
			id: placement["app_id"].as_str().unwrap_or(APP).into(),
			version: "1.0.0".into(),
		}),
		placement: Some(PlacementScope::Tenant {
			placement_id: Some(serde_json::from_value(placement["id"].clone()).unwrap()),
			allowed_nodes: None,
		}),
		placement_settings: json!({}),
		node: None,
		declared_effects: DeclaredEffects::new([
			DeclaredEffect::RecordsRead,
			DeclaredEffect::RecordsWrite,
		]),
		run_id: None,
		run_task_id: None,
		duty_id: None,
		script_tool_version: None,
		invocation_id: None,
		exp: (chrono::Utc::now() + chrono::Duration::minutes(10)).timestamp(),
	}
}

/// The token of a Script tool that alice's Run calls, brought by `app` if any.
fn script_claims(run: &aidash_domain::Run, node: &str, app: Option<&str>) -> AppTokenClaims {
	AppTokenClaims {
		caller_kind: AppCallerKind::ScriptRun,
		app_version_id: None,
		app: app.map(|id| EntityRef {
			id: id.into(),
			version: "1.0.0".into(),
		}),
		placement: None,
		node: Some(NodeName::parse(node).unwrap()),
		run_id: Some(run.id),
		run_task_id: Some(run.task_id),
		script_tool_version: Some("tool@1.0.0".into()),
		invocation_id: Some(Uuid::now_v7()),
		..claims(&json!({ "id": Uuid::now_v7() }), "alice")
	}
}

/// What the App API gives the holder of `claims`: the settings of the Placement
/// `id`, or of its own without one, and the key of the app for this person.
async fn settings_and_key(
	env: &TestEnv,
	claims: &AppTokenClaims,
	id: Option<&Value>,
) -> [Value; 2] {
	let token = scope_token::mint(&env.federation, claims).unwrap();
	let answer: Value = env
		.http
		.post(format!("{}/api/app", env.server.url))
		.bearer_auth(token)
		.json(&json!({
			"query": "query($id: ID) { me { appKey } placementSettings(id: $id) { settings } }",
			"variables": { "id": id },
		}))
		.send()
		.await
		.unwrap()
		.json()
		.await
		.unwrap();
	assert!(answer["errors"].is_null(), "{answer}");
	let data = &answer["data"];
	[
		data["placementSettings"]["settings"].clone(),
		data["me"]["appKey"].clone(),
	]
}

/// What the app's own server reads of `node` through `placement`.
async fn records(
	env: &TestEnv,
	placement: &Value,
	subject: &str,
	node: &str,
) -> Result<u64, String> {
	let token = scope_token::mint(&env.federation, &claims(placement, subject)).unwrap();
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
	let package = json!({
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
	});
	let (status, body) = call(
		&env,
		&alice,
		Method::POST,
		"/api/tenant-apps/install",
		package.clone(),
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
	records(&env, &everywhere, "bob", &b).await.unwrap_err();
	records(&env, &everywhere, "carol", &b).await.unwrap_err();
	assert_eq!(records(&env, &everywhere, "carol", &a).await, Ok(1));
	// A token names a Placement that is there, and reaches no further than it.
	let nowhere = json!({ "id": Uuid::now_v7() });
	records(&env, &nowhere, "carol", &a).await.unwrap_err();
	records(&env, &in_a, "bob", &b).await.unwrap_err();

	// Requests the boundary let in while A was approved, which have not read or
	// written yet when the approval of A goes.
	let admitted = crate::database::provider_io::test_root(async |outside| {
		reach::current_scope(
			outside,
			&env.federation.store,
			&alice.identity,
			claims(&everywhere, "alice").into_scope(),
		)
		.await
	})
	.await
	.unwrap();
	assert!(admitted.require_node(&NodeName::parse(&a).unwrap()).is_ok());
	let context = CallContext::default();
	let on_a = async |scope: &AppCallerScope| {
		let caller = |reads| RecordsCaller::app(&alice.identity, &context, Some(scope), reads);
		let listed = test_root(async |outside| {
			service::list_collections(outside, &env.federation, caller(true), &a, false).await
		})
		.await
		.map(|found| found.len());
		let written = test_root(async |outside| {
			service::create_collection(outside, &env.federation, caller(false), &a, "late", None)
				.await
		})
		.await;
		(listed.map_err(|error| error.to_string()), written.is_ok())
	};
	let caller = RecordsCaller::app(&alice.identity, &context, Some(&admitted), true);
	let listed_now = test_root(async |outside| {
		service::list_collections(outside, &env.federation, caller, &a, false).await
	})
	.await;
	assert_eq!(listed_now.unwrap().len(), 1);

	// A trial of another version opens in B, although the version in service is
	// approved in A alone.
	let mut next = package.clone();
	next["manifest"]["version"] = json!("1.1.0");
	let (status, body) = call(&env, &alice, Method::POST, "/api/tenant-apps/install", next).await;
	assert_eq!(status, 201, "{body}");
	let (status, trial) = call(
		&env,
		&alice,
		Method::POST,
		&format!("/api/tenant-apps/{APP}/versions/1.1.0/trial"),
		json!({ "node": b }),
	)
	.await;
	assert_eq!(status, 200, "{trial}");
	let (status, opened) = ticket(&alice, &trial).await;
	assert_eq!(status, 200, "{opened}");
	let trial_page = pages.open(&opened).await;
	let file = trial_page.send(Method::GET, "/static/app.css").await;
	assert_eq!(file.status(), 200);
	assert_eq!(ticket(&carol, &trial).await.0, 404);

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
	let (listed_late, written_late) = on_a(&admitted).await;
	assert!(listed_late.is_err(), "{listed_late:?}");
	assert!(!written_late);
	let late = env
		.count("SELECT COUNT(*) FROM collections WHERE name = 'late'")
		.await;
	assert_eq!(late, 0);
	// Alice herself, without the app, still works in A.
	let own = test_root(async |outside| {
		service::list_collections(outside, &env.federation, &alice.identity, &a, false).await
	})
	.await;
	assert_eq!(own.unwrap().len(), 1);
	assert_eq!(in_a_page.statuses().await, [403; 3]);
	assert_eq!(pages.open(&unused).await.statuses().await, [403; 3]);
	assert_eq!(ticket(&carol, &in_a).await.0, 403);
	records(&env, &everywhere, "carol", &a).await.unwrap_err();
	tokio::time::timeout(Duration::from_secs(60), async {
		while let Ok(Some(_)) = live.chunk().await {}
	})
	.await
	.expect("the open page is told nothing more");

	assert_eq!(records(&env, &everywhere, "bob", &b).await, Ok(1));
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
	records(&env, &everywhere, "bob", &b).await.unwrap_err();
	assert_eq!(records(&env, &everywhere, "carol", &b).await, Ok(1));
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

	// No approval bounds a built-in app, but its Placement does: a token serves
	// only whom it admits, where it is, and only while it is there.
	let view = json!({
		"app_id": BUILT_IN, "scope": "node", "node": b, "name": "Invoices",
		"settings": { "view": "table", "collection": "invoices" },
	});
	let (status, shown) = place(&env, &alice, view.clone()).await;
	assert_eq!(status, 201, "{shown}");
	assert_eq!(records(&env, &shown, "bob", &b).await, Ok(1));

	// A Script tool the built-in app brought has no Placement. It reads the
	// settings of one of its own app, and gets the key its page gets.
	let (_, run) = env.seed_run(TENANT, &a, &alice).await;
	let (own, other) = (&shown["id"], &in_b["id"]);
	let brought = script_claims(&run, &a, Some(BUILT_IN));
	let [settings, key] = settings_and_key(&env, &brought, Some(own)).await;
	assert_eq!(settings, view["settings"]);
	assert!(key.is_string(), "{key}");
	let page = claims(&shown, "alice");
	assert_eq!(
		settings_and_key(&env, &page, None).await,
		[settings, key.clone()]
	);
	// Neither names a Placement of another app, nor a page any but its own.
	for caller in [&brought, &page] {
		let [settings, _] = settings_and_key(&env, caller, Some(other)).await;
		assert_eq!(settings, Value::Null);
	}
	let [_, carols] = settings_and_key(&env, &claims(&shown, "carol"), None).await;
	assert!(carols.is_string() && carols != key, "{carols}");
	// Only built-in apps have either.
	for app in [None, Some(APP)] {
		let tool = script_claims(&run, &a, app);
		assert_eq!(
			settings_and_key(&env, &tool, Some(own)).await,
			[Value::Null, Value::Null]
		);
	}
	let [_, none] = settings_and_key(&env, &claims(&in_b, "carol"), None).await;
	assert_eq!(none, Value::Null);
	records(&env, &shown, "carol", &a).await.unwrap_err();
	let id = shown["id"].as_str().unwrap();
	sqlx::query("UPDATE app_placements SET viewer_restriction = $2 WHERE id = $1::uuid")
		.bind(id)
		.bind(json!({ "mode": "restricted", "subjects": ["carol"], "groups": [] }))
		.execute(env.driver())
		.await
		.unwrap();
	records(&env, &shown, "bob", &b).await.unwrap_err();
	assert_eq!(records(&env, &shown, "carol", &b).await, Ok(1));
	// A Script of the built-in app tells the settings only to whom it opens for.
	let [settings, _] = settings_and_key(&env, &brought, Some(own)).await;
	assert_eq!(settings, Value::Null, "alice is not among its viewers");
	let (_, run) = env.seed_run(TENANT, &a, &carol).await;
	let carols = AppTokenClaims {
		subject: "carol".into(),
		..script_claims(&run, &a, Some(BUILT_IN))
	};
	let [settings, _] = settings_and_key(&env, &carols, Some(own)).await;
	assert_eq!(settings, view["settings"]);
	// Taking the Placement away waits for a request it already let through.
	let scope = claims(&shown, "carol").into_scope();
	let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
	let (release_tx, release_rx) = tokio::sync::oneshot::channel();
	let holder_store = env.federation.store.clone();
	let holder_id = carol.identity.clone();
	let holder = tokio::spawn(async move {
		crate::database::provider_io::test_root(async |outside| {
			let admitted = reach::current_scope(outside, &holder_store, &holder_id, scope)
				.await
				.unwrap();
			let working = crate::database::native::Open::with(outside, async |opening| {
				service::open_app_access(&opening, &holder_store, &holder_id, &admitted).await
			})
			.await
			.unwrap();
			let _ = ready_tx.send(());
			let _ = release_rx.await;
			working.finish(Ok(())).await.unwrap();
		})
		.await;
	});
	ready_rx.await.unwrap();
	let path = format!("/api/app-placements/{id}");
	let removal = call(&env, &alice, Method::DELETE, &path, Value::Null);
	let mut removal = std::pin::pin!(removal);
	tokio::time::timeout(Duration::from_secs(1), &mut removal)
		.await
		.expect_err("the Placement went while a request was using it");
	let _ = release_tx.send(());
	holder.await.unwrap();
	let (status, body) = removal.await;
	assert!((200..300).contains(&status), "{status} {body}");
	records(&env, &shown, "carol", &b).await.unwrap_err();
}
