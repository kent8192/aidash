//! End-to-end PostgreSQL + real-router integration tests for App API Aidash
//! data, Placement-scoped tokens, Read Coalescing, Run Read dependencies,
//! streaming Drive content over 16 MiB, `notify`, and schema read-only invariants
//! (#1866 V1–V6).
#![allow(clippy::disallowed_methods)] // Fixtures inspect/seed rows outside a tenancy scope.

use super::data_flow_tests as flows;
use super::scope_token;
use super::tests::{BrowserPerson, TestEnv, full_policy};
use crate::apps::execution::test_database::{DatabaseFuture, database};
use crate::database::fixture::{AccessFixture as _, PoolFixture as _};
use crate::database::test_root;
use aidash_domain::app_api::{
	AidashDataKind, AppCallerKind, AppTokenClaims, DeclaredEffect, DeclaredEffects, PlacementScope,
};
use aidash_domain::nodes::NodeName;
use chrono::{Duration, Utc};
use reinhardt::query::ExprTrait as _;
use rstest::rstest;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use uuid::Uuid;

const OIDC_ISSUER: &str = "https://accounts.google.com";

fn future_exp() -> i64 {
	(Utc::now() + Duration::minutes(10)).timestamp()
}

fn all_aidash_effects() -> DeclaredEffects {
	DeclaredEffects::new(
		AidashDataKind::ALL
			.into_iter()
			.map(DeclaredEffect::Aidash)
			.chain([
				DeclaredEffect::RecordsRead,
				DeclaredEffect::RecordsWrite,
				DeclaredEffect::Notify,
			]),
	)
}

pub(super) async fn graphql_token(
	env: &TestEnv,
	token: &str,
	query: &str,
	variables: Value,
) -> (u16, Value) {
	let resp = env
		.http
		.post(format!("{}/api/app", env.server.url))
		.header("content-type", "application/json")
		.header("authorization", format!("Bearer {token}"))
		.header("accept-language", "ja-JP,ja;q=0.9")
		.json(&json!({ "query": query, "variables": variables }))
		.send()
		.await
		.unwrap();
	let status = resp.status().as_u16();
	let body = resp.json::<Value>().await.unwrap_or(Value::Null);
	(status, body)
}

fn two_node_policy(tenant: &str, bob_allowed_node: Option<&str>) -> Value {
	let mut policies = vec![json!({
		"id": "alice-all",
		"effect": "allow",
		"subjects": { "ids": ["alice"] },
		"actions": ["*"],
		"resources": { "kinds": ["*"] }
	})];
	match bob_allowed_node {
		None => {
			policies.push(json!({
				"id": "bob-all-read",
				"effect": "allow",
				"subjects": { "ids": ["bob"] },
				"actions": ["node.read", "thread.read", "task.read", "run.read", "memory.read"],
				"resources": { "kinds": ["*"] }
			}));
		}
		Some(node) => {
			policies.push(json!({
				"id": "bob-node-read",
				"effect": "allow",
				"subjects": { "ids": ["bob"] },
				"actions": ["node.read"],
				"resources": { "kinds": ["node"], "ids": [node] }
			}));
			policies.push(json!({
				"id": "bob-threads-read",
				"effect": "allow",
				"subjects": { "ids": ["bob"] },
				"actions": ["thread.read", "task.read", "run.read", "memory.read"],
				"resources": { "kinds": ["thread", "task", "run", "memory"] }
			}));
		}
	}
	json!({
		"tenant": tenant,
		"subjects": {
			"alice": { "kind": "user", "attributes": { "capability_approver": true } },
			"bob": { "kind": "user" }
		},
		"policies": policies
	})
}

async fn seed_catalog_request(env: &TestEnv, node: &str, alice: &BrowserPerson) -> Uuid {
	let tenant = &alice.identity.tenant;
	let tool = json!({"id":"review-tool","version":"1.0.0","kind":"tool",
		"name":{"en":"Review tool"},"description":{"en":"Requires approval"},
		"config":{"registry_deployment":env.federation.config.deployment,"provider":"integration.http@1",
			"operation":"invoke","default_alias":"review_tool","tier":"integration","narrow":{},
			"transport":{"transport":"http","endpoint":"https://tools.example/review",
				"replay":"read_only"}}});
	test_root(async |outside| {
		env.federation
			.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new(tenant.as_str()).unwrap(),
				serde_json::from_value(tool).unwrap(),
			)
			.await
	})
	.await
	.unwrap();

	let id = create_catalog_request(env, node, alice, "review-tool").await;
	// Also keep a stale closure and an unreviewable root open. Neither is actionable.
	for root in ["review-tool", "missing-tool"] {
		sqlx::query("INSERT INTO catalog_approval_requests (id, tenant, node, root_id, root_version, requester, reason, closure_digest, state, created_at, updated_at, revision) VALUES ($1, $2, $3, $4, '1.0.0', 'bob', 'Need tool', 'sha256:00', 'open', now(), now(), 1)")
			.bind(Uuid::now_v7()).bind(tenant).bind(node).bind(root).execute(env.driver()).await.unwrap();
	}
	id
}

async fn create_catalog_request(
	env: &TestEnv,
	node: &str,
	alice: &BrowserPerson,
	root: &str,
) -> Uuid {
	let tenant = &alice.identity.tenant;
	let response = env
		.http
		.post(format!(
			"{}/api/authorization/{tenant}/catalog/requests",
			env.server.url
		))
		.header("cookie", format!("__Host-aidash-session={}", alice.secret))
		.header("origin", "https://127.0.0.1:8080")
		.header("x-aidash-csrf", alice.secret.as_str())
		.header("x-aidash-context", alice.context.as_str())
		.json(&json!({"node":node, "root":{"id":root,"version":"1.0.0"},
			"reason":"Need tool"}))
		.send()
		.await
		.unwrap();
	let status = response.status();
	let request = response.json::<Value>().await.unwrap();
	assert_eq!(status.as_u16(), 200, "{request}");
	assert_eq!(request["state"], "open");
	serde_json::from_value(request["id"].clone()).unwrap()
}

async fn seed_drive_file(
	env: &TestEnv,
	tenant: &str,
	node: &str,
	path: &str,
	bytes: &[u8],
	author: &BrowserPerson,
) -> (Uuid, Uuid, Uuid) {
	let digest_hex = format!("{:x}", Sha256::digest(bytes));
	let parsed_digest: aidash_domain::capabilities::Digest = digest_hex.parse().unwrap();
	env.federation
		.store
		.capabilities
		.blob_store()
		.await
		.unwrap()
		.put_if_absent(
			tenant,
			parsed_digest,
			bytes.len() as u64,
			Box::pin(std::io::Cursor::new(bytes.to_vec())),
		)
		.await
		.unwrap();

	let drive_id = Uuid::now_v7();
	let version_id = Uuid::now_v7();
	let entry_id = Uuid::now_v7();
	sqlx::query(
		"INSERT INTO drives (id, tenant, node, closed, head) VALUES ($1, $2, $3, false, 1) \
		 ON CONFLICT (tenant, node) DO UPDATE SET head = drives.head + 1",
	)
	.bind(drive_id)
	.bind(tenant)
	.bind(node)
	.execute(env.driver())
	.await
	.unwrap();
	let actual_drive_id: Uuid =
		sqlx::query_scalar("SELECT id FROM drives WHERE tenant = $1 AND node = $2")
			.bind(tenant)
			.bind(node)
			.fetch_one(env.driver())
			.await
			.unwrap();
	let version_num: i64 = sqlx::query_scalar("SELECT head FROM drives WHERE id = $1")
		.bind(actual_drive_id)
		.fetch_one(env.driver())
		.await
		.unwrap();
	sqlx::query(
		"INSERT INTO drive_versions (id, tenant, drive_id, version, author, created_at, change_count) \
		 VALUES ($1, $2, $3, $4, $5, now(), 1)",
	)
	.bind(version_id)
	.bind(tenant)
	.bind(actual_drive_id)
	.bind(version_num)
	.bind(&author.identity.subject)
	.execute(env.driver())
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO core_blobs (tenant, digest, size, storage_generation) VALUES ($1, $2, $3, 1) \
		 ON CONFLICT (tenant, digest) DO NOTHING",
	)
	.bind(tenant)
	.bind(&digest_hex)
	.bind(bytes.len() as i64)
	.execute(env.driver())
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO drive_entries (id, tenant, drive_id, path, digest, size, media_type, added_in_version, indexed) \
		 VALUES ($1, $2, $3, $4, $5, $6, 'application/octet-stream', $7, false)",
	)
	.bind(entry_id)
	.bind(tenant)
	.bind(actual_drive_id)
	.bind(path)
	.bind(&digest_hex)
	.bind(bytes.len() as i64)
	.bind(version_num)
	.execute(env.driver())
	.await
	.unwrap();
	(actual_drive_id, version_id, entry_id)
}

// Two Root Tasks may have the same created_at (e.g. imported history).
// The board breaks this tie by descending UUID. The App API must attach
// the column to that exact Root, without changing its normal Task ordering.
#[rstest]
#[tokio::test]
async fn tasks_kanban_column_belongs_to_the_boards_exact_root(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let tenant = "acme";
	let (node, auth) = env
		.seed_tenant_with_policy(tenant, full_policy(tenant, &["alice"]))
		.await;
	let alice = env.browser_person(&auth, tenant, "alice").await;
	let (thread, earlier) = env.seed_run(tenant, &node, &alice).await;

	// Match the first Root's timestamp exactly and choose a strictly larger UUID.
	let latest = Uuid::max();
	assert!(latest > earlier.task_id);
	use crate::database::lock_order::{LockKey, LockResource, execute_fresh_row};
	use aidash_application::tenancy::TEST_FIXTURE;
	use reinhardt::query::{Alias, Expr};
	let store = &env.federation.store;
	let first =
		test_root(async |outside| store.task(outside, &TEST_FIXTURE, earlier.task_id).await)
			.await
			.unwrap();
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let inserted = execute_fresh_row(
		tx.as_mut(),
		LockResource::Tasks,
		LockKey::Uuid(latest),
		None,
		|insert| {
			insert
				.columns(
					[
						"id",
						"tenant",
						"thread_id",
						"title",
						"description",
						"status",
						"revision",
						"created_by",
						"created_at",
					]
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(latest),
					Expr::value(tenant),
					Expr::value(thread),
					Expr::value("Tied latest Root"),
					Expr::value(first.description.clone()),
					Expr::value("OPEN"),
					Expr::value(first.revision),
					Expr::value(alice.identity.subject.as_str()),
					Expr::value(first.created_at),
				]);
		},
	)
	.await
	.unwrap();
	assert_eq!(inserted, 1);
	tx.commit().await.unwrap();

	// Verify the actual board classifier and its current Root, not a copied
	// CardState implementation.
	let mut access =
		crate::authorization::access::Access::begin(&env.federation.store, &alice.identity)
			.await
			.unwrap();
	let board_root =
		crate::apps::workspaces::repositories::conducted::latest_root(&mut access, thread)
			.await
			.unwrap()
			.unwrap();
	assert_eq!(board_root.id, latest);
	let columns = crate::apps::workspaces::repositories::kanban::card_columns(
		&mut access,
		NodeName::parse(&node).unwrap(),
	)
	.await;
	let columns = access.finish(columns).await.unwrap();
	assert_eq!(
		columns[&thread],
		aidash_domain::threads::kanban::Column::Doing
	);

	let answer = env
		.graphql(
			&alice,
			"query($node: String!) { tasks(node: $node) { total items { id threadId kanbanColumn } } }",
			json!({"node":node}),
		)
		.await;
	assert!(answer["errors"].is_null(), "{answer}");
	assert_eq!(answer["data"]["tasks"]["total"], 2);
	let items = answer["data"]["tasks"]["items"].as_array().unwrap();
	let column = |id: Uuid| {
		let task = items.iter().find(|item| item["id"] == json!(id)).unwrap();
		assert_eq!(task["threadId"], json!(thread));
		task["kanbanColumn"].clone()
	};
	assert_eq!(column(latest), "doing", "{answer}");
	assert!(column(earlier.task_id).is_null(), "{answer}");
}

