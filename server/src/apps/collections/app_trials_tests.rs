//! App Trials over the public routes (#1658 decision 44): who may open one, what
//! it reads, and when it ends.
#![allow(clippy::disallowed_methods)] // Fixtures seed rows outside a tenancy scope.

use super::app_agents_tests::{APP, TENANT, call, package};
use super::scope_token;
use super::tests::{TestEnv, full_policy};
use crate::apps::execution::test_database::{DatabaseFuture, database};
use crate::apps::tenant_apps::trials;
use crate::authorization::{access::Access, identity::SubjectIdentity};
use crate::database::provider_io;
use aidash_domain::app_api::{AppCallerKind, AppTokenClaims, DeclaredEffects, PlacementScope};
use aidash_domain::registry::EntityRef;
use rstest::rstest;
use serde_json::{Value, json};
use uuid::Uuid;

/// Whether `identity` can use trial `id` now.
async fn usable(env: &TestEnv, identity: &SubjectIdentity, id: Uuid) -> bool {
	provider_io::run_root(async |outside| {
		Access::scoped(outside, &env.federation.store, identity, async |access| {
			trials::load(access, id).await
		})
		.await
	})
	.await
	.unwrap()
	.is_some()
}

async fn settings_of(env: &TestEnv, subject: &str, id: Uuid) -> Value {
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
				placement_id: Some(id),
				allowed_nodes: None,
			}),
			placement_settings: json!({}),
			node: None,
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
		.json(&json!({ "query": "{ placementSettings { name node settings } }" }))
		.send()
		.await
		.unwrap()
		.json()
		.await
		.unwrap();
	assert!(answer["errors"].is_null(), "{answer}");
	answer["data"]["placementSettings"].clone()
}

#[rstest]
#[tokio::test]
async fn an_approver_tries_an_unapproved_version_until_it_serves(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let (node, auth) = env
		.seed_tenant_with_policy(TENANT, full_policy(TENANT, &["alice", "bob"]))
		.await;
	let alice = env.browser_person(&auth, TENANT, "alice").await;
	let bob = env.browser_person(&auth, TENANT, "bob").await;
	let mut bundle = package("1.0.0");
	bundle["manifest"]["agents"] = json!([]);
	bundle["manifest"]["settings_schema"]["properties"] = json!({ "board": { "type": "string" } });
	let (status, body) = call(
		&env,
		&alice,
		reqwest::Method::POST,
		"/api/tenant-apps/install",
		bundle,
	)
	.await;
	assert_eq!(status, 201, "{body}");

	let path = format!("/api/tenant-apps/{APP}/versions/1.0.0/trial");
	for (input, refused) in [
		(json!({ "settings": {} }), 400),
		(json!({ "node": node, "settings": { "board": 1 } }), 400),
		(json!({ "placement_id": Uuid::now_v7() }), 404),
	] {
		let (status, body) = call(&env, &alice, reqwest::Method::POST, &path, input).await;
		assert_eq!(status, refused, "{body}");
	}
	let input = json!({ "node": node, "settings": { "board": "late" } });
	let (status, trial) = call(&env, &alice, reqwest::Method::POST, &path, input.clone()).await;
	assert_eq!(status, 200, "{trial}");
	assert_eq!(trial["serving_version"], "1.0.0");
	let id: Uuid = serde_json::from_value(trial["id"].clone()).unwrap();

	// It is this person's alone, and no list of Placements shows it.
	assert!(usable(&env, &alice.identity, id).await);
	assert!(!usable(&env, &bob.identity, id).await);
	assert_eq!(
		settings_of(&env, "alice", id).await,
		json!({ "name": "Invoices", "node": node, "settings": { "board": "late" } })
	);
	assert_eq!(settings_of(&env, "bob", id).await, Value::Null);
	let (_, placements) = call(
		&env,
		&alice,
		reqwest::Method::GET,
		"/api/app-placements",
		Value::Null,
	)
	.await;
	assert!(
		!placements.to_string().contains(&id.to_string()),
		"{placements}"
	);

	// Opening it again keeps its id, and so its origin.
	let (_, again) = call(&env, &alice, reqwest::Method::POST, &path, input.clone()).await;
	assert_eq!(again["id"], trial["id"]);

	// Putting the version into service ends the trial.
	let (status, body) = call(
		&env,
		&alice,
		reqwest::Method::POST,
		&format!("/api/authorization/{TENANT}/catalog"),
		json!({
			"node": node, "entry": { "id": APP, "version": "1.0.0" },
			"expected_revision": 0, "enabled": true,
		}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	assert!(usable(&env, &alice.identity, id).await);
	let (status, body) = call(
		&env,
		&alice,
		reqwest::Method::POST,
		&format!("/api/tenant-apps/{APP}/serving-version"),
		json!({ "version": "1.0.0" }),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	assert!(!usable(&env, &alice.identity, id).await);
	let (status, body) = call(&env, &alice, reqwest::Method::POST, &path, input).await;
	assert_eq!(status, 409, "{body}");
}

#[rstest]
#[tokio::test]
async fn a_person_who_may_not_approve_opens_no_trial(#[from(database)] database: DatabaseFuture) {
	let env = TestEnv::new(database.await).await;
	let (node, auth) = env
		.seed_tenant_with_policy(TENANT, full_policy(TENANT, &["alice", "carol"]))
		.await;
	let alice = env.browser_person(&auth, TENANT, "alice").await;
	let carol = env.browser_person(&auth, TENANT, "carol").await;
	let mut bundle = package("1.0.0");
	bundle["manifest"]["agents"] = json!([]);
	let (status, body) = call(
		&env,
		&alice,
		reqwest::Method::POST,
		"/api/tenant-apps/install",
		bundle,
	)
	.await;
	assert_eq!(status, 201, "{body}");
	let path = format!("/api/tenant-apps/{APP}/versions/1.0.0/trial");
	let input = json!({ "node": node });
	let (status, trial) = call(&env, &carol, reqwest::Method::POST, &path, input.clone()).await;
	assert_eq!(status, 200, "{trial}");
	let id: Uuid = serde_json::from_value(trial["id"].clone()).unwrap();

	let mut policy = full_policy(TENANT, &["alice", "carol"]);
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id": "carol-approves-nothing", "effect": "deny",
		"subjects": { "ids": ["carol"] }, "actions": ["catalog.approve"],
		"resources": { "kinds": ["*"] },
	}));
	env.replace_policy(&auth, TENANT, policy).await;
	let (status, body) = call(&env, &carol, reqwest::Method::POST, &path, input).await;
	assert_eq!(status, 403, "{body}");
	let refused = provider_io::run_root(async |outside| {
		Access::scoped(
			outside,
			&env.federation.store,
			&carol.identity,
			async |access| trials::load(access, id).await,
		)
		.await
	})
	.await;
	assert!(refused.is_err());
}
