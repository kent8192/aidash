//! Apps in the Marketplace over the public routes (#1658 decisions 34, 35, 41
//! and 42): one Tenant publishes, another takes in, customizes and merges, and
//! a Recall reaches both.
#![allow(clippy::disallowed_methods)] // Fixtures seed rows outside a tenancy scope.

use super::app_agents_tests::{APP, call, package};
use super::app_trials_tests::until_waiting;
use super::tests::{BrowserPerson, TestEnv, full_policy};
use crate::apps::execution::test_database::{DatabaseFuture, database};
use crate::apps::tenant_apps::{builtins, repository, tools};
use crate::authorization::identity::SubjectIdentity;
use crate::database::provider_io;
use rstest::rstest;
use serde_json::{Value, json};
use uuid::Uuid;

const CUSTOM: &str = "globex.invoices";

async fn get(env: &TestEnv, person: &BrowserPerson, path: &str) -> (u16, Value) {
	call(env, person, reqwest::Method::GET, path, Value::Null).await
}

async fn post(env: &TestEnv, person: &BrowserPerson, path: &str, body: Value) -> (u16, Value) {
	call(env, person, reqwest::Method::POST, path, body).await
}

/// A package without Agent places, whose server says `text`.
fn app(id: &str, version: &str, text: &str) -> Value {
	let mut bundle = package(version);
	bundle["manifest"]["id"] = json!(id);
	bundle["manifest"]["agents"] = json!([]);
	bundle["files"]["server.ts"] = json!(format!("export default {{}}; // {text}"));
	bundle["files"]["views/list.ts"] = json!("export const title = \"Invoices\";");
	bundle
}

async fn install(env: &TestEnv, person: &BrowserPerson, bundle: Value) {
	let (status, body) = post(env, person, "/api/tenant-apps/install", bundle).await;
	assert_eq!(status, 201, "{body}");
}