#[rstest]
#[tokio::test]
async fn v1_all_eight_kinds_placement_scoping_effects_privacy_and_coalescing(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let tenant = "acme";
	let (_default_node, auth) = env
		.seed_tenant_with_policy(tenant, two_node_policy(tenant, None))
		.await;
	let alpha = env.create_node(tenant, "alpha").await;
	let beta = env.create_node(tenant, "beta").await;
	env.replace_policy(&auth, tenant, two_node_policy(tenant, Some(&alpha)))
		.await;
	let alice = env.browser_person(&auth, tenant, "alice").await;
	let bob = env.browser_person(&auth, tenant, "bob").await;

	let (thread_alpha, run_alpha) = env.seed_run(tenant, &alpha, &alice).await;
	let (_thread_beta, _run_beta) = env.seed_run(tenant, &beta, &alice).await;
	let (_drive_id, drive_version_id, _entry_id) =
		seed_drive_file(&env, tenant, &alpha, "notes.txt", b"hello drive", &alice).await;
	let (_, beta_version, _) = seed_drive_file(
		&env,
		tenant,
		&beta,
		"cross.txt",
		b"cross-node evidence",
		&alice,
	)
	.await;
	let duty_id = env
		.seed_duty(tenant, thread_alpha, &alice, "Nightly digest", "Summarize.")
		.await;
	let trigger_id = Uuid::now_v7();
	sqlx::query(
		"INSERT INTO duty_triggers (id, tenant, thread_id, duty_id, kind, node, topic, while_busy, allow_own_events, created_by, created_at) \
		 SELECT $1, $2, thread_id, id, 'topic', $3, 'demo.topic', 'all', false, 'alice', now() FROM duties WHERE id = $4",
	)
	.bind(trigger_id)
	.bind(tenant)
	.bind(&alpha)
	.bind(duty_id)
	.execute(env.driver())
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO duty_events (id, tenant, thread_id, duty_id, trigger_id, received_at, seq, source, event_id, chain_depth, attempts, payload, payload_bytes, payload_visible, outcome) \
		 SELECT $1, $2, thread_id, id, $3, now(), 1, 'topic', $4, 0, 1, '{\"secret_payload\":\"DO_NOT_LEAK\"}'::jsonb, 32, true, 'started' FROM duties WHERE id = $5",
	)
	.bind(Uuid::now_v7())
	.bind(tenant)
	.bind(trigger_id)
	.bind(Uuid::now_v7())
	.bind(duty_id)
	.execute(env.driver())
	.await
	.unwrap();

	let tick = Uuid::now_v7();
	sqlx::query("INSERT INTO duty_ticks (id,tenant,duty_id,thread_id,scheduled_at,recorded_at,status) VALUES ($1,$2,$3,$4,now(),now(),'skipped')")
		.bind(tick).bind(tenant).bind(duty_id).bind(thread_alpha).execute(env.driver()).await.unwrap();

	let oldest = Uuid::now_v7();
	for age in 1..=20 {
		let id = if age == 20 { oldest } else { Uuid::now_v7() };
		sqlx::query("INSERT INTO duty_ticks (id,tenant,duty_id,thread_id,scheduled_at,recorded_at,status) VALUES ($1,$2,$3,$4,$5,now(),'skipped')")
			.bind(id).bind(tenant).bind(duty_id).bind(thread_alpha).bind(Utc::now() - Duration::hours(age)).execute(env.driver()).await.unwrap();
	}

	// Seed a pending Human Request with secret prompt text (must NEVER leak in `decisions`).
	sqlx::query(
		"INSERT INTO human_requests (id, tenant, thread_id, run_id, kind, prompt, request_key, created_at, participant_recipient) \
		 VALUES ($1, $2, $3, $4, 'APPROVAL_REQUIRED', 'SECRET_QUESTION_TEXT', $5, now(), 'alice')",
	)
	.bind(Uuid::now_v7())
	.bind(tenant)
	.bind(thread_alpha)
	.bind(run_alpha.id)
	.bind(Uuid::new_v4().to_string())
	.execute(env.driver())
	.await
	.unwrap();

	let cat_req_id = seed_catalog_request(&env, &alpha, &alice).await;

	// Seed a Collection + Record referencing Run + DriveVersion evidence (#1866 d11).
	let col_res = env
		.graphql(
			&alice,
			r#"mutation($node: String!) { createCollection(node: $node, name: "invoices") { id } }"#,
			json!({ "node": alpha }),
		)
		.await;
	assert!(col_res["errors"].is_null(), "{col_res}");
	let rec_res = env
		.graphql(
			&alice,
			r#"mutation($node: String!, $evidence: JSON!) {
				insertRecord(node: $node, collectionName: "invoices", data: { status: "paid" }, evidence: $evidence) {
					record { id } version
				}
			}"#,
			json!({
				"node": alpha,
				"evidence": [{ "kind": "drive_version", "drive_version_id": drive_version_id },{ "kind":"drive_version", "drive_version_id":beta_version }]
			}),
		)
		.await;
	assert!(rec_res["errors"].is_null(), "{rec_res}");
	let rec_id = rec_res["data"]["insertRecord"]["record"]["id"]
		.as_str()
		.unwrap()
		.to_owned();

	// Only a judgment of the Goal the Task has now is served.
	let verdict = |goal: &str, verdict: &str| {
		json!({
			"run_id": run_alpha.id,
			"response_epoch": 0,
			"goal": goal,
			"judgment": { "verdict": verdict, "reason": "checked" },
			"model": null,
			"cost_nanocredits": null,
			"judged_at": Utc::now(),
		})
	};
	sqlx::query("UPDATE tasks SET goal = 'Now', goal_verdicts = $1 WHERE thread_id = $2")
		.bind(json!([
			verdict("Now", "not_yet"),
			verdict("Now", "impossible"),
			verdict("Before", "met"),
		]))
		.bind(thread_alpha)
		.execute(env.driver())
		.await
		.unwrap();

	// Browser session queries all 8 typed kinds + RecordVersion.evidenceDriveVersions.
	let query_all = r#"query($recId: ID!, $node: String!) {
		tasks { items { id node threadId kanbanColumn goalJudgment } total }
		runs { items { id node costNanocredits outputsHidden } total }
		drive { files { id node path contentUrl } versions { id version node } total }
		people { members { subject displayName isTenantAdministrator nodeRoles } agents { node id version } }
		duties { items { id node name triggers { kind } firings { id source outcome } } total }
		decisions { items { id kind node link } total }
		spend { items { id scopeKind scopeRef standing } total }
		settings { viewer { subject displayName timeZone locale } tenant { name defaultTimeZone } nodes { name isDefault defaultTimeZone } budgets { id hardLimitNanocredits } }
		recordVersions(node: $node, collectionName: "invoices", recordId: $recId) {
			version
			evidenceDriveVersions { id version node }
		}
	}"#;
	let alice_all = env
		.graphql(&alice, query_all, json!({ "recId": rec_id, "node": alpha }))
		.await;
	assert!(alice_all["errors"].is_null(), "{alice_all}");
	assert_eq!(alice_all["data"]["tasks"]["total"], 2);
	for task in alice_all["data"]["tasks"]["items"].as_array().unwrap() {
		let judged = task["threadId"] == thread_alpha.to_string();
		assert_eq!(
			task["goalJudgment"],
			if judged {
				json!("impossible")
			} else {
				Value::Null
			},
			"{task}"
		);
	}
	assert_eq!(alice_all["data"]["runs"]["total"], 2);
	assert_eq!(alice_all["data"]["drive"]["total"], 2);
	assert_eq!(alice_all["data"]["duties"]["total"], 1);
	let firings = alice_all["data"]["duties"]["items"][0]["firings"]
		.as_array()
		.unwrap();
	assert!(firings.iter().any(|item| item["id"] == tick.to_string()
		&& item["source"] == "scheduled"
		&& item["outcome"] == "skipped"));
	assert!(
		firings
			.iter()
			.any(|item| item["source"] == "topic" && item["outcome"] == "started")
	);
	assert_eq!(firings.len(), 22);
	let older = env
		.graphql(
			&alice,
			"{ duties(firingOffset: 21, firingLimit: 1) { items { firings { id } } } }",
			json!({}),
		)
		.await;
	assert_eq!(
		older["data"]["duties"]["items"][0]["firings"],
		json!([{"id":oldest}]),
		"{older}"
	);
	assert_eq!(alice_all["data"]["decisions"]["total"], 2);
	assert_eq!(alice_all["data"]["settings"]["viewer"]["timeZone"], "UTC");
	assert_eq!(
		alice_all["data"]["settings"]["tenant"]["defaultTimeZone"],
		"UTC"
	);
	let alice_decisions = alice_all["data"]["decisions"]["items"].as_array().unwrap();
	assert!(
		alice_decisions
			.iter()
			.any(|d| d["kind"] == "catalog_approval"
				&& d["id"] == cat_req_id.to_string()
				&& d["link"]
					== format!(
						"/settings?view=registry&tenant={tenant}&node={alpha}&request={cat_req_id}"
					)),
		"alice should see open catalog approval request: {alice_decisions:?}"
	);

	let denied_standing = env
		.graphql(
			&alice,
			"query { settings { budgets { standing } } }",
			json!({}),
		)
		.await;
	assert!(denied_standing["errors"].is_array(), "{denied_standing}");

	let serialized = serde_json::to_string(&alice_all).unwrap();
	assert!(
		!serialized.contains("example.com"),
		"email leaked: {serialized}"
	);
	assert!(
		!serialized.contains(OIDC_ISSUER),
		"issuer leaked: {serialized}"
	);
	assert!(
		!serialized.contains("DO_NOT_LEAK"),
		"event payload leaked: {serialized}"
	);
	assert!(
		!serialized.contains("SECRET_QUESTION_TEXT"),
		"decision prompt leaked: {serialized}"
	);
	assert!(
		!serialized.contains("secret_key"),
		"secret leaked: {serialized}"
	);

	// RecordVersion evidenceDriveVersions resolves the linked Drive Version (#1866 d11).
	let ev_versions = alice_all["data"]["recordVersions"][0]["evidenceDriveVersions"]
		.as_array()
		.unwrap();
	assert_eq!(ev_versions.len(), 2, "{alice_all}");
	for (node, id) in [(&alpha, drive_version_id), (&beta, beta_version)] {
		assert!(
			ev_versions
				.iter()
				.any(|item| item["node"] == node.as_str() && item["id"] == id.to_string()),
			"{ev_versions:?}"
		);
	}

	// Second user (`bob`) with access only to `alpha` sees fewer rows and no catalog approval request.
	let bob_view = env
		.graphql(
			&bob,
			r#"query { tasks { items { id kanbanColumn } total } decisions { items { id kind } total } }"#,
			json!({}),
		)
		.await;
	assert!(bob_view["errors"].is_null(), "{bob_view}");
	assert_eq!(bob_view["data"]["tasks"]["total"], 1);
	assert_eq!(
		bob_view["data"]["tasks"]["items"],
		json!([{"id":run_alpha.task_id, "kanbanColumn":"ended"}])
	);
	assert_eq!(bob_view["data"]["decisions"]["total"], 0);

	let (_, private_version, _) = seed_drive_file(
		&env,
		tenant,
		&alpha,
		"private/alice/diary.txt",
		b"personal",
		&alice,
	)
	.await;
	let history = env
		.graphql(&bob, "query { drive { versions { id } } }", json!({}))
		.await;
	assert_eq!(
		history["data"]["drive"]["versions"],
		json!([{"id":drive_version_id}]),
		"{history}"
	);
	let evidence = test_root(async |outside| {
		super::aidash_data::load_evidence_drive_versions(
			outside,
			&env.federation,
			&bob.identity,
			&aidash_domain::app_api::AppCallerScope::browser_session(),
			&alpha,
			&[aidash_domain::collections::EvidenceRef::DriveVersion {
				drive_version_id: private_version,
			}],
		)
		.await
	})
	.await
	.unwrap();
	assert!(evidence.is_empty());
	let members = env
		.graphql(
			&alice,
			"query($n:String!){ people(node:$n) { members { subject } } }",
			json!({"n":beta}),
		)
		.await;
	assert_eq!(
		members["data"]["people"]["members"],
		json!([{"subject":"alice"}]),
		"{members}"
	);

	sqlx::query("UPDATE human_requests SET participant_recipient = 'bob' WHERE run_id = $1")
		.bind(run_alpha.id)
		.execute(env.driver())
		.await
		.unwrap();
	let denied = env
		.graphql(&bob, "query { decisions { total } }", json!({}))
		.await;
	assert_eq!(denied["data"]["decisions"]["total"], 0, "{denied}");

	let approval_id = Uuid::new_v4();
	sqlx::query("INSERT INTO core_records (id,tenant,owner,kind,state,revision,data,expires_at) VALUES ($1,$2,'alice','sampling','pending',1,$3,now()+interval '5 minutes')")
		.bind(approval_id).bind(tenant).bind(json!({"run_id":run_alpha.id,"targets":["sampling:demo"], "sampling_target":{"agent":"fixture","plugin":"demo","server":"demo","digest":"digest","origin":"https://example.org"}, "created_at":Utc::now()-Duration::seconds(30)}))
		.execute(env.driver()).await.unwrap();

	// Node Placement Viewer Token reaches ONLY `alpha`, backed by a real
	// `app_placements` row so live `placementSettings` lookup matches `valid_caller`.
	let alpha_placement_id =
		board_placement(&env, tenant, Some(&alpha), json!({ "theme": "compact" })).await;
	let viewer_claims = AppTokenClaims {
		tenant: tenant.into(),
		subject: "alice".into(),
		caller_kind: AppCallerKind::ViewerToken,
		app_version_id: Some(Uuid::now_v7()),
		app: Some(board_app()),
		placement: Some(PlacementScope::Node {
			placement_id: Some(alpha_placement_id),
			node: NodeName::parse(&alpha).unwrap(),
		}),
		placement_settings: json!({ "theme": "compact" }),
		node: None,
		declared_effects: all_aidash_effects(),
		run_id: None,
		run_task_id: None,
		duty_id: None,
		script_tool_version: None,
		invocation_id: None,
		exp: future_exp(),
	};
	for invalid in [
		AppTokenClaims {
			caller_kind: AppCallerKind::BrowserSession,
			..viewer_claims.clone()
		},
		AppTokenClaims {
			placement: None,
			..viewer_claims.clone()
		},
		AppTokenClaims {
			run_id: Some(run_alpha.id),
			..viewer_claims.clone()
		},
	] {
		assert!(scope_token::mint(&env.federation, &invalid).is_err());
	}
	let alpha_token = scope_token::mint(&env.federation, &viewer_claims).unwrap();
	let (_, pages) = graphql_token(
		&env,
		&alpha_token,
		r#"{
		first: drive(limit: 2147483647) { limit offset files { node } versions { node } }
		next: drive(limit: 1, offset: 1) { offset versions { id node } }
		oversized: runs(limit: 2147483647) { limit total items { node } }
	}"#,
		json!({}),
	)
	.await;
	assert!(pages["errors"].is_null(), "{pages}");
	let first = &pages["data"]["first"];
	assert_eq!(first["limit"], 1000);
	assert_eq!(first["offset"], 0);
	assert_eq!(first["versions"], json!([{"node":alpha},{"node":alpha}]));
	assert_eq!(
		pages["data"]["next"],
		json!({"offset":1,"versions":[{"id":drive_version_id,"node":alpha}]})
	);
	assert_eq!(
		pages["data"]["oversized"],
		json!({"limit":1000,"total":1,"items":[{"node":alpha}]})
	);
	let (status, scoped) = graphql_token(
		&env,
		&alpha_token,
		query_all,
		json!({"recId":rec_id,"node":alpha}),
	)
	.await;
	assert_eq!(status, 200);
	assert!(scoped["errors"].is_null(), "{scoped}");
	for kind in AidashDataKind::ALL {
		assert!(!scoped["data"][kind.as_str()].is_null(), "{scoped}");
	}
	assert_eq!(scoped["data"]["runs"]["total"], 1);
	let scoped_versions = scoped["data"]["recordVersions"][0]["evidenceDriveVersions"]
		.as_array()
		.unwrap();
	assert_eq!(scoped_versions.len(), 1, "{scoped}");
	assert_eq!(scoped_versions[0]["id"], drive_version_id.to_string());
	let (st, body) = graphql_token(
		&env,
		&alpha_token,
		r#"query { placementSettings { placementId node name settings } tasks { total } decisions { items { id kind node cardThreadId waitingSeconds } } }"#,
		json!({}),
	)
	.await;
	assert_eq!(st, 200);
	assert!(body["errors"].is_null(), "{body}");
	assert_eq!(
		body["data"]["placementSettings"]["settings"]["theme"],
		"compact"
	);
	assert_eq!(body["data"]["tasks"]["total"], 1);

	let approval = body["data"]["decisions"]["items"]
		.as_array()
		.unwrap()
		.iter()
		.find(|item| item["id"] == approval_id.to_string())
		.unwrap_or_else(|| panic!("{body}"));
	assert_eq!(approval["kind"], "sampling_approval");
	assert_eq!(approval["node"], alpha);
	assert_eq!(approval["cardThreadId"], thread_alpha.to_string());
	assert!(approval["waitingSeconds"].as_i64().unwrap() >= 30);

	// Explicitly asking for `beta` with a Node Placement token for `alpha` is refused & audited.
	let (_st, denied_node) = graphql_token(
		&env,
		&alpha_token,
		r#"query($n: String!) { tasks(node: $n) { total } }"#,
		json!({ "n": beta }),
	)
	.await;
	assert!(denied_node["errors"].is_array(), "{denied_node}");

	// App token is rejected on non-App-API routes (`/api/state`).
	let state_resp = env
		.http
		.get(format!("{}/api/state", env.server.url))
		.header("authorization", format!("Bearer {alpha_token}"))
		.send()
		.await
		.unwrap();
	assert_eq!(state_resp.status().as_u16(), 403);

	// Scoped tokens MUST NOT access browser-only bell endpoints (`myNotifications` / `markNotificationRead`).
	let (_st, bell_read_denied) = graphql_token(
		&env,
		&alpha_token,
		r#"query { myNotifications { id } }"#,
		json!({}),
	)
	.await;
	assert!(bell_read_denied["errors"].is_array(), "{bell_read_denied}");
	let (_st, bell_mark_denied) = graphql_token(
		&env,
		&alpha_token,
		r#"mutation($id: ID!) { markNotificationRead(id: $id) }"#,
		json!({ "id": Uuid::now_v7() }),
	)
	.await;
	assert!(bell_mark_denied["errors"].is_array(), "{bell_mark_denied}");

	// Undeclared kind is refused, and every denial inserts an audit row (never coalesced).
	let everywhere = board_placement(&env, tenant, None, json!({})).await;
	let tasks_only_token = scope_token::mint(
		&env.federation,
		&AppTokenClaims {
			tenant: tenant.into(),
			subject: "alice".into(),
			caller_kind: AppCallerKind::ViewerToken,
			app_version_id: Some(Uuid::now_v7()),
			app: Some(board_app()),
			placement: Some(PlacementScope::Tenant {
				placement_id: Some(everywhere),
				allowed_nodes: Some(BTreeSet::from([NodeName::parse(&alpha).unwrap()])),
			}),
			placement_settings: json!({}),
			node: None,
			declared_effects: DeclaredEffects::new([DeclaredEffect::Aidash(AidashDataKind::Tasks)]),
			run_id: None,
			run_task_id: None,
			duty_id: None,
			script_tool_version: None,
			invocation_id: None,
			exp: future_exp(),
		},
	)
	.unwrap();
	for _ in 0..2 {
		let (_st, refused) = graphql_token(
			&env,
			&tasks_only_token,
			r#"query { runs { total } }"#,
			json!({}),
		)
		.await;
		assert!(refused["errors"].is_array(), "{refused}");
	}
	for _ in 0..2 {
		let (_st, ok) = graphql_token(
			&env,
			&tasks_only_token,
			r#"query { tasks { total } }"#,
			json!({}),
		)
		.await;
		assert!(ok["errors"].is_null(), "{ok}");
	}
	let denials = env
		.count("SELECT count(*) FROM app_read_audit WHERE allowed = false AND kind = 'runs' AND reason = 'undeclared_effect'")
		.await;
	assert_eq!(denials, 2, "each denial must be recorded unconditionally");
	let coalesced_for_token = env
		.count(&format!(
			"SELECT count(*) FROM app_read_audit WHERE allowed = true AND kind = 'tasks' AND node = '{alpha}' AND viewer = 'alice' AND app_version_id IS NOT NULL"
		))
		.await;
	assert_eq!(
		coalesced_for_token, 2,
		"two distinct app_version_ids coalesce to 1 row each"
	);
}

