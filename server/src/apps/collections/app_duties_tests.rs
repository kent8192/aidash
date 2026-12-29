//! A Duty a person creates from an app's template (#1658 decision 31) hears of
//! every Record change committed after it, and of none before (#1655).
#![allow(clippy::disallowed_methods)] // Fixtures inspect rows outside a tenancy scope.

use super::app_agents_tests::{TENANT, call, register_checker, set_approval};
use super::service::{self, CallContext};
use super::tests::{BrowserPerson, TestEnv, full_policy, wait_for_ungranted_advisory_lock};
use crate::apps::{
	execution::test_database::{DatabaseFuture, database},
	workspaces::repositories::duty_events::test_hooks::{PauseGuard, Point},
};
use crate::database::test_root;
use aidash_domain::tenancy::TenantName;
use reqwest::Method;
use rstest::rstest;
use serde_json::{Value, json};
use std::time::Duration;
use uuid::Uuid;

const APP: &str = "acme.watch";

/// An app with one template: a Duty that watches two Collections.
fn package() -> Value {
	let watch = |collection: &str| {
		json!({ "trigger": {
			"kind": "data_change", "node": "${node}", "collection": collection, "while_busy": "all"
		} })
	};
	let template = json!({
		"id": "watch", "version": "1.0.0", "name": "Watch", "description": "Watches Records",
		"parameters": { "first": { "type": "text" }, "second": { "type": "text" } },
		"duty": { "title": "Watch ${first}", "mission": "Look at each change" },
		"triggers": [watch("${first}"), watch("${second}")],
	});
	json!({
		"manifest": {
			"schema_version": 1, "id": APP, "version": "1.0.0", "name": "Watch",
			"source": "marketplace", "entry": "server.ts",
			"declared_effects": ["records:read"],
			"duty_templates": [
				{ "id": "watch", "version": "1.0.0", "path": "duty_templates/watch.json" }
			],
			"settings_schema": {
				"$schema": "https://json-schema.org/draft/2020-12/schema",
				"type": "object", "additionalProperties": false, "properties": {}
			}
		},
		"files": {
			"app.json": "{}",
			"server.ts": "export default {};",
			"duty_templates/watch.json": template.to_string(),
		}
	})
}

/// Creates the Duty as the dashboard does: reads the draft, then confirms it.
async fn create_duty(
	env: &TestEnv,
	person: &BrowserPerson,
	placement: &str,
	node: &str,
	collections: [&str; 2],
) -> Uuid {
	let path = format!("/api/app-placements/{placement}");
	let draft = json!({
		"template_id": "watch", "node": node,
		"params": { "first": collections[0], "second": collections[1] },
	});
	let drafts = format!("{path}/duty-drafts");
	let (status, shown) = call(env, person, Method::POST, &drafts, draft.clone()).await;
	assert_eq!(status, 200, "{shown}");
	let (status, made) = call(
		env,
		person,
		Method::POST,
		&format!("{path}/duties"),
		json!({
			"draft": draft, "digest": shown["digest"],
			"agent": { "id": "checker", "version": "1.0.0" },
		}),
	)
	.await;
	assert_eq!(status, 201, "{made}");
	made["duty_id"].as_str().unwrap().parse().unwrap()
}

/// The versions of the Records a Duty was told of.
async fn heard(env: &TestEnv, duty: Uuid) -> Vec<i64> {
	sqlx::query_scalar(
		"SELECT (payload->>'version')::bigint FROM duty_events \
		 WHERE tenant = $1 AND duty_id = $2 ORDER BY seq",
	)
	.bind(TENANT)
	.bind(duty)
	.fetch_all(env.driver())
	.await
	.unwrap()
}

