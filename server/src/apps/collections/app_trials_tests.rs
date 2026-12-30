//! App Trials over the public routes (#1658 decision 44): who may open one, what
//! it reads, and when it ends.
#![allow(clippy::disallowed_methods)] // Fixtures seed rows outside a tenancy scope.

use super::app_agents_tests::{APP, TENANT, call, package};
use super::scope_token;
use super::tests::{BrowserPerson, TestEnv, full_policy};
use crate::apps::execution::serializers::preview::{DEFAULT_POD_PORT, PreviewConfig};
use crate::apps::execution::test_database::{DatabaseFuture, database};
use crate::apps::tenant_apps::{repository, trials};
use crate::authorization::{access::Access, identity::SubjectIdentity};
use crate::database::provider_io;
use aidash_domain::app_api::{
	AppCallerKind, AppTokenClaims, DeclaredEffect, DeclaredEffects, PlacementScope,
};
use aidash_domain::registry::EntityRef;
use rstest::rstest;
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;

/// Gives apps origins of their own.
fn preview() -> PreviewConfig {
	PreviewConfig {
		domain: "preview.test".into(),
		listen: "127.0.0.1:0".parse().unwrap(),
		in_process: false,
		public_port: None,
		pod_port: DEFAULT_POD_PORT,
		handover_port: 6080,
		federation_hold_days: 1,
	}
}

/// Whether `identity` can use trial `id` now.
async fn usable(env: &TestEnv, identity: &SubjectIdentity, id: Uuid) -> bool {
	provider_io::run_owner(provider_io::run_root(async |outside| {
		Access::scoped(outside, &env.federation.store, identity, async |access| {
			trials::load(access, id).await
		})
		.await
	}))
	.await
	.unwrap()
	.is_some()
}