#[rstest]
#[tokio::test]
async fn duty_firings_count_event_starts_once_but_keep_deliveries_and_clock_ticks(
	#[from(database)] database: DatabaseFuture,
) {
	use crate::apps::workspaces::repositories::{duties, duty_events};
	use aidash_domain::duties::{
		Tick, TickStatus,
		events::{DutyEvent, DutyTrigger, EventOutcome, EventSource, TriggerKind, WhileBusy},
	};

	let env = TestEnv::new(database.await).await;
	let tenant = "acme";
	let (node, auth) = env
		.seed_tenant_with_policy(tenant, full_policy(tenant, &["alice"]))
		.await;
	let alice = env.browser_person(&auth, tenant, "alice").await;
	let (thread, clock) = env.seed_run(tenant, &node, &alice).await;
	let (_, manual) = env.seed_run(tenant, &node, &alice).await;
	let (_, triggered) = env.seed_run(tenant, &node, &alice).await;
	let duty_id = env
		.seed_duty(tenant, thread, &alice, "Digest", "Summarize.")
		.await;
	let mut tx = env
		.federation
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	let now = Utc::now();
	let trigger_id = Uuid::now_v7();
	let trigger = DutyTrigger {
		id: trigger_id,
		duty_id,
		kind: TriggerKind::Webhook,
		while_busy: WhileBusy::All,
		allow_own_events: false,
		created_at: now - Duration::hours(1),
		created_by: "alice".into(),
	};
	duty_events::insert_trigger(tx.as_mut(), tenant, thread, &trigger)
		.await
		.unwrap();

	// A delivery can wake a Task that a genuine clock tick started.
	let started = Uuid::now_v7();
	let delivered = Uuid::now_v7();
	for (id, outcome, run, minutes) in [
		(started, EventOutcome::Started, &triggered, 3),
		(delivered, EventOutcome::Delivered, &clock, 2),
	] {
		let event = DutyEvent {
			id,
			duty_id,
			trigger_id,
			seq: 0,
			source: EventSource::Webhook,
			topic: None,
			event_key: None,
			event_id: Uuid::now_v7(),
			cause_task_id: None,
			cause_duty_id: None,
			chain_depth: 0,
			redelivered_from: None,
			attempts: 1,
			next_retry_at: None,
			received_at: now - Duration::minutes(minutes),
			payload: json!({}),
			payload_visible: true,
			outcome,
			reason: None,
			task_id: Some(run.task_id),
			router: None,
		};
		duty_events::insert_event(
			tx.as_mut(),
			tenant,
			thread,
			&event,
			(outcome == EventOutcome::Delivered).then_some(run.id),
			duty_events::StorageCheck::Unchecked,
		)
		.await
		.unwrap();
	}

	// The internal tick for the event-started Task sorts ahead of its event.
	let clock_tick = Uuid::now_v7();
	let manual_tick = Uuid::now_v7();
	for (id, task_id, minutes, started_by) in [
		(clock_tick, clock.task_id, 4, None),
		(manual_tick, manual.task_id, 1, Some("alice".to_owned())),
		(Uuid::now_v7(), triggered.task_id, 0, None),
	] {
		let at = now - Duration::minutes(minutes);
		let tick = Tick {
			id,
			duty_id,
			scheduled_at: at,
			recorded_at: at,
			status: TickStatus::Started,
			reason: None,
			task_id: Some(task_id),
			started_by,
			conductor: false,
		};
		duties::insert_tick(tx.as_mut(), tenant, thread, &tick)
			.await
			.unwrap();
	}
	tx.commit().await.unwrap();

	let result = env
		.graphql(
			&alice,
			"{
				recent: duties(firingLimit: 2) { items { firings { id source outcome } } }
				older: duties(firingOffset: 2) { items { firings { id source taskId triggerId } } }
			}",
			json!({}),
		)
		.await;
	assert!(result["errors"].is_null(), "{result}");
	assert_eq!(
		result["data"]["recent"]["items"][0]["firings"],
		json!([
			{"id": manual_tick, "source": "manual", "outcome": "started"},
			{"id": delivered, "source": "webhook", "outcome": "delivered"}
		])
	);
	assert_eq!(
		result["data"]["older"]["items"][0]["firings"],
		json!([
			{"id": started, "source": "webhook", "taskId": triggered.task_id, "triggerId": trigger_id},
			{"id": clock_tick, "source": "scheduled", "taskId": clock.task_id, "triggerId": null}
		])
	);

	// A delivery failure still belongs to the Run it woke. Only the other
	// event created a Task and owns its settlement tick.
	use crate::database::lock_order::{LockKey, LockMode, LockResource, execute_update_for_mode};
	use reinhardt::query::{Alias, Expr};
	for (resource, id, column, value) in [
		(LockResource::DutyEvents, delivered, "outcome", "failed"),
		(LockResource::Tasks, triggered.task_id, "status", "FAILED"),
	] {
		let mut tx = env
			.federation
			.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		execute_update_for_mode(
			tx.as_mut(),
			resource,
			vec![LockKey::Uuid(id)],
			LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(Alias::new(column), value)
					.and_where(Expr::col(Alias::new("id")).eq(Expr::value(id)));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	let pass = test_root(async |outside| {
		crate::apps::workspaces::services::duties::pass(outside, &env.federation, Utc::now()).await
	})
	.await
	.unwrap();
	assert_eq!(pass.settled, 3);

	let result = env
		.graphql(
			&alice,
			"{
			recent: duties(firingLimit: 2) { items { firings { id source } } }
			older: duties(firingOffset: 2) { items { firings { id source outcome taskId triggerId } } }
		}",
			json!({}),
		)
		.await;
	assert!(result["errors"].is_null(), "{result}");
	assert_eq!(
		result["data"]["recent"]["items"][0]["firings"],
		json!([
			{"id": manual_tick, "source": "manual"},
			{"id": delivered, "source": "webhook"}
		])
	);
	assert_eq!(
		result["data"]["older"]["items"][0]["firings"],
		json!([
			{"id": started, "source": "webhook", "outcome":"failed", "taskId": triggered.task_id, "triggerId": trigger_id},
			{"id": clock_tick, "source": "scheduled", "outcome":"completed", "taskId": clock.task_id, "triggerId": null}
		])
	);
}