#[rstest]
#[tokio::test]
async fn a_duty_from_an_app_hears_every_change_committed_after_it(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let (node, auth) = env
		.seed_tenant_with_policy(TENANT, full_policy(TENANT, &["alice"]))
		.await;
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
	set_approval(&env, &alice, &node, "checker", true).await;
	for (path, body, expected) in [
		("/api/tenant-apps/install".to_owned(), package(), 201),
		(
			format!("/api/tenant-apps/{APP}/serving-version"),
			json!({ "version": "1.0.0" }),
			200,
		),
	] {
		let (status, answer) = call(&env, &alice, Method::POST, &path, body).await;
		assert_eq!(status, expected, "{answer}");
		if expected == 201 {
			set_approval(&env, &alice, &node, APP, true).await;
		}
	}
	let (status, placement) = call(
		&env,
		&alice,
		Method::POST,
		"/api/app-placements",
		json!({ "app_id": APP, "scope": "tenant", "name": "Watch", "settings": {} }),
	)
	.await;
	assert_eq!(status, 201, "{placement}");
	let placement = placement["id"].as_str().unwrap();
	let mut collections = Vec::new();
	for name in ["invoices", "orders"] {
		let made = test_root(async |outside| {
			service::create_collection(outside, &env.federation, &alice.identity, &node, name, None)
				.await
		})
		.await;
		collections.push(made.unwrap().id);
	}
	let (env, alice, node) = (&env, &alice, node.as_str());
	let insert = async |collection: Uuid| {
		test_root(async |outside| {
			service::insert_record(
				outside,
				&env.federation,
				&alice.identity,
				node,
				collection,
				None,
				&json!({ "paid": true }),
				Vec::new(),
				&CallContext::default(),
			)
			.await
		})
		.await
		.unwrap()
	};
	let limit = Duration::from_secs(60);

	// A write that found nobody watching commits before the Duty is there.
	let mut writer = PauseGuard::arm(Point::AfterSecondSelect, TENANT, node, "invoices");
	let (record, duty) = tokio::time::timeout(limit, async {
		tokio::join!(insert(collections[0]), async {
			writer.arrived().await;
			let (duty, ()) = tokio::join!(
				create_duty(env, alice, placement, node, ["orders", "invoices"]),
				async {
					// Without the fence nothing ever waits here, and the limit fails the test.
					while !wait_for_ungranted_advisory_lock(env.driver(), "ExclusiveLock").await {}
					writer.release();
				}
			);
			duty
		})
	})
	.await
	.expect("the Duty waits for the write");
	assert_eq!(heard(env, duty).await, Vec::<i64>::new());
	test_root(async |outside| {
		service::update_record(
			outside,
			&env.federation,
			&alice.identity,
			node,
			collections[0],
			record.id,
			1,
			&json!({ "paid": false }),
			Vec::new(),
			&CallContext::default(),
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(heard(env, duty).await, [2]);

	// A write that comes while the Duty is being made waits, and is heard.
	let mut creation = PauseGuard::arm(Point::AfterTriggerInsert, TENANT, node, "orders");
	let (duty, ()) = tokio::time::timeout(limit, async {
		tokio::join!(
			create_duty(env, alice, placement, node, ["invoices", "orders"]),
			async {
				creation.arrived().await;
				tokio::join!(insert(collections[0]), async {
					while !wait_for_ungranted_advisory_lock(env.driver(), "ShareLock").await {}
					creation.release();
				});
			}
		)
	})
	.await
	.expect("the write waits for the Duty");
	assert_eq!(heard(env, duty).await, [1]);

	// Templates that name the same Collections in opposite orders do not block
	// each other or a writer. The server takes each request on a task of its own.
	let write = async |collection: &str| {
		let written = env
			.graphql(
				alice,
				"mutation($node: String!, $name: String!) { \
				 insertRecord(node: $node, collectionName: $name, data: {paid: true}) { version } }",
				json!({ "node": node, "name": collection }),
			)
			.await;
		assert_eq!(written["data"]["insertRecord"]["version"], 1, "{written}");
	};
	let (one, two, ..) = tokio::time::timeout(limit, async {
		tokio::join!(
			create_duty(env, alice, placement, node, ["invoices", "orders"]),
			create_duty(env, alice, placement, node, ["orders", "invoices"]),
			write("invoices"),
			write("orders"),
		)
	})
	.await
	.unwrap();
	insert(collections[1]).await;
	for duty in [one, two] {
		assert_eq!(heard(env, duty).await.last(), Some(&1));
	}
}
