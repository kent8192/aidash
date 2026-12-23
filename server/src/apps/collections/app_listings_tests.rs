//! Apps in the Marketplace over the public routes (#1658 decisions 34, 35, 41
//! and 42): one Tenant publishes, another takes in, customizes and merges, and
//! a Recall reaches both.
#![allow(clippy::disallowed_methods)] // Fixtures seed rows outside a tenancy scope.

use super::app_agents_tests::{APP, call, package};
use super::tests::{BrowserPerson, TestEnv, full_policy};
use crate::apps::execution::test_database::{DatabaseFuture, database};
use crate::apps::tenant_apps::{builtins, tools};
use crate::authorization::identity::SubjectIdentity;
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
	let (node, globex) = env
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
	// what only this Tenant changed; it stores nothing.
	let (_, run) = env.seed_run("globex", &node, &gina).await;
	let shipped = builtins::shipped().unwrap();
	let merged = tools::execute(
		&env.federation,
		&run,
		shipped,
		"app_scaffold",
		json!({ "source": "upstream", "app_id": CUSTOM }),
	)
	.await
	.unwrap();
	assert_eq!(merged["customized_from"], format!("{APP}@1.1.0"));
	assert_eq!(merged["taken"], json!(["server.ts"]), "{merged}");
	assert_eq!(merged["conflicts"], json!([]), "{merged}");
	assert!(
		merged["files"]["views/list.ts"]
			.as_str()
			.unwrap()
			.contains("Globex")
	);
	assert_eq!(merged["manifest"]["version"], "1.0.1");
	tools::execute(
		&env.federation,
		&run,
		shipped,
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
