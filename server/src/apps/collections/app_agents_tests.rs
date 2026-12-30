//! The Agents of an app from its import to the loss of one: the Approval Review
//! lists the open place, its approver fills it in, the app asks that Agent, a
//! later version keeps the choice, and administrators learn of its loss (#1658
//! decisions 43 and 46).
#![allow(clippy::disallowed_methods)] // Fixtures seed rows outside a tenancy scope.

use super::scope_token;
use super::tests::{BrowserPerson, TestEnv, full_policy};
use crate::apps::execution::test_database::{DatabaseFuture, database};
use crate::authorization::Authorization;
use aidash_domain::app_api::{AppCallerKind, AppTokenClaims, DeclaredEffects, PlacementScope};
use aidash_domain::nodes::{NodeAddress, NodeName};
use aidash_domain::qualified_agent;
use aidash_domain::registry::EntityRef;
use aidash_domain::tenancy::TenantName;
use rstest::rstest;
use serde_json::{Value, json};
use uuid::Uuid;

pub(super) const TENANT: &str = "acme";
pub(super) const APP: &str = "acme.invoices";

pub(super) async fn call(
	env: &TestEnv,
	person: &BrowserPerson,
	method: reqwest::Method,
	path: &str,
	body: Value,
) -> (u16, Value) {
	let mut request = env
		.http
		.request(method.clone(), format!("{}{path}", env.server.url))
		.header("cookie", format!("__Host-aidash-session={}", person.secret))
		.header("origin", "https://127.0.0.1:8080")
		.header("x-aidash-csrf", person.secret.as_str())
		.header("x-aidash-context", person.context.as_str());
	if method != reqwest::Method::GET {
		request = request.json(&body);
	}
	let response = request.send().await.unwrap();
	let status = response.status().as_u16();
	(status, response.json().await.unwrap_or(Value::Null))
}

pub(super) fn package(version: &str) -> Value {
	json!({
		"manifest": {
			"schema_version": 1, "id": APP, "version": version, "name": "Invoices",
			"source": "marketplace", "entry": "server.ts",
			"declared_effects": ["records:read", "notify"],
			"agents": [{ "id": "check", "purpose": "Checks an invoice" }],
			"settings_schema": {
				"$schema": "https://json-schema.org/draft/2020-12/schema",
				"type": "object", "additionalProperties": false, "properties": {}
			}
		},
		"files": { "app.json": "{}", "server.ts": "export default {};" }
	})
}

fn item(review: &Value) -> &Value {
	review["items"]
		.as_array()
		.and_then(|items| items.iter().find(|item| item["reference"]["id"] == APP))
		.unwrap_or_else(|| panic!("the app is not reviewed: {review}"))
}

async fn review(env: &TestEnv, person: &BrowserPerson, node: &str, version: &str) -> Value {
	let path =
		format!("/api/authorization/{TENANT}/catalog/review?node={node}&entry={APP}@{version}");
	let (status, review) = call(env, person, reqwest::Method::GET, &path, Value::Null).await;
	assert_eq!(status, 200, "{review}");
	review
}

async fn approve(
	env: &TestEnv,
	person: &BrowserPerson,
	node: &str,
	review: &Value,
	agents: Value,
) -> (u16, Value) {
	let item = item(review);
	call(
		env,
		person,
		reqwest::Method::POST,
		&format!("/api/authorization/{TENANT}/catalog/review"),
		json!({
			"node": node,
			"root": review["root"],
			"closure_digest": review["closure_digest"],
			"items": [{
				"reference": item["reference"],
				"digest": item["digest"],
				"expected_revision": item["expected_revision"],
				"agents": agents,
			}],
		}),
	)
	.await
}

/// A Placement of the app for the whole Tenant, whatever version serves.
async fn placed(env: &TestEnv) -> Uuid {
	let id = Uuid::now_v7();
	sqlx::query(
		"INSERT INTO app_placements (id, tenant, app_id, source, scope, name, settings, \
		 revision, created_by, created_at, updated_by, updated_at) \
		 VALUES ($1, $2, $3, 'marketplace', 'tenant', 'Invoices', '{}', \
		 1, 'alice', now(), 'alice', now())",
	)
	.bind(id)
	.bind(TENANT)
	.bind(APP)
	.execute(env.driver())
	.await
	.unwrap();
	id
}