#[rstest]
#[tokio::test]
async fn v2_v3_revocation_run_read_dependencies_and_hidden_outputs(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let tenant = "acme";
	let (_default_node, auth) = env
		.seed_tenant_with_policy(tenant, two_node_policy(tenant, None))
		.await;
	let alpha = env.create_node(tenant, "alpha").await;
	let beta = env.create_node(tenant, "beta").await;
	let alice = env.browser_person(&auth, tenant, "alice").await;
	let bob = env.browser_person(&auth, tenant, "bob").await;

	let (_thread_alpha, run_alpha) = env.seed_run(tenant, &alpha, &alice).await;
	let (_thread_beta, run_beta) = env.seed_run(tenant, &beta, &alice).await;
	let (_, filtered_run) = env.seed_run(tenant, &beta, &bob).await;
	let (drive_id, _drive_ver_id, drive_entry_id) = seed_drive_file(
		&env,
		tenant,
		&beta,
		"secret.txt",
		b"drive dependency",
		&alice,
	)
	.await;

	// Record an output on `run_beta` and a Run Read dependency via Run-scoped token on `alpha`.
	let output_id = Uuid::now_v7();
	sqlx::query(
		"INSERT INTO authorization_run_outputs (run_id, tenant, thread_id, resource_kind, resource_id) \
		 VALUES ($1, $2, $3, 'task', $4)",
	)
	.bind(run_beta.id)
	.bind(tenant)
	.bind(run_beta.thread_id)
	.bind(output_id)
	.execute(env.driver())
	.await
	.unwrap();

	// A tool of the Tenant's own reaches its Run's Node and no other.
	let walled = script_token(&env, &bob, &run_beta, &alpha);
	let read_beta = "query($n: String!) { drive(node: $n) { total } }";
	let (_, refused) = graphql_token(&env, &walled, read_beta, json!({"n": beta})).await;
	assert!(refused["errors"].is_array(), "{refused}");
	assert_eq!(
		env.count(&format!(
			"SELECT count(*) FROM app_run_reads WHERE run_id='{}'",
			run_beta.id
		))
		.await,
		0
	);
	let run_token = script_token(&env, &bob, &run_beta, &alpha);
	let (_st, read_res) = graphql_token(
		&env,
		&run_token,
		r#"query($n: String!) { tasks(node: $n) { total } }"#,
		json!({ "n": alpha }),
	)
	.await;
	assert!(read_res["errors"].is_null(), "{read_res}");
	// A command reaches only its own Node, though Bob may read both.
	let (_st, elsewhere) = graphql_token(
		&env,
		&run_token,
		r#"query($n: String!) { tasks(node: $n) { total } }"#,
		json!({ "n": beta }),
	)
	.await;
	assert_eq!(
		elsewhere["errors"][0]["extensions"]["code"], "FORBIDDEN",
		"{elsewhere}"
	);

	// V3: Read recorded in `app_run_reads`.
	let app_reads = env
		.count(&format!(
			"SELECT count(*) FROM app_run_reads WHERE run_id = '{}' AND node = '{alpha}' AND kind = 'tasks' AND source='\"node\"'",
			run_beta.id
		))
		.await;
	assert_eq!(app_reads, 1);

	// Two full batches plus one row. Only the delivered file and version
	// become dependencies of each page, even though total covers all rows.
	sqlx::query("UPDATE drives SET head=201 WHERE id=$1")
		.bind(drive_id)
		.execute(env.driver())
		.await
		.unwrap();
	sqlx::query("INSERT INTO drive_versions (id,tenant,drive_id,version,author,created_at,change_count)
		SELECT gen_random_uuid(),tenant,drive_id,n,author,now(),1 FROM drive_versions CROSS JOIN generate_series(2,201) n WHERE drive_id=$1 AND version=1")
	.bind(drive_id).execute(env.driver()).await.unwrap();
	sqlx::query("INSERT INTO drive_entries (id,tenant,drive_id,path,digest,size,media_type,added_in_version,indexed)
		SELECT gen_random_uuid(),tenant,drive_id,'z-'||lpad(n::text,3,'0'),digest,size,media_type,n,false FROM drive_entries CROSS JOIN generate_series(2,201) n WHERE id=$1")
	.bind(drive_entry_id).execute(env.driver()).await.unwrap();
	// An administrator sees this extra private file. It was never part
	// of Bob's aggregate and must not invalidate it when Alice reads his Run.
	sqlx::query("INSERT INTO drive_entries (id,tenant,drive_id,path,digest,size,media_type,added_in_version,indexed)
		SELECT gen_random_uuid(),tenant,drive_id,'private/alice/extra.txt',digest,size,media_type,1,false FROM drive_entries WHERE id=$1")
	.bind(drive_entry_id).execute(env.driver()).await.unwrap();
	// This producer contributes to total without appearing on either page.
	sqlx::query("UPDATE drive_versions SET run_id=$1 WHERE drive_id=$2 AND version=50")
		.bind(run_alpha.id)
		.bind(drive_id)
		.execute(env.driver())
		.await
		.unwrap();
	let own_token = script_token(&env, &bob, &run_beta, &beta);
	for (offset, path, version) in [(0, "secret.txt", 201), (1, "z-002", 200)] {
		let (status, page)=graphql_token(&env,&own_token,
			r#"query($n:String!,$start:Int!){ drive(node:$n,limit:1,offset:$start){files{path} versions{version} total} }"#,
			json!({"n":beta,"start":offset})).await;
		assert_eq!(status, 200);
		assert_eq!(
			page["data"]["drive"],
			json!({"files":[{"path":path}],"versions":[{"version":version}],"total":201}),
			"{page}"
		);
		for query in [
			format!(
				"SELECT count(*) FROM drive_run_reads WHERE run_id='{}'",
				run_beta.id
			),
			format!(
				"SELECT count(*) FROM app_run_reads WHERE run_id='{}' AND kind='drive' AND source LIKE '%drive_version%'",
				run_beta.id
			),
		] {
			assert_eq!(env.count(&query).await, offset + 1);
		}
	}

	let filtered_token = scope_token::mint(
		&env.federation,
		&AppTokenClaims {
			tenant: tenant.into(),
			subject: "bob".into(),
			caller_kind: AppCallerKind::ScriptRun,
			app_version_id: None,
			app: None,
			placement: None,
			placement_settings: json!({}),
			node: Some(NodeName::parse(&beta).unwrap()),
			declared_effects: all_aidash_effects(),
			run_id: Some(filtered_run.id),
			run_task_id: Some(filtered_run.task_id),
			duty_id: None,
			script_tool_version: Some("tool@1".into()),
			invocation_id: Some(Uuid::now_v7()),
			exp: future_exp(),
		},
	)
	.unwrap();
	let (_, filtered)=graphql_token(&env,&filtered_token,
		r#"query($n:String!, $f:JSON!){drive(node:$n,filter:$f){files{path} total}}"#,
		json!({"n":beta,"f":{"condition":{"field":"path","op":"exact","value_type":"text","value":"secret.txt"}}})).await;
	assert_eq!(
		filtered["data"]["drive"],
		json!({"files":[{"path":"secret.txt"}],"total":1}),
		"{filtered}"
	);

	// Before revocation, `bob` sees `run_beta`'s output.
	let before = env
		.graphql(
			&bob,
			r#"query { runs { items { id outputs { id kind } outputsHidden } } }"#,
			json!({}),
		)
		.await;
	assert!(before["errors"].is_null(), "{before}");
	let before_beta = before["data"]["runs"]["items"]
		.as_array()
		.unwrap()
		.iter()
		.find(|r| r["id"] == run_beta.id.to_string())
		.unwrap();
	assert_eq!(before_beta["outputs"].as_array().unwrap().len(), 1);
	assert_eq!(before_beta["outputsHidden"], false);

	// Withdraw only the off-page publisher's dependency. Both Nodes and
	// both page rows remain readable, but the previous total is no longer safe.
	let dependency = Uuid::now_v7();
	sqlx::query("INSERT INTO app_run_reads(id,tenant,run_id,node,kind,source,created_at) VALUES ($1,$2,$3,$4,'settings',$5,now())")
	.bind(dependency).bind(tenant).bind(run_alpha.id).bind(&alpha)
	.bind(serde_json::to_string(&super::aidash_audit::AppSource::Viewer("alice".into())).unwrap())
	.execute(env.driver()).await.unwrap();
	let reduced=env.graphql(&bob,r#"query($n:String!){drive(node:$n,limit:1){total files{path} versions{version}} runs{items{id}}}"#,json!({"n":beta})).await;
	assert_eq!(
		reduced["data"]["drive"],
		json!({"total":200,"files":[{"path":"secret.txt"}],"versions":[{"version":201}]}),
		"{reduced}"
	);
	assert!(
		reduced["data"]["runs"]["items"]
			.as_array()
			.unwrap()
			.iter()
			.all(|r| r["id"] != run_beta.id.to_string()),
		"{reduced}"
	);
	assert!(
		reduced["data"]["runs"]["items"]
			.as_array()
			.unwrap()
			.iter()
			.any(|r| r["id"] == filtered_run.id.to_string()),
		"{reduced}"
	);
	sqlx::query("DELETE FROM app_run_reads WHERE id=$1")
		.bind(dependency)
		.execute(env.driver())
		.await
		.unwrap();
	seed_drive_file(&env, tenant, &alpha, "report.txt", b"report", &alice).await;

	// Revoke `bob`'s access to `alpha` while keeping `beta` readable.
	let bob_beta_only = two_node_policy(tenant, Some(&beta));
	env.replace_policy(&auth, tenant, bob_beta_only).await;

	// V2: `alpha` tasks disappear AND `run_beta` (with its output) is hidden from `bob`
	// because `run_beta` read `alpha` via `app_run_reads`.
	let after = env
		.graphql(
			&bob,
			r#"query { tasks { items { id } total } runs { items { id outputs { id } outputsHidden } } }"#,
			json!({}),
		)
		.await;
	assert!(after["errors"].is_null(), "{after}");
	assert_eq!(after["data"]["tasks"]["total"], 2);
	let after_items = after["data"]["runs"]["items"].as_array().unwrap();
	assert!(
		after_items
			.iter()
			.all(|r| r["id"] != run_beta.id.to_string()),
		"run_beta must be hidden from bob once its alpha read dependency is revoked: {after_items:?}"
	);

	// `alice`, who still reads both `alpha` and `beta`, still sees `run_beta` and its output.
	let alice_after = env
		.graphql(
			&alice,
			r#"query { runs { items { id outputs { id } outputsHidden } } }"#,
			json!({}),
		)
		.await;
	assert!(alice_after["errors"].is_null(), "{alice_after}");
	let alice_beta = alice_after["data"]["runs"]["items"]
		.as_array()
		.unwrap()
		.iter()
		.find(|r| r["id"] == run_beta.id.to_string())
		.unwrap();
	assert_eq!(alice_beta["outputs"].as_array().unwrap().len(), 1);
	assert_eq!(alice_beta["outputsHidden"], false);

	let denied = env
		.http
		.get(format!(
			"{}/api/app/drive/content?node={alpha}&path=report.txt",
			env.server.url
		))
		.header("authorization", format!("Bearer {run_token}"))
		.send()
		.await
		.unwrap();
	assert_eq!(denied.status().as_u16(), 403);

	// Viewer Token reads record NO Run reads.
	let everywhere = board_placement(&env, tenant, None, json!({})).await;
	let viewer_token = scope_token::mint(
		&env.federation,
		&AppTokenClaims {
			tenant: tenant.into(),
			subject: "alice".into(),
			caller_kind: AppCallerKind::ViewerToken,
			app_version_id: Some(Uuid::now_v7()),
			app: Some(board_app()),
			placement: Some(PlacementScope::Tenant {
				placement_id: Some(everywhere),
				allowed_nodes: None,
			}),
			placement_settings: json!({}),
			node: None,
			declared_effects: all_aidash_effects(),
			run_id: None,
			run_task_id: None,
			duty_id: None,
			script_tool_version: None,
			invocation_id: None,
			exp: future_exp(),
		},
	)
	.unwrap();
	let (status, response) = graphql_token(
		&env,
		&viewer_token,
		r#"query { tasks { total } }"#,
		json!({}),
	)
	.await;
	assert_eq!(status, 200);
	assert!(response["errors"].is_null(), "{response}");
	assert_eq!(response["data"]["tasks"]["total"], 3, "{response}");
	let total_run_reads = env
		.count(&format!(
			"SELECT count(*) FROM app_run_reads WHERE run_id = '{}'",
			run_alpha.id
		))
		.await;
	assert_eq!(total_run_reads, 0);
}

#[rstest]
#[tokio::test]
async fn v4_v5_v6_large_drive_stream_notify_isolation_and_read_only_schema(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let tenant = "acme";
	let (_default_node, auth) = env
		.seed_tenant_with_policy(tenant, full_policy(tenant, &["alice", "bob"]))
		.await;
	let alpha = env.create_node(tenant, "alpha").await;
	let alice = env.browser_person(&auth, tenant, "alice").await;
	let bob = env.browser_person(&auth, tenant, "bob").await;
	let (thread_alpha, run_alpha) = env.seed_run(tenant, &alpha, &alice).await;
	let duty_id = env
		.seed_duty(tenant, thread_alpha, &alice, "KPI check", "Check KPI.")
		.await;

	// V4: Stream a 17 MiB (> 16 MiB GraphQL limit) Drive file over `/api/app/drive/content`.
	let size = 17 * 1024 * 1024 + 123;
	let mut payload = vec![0_u8; size];
	for (i, b) in payload.iter_mut().enumerate() {
		*b = (i % 251) as u8;
	}
	seed_drive_file(&env, tenant, &alpha, "large.bin", &payload, &alice).await;

	let in_alpha = board_placement(&env, tenant, Some(&alpha), json!({})).await;
	let drive_token = scope_token::mint(
		&env.federation,
		&AppTokenClaims {
			tenant: tenant.into(),
			subject: "alice".into(),
			caller_kind: AppCallerKind::ViewerToken,
			app_version_id: Some(Uuid::now_v7()),
			app: Some(board_app()),
			placement: Some(PlacementScope::Node {
				placement_id: Some(in_alpha),
				node: NodeName::parse(&alpha).unwrap(),
			}),
			placement_settings: json!({}),
			node: None,
			declared_effects: DeclaredEffects::new([DeclaredEffect::Aidash(AidashDataKind::Drive)]),
			run_id: None,
			run_task_id: None,
			duty_id: None,
			script_tool_version: None,
			invocation_id: None,
			exp: future_exp(),
		},
	)
	.unwrap();

	let resp = env
		.http
		.get(format!(
			"{}/api/app/drive/content?node={alpha}&path=large.bin",
			env.server.url
		))
		.header("authorization", format!("Bearer {drive_token}"))
		.send()
		.await
		.unwrap();
	assert_eq!(resp.status().as_u16(), 200);
	let downloaded = resp.bytes().await.unwrap();
	assert_eq!(downloaded.len(), size);
	assert_eq!(downloaded[0], payload[0]);
	assert_eq!(downloaded[size - 1], payload[size - 1]);

	let browser = env
		.http
		.get(format!(
			"{}/api/app/drive/content?node={alpha}&path=large.bin",
			env.server.url
		))
		.header("cookie", format!("__Host-aidash-session={}", alice.secret))
		.header("origin", "https://127.0.0.1:8080")
		.header("x-aidash-context", &alice.context)
		.send()
		.await
		.unwrap();
	assert_eq!(browser.status().as_u16(), 200);
	assert_eq!(browser.bytes().await.unwrap().as_ref(), payload.as_slice());
	// Byte-range streaming works too, also across the 4 MiB parts a download is
	// read in.
	for (first, last) in [(100, 199), (4_194_300, 4_194_310), (4_194_300, size - 1)] {
		let partial = env
			.http
			.get(format!(
				"{}/api/app/drive/content?node={alpha}&path=large.bin",
				env.server.url
			))
			.header("authorization", format!("Bearer {drive_token}"))
			.header("range", format!("bytes={first}-{last}"))
			.send()
			.await
			.unwrap();
		assert_eq!(partial.status().as_u16(), 206);
		assert!(
			partial.bytes().await.unwrap() == payload[first..=last],
			"wrong bytes for {first}-{last}"
		);
	}

	// V5: `notify` reaches ONLY the acting person's bell (`myNotifications`) under BOTH
	// ViewerToken and ScriptRun (Run/Duty) contexts.
	let everywhere = board_placement(&env, tenant, None, json!({})).await;
	let notify_token = scope_token::mint(
		&env.federation,
		&AppTokenClaims {
			tenant: tenant.into(),
			subject: "alice".into(),
			caller_kind: AppCallerKind::ViewerToken,
			app_version_id: Some(Uuid::now_v7()),
			app: Some(board_app()),
			placement: Some(PlacementScope::Tenant {
				placement_id: Some(everywhere),
				allowed_nodes: None,
			}),
			placement_settings: json!({}),
			node: None,
			declared_effects: DeclaredEffects::new([DeclaredEffect::Notify]),
			run_id: None,
			run_task_id: None,
			duty_id: None,
			script_tool_version: None,
			invocation_id: None,
			exp: future_exp(),
		},
	)
	.unwrap();
	let (_st, sent) = graphql_token(
		&env,
		&notify_token,
		r#"mutation { notify(title: "Report ready", body: "KPI updated.", link: "/collaboration?channel=abc") { id createdAt deduplicated } }"#,
		json!({}),
	)
	.await;
	assert!(sent["errors"].is_null(), "{sent}");
	assert_eq!(sent["data"]["notify"]["deduplicated"], false, "{sent}");

	// #1658 d45: an app sends events only when its version declares `events:emit`,
	// and nothing that starts work passes a token that was narrowed to reads.
	let viewer_with = |effects: DeclaredEffects| {
		scope_token::mint(
			&env.federation,
			&AppTokenClaims {
				tenant: tenant.into(),
				subject: "alice".into(),
				caller_kind: AppCallerKind::ViewerToken,
				app_version_id: Some(Uuid::now_v7()),
				app: Some(board_app()),
				placement: Some(PlacementScope::Tenant {
					placement_id: Some(everywhere),
					allowed_nodes: None,
				}),
				placement_settings: json!({}),
				node: None,
				declared_effects: effects,
				run_id: None,
				run_task_id: None,
				duty_id: None,
				script_tool_version: None,
				invocation_id: None,
				exp: future_exp(),
			},
		)
		.unwrap()
	};
	const SEND: &str = r#"mutation($n: String!) { emitEvent(node: $n, topic: "board.changed", payload: {}, key: "k", deliverAt: "2099-01-01T00:00:00Z") { delayed } }"#;
	const CANCEL: &str = r#"mutation($n: String!) { cancelEvent(node: $n, topic: "board.changed", key: "k") { cancelled } }"#;
	const START: &str = r#"mutation($n: String!) { startAgent(input: { node: $n, agent: "triage", title: "t", prompt: "p", eventKey: "k" }) { status } }"#;
	const ASK: &str = r#"mutation($n: String!) { generateWithModel(input: { node: $n, model: "fast", input: "hi" }) { text } }"#;
	let declared = DeclaredEffects::new([
		DeclaredEffect::RecordsRead,
		DeclaredEffect::Notify,
		DeclaredEffect::EventsEmit,
		DeclaredEffect::Model("fast".into()),
		DeclaredEffect::Agent("triage".into()),
	]);
	let reading =
		viewer_with(crate::apps::tenant_apps::service::narrow_effects_for_method(&declared, true));
	for query in [SEND, CANCEL, START, ASK] {
		let (_, refused) = graphql_token(&env, &reading, query, json!({ "n": alpha })).await;
		assert_eq!(
			refused["errors"][0]["extensions"]["code"], "FORBIDDEN",
			"{refused}"
		);
	}
	let undeclared = "SELECT count(*) FROM app_read_audit WHERE viewer = 'alice' AND reason = 'undeclared_effect' AND NOT allowed AND kind IN ('events:emit', 'agent', 'model')";
	assert_eq!(env.count(undeclared).await, 4);
	let waiting = "SELECT count(*) FROM duty_delayed_events WHERE topic = 'board.changed'";
	assert_eq!(env.count(waiting).await, 0);
	let writing = viewer_with(declared);
	let (_, sent) = graphql_token(&env, &writing, SEND, json!({ "n": alpha })).await;
	assert_eq!(sent["data"]["emitEvent"]["delayed"], true, "{sent}");
	assert_eq!(env.count(waiting).await, 1);
	let (_, cancelled) = graphql_token(&env, &writing, CANCEL, json!({ "n": alpha })).await;
	assert_eq!(
		cancelled["data"]["cancelEvent"]["cancelled"], true,
		"{cancelled}"
	);

	let script_notify_token = scope_token::mint(
		&env.federation,
		&AppTokenClaims {
			tenant: tenant.into(),
			subject: "alice".into(),
			caller_kind: AppCallerKind::ScriptRun,
			app_version_id: None,
			app: None,
			placement: None,
			placement_settings: json!({}),
			node: Some(NodeName::parse(&alpha).unwrap()),
			declared_effects: DeclaredEffects::new([DeclaredEffect::Notify]),
			run_id: Some(run_alpha.id),
			run_task_id: Some(run_alpha.task_id),
			duty_id: Some(duty_id),
			script_tool_version: Some("report.router@1".into()),
			invocation_id: Some(Uuid::now_v7()),
			exp: future_exp(),
		},
	)
	.unwrap();
	let (_st, script_sent) = graphql_token(
		&env,
		&script_notify_token,
		r#"mutation { notify(title: "Duty digest", body: "Threshold crossed.", link: "/settings?view=schedules") { id } }"#,
		json!({}),
	)
	.await;
	assert!(script_sent["errors"].is_null(), "{script_sent}");
	// Two at once under one key, and a later one that says something else, ring once.
	let keyed = |title: &str| {
		format!(
			r#"mutation {{ notify(title: "{title}", body: "b", idempotencyKey: "once") {{ id createdAt deduplicated }} }}"#
		)
	};
	let first = keyed("First");
	let ((_, one), (_, two)) = tokio::join!(
		graphql_token(&env, &script_notify_token, &first, json!({})),
		graphql_token(&env, &script_notify_token, &first, json!({}))
	);
	let notice = one["data"]["notify"]["id"].clone();
	let read = env
		.graphql(
			&alice,
			"mutation($id: ID!) { markNotificationRead(id: $id) }",
			json!({ "id": notice }),
		)
		.await;
	assert_eq!(read["data"]["markNotificationRead"], true, "{read}");
	let (_, late) = graphql_token(&env, &script_notify_token, &keyed("Second"), json!({})).await;
	// Every answer names the one notice in the bell, and only one sent it.
	let receipts = [&one, &two, &late].map(|answer| &answer["data"]["notify"]);
	for receipt in receipts {
		assert_eq!(receipt["id"], notice, "{receipt}");
		assert_eq!(receipt["createdAt"], receipts[0]["createdAt"], "{receipt}");
	}
	let sent = |receipt: &Value| receipt["deduplicated"] == false;
	assert_eq!(receipts.iter().filter(|receipt| sent(receipt)).count(), 1);
	assert!(!sent(receipts[2]), "{late}");

	let alice_notes = env
		.graphql(
			&alice,
			r#"query { myNotifications { id title body link sourceKind readAt } }"#,
			json!({}),
		)
		.await;
	let kept = alice_notes["data"]["myNotifications"]
		.as_array()
		.unwrap()
		.iter()
		.find(|kept| kept["id"] == notice)
		.unwrap();
	assert_eq!(kept["title"], "First");
	assert!(kept["readAt"].is_string(), "{kept}");
	let kinds: BTreeSet<_> = alice_notes["data"]["myNotifications"]
		.as_array()
		.unwrap()
		.iter()
		.map(|kept| kept["sourceKind"].as_str().unwrap())
		.collect();
	assert_eq!(kinds, BTreeSet::from(["script_run", "viewer_token"]));
	let bob_notes = env
		.graphql(&bob, r#"query { myNotifications { id title } }"#, json!({}))
		.await;
	assert_eq!(
		alice_notes["data"]["myNotifications"]
			.as_array()
			.unwrap()
			.len(),
		3
	);
	assert_eq!(
		bob_notes["data"]["myNotifications"]
			.as_array()
			.unwrap()
			.len(),
		0
	);

	// Unsafe link is rejected.
	let (_st, bad_link) = graphql_token(
		&env,
		&notify_token,
		r#"mutation { notify(title: "Bad", body: "x", link: "https://evil.example") { id } }"#,
		json!({}),
	)
	.await;
	assert!(bad_link["errors"].is_array(), "{bad_link}");

	// V6: Schema introspection confirms NO mutation modifies Aidash data.
	let schema = env
		.graphql(
			&alice,
			r#"query { __schema { mutationType { fields { name } } } }"#,
			json!({}),
		)
		.await;
	let mutation_names: Vec<&str> = schema["data"]["__schema"]["mutationType"]["fields"]
		.as_array()
		.unwrap()
		.iter()
		.map(|f| f["name"].as_str().unwrap())
		.collect();
	// Stage 2 (#1657) adds `runAgent` for Script-tool Agent delegation; it is
	// not an Aidash-data mutation on Runs.
	for forbidden in [
		"task", "run", "drive", "person", "people", "duty", "duties", "decision", "spend",
		"setting",
	] {
		assert!(
			mutation_names
				.iter()
				.filter(|m| **m != "runAgent")
				.all(|m| !m.to_lowercase().contains(forbidden)),
			"unexpected Aidash data mutation in schema: {mutation_names:?}"
		);
	}
	assert!(mutation_names.contains(&"notify"));
	assert!(mutation_names.contains(&"markNotificationRead"));
}

#[rstest]
#[tokio::test]
async fn catalog_decisions_include_dependency_only_approvals_until_the_dependency_is_ready(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let tenant = "acme";
	let mut policy = two_node_policy(tenant, None);
	policy["policies"].as_array_mut().unwrap().extend([
		json!({"id":"bob-reads-registry","effect":"allow","subjects":{"ids":["bob"]},
			"actions":["registry.read"],"resources":{"kinds":["*"]}}),
		json!({"id":"bob-approves-tool","effect":"allow","subjects":{"ids":["bob"]},
			"actions":["catalog.approve"],"resources":{"kinds":["registry"],"ids":["tool/review-tool@1.0.0"]}}),
	]);
	let (node, auth) = env.seed_tenant_with_policy(tenant, policy).await;
	let alice = env.browser_person(&auth, tenant, "alice").await;
	let bob = env.browser_person(&auth, tenant, "bob").await;
	let direct = seed_catalog_request(&env, &node, &alice).await;
	// The Agent itself and its Model are outside Bob's approval authority.
	let model = json!({"id":"review-model","version":"1.0.0","kind":"model",
		"name":{"en":"Review model"},"description":{"en":"Fixture"},
		"config":{"provider":"openai_compatible","model_id":"fixture","endpoint":"http://127.0.0.1:9/v1",
			"context_window":128000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}});
	sqlx::query("INSERT INTO registry (tenant,id,version,kind,metadata) VALUES ('acme','review-model','1.0.0','model',$1)")
		.bind(model).execute(env.driver()).await.unwrap();
	let agent = json!({"id":"review-agent","version":"1.0.0","kind":"agent",
		"name":{"en":"Review agent"},"description":{"en":"Uses review tool"},
		"config":{"model":{"id":"review-model","version":"1.0.0"},
			"instructions":"Wait","bindings":[{"kind":"tool","target":{
				"registry_deployment":env.federation.config.deployment,"id":"review-tool","version":"1.0.0"},
				"narrow":{}}],"remove_default":[],"exposure":{"version":"deferred@1"}}});
	sqlx::query("INSERT INTO registry (tenant,id,version,kind,metadata) VALUES ('acme','review-agent','1.0.0','agent',$1)")
		.bind(agent).execute(env.driver()).await.unwrap();
	let indirect = create_catalog_request(&env, &node, &alice, "review-agent").await;
	let query = "{ decisions { items { id } total } }";
	let before = env.graphql(&bob, query, json!({})).await;
	assert_eq!(before["data"]["decisions"]["total"], 2, "{before}");
	for id in [direct, indirect] {
		assert!(
			before["data"]["decisions"]["items"]
				.as_array()
				.unwrap()
				.iter()
				.any(|row| row["id"] == id.to_string()),
			"{before}"
		);
	}
	crate::database::run_owner(crate::database::run_root(async |outside| {
		auth.set_catalog(
			outside,
			tenant,
			&NodeName::parse(&node).unwrap(),
			&aidash_domain::registry::EntityRef {
				id: "review-tool".into(),
				version: "1.0.0".into(),
			},
			0,
			true,
			"deployment_administrator",
		)
		.await
	}))
	.await
	.unwrap();
	let after = env.graphql(&bob, query, json!({})).await;
	assert_eq!(after["data"]["decisions"]["total"], 0, "{after}");
}

/// A built-in app, which no Catalog Approval bounds.
fn board_app() -> aidash_domain::registry::EntityRef {
	aidash_domain::registry::EntityRef {
		id: "aidash.collection-view".into(),
		version: "1.0.0".into(),
	}
}

/// Places `board_app` in one Node or in the whole Tenant. A Viewer Token works
/// only while the Placement it names is there.
async fn board_placement(
	env: &TestEnv,
	tenant: &str,
	node: Option<&str>,
	settings: serde_json::Value,
) -> Uuid {
	let id = Uuid::now_v7();
	sqlx::query(
		"INSERT INTO app_placements (id, tenant, app_id, source, scope, node, name, settings, \
		 revision, created_by, created_at, updated_by, updated_at) \
		 VALUES ($1, $2, $3, 'builtin', $4, $5, 'Board', $6, 1, 'alice', now(), 'alice', now())",
	)
	.bind(id)
	.bind(tenant)
	.bind(board_app().id)
	.bind(if node.is_some() { "node" } else { "tenant" })
	.bind(node)
	.bind(settings)
	.execute(env.driver())
	.await
	.unwrap();
	id
}

fn script_run_token(env: &TestEnv, owner: &BrowserPerson, run: &aidash_domain::Run) -> String {
	script_token(env, owner, run, run.node.as_str())
}

/// The token of a tool in `node` that may also read `sources` for a notice.
async fn reaching_token(
	env: &TestEnv,
	owner: &BrowserPerson,
	run: &aidash_domain::Run,
	node: &str,
	sources: &[&str],
) -> String {
	let version = Uuid::now_v7().as_u128() % 1_000_000;
	let tool = ("acme.reader", format!("1.0.{version}"));
	let tool = (tool.0, tool.1.as_str());
	let reads = ["tasks", "runs", "spend", "settings"].map(|kind| format!("aidash:{kind}"));
	flows::seed_tool(env, tool, json!([{ "read": reads, "to": "bell" }])).await;
	for source in sources {
		flows::approve(env, node, tool, (source, "bell"), None).await;
	}
	flows::token_of(env, owner, run, node, tool, flows::DUTY).await
}

/// The token of a Script tool's command in `node`.
fn script_token(
	env: &TestEnv,
	owner: &BrowserPerson,
	run: &aidash_domain::Run,
	node: &str,
) -> String {
	scope_token::mint(
		&env.federation,
		&AppTokenClaims {
			tenant: owner.identity.tenant.clone(),
			subject: owner.identity.subject.clone(),
			caller_kind: AppCallerKind::ScriptRun,
			app_version_id: None,
			app: None,
			placement: None,
			placement_settings: json!({}),
			node: Some(NodeName::parse(node).unwrap()),
			declared_effects: all_aidash_effects(),
			run_id: Some(run.id),
			run_task_id: Some(run.task_id),
			duty_id: None,
			script_tool_version: Some("tool@1".into()),
			invocation_id: Some(Uuid::now_v7()),
			exp: future_exp(),
		},
	)
	.unwrap()
}

#[rstest]
#[tokio::test]
async fn decision_reads_survive_answers_and_takeover_but_not_lost_authority(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let tenant = "acme";
	let (node, auth) = env
		.seed_tenant_with_policy(tenant, two_node_policy(tenant, None))
		.await;
	let alice = env.browser_person(&auth, tenant, "alice").await;
	let bob = env.browser_person(&auth, tenant, "bob").await;
	let (thread, producer) = env.seed_run(tenant, &node, &alice).await;
	let (_, consumer) = env.seed_run(tenant, &node, &alice).await;
	for kind in ["APPROVAL_REQUIRED", "MCP_ELICITATION"] {
		sqlx::query("INSERT INTO human_requests (id, tenant, thread_id, run_id, kind, prompt, request_key, created_at, participant_recipient) VALUES ($1,$2,$3,$4,$5,'Private question',$6,now(),'alice')")
			.bind(Uuid::new_v4()).bind(tenant).bind(thread).bind(producer.id).bind(kind).bind(Uuid::new_v4().to_string()).execute(env.driver()).await.unwrap();
	}
	let sampling = Uuid::new_v4();
	let tool = Uuid::new_v4();
	for (id, kind, data) in [
		(
			sampling,
			"sampling",
			json!({"run_id":producer.id,"targets":["sampling:demo"],
			"sampling_target":{"agent":"fixture","plugin":"demo","server":"demo","digest":"digest","origin":"https://example.org"},
			"created_at":Utc::now()}),
		),
		(
			tool,
			"tool_call",
			json!({"run_id":producer.id,"targets":["tool:demo@1.0.0#invoke"],
			"tool":"demo","version":"1.0.0","operation":"invoke","created_at":Utc::now()}),
		),
	] {
		sqlx::query("INSERT INTO core_records (id,tenant,owner,kind,state,revision,data,expires_at) VALUES ($1,$2,'alice',$3,'pending',1,$4,now()+interval '5 minutes')")
			.bind(id).bind(tenant).bind(kind).bind(data).execute(env.driver()).await.unwrap();
	}
	let duty = env
		.seed_duty(tenant, thread, &bob, "Digest", "Summarize")
		.await;
	sqlx::query(
		"UPDATE duties SET halt = 'requester_left', halted_at = now(), successor = 'alice' WHERE id = $1",
	)
	.bind(duty)
	.execute(env.driver())
	.await
	.unwrap();

	let (_, listed) = graphql_token(
		&env,
		&script_run_token(&env, &alice, &consumer),
		"{ decisions { total } }",
		json!({}),
	)
	.await;
	assert_eq!(listed["data"]["decisions"]["total"], 5, "{listed}");
	sqlx::query("UPDATE human_requests SET response = '{\"answered\":true}'::jsonb, answered_by = 'alice' WHERE run_id = $1")
		.bind(producer.id).execute(env.driver()).await.unwrap();
	sqlx::query("UPDATE core_records SET state = 'approved', data = data || '{\"decided_by\":\"alice\"}'::jsonb WHERE id IN ($1, $2)")
		.bind(sampling).bind(tool).execute(env.driver()).await.unwrap();
	sqlx::query("UPDATE duties SET halt = 'paused', requester = 'alice', successor = NULL, credential_id = $2 WHERE id = $1")
		.bind(duty).bind(alice.identity.credential_id).execute(env.driver()).await.unwrap();

	let query = "{ decisions { total } runs { items { id } } }";
	let after = env.graphql(&alice, query, json!({})).await;
	assert_eq!(after["data"]["decisions"]["total"], 0, "{after}");
	assert!(
		after["data"]["runs"]["items"]
			.as_array()
			.unwrap()
			.iter()
			.any(|row| row["id"] == consumer.id.to_string()),
		"{after}"
	);

	// Either lost permission alone must hide the consumer's outputs.
	for action in ["human.read", "capability.approve"] {
		let mut policy = two_node_policy(tenant, None);
		policy["policies"].as_array_mut().unwrap().push(
			json!({"id":"deny-source","effect":"deny","subjects":{"ids":["alice"]},
		"actions":[action],"resources":{"kinds":["*"]}}),
		);
		env.replace_policy(&auth, tenant, policy).await;
		let denied = env.graphql(&alice, query, json!({})).await;
		assert!(
			!denied["data"]["runs"]["items"]
				.as_array()
				.unwrap()
				.iter()
				.any(|row| row["id"] == consumer.id.to_string()),
			"{action}: {denied}"
		);
	}
}

#[rstest]
#[tokio::test]
async fn budget_and_decision_reads_require_current_eligibility_even_with_node_read(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let tenant = "acme";
	let (node, auth) = env
		.seed_tenant_with_policy(tenant, two_node_policy(tenant, None))
		.await;
	let alice = env.browser_person(&auth, tenant, "alice").await;
	let bob = env.browser_person(&auth, tenant, "bob").await;
	sqlx::query("INSERT INTO budgets (id, tenant, scope_kind, scope_key, period, hard_limit_nanocredits, on_hard_limit, recipients, revision, created_at, created_by, updated_at) VALUES ($1, 'acme', 'tenant', '', 'monthly', 1, 'stop', '{}', 1, now(), 'alice', now())")
	.bind(Uuid::now_v7()).execute(env.driver()).await.unwrap();
	let cat_req_id = seed_catalog_request(&env, &node, &alice).await;
	for (kind, query) in [
		("spend", "query { spend { items { id } } }"),
		("settings", "query { settings { budgets { id } } }"),
		("decisions", "query { decisions { items { id } } }"),
	] {
		let (_, run) = env.seed_run(tenant, &node, &alice).await;
		if kind == "spend" {
			// The Tenant's own Budget is none of one Node's business.
			let walled = script_run_token(&env, &alice, &run);
			let (_, result) = graphql_token(&env, &walled, query, json!({})).await;
			assert_eq!(result["data"][kind]["items"], json!([]), "{result}");
		}
		let token = reaching_token(&env, &alice, &run, &node, &["tenant"]).await;
		let (_, result) = graphql_token(&env, &token, query, json!({})).await;
		let field = if kind == "settings" {
			"budgets"
		} else {
			"items"
		};
		assert_eq!(
			result["data"][kind][field].as_array().map(Vec::len),
			Some(1),
			"{result}"
		);
		if kind == "decisions" {
			assert_eq!(
				result["data"]["decisions"]["items"][0]["id"],
				cat_req_id.to_string()
			);
		}
		for (person, expected) in [(&alice, true), (&bob, false)] {
			let result = env
				.graphql(person, "query { runs { items { id } } }", json!({}))
				.await;
			assert_eq!(
				result["data"]["runs"]["items"]
					.as_array()
					.unwrap()
					.iter()
					.any(|row| row["id"] == run.id.to_string()),
				expected,
				"{kind}: {result}"
			);
		}
		if kind == "decisions" {
			sqlx::query("UPDATE catalog_approval_requests SET state = 'withdrawn', decided_by = 'alice', revision = revision + 1 WHERE id = $1")
				.bind(cat_req_id).execute(env.driver()).await.unwrap();
			let resolved = env
				.graphql(
					&alice,
					"{ decisions { total } runs { items { id } } }",
					json!({}),
				)
				.await;
			assert_eq!(resolved["data"]["decisions"]["total"], 0, "{resolved}");
			assert!(
				resolved["data"]["runs"]["items"]
					.as_array()
					.unwrap()
					.iter()
					.any(|row| row["id"] == run.id.to_string()),
				"{resolved}"
			);
			sqlx::query(
				"UPDATE catalog_approval_requests SET closure_digest = 'sha256:00' WHERE id = $1",
			)
			.bind(cat_req_id)
			.execute(env.driver())
			.await
			.unwrap();
			let response = env
				.graphql(
					&alice,
					"{ decisions { total } runs { items { id } } }",
					json!({}),
				)
				.await;
			assert_eq!(response["data"]["decisions"]["total"], 0, "{response}");
			assert!(
				!response["data"]["runs"]["items"]
					.as_array()
					.unwrap()
					.iter()
					.any(|row| row["id"] == run.id.to_string()),
				"{response}"
			);
		}
	}
}

#[rstest]
#[tokio::test]
async fn app_task_updated_at_tracks_only_its_own_changes(
	#[from(database)] database: DatabaseFuture,
) {
	use crate::apps::execution::models::Event;
	use crate::apps::workspaces::models::Task as TaskRecord;
	use reinhardt::db::migrations::{
		FilesystemSource, MigrationSource, executor::DatabaseMigrationExecutor,
	};
	use reinhardt::db::orm::Model as _;

	async fn post(env: &TestEnv, person: &BrowserPerson, path: &str, body: Value) -> Value {
		let response = env
			.browser_post(person, path)
			.json(&body)
			.send()
			.await
			.unwrap();
		let status = response.status();
		let result = response.json::<Value>().await.unwrap();
		assert!(status.is_success(), "{path} returned {status}: {result}");
		result
	}

	fn item<'a>(response: &'a Value, id: &Value) -> &'a Value {
		response["data"]["tasks"]["items"]
			.as_array()
			.unwrap()
			.iter()
			.find(|row| &row["id"] == id)
			.unwrap_or_else(|| panic!("missing Task {id} in {response}"))
	}

	let env = TestEnv::new(database.await).await;
	let tenant = "acme";
	let (node, auth) = env
		.seed_tenant_with_policy(tenant, two_node_policy(tenant, None))
		.await;
	let alice = env.browser_person(&auth, tenant, "alice").await;
	let opened = post(
		&env,
		&alice,
		"/api/threads",
		json!({
			"title": "Measurements", "request": "Report the units.",
			"target_kind": "node", "target": {"id": node, "version": "1"}
		}),
	)
	.await;
	let parent = &opened["task"];
	let thread = parent["thread_id"].as_str().unwrap();
	let child = post(
		&env,
		&alice,
		&format!("/api/threads/{thread}/tasks"),
		json!({"title": "Read scale", "description": "Record the units.", "parent_id": parent["id"]}),
	)
	.await;
	let query = "{ tasks { items { id status createdAt updatedAt } } }";
	let before = env.graphql(&alice, query, json!({})).await;
	let original = item(&before, &child["id"]);
	assert_eq!(original["status"], "OPEN");
	assert_eq!(original["updatedAt"], original["createdAt"]);

	let id = child["id"].as_str().unwrap();
	post(
		&env,
		&alice,
		&format!("/api/tasks/{id}/abandon"),
		json!({"revision": child["revision"], "reason": "Already measured"}),
	)
	.await;
	let after = env.graphql(&alice, query, json!({})).await;
	let abandoned = item(&after, &child["id"]);
	assert_eq!(abandoned["status"], "ABANDONED");
	assert_eq!(abandoned["createdAt"], original["createdAt"]);
	let time =
		|value: &Value| chrono::DateTime::parse_from_rfc3339(value.as_str().unwrap()).unwrap();
	assert!(time(&abandoned["updatedAt"]) > time(&original["updatedAt"]));
	assert_eq!(item(&after, &parent["id"]), item(&before, &parent["id"]));
	let again = env.graphql(&alice, query, json!({})).await;
	assert_eq!(item(&again, &child["id"]), abandoned);

	let mut tx = env.database.begin_fixture().await;
	let task = TaskRecord::objects()
		.filter(TaskRecord::field_id().eq(Uuid::parse_str(id).unwrap()))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	let event = Event::objects()
		.filter(Event::field_thread_id().eq(Some(task.thread_id)))
		.filter(Event::field_kind().eq("task.abandoned".to_owned()))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(time(&abandoned["updatedAt"]), task.updated_at.unwrap());

	// Reinstall the migration over the same records. Now neither Task has
	// a row timestamp and only the child has an abandonment event.
	let source = FilesystemSource::new(
		std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"),
	);
	let migration = source
		.get_migration("workspaces", "0157_task_updated_at")
		.await
		.unwrap();
	let mut executor = DatabaseMigrationExecutor::new(env.database.owner_connection.clone())
		.with_migration_history(source.all_migrations().await.unwrap());
	executor
		.rollback_migrations(std::slice::from_ref(&migration))
		.await
		.unwrap();
	executor.apply_migrations(&[migration]).await.unwrap();
	let legacy = env.graphql(&alice, query, json!({})).await;
	assert_eq!(
		time(&item(&legacy, &child["id"])["updatedAt"]),
		event.created_at
	);
	assert_eq!(item(&legacy, &parent["id"]), item(&before, &parent["id"]));
}

#[rstest]
#[tokio::test]
async fn filtered_tasks_journal_only_the_returned_task(#[from(database)] database: DatabaseFuture) {
	let env = TestEnv::new(database.await).await;
	let tenant = "acme";
	let (node, auth) = env
		.seed_tenant_with_policy(tenant, two_node_policy(tenant, None))
		.await;
	let alice = env.browser_person(&auth, tenant, "alice").await;
	let (_, included) = env.seed_run(tenant, &node, &alice).await;
	let (_, omitted) = env.seed_run(tenant, &node, &alice).await;
	let (_, consumer) = env.seed_run(tenant, &node, &alice).await;
	let token = script_run_token(&env, &alice, &consumer);
	let (_, result) = graphql_token(
		&env, &token,
		"query($filter: JSON!) { tasks(filter: $filter) { total items { id } } }",
		json!({"filter":{"condition":{"field":"id", "op":"exact","value_type":"text","value":included.task_id}}}),
	).await;
	assert_eq!(
		result["data"]["tasks"],
		json!({"total":1,"items":[{"id":included.task_id}]}),
		"{result}"
	);
	let journal: Vec<Uuid> = sqlx::query_scalar(
		"SELECT resource_id FROM authorization_run_reads WHERE run_id=$1 AND resource_kind='task'",
	)
	.bind(consumer.id)
	.fetch_all(env.driver())
	.await
	.unwrap();
	assert_eq!(journal, [included.task_id]);

	// The same policy change should affect the consumer only for a delivered Task.
	for (task, expected) in [(omitted.task_id, true), (included.task_id, false)] {
		let mut policy = two_node_policy(tenant, None);
		policy["policies"].as_array_mut().unwrap().push(
			json!({"id":"deny-task","effect":"deny","subjects":{"ids":["alice"]},
			"actions":["task.read"],"resources":{"kinds":["task"],"ids":[task]}}),
		);
		env.replace_policy(&auth, tenant, policy).await;
		let runs = env
			.graphql(&alice, "{ runs { items { id } } }", json!({}))
			.await;
		assert_eq!(
			runs["data"]["runs"]["items"]
				.as_array()
				.unwrap()
				.iter()
				.any(|item| item["id"] == consumer.id.to_string()),
			expected,
			"{runs}"
		);
	}
}

/// The report an app reads has every limit of the App API on it: both declared
/// effects, the Placement, the viewer's own rights and the Run's read record.
#[rstest]
#[tokio::test]
async fn a_work_report_needs_both_effects_the_placement_and_the_viewers_rights(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let tenant = "acme";
	let (_, auth) = env
		.seed_tenant_with_policy(tenant, two_node_policy(tenant, None))
		.await;
	let alpha = env.create_node(tenant, "alpha").await;
	let beta = env.create_node(tenant, "beta").await;
	env.replace_policy(&auth, tenant, two_node_policy(tenant, None))
		.await;
	let alice = env.browser_person(&auth, tenant, "alice").await;
	let bob = env.browser_person(&auth, tenant, "bob").await;
	let (thread, seen) = env.seed_run(tenant, &alpha, &alice).await;
	{
		let mut tx = env
			.federation
			.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		crate::database::lock_order::execute_update_for_mode(
			tx.as_mut(),
			crate::database::lock_order::LockResource::Tasks,
			vec![crate::database::lock_order::LockKey::Uuid(seen.task_id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value(reinhardt::query::Alias::new("status"), "RUNNING")
					.value(reinhardt::query::Alias::new("owner"), "alice")
					.and_where(
						reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
							.eq(reinhardt::query::Expr::value(seen.task_id)),
					);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	let (_, consumer) = env.seed_run(tenant, &beta, &alice).await;

	let query = "query($node: String!) { workReport(node: $node) }";
	let in_alpha = board_placement(&env, tenant, Some(&alpha), json!({})).await;
	let token = |effects: DeclaredEffects| {
		scope_token::mint(
			&env.federation,
			&AppTokenClaims {
				tenant: tenant.into(),
				subject: bob.identity.subject.clone(),
				caller_kind: AppCallerKind::ViewerToken,
				app_version_id: Some(Uuid::now_v7()),
				placement: Some(PlacementScope::Node {
					placement_id: Some(in_alpha),
					node: NodeName::parse(&alpha).unwrap(),
				}),
				placement_settings: json!({}),
				declared_effects: effects,
				run_id: None,
				run_task_id: None,
				duty_id: None,
				script_tool_version: None,
				app: Some(board_app()),
				node: None,
				invocation_id: None,
				exp: future_exp(),
			},
		)
		.unwrap()
	};
	let both = token(all_aidash_effects());
	let (_, report) = graphql_token(&env, &both, query, json!({"node":alpha})).await;
	let report = &report["data"]["workReport"];
	assert_eq!(report["scope"]["viewer_id"], "bob", "{report}");
	assert_eq!(report["scope"]["placement_scope"], format!("node:{alpha}"));
	assert_eq!(report["rollup"]["total"], 1);

	let tasks_only = token(DeclaredEffects::new([DeclaredEffect::Aidash(
		AidashDataKind::Tasks,
	)]));
	for (token, node, kind, reason) in [
		(&tasks_only, &alpha, "runs", "undeclared_effect"),
		(&both, &beta, "tasks", "placement_scope"),
	] {
		let (_, refused) = graphql_token(&env, token, query, json!({"node":node})).await;
		assert!(refused["errors"].is_array(), "{refused}");
		assert!(refused["data"]["workReport"].is_null(), "{refused}");
		let denials: i64 = sqlx::query_scalar(
			"SELECT count(*) FROM app_read_audit WHERE allowed = false AND kind = $1 AND reason = $2",
		)
		.bind(kind)
		.bind(reason)
		.fetch_one(env.driver())
		.await
		.unwrap();
		assert_eq!(denials, 1, "{kind} {reason}");
	}

	// A Script's Run keeps what it read, so losing a Task later closes the Run.
	let question = Uuid::new_v4();
	sqlx::query("INSERT INTO human_requests (id, tenant, thread_id, run_id, kind, prompt, request_key, created_at) VALUES ($1,$2,$3,$4,'QUESTION','Which edition?',$5,now())")
		.bind(question).bind(tenant).bind(thread).bind(seen.id).bind(question.to_string()).execute(env.driver()).await.unwrap();
	let waiting = aidash_domain::run_state::encode(
		&aidash_domain::RunState::Waiting(Box::new(aidash_domain::WaitingState::Human {
			request_id: question,
			answer_by: None,
			resume: aidash_domain::ResumeState::Ready(aidash_domain::ReadyState {}),
		})),
		&Default::default(),
	)
	.unwrap();
	{
		let mut tx = env
			.federation
			.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		crate::database::lock_order::execute_update_for_mode(
			tx.as_mut(),
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(seen.id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				// `pending_human_request_id` is generated from what the Run waits for.
				update
					.value(reinhardt::query::Alias::new("phase"), "WAITING")
					.value(reinhardt::query::Alias::new("pending"), waiting.clone())
					.and_where(
						reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
							.eq(reinhardt::query::Expr::value(seen.id)),
					);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	let walled = script_run_token(&env, &alice, &consumer);
	let (_, refused) = graphql_token(&env, &walled, query, json!({"node":alpha})).await;
	assert!(refused["errors"].is_array(), "{refused}");
	let script = reaching_token(&env, &alice, &consumer, &beta, &[&alpha]).await;
	let (_, report) = graphql_token(&env, &script, query, json!({"node":alpha})).await;
	assert!(report["errors"].is_null(), "{report}");
	assert_eq!(
		report["data"]["workReport"]["kanban_columns"]["your_turn"],
		1
	);
	assert_eq!(
		env.count(&format!(
			"SELECT count(*) FROM app_run_reads WHERE run_id='{}' AND source LIKE '%human_request%{question}%'",
			consumer.id
		))
		.await,
		1
	);
	let sources: Vec<(Uuid, Uuid)> = sqlx::query_as(
		"SELECT thread_id, resource_id FROM authorization_run_reads WHERE run_id = $1 AND resource_kind = 'task'",
	)
	.bind(consumer.id)
	.fetch_all(env.driver())
	.await
	.unwrap();
	assert_eq!(sources, [(thread, seen.task_id)]);
	// Without its Run Input the recorded read would hide the Script's Run even from
	// someone who may read everything (ADR 0221).
	assert_eq!(
		env.count(&format!(
			"SELECT count(*) FROM authorization_run_inputs WHERE run_id='{}' AND resource_kind='task' AND resource_id='{}'",
			consumer.id, seen.task_id
		))
		.await,
		1
	);

	// The question placed the Card, so losing it closes the Script's Run too.
	let runs = "{ runs { items { id } } }";
	let lists_consumer = |page: &Value| {
		page["data"]["runs"]["items"]
			.as_array()
			.unwrap()
			.iter()
			.any(|row| row["id"] == consumer.id.to_string())
	};
	let before = env.graphql(&alice, runs, json!({})).await;
	assert!(lists_consumer(&before), "{before}");
	let mut policy = two_node_policy(tenant, None);
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id": "deny-question",
		"effect": "deny",
		"subjects": {"ids": ["alice"]},
		"actions": ["human.read"],
		"resources": {"kinds": ["*"]}
	}));
	env.replace_policy(&auth, tenant, policy).await;
	let after = env.graphql(&alice, runs, json!({})).await;
	assert!(!lists_consumer(&after), "{after}");

	// Rights are read live: a viewer who loses the Node loses the report.
	env.replace_policy(&auth, tenant, two_node_policy(tenant, Some(&beta)))
		.await;
	let (status, refused) = graphql_token(&env, &both, query, json!({"node":alpha})).await;
	assert_eq!(status, 403, "{refused}");
	assert_eq!(refused, json!({"error": "forbidden"}));
}

#[rstest]
#[tokio::test]
async fn omitted_metadata_pages_do_not_become_resource_dependencies(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let tenant = "acme";
	let (node, auth) = env
		.seed_tenant_with_policy(tenant, two_node_policy(tenant, None))
		.await;
	let alice = env.browser_person(&auth, tenant, "alice").await;
	let (thread, first) = env.seed_run(tenant, &node, &alice).await;
	let (_, second) = env.seed_run(tenant, &node, &alice).await;
	let (_, consumer) = env.seed_run(tenant, &node, &alice).await;
	env.seed_duty(tenant, thread, &alice, "Review", "Summarize")
		.await;
	seed_catalog_request(&env, &node, &alice).await;
	sqlx::query("INSERT INTO budgets (id, tenant, scope_kind, scope_key, period, hard_limit_nanocredits, on_hard_limit, recipients, revision, created_at, created_by, updated_at) VALUES ($1, 'acme', 'tenant', '', 'monthly', 1, 'stop', '{}', 1, now(), 'alice', now())")
		.bind(Uuid::now_v7()).execute(env.driver()).await.unwrap();
	let token = script_run_token(&env, &alice, &consumer);
	let (_, result) = graphql_token(&env, &token,
		"query($filter: JSON!) {
			runs(filter:$filter, offset:1, limit:1) { items { id } }
			duties(offset:1) { items { id } }
			decisions(offset:1) { items { id } }
			spend(offset:1) { items { id } }
			settings { nodes { name } }
		}",json!({"filter":{"condition":{"field":"id","op":"in","value_type":"text","values":[first.id,second.id]}}})
	).await;
	assert!(result["errors"].is_null(), "{result}");
	for field in ["duties", "decisions", "spend"] {
		assert_eq!(result["data"][field], json!({"items":[]}), "{result}");
	}

	let journal: Vec<Uuid> = sqlx::query_scalar(
		"SELECT resource_id FROM authorization_run_reads WHERE run_id=$1 AND resource_kind='run'",
	)
	.bind(consumer.id)
	.fetch_all(env.driver())
	.await
	.unwrap();
	assert_eq!(journal.len(), 1);
	assert_eq!(result["data"]["runs"]["items"], json!([{"id":journal[0]}]));
	let sources: Vec<String> =
		sqlx::query_scalar("SELECT source FROM app_run_reads WHERE run_id=$1")
			.bind(consumer.id)
			.fetch_all(env.driver())
			.await
			.unwrap();
	assert!(!sources.is_empty());
	assert!(
		sources
			.iter()
			.all(|source| source == r#""node""# || source.contains("\"thread\"")),
		"{sources:?}"
	);
	// An explicitly requested total reveals the matching set even with
	// an empty page. The decision itself must then remain readable.
	let (_, count) =
		graphql_token(&env, &token, "{ decisions(limit:0) { total } }", json!({})).await;
	assert_eq!(count["data"]["decisions"]["total"], 1, "{count}");
	assert_eq!(env.count(&format!("SELECT count(*) FROM app_run_reads WHERE run_id='{}' AND kind='decisions' AND source LIKE '%decision%'",consumer.id)).await,1);
}

#[rstest]
#[tokio::test]
async fn off_page_thread_revocation_affects_selected_totals_only(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let tenant = "acme";
	let (node, auth) = env
		.seed_tenant_with_policy(tenant, two_node_policy(tenant, None))
		.await;
	let alice = env.browser_person(&auth, tenant, "alice").await;
	let (thread_a, a) = env.seed_run(tenant, &node, &alice).await;
	let (thread_b, b) = env.seed_run(tenant, &node, &alice).await;
	let (_, items) = env.seed_run(tenant, &node, &alice).await;
	let (_, total) = env.seed_run(tenant, &node, &alice).await;
	let (_, both) = env.seed_run(tenant, &node, &alice).await;
	let variables = json!({"filter":{"condition":{"field":"id","op":"in","value_type":"text","values":[a.task_id,b.task_id]}}});
	let mut delivered = None;
	for (consumer, selection) in [
		(&items, "items { id }"),
		(&total, "total"),
		(&both, "total items { id }"),
	] {
		let query =
			format!("query($filter: JSON!) {{ tasks(filter:$filter,limit:1) {{ {selection} }} }}");
		let (_, page) = graphql_token(
			&env,
			&script_run_token(&env, &alice, consumer),
			&query,
			variables.clone(),
		)
		.await;
		assert!(page["errors"].is_null(), "{page}");
		let result = &page["data"]["tasks"];
		if consumer.id != items.id {
			assert_eq!(result["total"], 2);
		}
		if consumer.id != total.id {
			let task: Uuid = serde_json::from_value(result["items"][0]["id"].clone()).unwrap();
			if let Some(first) = delivered {
				assert_eq!(first, task);
			}
			delivered = Some(task);
		}
	}
	let off_page = if delivered.unwrap() == a.task_id {
		thread_b
	} else {
		thread_a
	};
	let mut policy = two_node_policy(tenant, None);
	policy["policies"].as_array_mut().unwrap().push(json!({"id":"deny-thread","effect":"deny","subjects":{"ids":["alice"]},"actions":["thread.read"],"resources":{"kinds":["thread"],"ids":[off_page]}}));
	env.replace_policy(&auth, tenant, policy).await;
	let result = env
		.graphql(&alice, "{ runs { items { id } } }", json!({}))
		.await;
	let visible = result["data"]["runs"]["items"].as_array().unwrap();
	for (id, expected) in [(items.id, true), (total.id, false), (both.id, false)] {
		assert_eq!(
			visible.iter().any(|run| run["id"] == id.to_string()),
			expected,
			"{result}"
		);
	}
}

/// The time belongs to the Task, whoever may see the Run that ended it.
#[rstest]
#[tokio::test]
async fn a_completed_task_tells_when_it_was_settled(#[from(database)] database: DatabaseFuture) {
	let env = TestEnv::new(database.await).await;
	let (node, auth) = env
		.seed_tenant_with_policy("acme", full_policy("acme", &["alice"]))
		.await;
	let alice = env.browser_person(&auth, "acme", "alice").await;
	let (_, run) = env.seed_run("acme", &node, &alice).await;
	let completed_at = async || {
		let answer = env
			.graphql(
				&alice,
				"{ tasks { items { status completedAt } } }",
				json!({}),
			)
			.await;
		assert!(answer["errors"].is_null(), "{answer}");
		answer["data"]["tasks"]["items"][0].clone()
	};
	// Completed as far as its status goes, but nothing settled it.
	assert_eq!(
		completed_at().await,
		json!({ "status": "COMPLETED", "completedAt": null })
	);

	let store = &env.federation.store;
	let mut tx = store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	let mut running = reinhardt::query::Query::update();
	running
		.value(reinhardt::query::Alias::new("status"), "RUNNING")
		.value(reinhardt::query::Alias::new("owner"), "alice")
		.and_where(
			reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(run.task_id)),
		);
	let _: Option<aidash_domain::Task> = crate::database::lock_order::execute_built_row_update(
		tx.as_mut(),
		crate::database::lock_order::LockResource::Tasks,
		run.task_id,
		&mut running,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(completed_at().await["completedAt"], Value::Null);
	let before = Utc::now();
	let scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
	let task = test_root(async |outside| store.task(outside, &scope, run.task_id).await)
		.await
		.unwrap();
	let mut tx = store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	crate::apps::workspaces::models::Task::complete(tx.as_mut(), &task, "Done", "done", None)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let completed = completed_at().await;
	let at = chrono::DateTime::parse_from_rfc3339(completed["completedAt"].as_str().unwrap());
	assert!(
		(before..=Utc::now()).contains(&at.unwrap().to_utc()),
		"{completed}"
	);
}