/// What a page of trial `id` gets for `query`, as its GET requests may ask.
async fn page_asks(env: &TestEnv, subject: &str, id: Uuid, version: &str, query: Value) -> Value {
	let token = scope_token::mint(
		&env.federation,
		&AppTokenClaims {
			tenant: TENANT.into(),
			subject: subject.into(),
			caller_kind: AppCallerKind::ViewerToken,
			app_version_id: Some(Uuid::now_v7()),
			app: Some(EntityRef {
				id: APP.into(),
				version: version.into(),
			}),
			placement: Some(PlacementScope::Tenant {
				placement_id: Some(id),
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
	env.http
		.post(format!("{}/api/app", env.server.url))
		.bearer_auth(token)
		.json(&query)
		.send()
		.await
		.unwrap()
		.json()
		.await
		.unwrap()
}

async fn settings_of(env: &TestEnv, subject: &str, id: Uuid, version: &str) -> Value {
	let query = json!({ "query": "{ placementSettings { name node settings } }" });
	page_asks(env, subject, id, version, query).await["data"]["placementSettings"].clone()
}

/// Installs `version`, which asks no Agent.
async fn install(env: &TestEnv, person: &BrowserPerson, version: &str) {
	let mut bundle = package(version);
	bundle["manifest"]["agents"] = json!([]);
	let (status, body) = call(
		env,
		person,
		reqwest::Method::POST,
		"/api/tenant-apps/install",
		bundle,
	)
	.await;
	assert_eq!(status, 201, "{body}");
}

async fn approve(env: &TestEnv, person: &BrowserPerson, node: &str, version: &str) {
	let (status, body) = call(
		env,
		person,
		reqwest::Method::POST,
		&format!("/api/authorization/{TENANT}/catalog"),
		json!({
			"node": node, "entry": { "id": APP, "version": version },
			"expected_revision": 0, "enabled": true,
		}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
}

async fn open_trial(
	env: &TestEnv,
	person: &BrowserPerson,
	node: &str,
	version: &str,
) -> (u16, Value) {
	let path = format!("/api/tenant-apps/{APP}/versions/{version}/trial");
	let input = json!({ "node": node });
	call(env, person, reqwest::Method::POST, &path, input).await
}

async fn serve(env: &TestEnv, person: &BrowserPerson, version: &str) -> (u16, Value) {
	let path = format!("/api/tenant-apps/{APP}/serving-version");
	let input = json!({ "version": version });
	call(env, person, reqwest::Method::POST, &path, input).await
}

/// Returns once `count` other transactions wait for an advisory lock.
pub(super) async fn until_waiting(env: &TestEnv, count: i64) {
	tokio::time::timeout(Duration::from_secs(30), async {
		loop {
			let waiting: i64 = sqlx::query_scalar(
				"SELECT COUNT(*) FROM pg_locks l JOIN pg_database d ON d.oid = l.database \
				 WHERE d.datname = current_database() AND l.locktype = 'advisory' AND NOT l.granted",
			)
			.fetch_one(env.driver())
			.await
			.unwrap();
			if waiting == count {
				return;
			}
			tokio::time::sleep(Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("the transactions wait for the app's lock");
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
		settings_of(&env, "alice", id, "1.0.0").await,
		json!({ "name": "Invoices", "node": node, "settings": { "board": "late" } })
	);
	let query = json!({ "query": "{ placementSettings { name } }" });
	let refused = page_asks(&env, "bob", id, "1.0.0", query).await;
	assert!(refused["data"]["placementSettings"].is_null(), "{refused}");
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
	assert_eq!(settings_of(&env, "alice", id, "1.0.0").await, Value::Null);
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
	let refused = provider_io::run_owner(provider_io::run_root(async |outside| {
		Access::scoped(
			outside,
			&env.federation.store,
			&carol.identity,
			async |access| trials::load(access, id).await,
		)
		.await
	}))
	.await;
	assert!(refused.is_err());
}

#[rstest]
#[case::the_trial_is_first(true)]
#[case::the_choice_is_first(false)]
#[tokio::test]
async fn a_trial_opened_while_its_version_goes_into_service_does_not_outlive_it(
	#[from(database)] database: DatabaseFuture,
	#[case] trial_first: bool,
) {
	let env = TestEnv::with_preview(database.await, Some(preview())).await;
	let (node, auth) = env
		.seed_tenant_with_policy(TENANT, full_policy(TENANT, &["alice"]))
		.await;
	let alice = env.browser_person(&auth, TENANT, "alice").await;
	for version in ["1.0.0", "1.1.0"] {
		install(&env, &alice, version).await;
		approve(&env, &alice, &node, version).await;
	}
	let (status, body) = serve(&env, &alice, "1.0.0").await;
	assert_eq!(status, 200, "{body}");
	let (status, before) = open_trial(&env, &alice, &node, "1.1.0").await;
	assert_eq!(status, 200, "{before}");

	// Both requests wait behind this transaction, in the order they came.
	let mut barrier = env.database.begin_fixture().await;
	repository::lock_app(&mut *barrier, TENANT, APP)
		.await
		.unwrap();
	let turn = async |mine: bool| {
		if !mine {
			until_waiting(&env, 1).await;
		}
	};
	let (opened, served, ()) = tokio::join!(
		async {
			turn(trial_first).await;
			open_trial(&env, &alice, &node, "1.1.0").await
		},
		async {
			turn(!trial_first).await;
			serve(&env, &alice, "1.1.0").await
		},
		async {
			until_waiting(&env, 2).await;
			barrier.commit().await.unwrap();
		},
	);
	assert_eq!(served.0, 200, "{}", served.1);
	if trial_first {
		assert_eq!(opened.0, 200, "{}", opened.1);
	} else {
		assert_eq!(
			(opened.0, &opened.1["code"]),
			(409, &json!("APP_IN_SERVICE")),
			"{}",
			opened.1
		);
	}

	// Going back to the earlier version revives nothing of the old trial.
	// Not while the version it showed is in service and approved, either.
	let old: Uuid = serde_json::from_value(before["id"].clone()).unwrap();
	let collections = json!({
		"query": "query($node: String!) { collections(node: $node) { id } }",
		"variables": { "node": node },
	});
	let ended = async || {
		let answer = page_asks(&env, "alice", old, "1.1.0", collections.clone()).await;
		assert!(answer["data"]["collections"].is_null(), "{answer}");
	};
	ended().await;
	let (status, placed) = call(
		&env,
		&alice,
		reqwest::Method::POST,
		"/api/app-placements",
		json!({ "app_id": APP, "scope": "node", "node": node, "name": "Invoices", "settings": {} }),
	)
	.await;
	assert_eq!(status, 201, "{placed}");
	let placed: Uuid = serde_json::from_value(placed["id"].clone()).unwrap();
	let answer = page_asks(&env, "alice", placed, "1.1.0", collections.clone()).await;
	assert!(answer["data"]["collections"].is_array(), "{answer}");
	let (status, body) = serve(&env, &alice, "1.0.0").await;
	assert_eq!(status, 200, "{body}");
	ended().await;
	assert!(!usable(&env, &alice.identity, old).await);
	assert_eq!(settings_of(&env, "alice", old, "1.1.0").await, Value::Null);
	let (status, body) = call(
		&env,
		&alice,
		reqwest::Method::POST,
		&format!("/api/app-placements/{old}/ticket"),
		json!({ "path": "/" }),
	)
	.await;
	assert_eq!(status, 404, "{body}");
	let (status, again) = open_trial(&env, &alice, &node, "1.1.0").await;
	assert_eq!(status, 200, "{again}");
	assert_ne!(again["id"], before["id"]);
	assert_ne!(again["origin"], before["origin"]);
}

#[rstest]
#[tokio::test]
async fn a_trial_calls_the_reading_tools_of_its_unapproved_version(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let (node, auth) = env
		.seed_tenant_with_policy(TENANT, full_policy(TENANT, &["alice"]))
		.await;
	let alice = env.browser_person(&auth, TENANT, "alice").await;
	install(&env, &alice, "1.0.0").await;
	// No Runner runs example tests here, so the tools and their passed tests are
	// put where the import leaves them.
	sqlx::query(
		"UPDATE registry SET metadata = jsonb_set(jsonb_set(metadata, \
		 '{config,manifest,bundled_tools}', $3), '{config,bundled_tool_sources}', $4) \
		 WHERE tenant = $1 AND id = $2 AND kind = 'app'",
	)
	.bind(TENANT)
	.bind(APP)
	.bind(json!([
		{ "name": "count", "runtime": "python", "entry": "tools/tool.py",
			"declared_effects": ["records:read"],
			"examples": [{ "name": "counts", "input": {}, "expected_output": {} }] },
		{ "name": "write", "runtime": "python", "entry": "tools/tool.py",
			"declared_effects": ["records:write"],
			"examples": [{ "name": "writes", "input": {}, "expected_output": {} }] },
	]))
	.bind(json!({ "tools/tool.py": "print('{}')" }))
	.execute(env.driver())
	.await
	.unwrap();
	for (tool, name) in [("count", "counts"), ("write", "writes")] {
		sqlx::query(
			"INSERT INTO script_tool_tests \
			 (tenant, tool_id, tool_version, name, passed, image_digest, ran_at) \
			 VALUES ($1, $2, '1.0.0', $3, true, 'sha256:' || repeat('0', 64), now())",
		)
		.bind(TENANT)
		.bind(format!("{APP}.{tool}"))
		.bind(name)
		.execute(env.driver())
		.await
		.unwrap();
	}
	let (status, trial) = open_trial(&env, &alice, &node, "1.0.0").await;
	assert_eq!(status, 200, "{trial}");
	let id: Uuid = serde_json::from_value(trial["id"].clone()).unwrap();

	let ask = async |tool: &str| {
		let query = json!({
			"query": "mutation($node: String!, $tool: String!) { \
				callScriptTool(node: $node, toolRef: $tool, input: {}) { tool status error } }",
			"variables": { "node": node, "tool": tool },
		});
		page_asks(&env, "alice", id, "1.0.0", query).await
	};
	let info = page_asks(
		&env,
		"alice",
		id,
		"1.0.0",
		json!({
			"query": "query($node: String!, $id: String!) { \
				scriptTool(node: $node, id: $id, version: \"1.0.0\") { bundledApp } }",
			"variables": { "node": node, "id": format!("{APP}.count") },
		}),
	)
	.await;
	assert_eq!(
		info["data"]["scriptTool"]["bundledApp"],
		format!("{APP}@1.0.0"),
		"{info}"
	);
	// The call is accepted and recorded. It is refused before the tool starts,
	// because no App Pod runs here.
	let called = ask(&format!("{APP}.count@1.0.0")).await;
	assert_eq!(
		called["data"]["callScriptTool"]["status"], "refused",
		"{called}"
	);
	let calls = async || -> Vec<(String, String)> {
		sqlx::query_as("SELECT tool_id, caller_kind FROM script_tool_invocations WHERE tenant = $1")
			.bind(TENANT)
			.fetch_all(env.driver())
			.await
			.unwrap()
	};
	let recorded = vec![(format!("{APP}.count"), "viewer_token".to_owned())];
	assert_eq!(calls().await, recorded);

	// A writing tool, another version and an unknown tool stay out of reach.
	let refused = ask(&format!("{APP}.write@1.0.0")).await;
	assert!(
		refused["errors"].to_string().contains("records:write"),
		"{refused}"
	);
	for tool in ["count@2.0.0", "missing@1.0.0"] {
		let refused = ask(&format!("{APP}.{tool}")).await;
		assert!(!refused["errors"].is_null(), "{refused}");
	}
	assert_eq!(calls().await, recorded);
	let registered: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM registry WHERE tenant = $1 AND kind = 'tool'")
			.bind(TENANT)
			.fetch_one(env.driver())
			.await
			.unwrap();
	assert_eq!(registered, 0, "a trial registers no tool");
}