async fn app_agents(env: &TestEnv, node: &str, version: &str) -> Value {
	let placement = placed(env).await;
	let token = scope_token::mint(
		&env.federation,
		&AppTokenClaims {
			tenant: TENANT.into(),
			subject: "alice".into(),
			caller_kind: AppCallerKind::ViewerToken,
			app_version_id: Some(Uuid::now_v7()),
			app: Some(EntityRef {
				id: APP.into(),
				version: version.into(),
			}),
			placement: Some(PlacementScope::Tenant {
				placement_id: Some(placement),
				allowed_nodes: None,
			}),
			placement_settings: json!({}),
			node: None,
			// A token for a GET names no Agent; the query answers all the same.
			declared_effects: DeclaredEffects::default(),
			run_id: None,
			run_task_id: None,
			duty_id: None,
			script_tool_version: None,
			invocation_id: None,
			exp: (chrono::Utc::now() + chrono::Duration::minutes(10)).timestamp(),
		},
	)
	.unwrap();
	let answer: Value = env
		.http
		.post(format!("{}/api/app", env.server.url))
		.bearer_auth(token)
		.json(&json!({
			"query": "query($node: String!) { appAgents(node: $node) { id agent available reason } }",
			"variables": { "node": node },
		}))
		.send()
		.await
		.unwrap()
		.json()
		.await
		.unwrap();
	assert!(answer["errors"].is_null(), "{answer}");
	answer["data"]["appAgents"].clone()
}

async fn set_agent_approval(env: &TestEnv, person: &BrowserPerson, node: &str, enabled: bool) {
	set_approval(env, person, node, "checker", enabled).await;
}