/// Publishes a version and shares it with `tenants`.
async fn publish(
	env: &TestEnv,
	person: &BrowserPerson,
	version: &str,
	customizable: bool,
	tenants: &[&str],
) -> Value {
	let input = json!({
		"author": "Acme", "customizable": customizable, "idempotency_key": Uuid::now_v7(),
	});
	let path = format!("/api/tenant-apps/{APP}/versions/{version}/publish");
	let (status, published) = post(env, person, &path, input).await;
	assert_eq!(status, 200, "{published}");
	let key = published["key"].as_str().unwrap();
	let (status, detail) = get(env, person, &format!("/api/marketplace/packages/{key}")).await;
	assert_eq!(status, 200, "{detail}");
	assert_eq!(detail["summary"]["kind"], "app");
	let (status, body) = call(
		env,
		person,
		reqwest::Method::PUT,
		&format!("/api/marketplace/packages/{key}/audience"),
		json!({ "expected_revision": detail["audience"]["revision"], "tenants": tenants }),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	published
}

async fn take_in(env: &TestEnv, person: &BrowserPerson, listing: &Value) -> (u16, Value) {
	post(
		env,
		person,
		&format!(
			"/api/marketplace/packages/{}/app",
			listing["key"].as_str().unwrap()
		),
		json!({ "digest": listing["digest"] }),
	)
	.await
}

async fn version_of(env: &TestEnv, person: &BrowserPerson, app: &str, version: &str) -> Value {
	let (status, body) = get(env, person, &format!("/api/tenant-apps/{app}")).await;
	assert_eq!(status, 200, "{body}");
	body["versions"]
		.as_array()
		.unwrap()
		.iter()
		.find(|found| found["version"] == version)
		.unwrap_or_else(|| panic!("no version {version}: {body}"))
		.clone()
}

/// What tool `name` answers the Configurator who acts for `person`.
async fn configurator(
	env: &TestEnv,
	person: &BrowserPerson,
	name: &str,
	input: Value,
) -> aidash_application::Result<Value> {
	let shipped = builtins::shipped().unwrap();
	provider_io::run_owner(provider_io::run_root(async |outside| {
		tools::perform(
			outside,
			&env.federation,
			&person.identity,
			shipped,
			name,
			input,
		)
		.await
	}))
	.await
}

/// The person as the Deployment Administrator.
async fn administrator(env: &TestEnv, person: &BrowserPerson) -> BrowserPerson {
	sqlx::query(
		"INSERT INTO dashboard_deployment_administrator_grants (identity_id) \
		 SELECT id FROM dashboard_identities WHERE subject = $1",
	)
	.bind(&person.secret)
	.execute(env.driver())
	.await
	.unwrap();
	BrowserPerson {
		secret: person.secret.clone(),
		context: "deployment_administrator".into(),
		identity: SubjectIdentity {
			http_session: None,
			credential_id: person.identity.credential_id,
			tenant: person.identity.tenant.clone(),
			subject: person.identity.subject.clone(),
		},
	}
}

#[rstest]
#[tokio::test]
async fn a_published_app_is_taken_in_customized_merged_and_recalled(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let (_, acme) = env
		.seed_tenant_with_policy("acme", full_policy("acme", &["alice"]))
		.await;
	let alice = env.browser_person(&acme, "acme", "alice").await;
	let (_, globex) = env
		.seed_tenant_with_policy("globex", full_policy("globex", &["gina"]))
		.await;
	let gina = env.browser_person(&globex, "globex", "gina").await;

	// Published, it is the publisher's Tenant's alone until it is shared.
	install(&env, &alice, app(APP, "1.0.0", "one")).await;
	let first = publish(&env, &alice, "1.0.0", true, &["acme"]).await;
	let (status, body) = take_in(&env, &gina, &first).await;
	assert!(matches!(status, 403 | 404), "{status} {body}");
	install(&env, &alice, app(APP, "1.0.1", "one")).await;
	let shared = publish(&env, &alice, "1.0.1", true, &["acme", "globex"]).await;

	// The reviewed digest is what is taken in, and it waits for approval.
	let mut other = shared.clone();
	other["digest"] = json!("sha256:other");
	let (status, body) = take_in(&env, &gina, &other).await;
	assert_eq!(status, 409, "{body}");
	let (status, body) = take_in(&env, &gina, &shared).await;
	assert_eq!(status, 201, "{body}");
	let taken = version_of(&env, &gina, APP, "1.0.1").await;
	assert_eq!(taken["approved"], false);
	assert_eq!(taken["listing"]["key"], shared["key"]);
	assert_eq!(taken["listing"]["owner_tenant"], "acme");
	// What came from the Marketplace is not published again.
	let (status, body) = post(
		&env,
		&gina,
		&format!("/api/tenant-apps/{APP}/versions/1.0.1/publish"),
		json!({ "author": "Globex", "idempotency_key": Uuid::now_v7() }),
	)
	.await;
	assert_eq!(status, 400, "{body}");
	// The app id belongs to its Listing now.
	let (status, body) = post(
		&env,
		&gina,
		"/api/tenant-apps/install",
		app(APP, "2.0.0", "mine"),
	)
	.await;
	assert_eq!(status, 409, "{body}");
	assert_eq!(body["code"], "APP_ID_TAKEN", "{body}");

	// Customized under an id of its own, it hears of the original's next version.
	let mut custom = app(CUSTOM, "1.0.0", "one");
	custom["files"]["views/list.ts"] = json!("export const title = \"Globex invoices\";");
	custom["customized_from"] = json!(format!("{APP}@1.0.1"));
	install(&env, &gina, custom).await;
	let (_, body) = get(&env, &gina, &format!("/api/tenant-apps/{CUSTOM}")).await;
	assert_eq!(body["upstream_update"], Value::Null, "{body}");
	install(&env, &alice, app(APP, "1.1.0", "two")).await;
	let next = publish(&env, &alice, "1.1.0", true, &["acme", "globex"]).await;
	let (_, body) = get(&env, &gina, &format!("/api/tenant-apps/{CUSTOM}")).await;
	assert_eq!(
		body["upstream_update"],
		json!({
			"app_id": APP, "from": "1.0.1", "latest": "1.1.0",
			"listing": next["key"], "mergeable": true,
		}),
		"{body}"
	);

	// The Configurator's merge takes what only the original changed and keeps
	// what only this Tenant changed; it stores nothing. Both sides have a
	// manifest of their own, so that one is always left to compare.
	let merged = configurator(
		&env,
		&gina,
		"app_scaffold",
		json!({ "source": "upstream", "app_id": CUSTOM }),
	)
	.await
	.unwrap();
	assert_eq!(merged["customized_from"], format!("{APP}@1.1.0"));
	assert_eq!(merged["taken"], json!(["server.ts"]), "{merged}");
	let conflicts: Vec<&Value> = merged["conflicts"]
		.as_array()
		.unwrap()
		.iter()
		.map(|conflict| &conflict["path"])
		.collect();
	assert_eq!(conflicts, ["app.json"], "{merged}");
	assert!(
		merged["files"]["views/list.ts"]
			.as_str()
			.unwrap()
			.contains("Globex")
	);
	assert_eq!(merged["manifest"]["version"], "1.0.1");
	configurator(
		&env,
		&gina,
		"app_register",
		json!({
			"manifest": merged["manifest"], "files": merged["files"],
			"customized_from": merged["customized_from"],
		}),
	)
	.await
	.unwrap();
	let (_, body) = get(&env, &gina, &format!("/api/tenant-apps/{CUSTOM}")).await;
	assert_eq!(body["upstream_update"], Value::Null, "{body}");

	// A Recall is the Deployment Administrator's, and withdraws it everywhere.
	let path = format!(
		"/api/marketplace/packages/{}/recall",
		shared["key"].as_str().unwrap()
	);
	let reason = json!({ "reason": "It leaks data." });
	let (status, body) = post(&env, &alice, &path, reason.clone()).await;
	assert_eq!(status, 403, "{body}");
	let admin = administrator(&env, &alice).await;
	let (status, body) = post(&env, &admin, &path, reason).await;
	assert_eq!(status, 200, "{body}");
	for person in [&alice, &gina] {
		let version = version_of(&env, person, APP, "1.0.1").await;
		assert_eq!(version["withdrawn"], true, "{version}");
	}
	// Nothing new starts from a recalled version.
	let mut late = app("globex.late", "1.0.0", "one");
	late["customized_from"] = json!(format!("{APP}@1.0.1"));
	let (status, body) = post(&env, &gina, "/api/tenant-apps/install", late).await;
	assert_eq!(status, 409, "{body}");
	assert_eq!(body["code"], "ORIGINAL_WITHDRAWN", "{body}");
	let kept = version_of(&env, &gina, CUSTOM, "1.0.1").await;
	assert_eq!(kept["withdrawn"], false);
	let (status, body) = take_in(&env, &gina, &shared).await;
	assert_eq!(status, 400, "{body}");
	assert!(body.to_string().contains("APP_RECALLED"), "{body}");
}

#[rstest]
#[tokio::test]
async fn a_listing_that_allows_no_customization_is_only_used_as_it_is(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let (_, acme) = env
		.seed_tenant_with_policy("acme", full_policy("acme", &["alice"]))
		.await;
	let alice = env.browser_person(&acme, "acme", "alice").await;
	let (_, globex) = env
		.seed_tenant_with_policy("globex", full_policy("globex", &["gina"]))
		.await;
	let gina = env.browser_person(&globex, "globex", "gina").await;
	install(&env, &alice, app(APP, "1.0.0", "one")).await;
	let listing = publish(&env, &alice, "1.0.0", false, &["acme", "globex"]).await;
	let (status, body) = take_in(&env, &gina, &listing).await;
	assert_eq!(status, 201, "{body}");
	let mut custom = app(CUSTOM, "1.0.0", "one");
	custom["customized_from"] = json!(format!("{APP}@1.0.0"));
	let (status, body) = post(&env, &gina, "/api/tenant-apps/install", custom).await;
	assert_eq!(status, 400, "{body}");
	assert_eq!(body["code"], "NOT_CUSTOMIZABLE", "{body}");

	// The publisher's own app with a secret in it is not published.
	let mut leaking = app(APP, "1.0.1", "one");
	leaking["files"]["server.ts"] = json!(format!("// -----BEGIN {} KEY-----", "PRIVATE"));
	install(&env, &alice, leaking).await;
	let (status, body) = post(
		&env,
		&alice,
		&format!("/api/tenant-apps/{APP}/versions/1.0.1/publish"),
		json!({ "author": "Acme", "idempotency_key": Uuid::now_v7() }),
	)
	.await;
	assert_eq!(status, 400, "{body}");
}

/// What the Registry keeps under the id of [`APP`] in `globex`.
async fn stored(env: &TestEnv) -> Vec<(String, String, String)> {
	sqlx::query_as(
		"SELECT version, kind, metadata::text FROM registry \
		 WHERE tenant = 'globex' AND id = $1 ORDER BY version",
	)
	.bind(APP)
	.fetch_all(env.driver())
	.await
	.unwrap()
}

async fn approve(
	env: &TestEnv,
	person: &BrowserPerson,
	tenant: &str,
	node: &str,
	version: &str,
) -> (u16, Value) {
	let path = format!("/api/authorization/{tenant}/catalog");
	let input = json!({
		"node": node, "entry": { "id": APP, "version": version },
		"expected_revision": 0, "enabled": true,
	});
	post(env, person, &path, input).await
}

#[derive(Clone, Copy, Debug)]
enum Origin {
	File(&'static str),
	Listing,
}

#[rstest]
#[case::one_version_twice(Origin::File("1.0.0"), Origin::File("1.0.0"), Some("VERSION_EXISTS"))]
#[case::two_versions_of_one_place(Origin::File("1.0.0"), Origin::File("1.1.0"), None)]
#[case::a_file_and_a_listing(Origin::File("2.0.0"), Origin::Listing, Some("APP_ID_TAKEN"))]
#[case::a_listing_and_a_file(Origin::Listing, Origin::File("2.0.0"), Some("APP_ID_TAKEN"))]
#[tokio::test]
async fn versions_registered_at_once_keep_one_origin(
	#[from(database)] database: DatabaseFuture,
	#[case] first: Origin,
	#[case] second: Origin,
	#[case] refused: Option<&str>,
) {
	let env = TestEnv::new(database.await).await;
	let (_, acme) = env
		.seed_tenant_with_policy("acme", full_policy("acme", &["alice"]))
		.await;
	let alice = env.browser_person(&acme, "acme", "alice").await;
	let (node, globex) = env
		.seed_tenant_with_policy("globex", full_policy("globex", &["gina"]))
		.await;
	let gina = env.browser_person(&globex, "globex", "gina").await;
	install(&env, &alice, app(APP, "1.0.0", "listed")).await;
	let listing = publish(&env, &alice, "1.0.0", true, &["acme", "globex"]).await;

	// Both requests passed their first check and wait to store their version.
	let mut barrier = env.database.begin_fixture().await;
	repository::lock_app(&mut *barrier, "globex", APP)
		.await
		.unwrap();
	let register = async |from: Origin, text: &str, before: i64| {
		until_waiting(&env, before).await;
		match from {
			Origin::File(version) => {
				let bundle = app(APP, version, text);
				post(&env, &gina, "/api/tenant-apps/install", bundle).await
			}
			Origin::Listing => take_in(&env, &gina, &listing).await,
		}
	};
	let (won, lost, ()) = tokio::join!(
		register(first, "first", 0),
		register(second, "second", 1),
		async {
			until_waiting(&env, 2).await;
			barrier.commit().await.unwrap();
		},
	);
	assert_eq!(won.0, 201, "{}", won.1);
	let kept = stored(&env).await;
	let Some(refused) = refused else {
		assert_eq!(lost.0, 201, "{}", lost.1);
		assert_eq!(kept.len(), 2);
		return;
	};
	assert_eq!(
		(lost.0, &lost.1["code"]),
		(409, &json!(refused)),
		"{}",
		lost.1
	);
	let [(version, _, metadata)] = kept.as_slice() else {
		panic!("one version is stored: {kept:?}");
	};
	let listed = matches!(first, Origin::Listing);
	assert!(metadata.contains(if listed { "// listed" } else { "// first" }));
	assert!(!metadata.contains("// second"));

	// Registering it again changes nothing an approval decided.
	let (status, body) = approve(&env, &gina, "globex", &node, version).await;
	assert_eq!(status, 200, "{body}");
	let approved = stored(&env).await;
	let (status, body) = register(first, "again", 0).await;
	assert_eq!(status, 409, "{body}");
	assert_eq!(stored(&env).await, approved);

	// The next version from the same place is welcome.
	let (status, body) = if listed {
		install(&env, &alice, app(APP, "1.1.0", "listed")).await;
		let next = publish(&env, &alice, "1.1.0", true, &["acme", "globex"]).await;
		take_in(&env, &gina, &next).await
	} else {
		post(
			&env,
			&gina,
			"/api/tenant-apps/install",
			app(APP, "3.0.0", "next"),
		)
		.await
	};
	assert_eq!(status, 201, "{body}");
	assert_eq!(stored(&env).await.len(), 2);
}

/// Puts an ordinary definition into the Registry of `globex`.
async fn define(env: &TestEnv, id: &str, version: &str, kind: &str) {
	let config = match kind {
		"tool" => json!({
			"registry_deployment": env.federation.config.deployment,
			"provider": "integration.http@1", "operation": "invoke",
			"default_alias": "mine", "tier": "integration", "narrow": {},
			"transport": {
				"transport": "http", "endpoint": "https://tools.example/mine",
				"replay": "read_only",
			},
		}),
		"model" => json!({
			"provider": "openai_compatible", "model_id": "fixture",
			"endpoint": "http://127.0.0.1:9/v1", "context_window": 128000,
			"provider_max_output_tokens": 4096, "modalities": ["text"], "cost": {},
		}),
		_ => json!({
			"model": { "id": "mine-model", "version": "1.0.0" },
			"instructions": "Wait", "bindings": [], "remove_default": [],
			"exposure": { "version": "deferred@1" },
		}),
	};
	sqlx::query(
		"INSERT INTO registry (tenant, id, version, kind, metadata) \
		 VALUES ('globex', $1, $2, $3, $4)",
	)
	.bind(id)
	.bind(version)
	.bind(kind)
	.bind(json!({
		"id": id, "version": version, "kind": kind, "name": { "en": "Mine" },
		"description": { "en": "Mine" }, "capabilities": [], "tags": [],
		"languages": [], "schema": {}, "config": config,
	}))
	.execute(env.driver())
	.await
	.unwrap();
}

#[rstest]
#[case::agent("agent")]
#[case::tool("tool")]
#[tokio::test]
async fn an_app_never_replaces_another_kind_of_definition(
	#[from(database)] database: DatabaseFuture,
	#[case] kind: &str,
) {
	let env = TestEnv::new(database.await).await;
	let (node, globex) = env
		.seed_tenant_with_policy("globex", full_policy("globex", &["gina"]))
		.await;
	let gina = env.browser_person(&globex, "globex", "gina").await;
	if kind == "agent" {
		define(&env, "mine-model", "1.0.0", "model").await;
	}
	define(&env, APP, "1.0.0", kind).await;
	let before = stored(&env).await;
	let bundle = app(APP, "1.0.0", "app");
	let (status, body) = post(&env, &gina, "/api/tenant-apps/install", bundle).await;
	assert_eq!(status, 409, "{body}");
	assert_eq!(body["code"], "REGISTRY_ID_TAKEN", "{body}");
	assert_eq!(stored(&env).await, before);

	// Nor does a tool an app bundles, which its approval registers.
	install(&env, &gina, app(APP, "1.1.0", "app")).await;
	sqlx::query(
		"UPDATE registry SET metadata = jsonb_set(jsonb_set(metadata, \
		 '{config,manifest,bundled_tools}', $2), '{config,bundled_tool_sources}', $3) \
		 WHERE tenant = 'globex' AND id = $1 AND kind = 'app'",
	)
	.bind(APP)
	.bind(json!([{
		"name": "count", "runtime": "python", "entry": "tools/count.py",
		"declared_effects": ["records:read"],
		"examples": [{ "name": "counts", "input": {}, "expected_output": {} }],
	}]))
	.bind(json!({ "tools/count.py": "print('{}')" }))
	.execute(env.driver())
	.await
	.unwrap();
	let tool = format!("{APP}.count");
	define(&env, &tool, "1.1.0", kind).await;
	let definition = async || -> (String, String) {
		sqlx::query_as(
			"SELECT kind, metadata::text FROM registry WHERE tenant = 'globex' AND id = $1",
		)
		.bind(&tool)
		.fetch_one(env.driver())
		.await
		.unwrap()
	};
	let before = definition().await;
	let (status, body) = approve(&env, &gina, "globex", &node, "1.1.0").await;
	assert_eq!(status, 409, "{body}");
	assert_eq!(definition().await, before);
	assert_eq!(
		version_of(&env, &gina, APP, "1.1.0").await["approved"],
		false
	);
}

#[rstest]
#[tokio::test]
async fn a_version_withdrawn_here_does_not_hide_the_one_before_it(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let (_, acme) = env
		.seed_tenant_with_policy("acme", full_policy("acme", &["alice"]))
		.await;
	let alice = env.browser_person(&acme, "acme", "alice").await;
	// Gil uses the Tenant's apps and does not administer it.
	let mut policy = full_policy("globex", &["gina", "gil"]);
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id": "gil-administers-nothing", "effect": "deny",
		"subjects": { "ids": ["gil"] }, "actions": ["policy.update"],
		"resources": { "kinds": ["*"] },
	}));
	let (_, globex) = env.seed_tenant_with_policy("globex", policy).await;
	let gina = env.browser_person(&globex, "globex", "gina").await;
	let gil = env.browser_person(&globex, "globex", "gil").await;
	let mut listings = Vec::new();
	for version in ["1.0.0", "2.0.0", "3.0.0"] {
		install(&env, &alice, app(APP, version, version)).await;
		listings.push(publish(&env, &alice, version, true, &["acme", "globex"]).await);
	}
	for listing in [&listings[0], &listings[2]] {
		let (status, body) = take_in(&env, &gina, listing).await;
		assert_eq!(status, 201, "{body}");
	}
	let mut custom = app(CUSTOM, "1.0.0", "1.0.0");
	custom["customized_from"] = json!(format!("{APP}@1.0.0"));
	install(&env, &gina, custom).await;
	let (status, body) = post(
		&env,
		&gina,
		&format!("/api/tenant-apps/{APP}/versions/3.0.0/withdraw"),
		json!({ "reason": "It is slow." }),
	)
	.await;
	assert_eq!(status, 204, "{body}");

	let path = format!("/api/tenant-apps/{CUSTOM}");
	let (_, body) = get(&env, &gina, &path).await;
	assert_eq!(
		body["upstream_update"],
		json!({
			"app_id": APP, "from": "1.0.0", "latest": "2.0.0",
			"listing": listings[1]["key"], "mergeable": true,
		}),
		"{body}"
	);
	let (status, body) = get(&env, &gil, &path).await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["upstream_update"], Value::Null, "{body}");

	let merged = configurator(
		&env,
		&gina,
		"app_scaffold",
		json!({ "source": "upstream", "app_id": CUSTOM }),
	)
	.await
	.unwrap();
	assert_eq!(merged["customized_from"], format!("{APP}@2.0.0"));
	assert!(
		merged["files"]["server.ts"]
			.as_str()
			.unwrap()
			.contains("// 2.0.0")
	);
	configurator(
		&env,
		&gina,
		"app_register",
		json!({
			"manifest": merged["manifest"], "files": merged["files"],
			"customized_from": merged["customized_from"],
		}),
	)
	.await
	.unwrap();
	let (_, body) = get(&env, &gina, &path).await;
	assert_eq!(body["upstream_update"], Value::Null, "{body}");
	let withdrawn = version_of(&env, &gina, APP, "3.0.0").await;
	assert_eq!(withdrawn["withdrawn"], true, "{withdrawn}");
}