pub(super) async fn set_approval(
	env: &TestEnv,
	person: &BrowserPerson,
	node: &str,
	entry: &str,
	enabled: bool,
) {
	let revision: i64 = sqlx::query_scalar(
		"SELECT COALESCE(MAX(revision), 0) FROM authorization_catalog \
		 WHERE tenant = $1 AND node = $2 AND entry_id = $3",
	)
	.bind(TENANT)
	.bind(node)
	.bind(entry)
	.fetch_one(env.driver())
	.await
	.unwrap();
	let (status, body) = call(
		env,
		person,
		reqwest::Method::POST,
		&format!("/api/authorization/{TENANT}/catalog"),
		json!({
			"node": node, "entry": { "id": entry, "version": "1.0.0" },
			"expected_revision": revision, "enabled": enabled, "scope": "node",
		}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
}

/// Registers the Agent `checker`, which nothing approves yet, with its Model.
pub(super) async fn register_checker(
	env: &TestEnv,
	auth: &Authorization,
	alice: &BrowserPerson,
	node: &str,
) {
	// An Agent works as a subject of its own, which the Tenant's policy names.
	let mut policy = full_policy(TENANT, &["alice"]);
	let address = NodeAddress {
		deployment: env.federation.config.deployment.clone(),
		node: NodeName::parse(node).unwrap(),
	};
	policy["subjects"][qualified_agent(&address, "checker", "1.0.0")] =
		json!({ "kind": "agent", "node": node });
	env.replace_policy(auth, TENANT, policy).await;
	for (kind, entry) in [
		(
			"model",
			json!({"id":"checker-model","version":"1.0.0","kind":"model",
				"name":{"en":"Model"},"description":{"en":"Fixture"},
				"config":{"provider":"openai_compatible","model_id":"fixture",
					"endpoint":"http://127.0.0.1:9/v1","context_window":128000,
					"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}}),
		),
		(
			"agent",
			json!({"id":"checker","version":"1.0.0","kind":"agent",
				"name":{"en":"Checker"},"description":{"en":"Checks invoices"},
				"config":{"model":{"id":"checker-model","version":"1.0.0"},
					"instructions":"Check","bindings":[],
					"remove_default":["file_search","file_read"],
					"exposure":{"version":"deferred@1"}}}),
		),
	] {
		sqlx::query(
			"INSERT INTO registry (tenant, id, version, kind, metadata) \
			 VALUES ($1, $2, '1.0.0', $3, $4)",
		)
		.bind(TENANT)
		.bind(entry["id"].as_str().unwrap())
		.bind(kind)
		.bind(&entry)
		.execute(env.driver())
		.await
		.unwrap();
	}
	let (status, body) = call(
		env,
		alice,
		reqwest::Method::POST,
		&format!("/api/authorization/{TENANT}/catalog"),
		json!({
			"node": node, "entry": { "id": "checker-model", "version": "1.0.0" },
			"expected_revision": 0, "enabled": true,
		}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
}

#[rstest]
#[tokio::test]
async fn an_approver_fills_in_the_agent_and_administrators_learn_of_its_loss(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let (node, auth) = env
		.seed_tenant_with_policy(TENANT, full_policy(TENANT, &["alice"]))
		.await;
	// Starting an Agent reads the built-in definitions a real Tenant is born with.
	crate::database::test_root(async |outside| {
		env.federation
			.registry
			.seed(outside, &TenantName::new(TENANT).unwrap())
			.await
	})
	.await
	.unwrap();
	let alice = env.browser_person(&auth, TENANT, "alice").await;
	register_checker(&env, &auth, &alice, &node).await;

	let install = |version: &'static str| {
		let (env, alice) = (&env, &alice);
		async move {
			let (status, body) = call(
				env,
				alice,
				reqwest::Method::POST,
				"/api/tenant-apps/install",
				package(version),
			)
			.await;
			assert_eq!(status, 201, "{body}");
		}
	};
	install("1.0.0").await;
	let (status, asked) = call(
		&env,
		&alice,
		reqwest::Method::POST,
		&format!("/api/authorization/{TENANT}/catalog/requests"),
		json!({ "node": node, "root": { "id": APP, "version": "1.0.0" }, "reason": "Need it" }),
	)
	.await;
	assert_eq!(status, 200, "{asked}");

	// The review says all the version may do and leaves the Agent open.
	let first = review(&env, &alice, &node, "1.0.0").await;
	assert_eq!(
		item(&first)["app"],
		json!({
			"effects": ["records:read", "notify"],
			"agents": [{ "id": "check", "purpose": "Checks an invoice" }],
			"builtin_agents": item(&first)["app"]["builtin_agents"],
			"tools": [],
		})
	);
	let built_in = item(&first)["app"]["builtin_agents"].as_array().unwrap();
	assert!(built_in.contains(&json!("aidash.general-assistant")));
	assert!(!built_in.contains(&json!("aidash.conductor")));

	// Neither an unfilled place nor an Agent this Node does not approve will do.
	for agents in [json!({}), json!({ "check": "checker" })] {
		let (status, body) = approve(&env, &alice, &node, &first, agents).await;
		assert_eq!(status, 400, "{body}");
	}
	assert_eq!(
		item(&review(&env, &alice, &node, "1.0.0").await)["approved"],
		false
	);

	set_agent_approval(&env, &alice, &node, true).await;
	let (status, body) = approve(&env, &alice, &node, &first, json!({ "check": "checker" })).await;
	assert_eq!(status, 200, "{body}");

	// Approving the app answers the request that asked for it.
	let (_, mine) = call(
		&env,
		&alice,
		reqwest::Method::GET,
		&format!("/api/authorization/{TENANT}/catalog/requests/mine?node={node}"),
		Value::Null,
	)
	.await;
	assert_eq!(mine["requests"][0]["state"], "fulfilled", "{mine}");

	let (status, body) = call(
		&env,
		&alice,
		reqwest::Method::POST,
		&format!("/api/tenant-apps/{APP}/serving-version"),
		json!({ "version": "1.0.0" }),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(
		app_agents(&env, &node, "1.0.0").await,
		json!([{ "id": "check", "agent": "checker", "available": true, "reason": null }])
	);

	// A later version keeps the choice, and nobody can choose again.
	install("1.1.0").await;
	let second = review(&env, &alice, &node, "1.1.0").await;
	assert_eq!(item(&second)["app"]["agents"][0]["kept"], "checker");
	let (status, body) = approve(&env, &alice, &node, &second, json!({ "check": "other" })).await;
	assert_eq!(status, 400, "{body}");
	let (status, body) = approve(&env, &alice, &node, &second, json!({})).await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(
		app_agents(&env, &node, "1.1.0").await[0]["agent"],
		"checker"
	);

	// The Agent stays approved, but it cannot work without its model.
	set_approval(&env, &alice, &node, "checker-model", false).await;
	assert_eq!(
		app_agents(&env, &node, "1.0.0").await,
		json!([{ "id": "check", "agent": "checker", "available": false, "reason": "NOT_APPROVED" }])
	);
	set_approval(&env, &alice, &node, "checker-model", true).await;
	assert_eq!(app_agents(&env, &node, "1.0.0").await[0]["available"], true);

	set_agent_approval(&env, &alice, &node, false).await;
	assert_eq!(
		app_agents(&env, &node, "1.0.0").await,
		json!([{ "id": "check", "agent": "checker", "available": false, "reason": "NOT_APPROVED" }])
	);
	let bell = env
		.graphql(
			&alice,
			"{ myNotifications { title body link sourceKind } }",
			json!({}),
		)
		.await;
	let notices = bell["data"]["myNotifications"].as_array().unwrap();
	assert_eq!(notices.len(), 2, "{bell}");
	assert!(
		notices.iter().any(|notice| notice["body"]
			.as_str()
			.unwrap()
			.contains("needs checker-model@1.0.0")),
		"{bell}"
	);
	assert_eq!(notices[0]["title"], "Invoices can no longer ask an Agent");
	assert_eq!(notices[0]["link"], "/settings?view=apps");

	// A withdrawn version is not approved again, by a review read before or after.
	let before = review(&env, &alice, &node, "1.0.0").await;
	let (status, body) = call(
		&env,
		&alice,
		reqwest::Method::POST,
		&format!("/api/tenant-apps/{APP}/versions/1.0.0/withdraw"),
		json!({ "reason": "Broken" }),
	)
	.await;
	assert!(status < 300, "{status} {body}");
	let after = review(&env, &alice, &node, "1.0.0").await;
	assert_ne!(before["closure_digest"], after["closure_digest"]);
	let (status, body) = approve(&env, &alice, &node, &before, json!({})).await;
	assert_eq!(status, 409, "{body}");
	let (status, body) = approve(&env, &alice, &node, &after, json!({})).await;
	assert_eq!(status, 400, "{body}");
	assert_eq!(body["error"], "APPROVAL_REVIEW_NO_CHANGE");
	// Nor once the Node approves it no longer.
	set_approval(&env, &alice, &node, APP, false).await;
	let gone = review(&env, &alice, &node, "1.0.0").await;
	let (status, body) = approve(&env, &alice, &node, &gone, json!({})).await;
	assert_eq!(status, 409, "{body}");
}

#[rstest]
#[tokio::test]
async fn a_built_in_agent_fills_a_place_without_an_approval(
	#[from(database)] database: DatabaseFuture,
) {
	const ASSISTANT: &str = "aidash.general-assistant";
	let env = TestEnv::new(database.await).await;
	let (node, auth) = env
		.seed_tenant_with_policy(TENANT, full_policy(TENANT, &["alice"]))
		.await;
	crate::database::test_root(async |outside| env.federation.registry.seed_system(outside).await)
		.await
		.unwrap();
	let alice = env.browser_person(&auth, TENANT, "alice").await;
	let (status, body) = call(
		&env,
		&alice,
		reqwest::Method::POST,
		"/api/tenant-apps/install",
		package("1.0.0"),
	)
	.await;
	assert_eq!(status, 201, "{body}");
	let open = review(&env, &alice, &node, "1.0.0").await;
	// The Conductor starts no work for an app, although it is built in as well.
	let (status, body) = approve(
		&env,
		&alice,
		&node,
		&open,
		json!({ "check": "aidash.conductor" }),
	)
	.await;
	assert_eq!(status, 400, "{body}");
	let (status, body) = approve(&env, &alice, &node, &open, json!({ "check": ASSISTANT })).await;
	assert_eq!(status, 200, "{body}");
	// A built-in Agent has no model of its own here, so the Node's approval is
	// not what it lacks.
	let listed = app_agents(&env, &node, "1.0.0").await;
	assert_eq!(listed[0]["agent"], ASSISTANT);
	assert_ne!(listed[0]["reason"], "NOT_APPROVED", "{listed}");
}
