//! A Tenant decides its own policy, Subject Credentials and Peer Mappings
//! through its members' Mappings, without a Deployment Administrator (#363).
use super::*;
use aidash_server::database::test_root;

/// A Tenant created by alice, who administers it, with bob as a member.
struct Team {
	d: Deployment,
	tenant: String,
	node: String,
	alice: Person,
	alice_context: String,
	bob: Person,
	bob_context: String,
}

impl Team {
	async fn new(runtime: common::RuntimeFuture) -> Self {
		let d = Deployment::new(runtime, open_rules()).await;
		let alice = d.person("alice").await;
		let bob = d.person("bob").await;
		let (status, created) = d
			.as_person(
				&alice,
				"POST",
				"/api/tenants",
				None,
				json!({"label":"Team"}),
			)
			.await;
		assert_eq!(status, 201, "{created}");
		let tenant = created["name"].as_str().unwrap().to_owned();
		let alice_context = d.context(&alice, &tenant).await;
		let node = d.nodes_of(&alice, &alice_context, &tenant).await[0]["name"]
			.as_str()
			.unwrap()
			.to_owned();
		let bob_context = d.admit(&tenant, &bob, "bob", json!(["members"])).await;
		Self {
			d,
			tenant,
			node,
			alice,
			alice_context,
			bob,
			bob_context,
		}
	}

	fn path(&self, rest: &str) -> String {
		format!("/api/authorization/{}{rest}", self.tenant)
	}

	async fn alice(&self, method: &str, rest: &str, body: Value) -> (u16, Value) {
		self.d
			.as_person(
				&self.alice,
				method,
				&self.path(rest),
				Some(&self.alice_context),
				body,
			)
			.await
	}

	async fn bob(&self, method: &str, rest: &str, body: Value) -> (u16, Value) {
		self.d
			.as_person(
				&self.bob,
				method,
				&self.path(rest),
				Some(&self.bob_context),
				body,
			)
			.await
	}

	async fn bearer(&self, token: &str, method: &str, path: &str, body: Value) -> u16 {
		self.d
			.send(method, path, None, None, Some(token), body)
			.await
			.0
	}

	/// Replaces the policy as alice after `change` edits the current bundle.
	async fn replace(&self, change: impl FnOnce(&mut Value)) -> (u16, Value) {
		let (status, policy) = self.alice("GET", "", Value::Null).await;
		assert_eq!(status, 200, "{policy}");
		let mut bundle = policy["bundle"].clone();
		change(&mut bundle);
		self.alice(
			"POST",
			"",
			json!({"expected_revision":policy["revision"],"bundle":bundle}),
		)
		.await
	}

	async fn denials(&self, subject: &str, action: &str) -> i64 {
		self.d
			.count(&format!(
				"SELECT count(*) FROM authorization_decisions WHERE tenant = '{}' \
				 AND subject = '{subject}' AND action = '{action}' \
				 AND NOT (decision->>'allowed')::boolean",
				self.tenant
			))
			.await
	}

	fn mapping(context: &str) -> &str {
		context.rsplit(':').next().unwrap()
	}

	async fn finish(self) {
		self.d.finish().await;
	}
}

#[rstest::rstest]
#[tokio::test]
async fn state_projects_node_conversations_alongside_archived_agent_rows(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	let mut ids = Vec::new();
	for kind in ["agent", "node"] {
		let (status, opened) =
			t.d.as_person(
				&t.alice,
				"POST",
				"/api/threads",
				Some(&t.alice_context),
				json!({"title":format!("{kind} conversation fixture"),
				"request":"Project the Node conversation", "target_kind":"node",
				"target":{"id":t.node,"version":"1"}}),
			)
			.await;
		assert_eq!(status, 200, "{opened}");
		let thread: Uuid = serde_json::from_value(opened["id"].clone()).unwrap();
		let id: Uuid = serde_json::from_value(opened["conversation"]["id"].clone()).unwrap();
		if kind == "agent" {
			let pool = t.d.federation.store.pool.fixture_driver();
			sqlx::query(
				"UPDATE conversations SET target_kind = 'agent', target = 'old-agent@1.0.0' WHERE id = $1",
			)
			.bind(id)
			.execute(pool)
			.await
			.unwrap();
			let mut tx =
				t.d.federation
					.store
					.pool
					.begin(&aidash_application::tenancy::TEST_FIXTURE)
					.await
					.unwrap();
			{
				use reinhardt::query::{Alias, Expr, ExprTrait as _};
				aidash_server::database::lock_order::execute_update_for_mode(
					tx.as_mut(),
					aidash_server::database::lock_order::LockResource::Threads,
					vec![aidash_server::database::lock_order::LockKey::Uuid(thread)],
					aidash_server::database::lock_order::LockMode::Update,
					true,
					|update| {
						update
							.value_expr(Alias::new("archived_at"), Expr::cust("clock_timestamp()"))
							.and_where(Expr::col(Alias::new("id")).eq(Expr::value(thread)));
					},
				)
				.await
				.unwrap();
			}
			tx.commit().await.unwrap();
		}
		ids.push(id);
	}
	let (status, state) =
		t.d.as_person(
			&t.alice,
			"GET",
			"/api/state",
			Some(&t.alice_context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{state}");
	let conversations = state["conversations"].as_array().unwrap();
	assert!(
		conversations.iter().any(|row| row["id"] == json!(ids[1])),
		"{state}"
	);
	assert!(
		!conversations.iter().any(|row| row["id"] == json!(ids[0])),
		"{state}"
	);
	t.finish().await;
}

fn simulation(tenant: &str, subject: &str) -> Value {
	json!({
		"subject":subject,"action":"thread.read",
		"resource":{"tenant":tenant,"kind":"thread","id":"w","attributes":{}},
		"environment":{}
	})
}

#[rstest::rstest]
#[tokio::test]
async fn a_tenant_administrator_reads_simulates_and_replaces_its_policy(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	let (status, policy) = t.alice("GET", "", Value::Null).await;
	assert_eq!(status, 200, "{policy}");
	assert_eq!(
		policy["bundle"]["subjects"]["bob"]["groups"],
		json!(["members"])
	);
	let (status, revisions) = t.alice("GET", "/revisions", Value::Null).await;
	assert_eq!(status, 200, "{revisions}");
	assert!(!revisions.as_array().unwrap().is_empty());

	let (status, decision) = t
		.alice("POST", "/simulate", simulation(&t.tenant, "bob"))
		.await;
	assert_eq!(status, 200, "{decision}");
	assert_eq!(decision["allowed"], true);
	// A simulation never enters the decision log, and a persisted evaluation,
	// which would, stays with Deployment Administrators.
	let (status, decisions) = t.alice("GET", "/decisions", Value::Null).await;
	assert_eq!(status, 200, "{decisions}");
	assert!(
		decisions
			.as_array()
			.unwrap()
			.iter()
			.all(|row| row["action"] != "thread.read"),
		"{decisions}"
	);
	let (status, _) = t
		.alice("POST", "/evaluate", simulation(&t.tenant, "bob"))
		.await;
	assert_eq!(status, 403);

	let (status, replaced) = t
		.replace(|bundle| {
			bundle["groups"]["reviewers"] = json!({"roles":[],"assignable":true});
		})
		.await;
	assert_eq!(status, 200, "{replaced}");
	assert_eq!(
		replaced["revision"],
		policy["revision"].as_i64().unwrap() + 1
	);
	let stale = t
		.alice(
			"POST",
			"",
			json!({"expected_revision":policy["revision"],"bundle":replaced["bundle"]}),
		)
		.await;
	assert_eq!(stale.0, 409, "{}", stale.1);
	assert_eq!(
		t.d.count(&format!(
			"SELECT count(*) FROM authorization_revisions WHERE tenant = '{}' \
			 AND revision = {} AND actor = 'oidc:{}' AND actor_mapping_id = '{}'",
			t.tenant,
			replaced["revision"],
			t.alice.identity,
			Team::mapping(&t.alice_context)
		))
		.await,
		1
	);
	assert_eq!(
		t.d.count(&format!(
			"SELECT count(*) FROM dashboard_administration_history WHERE tenant = '{}' \
			 AND action = 'policy.update' AND actor_kind = 'tenant_administrator' \
			 AND actor_identity_id = '{}'",
			t.tenant, t.alice.identity
		))
		.await,
		1
	);
	t.finish().await;
}

#[rstest::rstest]
#[case::leaves_no_administrator(json!([]))]
#[case::cannot_repair_the_policy(json!(["administrators"]))]
#[tokio::test]
async fn a_replacement_must_leave_someone_who_can_repair_the_policy(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
	#[case] owner_groups: Value,
) {
	let t = Team::new(runtime).await;
	let (status, body) = t
		.replace(|bundle| {
			bundle["subjects"]["owner"]["groups"] = owner_groups.clone();
			if owner_groups != json!([]) {
				bundle["policies"].as_array_mut().unwrap().push(json!({
					"id":"no-policy-writes","effect":"deny","subjects":{"ids":["owner"]},
					"actions":["policy.update"],"resources":{"kinds":["policy"]}
				}));
			}
		})
		.await;
	assert_eq!(status, 409, "{body}");
	t.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn members_without_the_actions_are_refused_with_an_audit(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	for (method, rest, action) in [
		("GET", "", "policy.read"),
		("GET", "/revisions", "policy.read"),
		("POST", "/simulate", "policy.read"),
		("GET", "/decisions", "decision.read"),
		("GET", "/safety-stops", "decision.read"),
		("GET", "/credentials", "credential.read"),
		("GET", "/peer-mappings", "peer_mapping.read"),
	] {
		let before = t.denials("bob", action).await;
		let body = if method == "POST" {
			simulation(&t.tenant, "bob")
		} else {
			Value::Null
		};
		let (status, response) = t.bob(method, rest, body).await;
		assert_eq!(status, 403, "{method} {rest}: {response}");
		assert_eq!(t.denials("bob", action).await, before + 1, "{action}");
	}
	let (status, policy) = t.alice("GET", "", Value::Null).await;
	assert_eq!(status, 200);
	let (status, _) = t
		.bob(
			"POST",
			"",
			json!({"expected_revision":policy["revision"],"bundle":policy["bundle"]}),
		)
		.await;
	assert_eq!(status, 403);
	// Another Tenant's policy is refused whatever this one allows.
	let (status, other) =
		t.d.as_deployment_administrator("POST", "/api/tenants", json!({"label":"Other"}))
			.await;
	assert_eq!(status, 201, "{other}");
	let (status, _) =
		t.d.as_person(
			&t.alice,
			"GET",
			&format!("/api/authorization/{}", other["name"].as_str().unwrap()),
			Some(&t.alice_context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 403);
	t.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn safety_stops_are_audited_to_the_tenant_and_not_to_a_deployment_administrator(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	let (status, empty) = t.alice("GET", "/safety-stops", Value::Null).await;
	assert_eq!(status, 200, "{empty}");
	assert_eq!(empty, json!([]));
	let record = Uuid::new_v4();
	sqlx::query(
		"INSERT INTO run_safety_stops (id, tenant, run_id, action, expected_control_revision, actor_kind, identity_id, reason, operation_id, caller_key, fingerprint, outcome, created_at) \
		 VALUES ($1, $2, $3, 'pause', 0, 'shared_bearer', NULL, 'runaway spend', $4, 'shared_bearer', 'digest', 'accepted', clock_timestamp())",
	)
	.bind(record)
	.bind(&t.tenant)
	.bind(Uuid::new_v4())
	.bind(Uuid::new_v4())
	.execute(t.d.federation.store.pool.fixture_driver())
	.await
	.unwrap();
	let (status, listed) = t.alice("GET", "/safety-stops", Value::Null).await;
	assert_eq!(status, 200, "{listed}");
	assert_eq!(listed[0]["id"], record.to_string());
	assert_eq!(listed[0]["reason"], "runaway spend");
	assert_eq!(listed[0]["actor_kind"], "shared_bearer");
	assert!(listed[0]["identity_id"].is_null());
	// Without `decision.read` the member is refused; so is a Deployment
	// Administrator, whose receipt grants no read of the Tenant's audit history.
	assert_eq!(t.bob("GET", "/safety-stops", Value::Null).await.0, 403);
	let (status, body) =
		t.d.as_deployment_administrator("GET", &t.path("/safety-stops"), Value::Null)
			.await;
	assert_eq!(status, 403, "{body}");
	t.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_member_issues_credentials_for_itself_that_end_with_its_mapping(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	let (status, issued) = t
		.bob(
			"POST",
			"/credentials",
			json!({"subject":"bob","expires_in_seconds":3600}),
		)
		.await;
	assert_eq!(status, 200, "{issued}");
	assert_eq!(
		issued["credential"]["mapping_id"],
		Team::mapping(&t.bob_context)
	);
	let token = issued["token"].as_str().unwrap().to_owned();
	assert_eq!(
		t.bearer(&token, "GET", "/api/state", Value::Null).await,
		200
	);
	// A credential never issues another, and a member issues none for others.
	assert_eq!(
		t.bearer(
			&token,
			"POST",
			&t.path("/credentials"),
			json!({"subject":"bob"})
		)
		.await,
		403
	);
	let (status, _) = t
		.bob("POST", "/credentials", json!({"subject":"owner"}))
		.await;
	assert_eq!(status, 403);
	let (status, mine) = t.bob("GET", "/credentials?mine=true", Value::Null).await;
	assert_eq!(status, 200, "{mine}");
	assert_eq!(mine.as_array().unwrap().len(), 1);
	let (status, all) = t.alice("GET", "/credentials", Value::Null).await;
	assert_eq!(status, 200, "{all}");
	assert!(
		all.as_array()
			.unwrap()
			.iter()
			.any(|row| row["id"] == issued["credential"]["id"])
	);

	let (status, mappings) =
		t.d.as_person(
			&t.alice,
			"GET",
			&format!("/api/tenants/{}/mappings", t.tenant),
			Some(&t.alice_context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{mappings}");
	let bob = mappings
		.as_array()
		.unwrap()
		.iter()
		.find(|mapping| mapping["subject"] == "bob")
		.unwrap()
		.clone();
	let (status, body) =
		t.d.as_person(
			&t.alice,
			"POST",
			&format!(
				"/api/tenants/{}/mappings/{}/disable",
				t.tenant,
				bob["id"].as_str().unwrap()
			),
			Some(&t.alice_context),
			json!({"expected_revision":bob["revision"]}),
		)
		.await;
	assert_eq!(status, 204, "{body}");
	assert_eq!(
		t.d.count(&format!(
			"SELECT count(*) FROM authorization_credentials WHERE mapping_id = '{}' \
			 AND revoked_at IS NULL",
			bob["id"].as_str().unwrap()
		))
		.await,
		0
	);
	// A credential that ended with its Mapping answers 403 (#876 decision 12).
	assert_eq!(
		t.bearer(&token, "GET", "/api/state", Value::Null).await,
		403
	);
	t.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn active_self_issued_credentials_are_bounded_independently_of_history(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	use aidash_server::apps::identity::models::AuthorizationCredential;
	use reinhardt::db::orm::Model;
	let t = Team::new(runtime).await;
	let active_id = Uuid::new_v4();
	let mapping = Team::mapping(&t.bob_context).parse::<Uuid>().unwrap();
	t.d.federation
		.store
		.pool
		.atomic(&aidash_application::tenancy::TEST_FIXTURE, async |tx| {
			let now = chrono::Utc::now();
			for n in 0_u32..202 {
				let entropy = Uuid::new_v4();
				let row = AuthorizationCredential::build()
					.id(if n == 0 { active_id } else { Uuid::new_v4() })
					.tenant(t.tenant.clone())
					.subject("bob")
					.token_hash(entropy.as_bytes().repeat(2))
					.created_at(now - chrono::Duration::hours(if n == 0 { 2 } else { 1 }))
					.expires_at(if n > 0 && n.is_multiple_of(2) {
						now - chrono::Duration::minutes(30)
					} else {
						now + chrono::Duration::hours(1)
					})
					.revoked_at(if n.is_multiple_of(2) {
						None
					} else {
						Some(now - chrono::Duration::minutes(10))
					})
					.issued_by("history-fixture")
					.mapping_id(Some(mapping))
					.end_reason(None)
					.parent_id(None)
					.finish();
				AuthorizationCredential::objects()
					.create_with_conn(tx, &row)
					.await?;
			}
			Ok(())
		})
		.await
		.unwrap();
	let (status, history) = t.bob("GET", "/credentials?mine=true", Value::Null).await;
	assert_eq!(status, 200, "{history}");
	assert_eq!(history.as_array().unwrap().len(), 200);
	assert!(
		history
			.as_array()
			.unwrap()
			.iter()
			.all(|row| row["id"] != json!(active_id))
	);
	let (status, active) = t
		.bob("GET", "/credentials?mine=true&active=true", Value::Null)
		.await;
	assert_eq!(status, 200, "{active}");
	assert_eq!(active.as_array().unwrap().len(), 1);
	assert_eq!(active[0]["id"], json!(active_id));
	let (status, page) = t
		.bob("GET", "/credentials?mine=true&offset=200", Value::Null)
		.await;
	assert_eq!(status, 200, "{page}");
	assert_eq!(page.as_array().unwrap().len(), 2);
	t.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn tenant_owned_credential_may_issue_independent_credentials_under_policy(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	let (status, body) = t.replace(|bundle| {
		bundle["subjects"]["ci"] = json!({"kind":"service", "node":t.node, "groups":["members"]});
		bundle["subjects"]["other-ci"] = json!({"kind":"service", "node":t.node, "groups":["members"]});
		bundle["policies"].as_array_mut().unwrap().push(json!({"id":"ci-issue", "effect":"allow", "subjects":{"ids":["ci"]}, "actions":["credential.issue"], "resources":{"kinds":["*"], "ids":["other-ci"]}}));
	}).await;
	assert_eq!(status, 200, "{body}");
	let (status, issuer) = t
		.alice("POST", "/credentials", json!({"subject":"ci"}))
		.await;
	assert_eq!(status, 200, "{issuer}");
	let issuer_token = issuer["token"].as_str().unwrap();
	let (status, issued, _) =
		t.d.send(
			"POST",
			&t.path("/credentials"),
			None,
			None,
			Some(issuer_token),
			json!({"subject":"other-ci"}),
		)
		.await;
	assert_eq!(status, 200, "{issued}");
	let (status, child, _) =
		t.d.send(
			"POST",
			&t.path("/credentials"),
			None,
			None,
			Some(issuer_token),
			json!({"subject":"ci", "child":true, "expires_in_seconds":300}),
		)
		.await;
	assert_eq!(status, 200, "{child}");
	let (status, _, _) =
		t.d.send(
			"POST",
			&t.path("/credentials"),
			None,
			None,
			child["token"].as_str(),
			json!({"subject":"other-ci"}),
		)
		.await;
	assert_eq!(status, 403);
	let (status, revoked) = t
		.alice(
			"POST",
			&format!(
				"/credentials/{}/revoke",
				issuer["credential"]["id"].as_str().unwrap()
			),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{revoked}");
	assert_eq!(
		t.bearer(
			issued["token"].as_str().unwrap(),
			"GET",
			"/api/state",
			Value::Null
		)
		.await,
		200
	);
	t.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_child_credential_ends_with_its_parent_and_cannot_issue_children(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	let (status, parent) = t
		.bob(
			"POST",
			"/credentials",
			json!({"subject":"bob", "expires_in_seconds":3600}),
		)
		.await;
	assert_eq!(status, 200, "{parent}");
	let token = parent["token"].as_str().unwrap();
	for invalid in [
		json!({"subject":"alice", "child":true, "expires_in_seconds":300}),
		json!({"subject":"bob", "child":true, "expires_in_seconds":7200}),
	] {
		let (status, _, _) =
			t.d.send(
				"POST",
				&t.path("/credentials"),
				None,
				None,
				Some(token),
				invalid,
			)
			.await;
		assert!(status == 400 || status == 403, "unexpected status {status}");
	}
	let (status, child, _) =
		t.d.send(
			"POST",
			&t.path("/credentials"),
			None,
			None,
			Some(token),
			json!({"subject":"bob", "child":true, "expires_in_seconds":1800}),
		)
		.await;
	assert_eq!(status, 200, "{child}");
	assert_eq!(child["credential"]["parent_id"], parent["credential"]["id"]);
	let child_token = child["token"].as_str().unwrap();
	let (status, _, _) =
		t.d.send(
			"POST",
			&t.path("/credentials"),
			None,
			None,
			Some(child_token),
			json!({"subject":"bob", "child":true, "expires_in_seconds":300}),
		)
		.await;
	assert_eq!(status, 403);
	let (status, body) = t
		.bob(
			"POST",
			&format!(
				"/credentials/{}/revoke",
				parent["credential"]["id"].as_str().unwrap()
			),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{body}");
	let (status, parent_body, _) =
		t.d.send("GET", "/api/state", None, None, Some(token), Value::Null)
			.await;
	assert_eq!(status, 401, "{parent_body}");
	assert_eq!(parent_body["reason"], "revoked");
	let (status, body, _) =
		t.d.send(
			"GET",
			"/api/state",
			None,
			None,
			Some(child_token),
			Value::Null,
		)
		.await;
	assert_eq!(status, 401, "{body}");
	assert_eq!(body["reason"], "parent_ended");
	t.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn tenant_credential_maximum_shortens_existing_credentials(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	let (status, body) = t
		.replace(|bundle| {
			bundle["subjects"]["ci"] =
				json!({"kind":"service", "node": t.node,"groups":["members"]});
		})
		.await;
	assert_eq!(status, 200, "{body}");
	let (status, issued) = t
		.alice(
			"POST",
			"/credentials",
			json!({"subject":"ci", "expires_in_seconds": 60 * 86400}),
		)
		.await;
	assert_eq!(status, 200, "{issued}");
	let path = format!("/api/tenants/{}/credential-maximum", t.tenant);
	let (status, body) =
		t.d.as_person(
			&t.bob,
			"PUT",
			&path,
			Some(&t.bob_context),
			json!({"seconds":86400}),
		)
		.await;
	assert_eq!(status, 403, "{body}");
	let (status, body) =
		t.d.as_person(
			&t.alice,
			"PUT",
			&path,
			Some(&t.alice_context),
			json!({"seconds":86400}),
		)
		.await;
	assert_eq!(status, 200, "{body}");
	let (status, listed) = t.alice("GET", "/credentials", Value::Null).await;
	assert_eq!(status, 200, "{listed}");
	let row = listed
		.as_array()
		.unwrap()
		.iter()
		.find(|row| row["id"] == issued["credential"]["id"])
		.unwrap();
	assert_eq!(row["end_reason"], "lowered_maximum");
	let created =
		chrono::DateTime::parse_from_rfc3339(row["created_at"].as_str().unwrap()).unwrap();
	let expires =
		chrono::DateTime::parse_from_rfc3339(row["expires_at"].as_str().unwrap()).unwrap();
	assert_eq!((expires - created).num_seconds(), 86400);
	let (status, body) = t
		.alice(
			"POST",
			"/credentials",
			json!({"subject":"ci", "expires_in_seconds":86401}),
		)
		.await;
	assert_eq!(status, 400, "{body}");
	t.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_tenant_maximum_shortens_credentials_issued_under_a_higher_deployment_maximum(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	let (status, body) = t
		.replace(|bundle| {
			bundle["subjects"]["ci"] =
				json!({"kind":"service", "node": t.node,"groups":["members"]});
		})
		.await;
	assert_eq!(status, 200, "{body}");
	let (status, issued) = t
		.alice("POST", "/credentials", json!({"subject":"ci"}))
		.await;
	assert_eq!(status, 200, "{issued}");
	let id = Uuid::parse_str(issued["credential"]["id"].as_str().unwrap()).unwrap();
	// Issued while the Deployment allowed 200 days; the Deployment's 90 days is
	// already below it, so the Tenant's 90 days is no lower than what it reads.
	sqlx::query(
		"UPDATE authorization_credentials SET expires_at = created_at + interval '200 days' WHERE id = $1",
	)
	.bind(id)
	.execute(t.d.federation.store.pool.fixture_driver())
	.await
	.unwrap();
	let (status, body) =
		t.d.as_person(
			&t.alice,
			"PUT",
			&format!("/api/tenants/{}/credential-maximum", t.tenant),
			Some(&t.alice_context),
			json!({"seconds": 90 * 86400}),
		)
		.await;
	assert_eq!(status, 200, "{body}");
	let (status, listed) = t.alice("GET", "/credentials", Value::Null).await;
	assert_eq!(status, 200, "{listed}");
	let row = listed
		.as_array()
		.unwrap()
		.iter()
		.find(|row| row["id"] == issued["credential"]["id"])
		.unwrap();
	assert_eq!(row["end_reason"], "lowered_maximum");
	let created =
		chrono::DateTime::parse_from_rfc3339(row["created_at"].as_str().unwrap()).unwrap();
	let expires =
		chrono::DateTime::parse_from_rfc3339(row["expires_at"].as_str().unwrap()).unwrap();
	assert_eq!((expires - created).num_seconds(), 90 * 86400);
	t.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn an_administrator_issues_credentials_only_for_subjects_no_person_was_mapped_to(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	let (status, body) = t
		.replace(|bundle| {
			bundle["subjects"]["ci"] =
				json!({"kind":"service", "node": t.node,"groups":["members"]});
			// A person's subject stays theirs even after its kind changes.
			bundle["subjects"]["bob"]["kind"] = json!("service");
			bundle["subjects"]["bob"]["node"] = json!(t.node);
		})
		.await;
	assert_eq!(status, 200, "{body}");
	let (status, issued) = t
		.alice("POST", "/credentials", json!({"subject":"ci"}))
		.await;
	assert_eq!(status, 200, "{issued}");
	assert_eq!(issued["credential"]["mapping_id"], Value::Null);
	assert_eq!(
		issued["credential"]["issued_by"],
		format!("oidc:{}", t.alice.identity)
	);
	let (status, body) = t
		.alice("POST", "/credentials", json!({"subject":"bob"}))
		.await;
	assert_eq!(status, 400, "{body}");
	let (status, revoked) = t
		.alice(
			"POST",
			&format!(
				"/credentials/{}/revoke",
				issued["credential"]["id"].as_str().unwrap()
			),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{revoked}");
	assert!(revoked["revoked_at"].is_string());
	t.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_peer_mapping_binds_only_a_credential_its_author_could_issue(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	// A Node of another Tenant, registered at this Tenant's default Node.
	let (_, _, _, remote) = t.d.nodes_tenant("Remote").await;
	let receiving =
		t.d.default_node(&t.alice, &t.alice_context, &t.tenant)
			.await;
	t.d.accepts(&t.alice, &t.alice_context, &t.tenant, &remote)
		.await;
	let (status, body) = t
		.replace(|bundle| {
			bundle["subjects"]["ci"] =
				json!({"kind":"service", "node": t.node,"groups":["members"]});
		})
		.await;
	assert_eq!(status, 200, "{body}");
	let (_, service) = t
		.alice("POST", "/credentials", json!({"subject":"ci"}))
		.await;
	let (_, own) = t
		.bob("POST", "/credentials", json!({"subject":"bob"}))
		.await;
	let mapping = |credential: &Value, revision: i64, enabled: bool| {
		json!({"node":receiving,"source_node":remote,"source_subject":"agent",
			"credential_id":credential["credential"]["id"],"enabled":enabled,
			"expected_revision":revision})
	};

	let (status, body) = t
		.bob("POST", "/peer-mappings", mapping(&service, 0, true))
		.await;
	assert_eq!(status, 403, "{body}");
	// A member's own credential would let someone outside act as that person,
	// and nobody but that person issues one for it.
	let (status, body) = t
		.alice("POST", "/peer-mappings", mapping(&own, 0, true))
		.await;
	assert_eq!(status, 400, "{body}");
	let (status, created) = t
		.alice("POST", "/peer-mappings", mapping(&service, 0, true))
		.await;
	assert_eq!(status, 200, "{created}");
	assert_eq!(created["actor"], format!("oidc:{}", t.alice.identity));
	let (status, history) = t.alice("GET", "/peer-mapping-history", Value::Null).await;
	assert_eq!(status, 200, "{history}");
	assert_eq!(history.as_array().unwrap().len(), 1);
	let (status, _) = t
		.alice("POST", "/peer-mappings", mapping(&service, 0, true))
		.await;
	assert_eq!(status, 409, "a stale revision conflicts");
	let (status, disabled) = t
		.alice("POST", "/peer-mappings", mapping(&service, 1, false))
		.await;
	assert_eq!(status, 200, "{disabled}");
	let revision = disabled["revision"].as_i64().unwrap();
	// A disabled mapping takes no credential an enabled one could not.
	let (status, body) = t
		.alice("POST", "/peer-mappings", mapping(&own, revision, false))
		.await;
	assert_eq!(status, 403, "{body}");
	// No one binds a Mapping's own credential, Deployment Administrators included.
	let mapping_credential: Uuid =
		sqlx::query_scalar("SELECT credential_id FROM dashboard_mappings WHERE id = $1::uuid")
			.bind(Team::mapping(&t.alice_context))
			.fetch_one(t.d.federation.store.pool.fixture_driver())
			.await
			.unwrap();
	let (status, body) =
		t.d.as_deployment_administrator(
			"POST",
			&t.path("/peer-mappings"),
			json!({"node":receiving,"source_node":remote,"source_subject":"other",
				"credential_id":mapping_credential,"enabled":true,"expected_revision":0}),
		)
		.await;
	assert_eq!(status, 403, "{body}");
	let mut disabled = mapping(&service, revision, false);
	disabled["credential_id"] = json!(mapping_credential);
	let (status, body) =
		t.d.as_deployment_administrator("POST", &t.path("/peer-mappings"), disabled)
			.await;
	assert_eq!(status, 403, "{body}");
	t.finish().await;
}

/// A mapped subject's discovery of a Node in another Tenant of this Deployment
/// runs the receiver's scoped discovery in this process, under the sender's
/// own stack (#645). It completes on a debug build's worker stack whatever
/// `RUST_MIN_STACK` the test run sets.
#[rstest::rstest]
fn a_mapped_subject_discovers_another_tenants_node_on_the_worker_stack(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let discovery = async move {
		let t = Team::new(runtime).await;
		let (remote_person, remote_tenant, remote_context, remote) =
			t.d.nodes_tenant("Remote").await;
		let receiving =
			t.d.default_node(&t.alice, &t.alice_context, &t.tenant)
				.await;
		let address = t.d.address_of(&t.alice, &t.alice_context, &t.tenant).await;
		t.d.accepts(&t.alice, &t.alice_context, &t.tenant, &remote)
			.await;
		t.d.accepts(&remote_person, &remote_context, &remote_tenant, &address)
			.await;
		let (status, body) = t
			.replace(|bundle| {
				bundle["subjects"]["ci"] =
					json!({"kind":"service","node":receiving,"groups":["members"]});
				bundle["policies"].as_array_mut().unwrap().push(json!({
					"id":"ci-discovers","effect":"allow","subjects":{"ids":["ci"]},
					"actions":["federation.discover","agent.execute"],"resources":{"kinds":["*"]}
				}));
			})
			.await;
		assert_eq!(status, 200, "{body}");
		let (_, service) = t
			.alice("POST", "/credentials", json!({"subject":"ci"}))
			.await;
		let (status, body) = t
			.alice(
				"POST",
				"/peer-mappings",
				json!({"node":receiving,"source_node":remote,"source_subject":"agent",
					"credential_id":service["credential"]["id"],"enabled":true,
					"expected_revision":0}),
			)
			.await;
		assert_eq!(status, 200, "{body}");
		let sender = aidash_domain::federation::route::Sender {
			tenant: aidash_domain::tenancy::TenantName::new(&remote_tenant).unwrap(),
			node: None,
			subject: Some("agent".into()),
		};

		let discovered =
			t.d.federation
				.request::<Value>(
					&sender,
					&address,
					reqwest::Method::POST,
					"/scoped/discover",
					Some(&json!({"search":{}})),
				)
				.await;

		assert!(discovered.is_ok(), "{discovered:?}");
		t.finish().await;
	};
	std::thread::Builder::new()
		.stack_size(aidash_server::bootstrap::management::DEBUG_WORKER_STACK_BYTES)
		.spawn(move || {
			tokio::runtime::Builder::new_current_thread()
				.enable_all()
				.build()
				.unwrap()
				.block_on(discovery)
		})
		.unwrap()
		.join()
		.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn overview_lists_item_scoped_credential_targets_without_policy_read(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	let (status, response) = t.replace(|bundle| {
  bundle["subjects"]["ci"] = json!({"kind":"service","node":t.node});
  bundle["subjects"]["other-ci"] = json!({"kind":"service","node":t.node});
  bundle["policies"].as_array_mut().unwrap().extend([
   json!({"id":"issue-ci","effect":"allow","subjects":{"ids":["bob"]},"actions":["credential.issue"],"resources":{"kinds":["*"],"ids":["ci"]}}),
   json!({"id":"no-policy-read","effect":"deny","subjects":{"ids":["bob"]},"actions":["policy.read"],"resources":{"kinds":["*"]}}),
  ]);
 }).await;
	assert_eq!(status, 200, "{response}");
	let (status, overview) =
		t.d.as_person(
			&t.bob,
			"GET",
			&format!("/api/tenants/{}/administration", t.tenant),
			Some(&t.bob_context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{overview}");
	assert_eq!(overview["issuable_subjects"], json!(["ci"]));
	assert!(
		!overview["actions"]
			.as_array()
			.unwrap()
			.contains(&json!("policy.read"))
	);
	assert!(
		!overview["actions"]
			.as_array()
			.unwrap()
			.contains(&json!("credential.issue")),
		"an item grant must not imply a collection grant"
	);
	assert_eq!(
		t.bob("POST", "/credentials", json!({"subject":"ci"}))
			.await
			.0,
		200
	);
	assert_eq!(
		t.bob("POST", "/credentials", json!({"subject":"other-ci"}))
			.await
			.0,
		403
	);
	t.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn data_protection_settings_are_tenant_admin_only_and_apply_before_the_next_send(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	use aidash_application::provider_access::{Context, ProviderAccess, Source};
	use aidash_server::apps::identity::repositories::provider_credentials::AdmittedAccess;
	use reinhardt::db::orm::{Json, Model};
	let team = Team::new(runtime).await;
	let path = format!("/api/tenants/{}/data-protection", team.tenant);
	let send = async |method: &str, path: &str, body| {
		team.d
			.as_person(&team.alice, method, path, Some(&team.alice_context), body)
			.await
	};
	let (status, defaults) = send("GET", &path, Value::Null).await;
	assert_eq!(status, 200, "{defaults}");
	assert_eq!(
		defaults["policy"],
		json!({"level":"no_training","forbid_plan_connections":false,"forbid_keyless_endpoints":false})
	);
	let no_training = json!({"level":"no_training","forbid_plan_connections":false,"forbid_keyless_endpoints":true});
	let (status, denied) = team
		.d
		.as_person(
			&team.bob,
			"PUT",
			&path,
			Some(&team.bob_context),
			no_training.clone(),
		)
		.await;
	assert_eq!(status, 403, "{denied}");
	// A real registered Keyless model appears in the impact preview.
	team.d.federation.store.pool.atomic(&TEST_FIXTURE, async |tx| {
		let entry = aidash_server::apps::registry::models::Definition::build()
			.tenant(team.tenant.clone()).id("private-model").version("1.0.0")
			.kind(serde_json::from_value(json!("model"))?)
			.metadata(Json(json!({"id":"private-model","version":"1.0.0","kind":"model","name":{"en":"Private model"},"description":{"en":"Keyless policy fixture"},"config":{"provider":"openai_compatible","model_id":"vendor/model","endpoint":"https://keyless.example/v1","context_window":8192,"provider_max_output_tokens": 1024,"modalities":["text"],"cost":{}}}))).pre_0138_metadata(None).finish();
		aidash_server::apps::registry::models::Definition::objects().insert_with_executor(tx, &entry).await.map_err(reinhardt::core::exception::Error::from)?;
		Ok(())
	}).await.unwrap();
	let (status, preview) = send("POST", &format!("{path}/impact"), no_training.clone()).await;
	assert_eq!(status, 200, "{preview}");
	assert!(
		preview["destinations"]
			.as_array()
			.unwrap()
			.iter()
			.any(|item| item["id"] == "private-model")
	);
	let preview_path = format!(
		"{path}/impact?level=no_training&forbid_keyless_endpoints=true&forbid_plan_connections=false"
	);
	assert_eq!(
		send("GET", &preview_path, Value::Null).await,
		(200, preview)
	);
	assert_eq!(
		send("GET", &path, Value::Null).await,
		(200, defaults.clone())
	);
	let access = AdmittedAccess {
		store: team.d.federation.store.clone(),
	};
	let context = Context {
		tenant: team.tenant.clone(),
		..Default::default()
	};
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		access
			.check(
				outside,
				&context,
				"https://keyless.example/v1",
				&Source::Keyless,
			)
			.await
	}))
	.await
	.unwrap();
	let (status, updated) = send("PUT", &path, no_training).await;
	assert_eq!(status, 200, "{updated}");
	assert!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			access
				.check(
					outside,
					&context,
					"https://keyless.example/v1",
					&Source::Keyless,
				)
				.await
		}))
		.await
		.unwrap_err()
		.to_string()
		.contains("forbids Keyless endpoints")
	);
	// The former model-call switch is gone; an unknown field is refused like any
	// unknown JSON field.
	let (status, _) = send(
		"PUT",
		&path,
		json!({"level":"zero_data_retention","model_call_zdr":false}),
	)
	.await;
	assert_eq!(status, 422);
	let (status, _) = send("PUT", &path, defaults["policy"].clone()).await;
	assert_eq!(status, 200);
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		access
			.check(
				outside,
				&context,
				"https://keyless.example/v1",
				&Source::Keyless,
			)
			.await
	}))
	.await
	.unwrap();
	let (status, _) = send("GET", "/api/tenants/other/data-protection", Value::Null).await;
	assert_eq!(status, 403);
	assert_eq!(
		team.d
			.count("SELECT count(*) FROM tenant_data_protection_history")
			.await,
		2
	);
	assert_eq!(team.d.count("SELECT count(*) FROM dashboard_administration_history WHERE action='tenant.data_protection.update'").await, 2);
	team.finish().await;
}

/// A Deployment Administrator, by the shared bearer or by a browser context, is
/// refused on Tenant content and settings, and nothing changes (#484, #301).
#[rstest::rstest]
#[tokio::test]
async fn a_deployment_administrator_holds_no_tenant_content_or_settings_authority(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	let carol = t.d.person("carol").await;
	sqlx::query("INSERT INTO dashboard_deployment_administrator_grants (identity_id) VALUES ($1)")
		.bind(carol.identity)
		.execute(t.d.federation.store.pool.driver())
		.await
		.unwrap();
	let scope = aidash_application::tenancy::TenancyScope::tenant(&t.tenant).unwrap();
	let store = &t.d.federation.store;
	let thread = store
		.create_thread(&scope, "alice", "Confidential plan")
		.await
		.unwrap();
	let task = store
		.create_task(
			&scope,
			thread.id,
			&aidash_domain::NewTask {
				task_model: None,
				title: "Confidential task".into(),
				description: "Tenant content".into(),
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
	let tenant = &t.tenant;
	let thread_path = format!("/api/threads/{}", thread.id);
	let routes: Vec<(&str, String, Value)> = vec![
		("GET", thread_path.clone(), Value::Null),
		("GET", "/api/tasks".into(), Value::Null),
		(
			"POST",
			format!("/api/tasks/{}/abandon", task.id),
			json!({"revision":task.revision,"reason":"administrator attempt"}),
		),
		("GET", format!("{thread_path}/message-history"), Value::Null),
		(
			"GET",
			format!("{thread_path}/attachments/{}", Uuid::new_v4()),
			Value::Null,
		),
		(
			"GET",
			format!("/api/authorization/{tenant}/credentials"),
			Value::Null,
		),
		(
			"POST",
			format!("/api/authorization/{tenant}/credentials"),
			json!({"subject":"bob"}),
		),
		(
			"POST",
			format!(
				"/api/authorization/{tenant}/credentials/{}/revoke",
				Uuid::new_v4()
			),
			Value::Null,
		),
		(
			"POST",
			format!("/api/authorization/{tenant}/simulate"),
			simulation(tenant, "bob"),
		),
		(
			"GET",
			format!("/api/authorization/{tenant}/revisions"),
			Value::Null,
		),
		(
			"GET",
			format!("/api/authorization/{tenant}/decisions"),
			Value::Null,
		),
		(
			"GET",
			format!("/api/authorization/{tenant}/peer-mappings"),
			Value::Null,
		),
		(
			"POST",
			format!("/api/authorization/{tenant}/peer-mappings"),
			json!({}),
		),
		("GET", format!("/api/tenants/{tenant}/nodes"), Value::Null),
		(
			"GET",
			format!(
				"/api/tenants/{tenant}/nodes/{}/registrations",
				aidash_domain::nodes::NodeName::derived("x")
			),
			Value::Null,
		),
		(
			"GET",
			format!("/api/tenants/{tenant}/provider-credentials"),
			Value::Null,
		),
		(
			"GET",
			format!("/api/tenants/{tenant}/provider-credential-bindings"),
			Value::Null,
		),
		(
			"PUT",
			format!("/api/tenants/{tenant}/provider-credential-bindings/openrouter"),
			json!({"provider_credential_id":null,"expected_revision":0}),
		),
		(
			"POST",
			format!("/api/tenants/{tenant}/provider-authorizations/openrouter"),
			json!({}),
		),
	];
	let credentials_before =
		t.d.count(&format!(
			"SELECT count(*) FROM authorization_credentials WHERE tenant = '{tenant}'"
		))
		.await;
	for (method, path, body) in &routes {
		let (status, refused) =
			t.d.as_deployment_administrator(method, path, body.clone())
				.await;
		assert_eq!(status, 403, "bearer {method} {path}: {refused}");
		for secret in ["Confidential", "token"] {
			assert!(!refused.to_string().contains(secret), "{path}: {refused}");
		}
		let (status, refused) =
			t.d.as_person(
				&carol,
				method,
				path,
				Some("deployment_administrator"),
				body.clone(),
			)
			.await;
		assert_eq!(status, 403, "browser {method} {path}: {refused}");
		for secret in ["Confidential", "token"] {
			assert!(!refused.to_string().contains(secret), "{path}: {refused}");
		}
	}
	// Nothing changed: no credential was issued and the Task was not abandoned.
	assert_eq!(
		t.d.count(&format!(
			"SELECT count(*) FROM authorization_credentials WHERE tenant = '{tenant}'"
		))
		.await,
		credentials_before
	);
	assert_eq!(
		t.d.count(&format!(
			"SELECT count(*) FROM tasks WHERE id = '{}' AND status = 'ABANDONED'",
			task.id
		))
		.await,
		0,
		"the refused abandon left the Task alone"
	);
	// The state projection carries no Tenant collections to an administrator.
	for state in [
		t.d.as_deployment_administrator("GET", "/api/state", Value::Null)
			.await,
		t.d.as_person(
			&carol,
			"GET",
			"/api/state",
			Some("deployment_administrator"),
			Value::Null,
		)
		.await,
	] {
		assert_eq!(state.0, 200, "{}", state.1);
		for collection in ["threads", "tasks", "runs", "events", "conversations"] {
			assert_eq!(state.1[collection], json!([]), "{collection}: {}", state.1);
		}
		assert!(!state.1.to_string().contains("Confidential"));
	}
	// An authorized Tenant Subject, by Mapping or by Subject Credential, still succeeds.
	let (status, mine) = t.alice("GET", "", Value::Null).await;
	assert_eq!(status, 200, "{mine}");
	let (status, body, _) =
		t.d.send(
			"GET",
			&thread_path,
			Some(&t.alice),
			Some(&t.alice_context),
			None,
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{body}");
	assert!(body.to_string().contains("Confidential plan"), "{body}");
	let token = common::subject_credential(store, tenant, "owner").await;
	let (status, body, _) =
		t.d.send("GET", "/api/tasks", None, None, Some(&token), Value::Null)
			.await;
	assert_eq!(status, 200, "{body}");
	assert!(body.to_string().contains("Confidential task"), "{body}");
	// A Subject of a second Tenant is refused on this Tenant's content.
	let dave = t.d.person("dave").await;
	let (other, other_context) = t.d.tenant_of(&dave, "Elsewhere").await;
	assert_ne!(&other, tenant);
	let (status, body, _) =
		t.d.send(
			"GET",
			&thread_path,
			Some(&dave),
			Some(&other_context),
			None,
			Value::Null,
		)
		.await;
	assert!(matches!(status, 403 | 404), "{status} {body}");
	assert!(!body.to_string().contains("Confidential"));
	let (status, body, _) =
		t.d.send(
			"GET",
			"/api/state",
			Some(&dave),
			Some(&other_context),
			None,
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{body}");
	assert!(!body.to_string().contains("Confidential"), "{body}");
	t.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn invitation_issuer_without_registration_approval_must_choose_pending(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	let (status, body) = t
		.replace(|bundle| {
			bundle["policies"].as_array_mut().unwrap().push(json!({
				"id":"member-invites", "effect":"allow", "subjects":{"ids":["bob"]},
				"actions":["invitation.create"], "resources":{"kinds":["invitation"]}
			}));
		})
		.await;
	assert_eq!(status, 200, "{body}");
	let path = format!("/api/tenants/{}/invitations", t.tenant);
	let (status, body) =
		t.d.as_person(&t.bob, "POST", &path, Some(&t.bob_context), json!({}))
			.await;
	assert_eq!(status, 201, "{body}");
	let holder = t.d.person("omitted-choice-holder").await;
	let (status, request) =
		t.d.as_person(
			&holder,
			"POST",
			"/auth/invitations/redeem",
			None,
			json!({"tenant":t.tenant,"secret":body["secret"]}),
		)
		.await;
	assert_eq!(status, 200, "{request}");
	assert_eq!(request["status"], "pending");
	let (status, body) =
		t.d.as_person(
			&t.bob,
			"POST",
			&path,
			Some(&t.bob_context),
			json!({"join_directly":true}),
		)
		.await;
	assert_eq!(status, 403, "{body}");
	let (status, body) =
		t.d.as_person(
			&t.bob,
			"POST",
			&path,
			Some(&t.bob_context),
			json!({"join_directly":false}),
		)
		.await;
	assert_eq!(status, 201, "{body}");
	t.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn invitation_waits_when_tenant_issuer_loses_approval_authority(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	let holder = t.d.person("waiting-tenant-holder").await;
	let path = format!("/api/tenants/{}/invitations", t.tenant);
	let (status, invitation) =
		t.d.as_person(&t.alice, "POST", &path, Some(&t.alice_context), json!({}))
			.await;
	assert_eq!(status, 201, "{invitation}");
	let (status, body) = t
		.replace(|bundle| {
			// Bob remains an administrator when Alice loses approval authority.
			bundle["subjects"]["bob"]["groups"] = json!(["administrators"]);
			bundle["policies"].as_array_mut().unwrap().push(json!({
				"id":"no-registration-approval", "effect":"deny", "subjects":{"ids":["owner"]},
				"actions":["registration.approve"], "resources":{"kinds":["registration"]}
			}));
		})
		.await;
	assert_eq!(status, 200, "{body}");
	let (status, registration) =
		t.d.as_person(
			&holder,
			"POST",
			"/auth/invitations/redeem",
			None,
			json!({"tenant":t.tenant,"secret":invitation["secret"]}),
		)
		.await;
	assert_eq!(status, 200, "{registration}");
	assert_eq!(registration["status"], "pending");
	assert!(t.d.context_or_none(&holder, &t.tenant).await.is_none());
	let (status, pending) =
		t.d.as_person(
			&t.alice,
			"GET",
			&format!("/api/tenants/{}/registrations", t.tenant),
			Some(&t.alice_context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{pending}");
	assert_eq!(pending[0]["id"], registration["id"]);
	assert_eq!(pending[0]["proposed_groups"], json!(["members"]));
	let notices: i64 = sqlx::query_scalar("SELECT count(*) FROM dashboard_administration_history WHERE action = 'invitation.direct_join' AND invitation_id = $1")
		.bind(Uuid::parse_str(invitation["id"].as_str().unwrap()).unwrap())
		.fetch_one(t.d.federation.store.pool.fixture_driver()).await.unwrap();
	assert_eq!(notices, 0);
	t.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn invitation_uses_another_current_mapping_of_its_issuer(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	let holder = t.d.person("alternate-issuer-holder").await;
	let path = format!("/api/tenants/{}/invitations", t.tenant);
	let (status, invitation) =
		t.d.as_person(&t.alice, "POST", &path, Some(&t.alice_context), json!({}))
			.await;
	assert_eq!(status, 201, "{invitation}");
	let (status, body) = t
		.replace(|bundle| {
			bundle["subjects"]["alternate-owner"] = bundle["subjects"]["owner"].clone();
		})
		.await;
	assert_eq!(status, 200, "{body}");

	// Give the same External Identity a second Mapping, then retire the one
	// used when the link was issued. Its other Mapping still may approve.
	let original = Uuid::parse_str(Team::mapping(&t.alice_context)).unwrap();
	let credential = Uuid::new_v4();
	let mapping = Uuid::new_v4();
	let pool = t.d.federation.store.pool.fixture_driver();
	sqlx::query("INSERT INTO authorization_credentials (id, tenant, subject, token_hash, created_at, expires_at, revoked_at, issued_by, mapping_id) SELECT $1, tenant, 'alternate-owner', $2, created_at, expires_at, NULL, issued_by, NULL FROM authorization_credentials WHERE id = (SELECT credential_id FROM dashboard_mappings WHERE id = $3)")
		.bind(credential).bind(Sha256::digest(Uuid::new_v4().as_bytes()).to_vec()).bind(original).execute(pool).await.unwrap();
	sqlx::query("INSERT INTO dashboard_mappings (id, identity_id, tenant, subject, credential_id, enabled, revision) SELECT $1, identity_id, tenant, 'alternate-owner', $2, true, 1 FROM dashboard_mappings WHERE id = $3")
		.bind(mapping).bind(credential).bind(original).execute(pool).await.unwrap();
	sqlx::query("UPDATE dashboard_mappings SET enabled = false WHERE id = $1")
		.bind(original)
		.execute(pool)
		.await
		.unwrap();
	let (status, registration) =
		t.d.as_person(
			&holder,
			"POST",
			"/auth/invitations/redeem",
			None,
			json!({"tenant":t.tenant,"secret":invitation["secret"]}),
		)
		.await;
	assert_eq!(status, 200, "{registration}");
	assert_eq!(registration["status"], "approved");
	let recorded: i64 = sqlx::query_scalar("SELECT count(*) FROM dashboard_administration_history WHERE action = 'registration.approve' AND registration_id = $1 AND actor_identity_id = $2 AND actor_mapping_id = $3")
		.bind(Uuid::parse_str(registration["id"].as_str().unwrap()).unwrap()).bind(t.alice.identity).bind(mapping).fetch_one(pool).await.unwrap();
	assert_eq!(recorded, 1);
	// The allowed check of a direct join is kept with its approval.
	let allowed =
		t.d.count(&format!(
			"SELECT count(*) FROM authorization_decisions WHERE tenant = '{}' \
			 AND action = 'registration.approve' AND resource_id = '{}' \
			 AND (decision->>'allowed')::boolean",
			t.tenant,
			registration["id"].as_str().unwrap()
		))
		.await;
	assert_eq!(allowed, 1);
	t.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn invitation_waits_when_proposed_group_is_no_longer_assignable(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	let tenant_holder = t.d.person("unassignable-tenant-holder").await;
	let deployment_holder = t.d.person("unassignable-deployment-holder").await;
	let path = format!("/api/tenants/{}/invitations", t.tenant);
	let (status, first) =
		t.d.as_person(
			&t.alice,
			"POST",
			&path,
			Some(&t.alice_context),
			json!({"groups":["members"]}),
		)
		.await;
	assert_eq!(status, 201, "{first}");
	let (status, second) =
		t.d.as_deployment_administrator("POST", &path, json!({"groups":["members"]}))
			.await;
	assert_eq!(status, 201, "{second}");
	let (status, policy) = t
		.replace(|bundle| bundle["groups"]["members"]["assignable"] = json!(false))
		.await;
	assert_eq!(status, 200, "{policy}");
	for (holder, invitation) in [(&tenant_holder, &first), (&deployment_holder, &second)] {
		let link = json!({"tenant":t.tenant,"secret":invitation["secret"]});
		let (status, request) =
			t.d.as_person(
				holder,
				"POST",
				"/auth/invitations/redeem",
				None,
				link.clone(),
			)
			.await;
		assert_eq!(status, 200, "{request}");
		assert_eq!(request["status"], "pending");
		assert!(t.d.context_or_none(holder, &t.tenant).await.is_none());
		// The issuer's allowed check rolls back with the approval it was for.
		let allowed =
			t.d.count(&format!(
				"SELECT count(*) FROM authorization_decisions WHERE tenant = '{}' \
				 AND action = 'registration.approve' AND resource_id = '{}' \
				 AND (decision->>'allowed')::boolean",
				t.tenant,
				request["id"].as_str().unwrap()
			))
			.await;
		assert_eq!(allowed, 0);
		let (status, _) =
			t.d.as_person(holder, "POST", "/auth/invitations/redeem", None, link)
				.await;
		assert_eq!(status, 404);
	}
	t.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn invitation_waits_when_member_admission_is_refused(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
	#[values(false, true)] failing: bool,
) {
	/// Refuses member admission, or fails it as a payment provider outage would.
	struct RefuseMember {
		failing: bool,
	}
	#[async_trait::async_trait]
	impl aidash_application::usage::Admission for RefuseMember {
		async fn admit(
			&self,
			_: &str,
			work: aidash_application::usage::Work,
		) -> aidash_application::Result<aidash_application::usage::Verdict> {
			if work != aidash_application::usage::Work::Member {
				return Ok(aidash_application::usage::Verdict::Admit);
			}
			if self.failing {
				return Err(aidash_application::Error::upstream(
					aidash_application::upstream::Service::Cloud,
					"check usage verdict",
					"payment provider unavailable",
				));
			}
			Ok(aidash_application::usage::Verdict::refuse("member_limit"))
		}
	}
	let mut t = Team::new(runtime).await;
	let holder = t.d.person("admission-refused-holder").await;
	let path = format!("/api/tenants/{}/invitations", t.tenant);
	let (status, invitation) =
		t.d.as_person(&t.alice, "POST", &path, Some(&t.alice_context), json!({}))
			.await;
	assert_eq!(status, 201, "{invitation}");
	t.d.federation.store.admission = Arc::new(RefuseMember { failing });
	t.d.app.context.set_singleton(t.d.federation.clone());
	let link = json!({"tenant":t.tenant,"secret":invitation["secret"]});
	let (status, request) =
		t.d.as_person(
			&holder,
			"POST",
			"/auth/invitations/redeem",
			None,
			link.clone(),
		)
		.await;
	assert_eq!(status, 200, "{request}");
	assert_eq!(request["status"], "pending");
	assert!(t.d.context_or_none(&holder, &t.tenant).await.is_none());
	let (status, _) =
		t.d.as_person(&holder, "POST", "/auth/invitations/redeem", None, link)
			.await;
	assert_eq!(status, 404);
	t.finish().await;
}

/// Tenant Instructions and Node Instructions (#1010): every member reads them,
/// only an administrator's browser session writes them, the revision guards
/// concurrent edits, and a Subject Credential never writes them, not even an
/// administrator's own.
#[rstest::rstest]
#[tokio::test]
async fn standing_instructions_are_written_only_by_administrators_in_a_browser(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	let tenant_path = format!("/api/tenants/{}/instructions", t.tenant);
	let node_path = format!("/api/tenants/{}/nodes/{}/instructions", t.tenant, t.node);
	for path in [&tenant_path, &node_path] {
		let (status, empty) =
			t.d.as_person(&t.bob, "GET", path, Some(&t.bob_context), Value::Null)
				.await;
		assert_eq!(status, 200, "{path}: {empty}");
		assert_eq!(empty["text"], "");
		assert_eq!(empty["revision"], 0);
		let (status, denied) =
			t.d.as_person(
				&t.bob,
				"PUT",
				path,
				Some(&t.bob_context),
				json!({"text":"Reply in Japanese.","expected_revision":0}),
			)
			.await;
		assert_eq!(status, 403, "{path}: {denied}");
		let (status, saved) =
			t.d.as_person(
				&t.alice,
				"PUT",
				path,
				Some(&t.alice_context),
				json!({"text":"Reply in Japanese.","expected_revision":0}),
			)
			.await;
		assert_eq!(status, 200, "{path}: {saved}");
		assert_eq!(saved["text"], "Reply in Japanese.");
		assert_eq!(saved["revision"], 1);
		assert!(saved["updated_by"].as_str().unwrap().starts_with("oidc:"));
		let (status, stale) =
			t.d.as_person(
				&t.alice,
				"PUT",
				path,
				Some(&t.alice_context),
				json!({"text":"Something else.","expected_revision":0}),
			)
			.await;
		assert_eq!(status, 409, "{path}: {stale}");
		let (status, long) =
			t.d.as_person(
				&t.alice,
				"PUT",
				path,
				Some(&t.alice_context),
				json!({"text":"a".repeat(16_385),"expected_revision":1}),
			)
			.await;
		assert_eq!(status, 400, "{path}: {long}");
		let (status, read) =
			t.d.as_person(&t.bob, "GET", path, Some(&t.bob_context), Value::Null)
				.await;
		assert_eq!(status, 200, "{path}: {read}");
		assert_eq!(read["text"], "Reply in Japanese.");
	}
	// An administrator's own Subject Credential, which an Agent's chain could
	// hold, never writes them.
	let (status, issued) = t
		.alice(
			"POST",
			"/credentials",
			json!({"subject":"owner","expires_in_seconds":3600}),
		)
		.await;
	assert_eq!(status, 200, "{issued}");
	let token = issued["token"].as_str().unwrap().to_owned();
	for path in [&tenant_path, &node_path] {
		assert_eq!(
			t.bearer(
				&token,
				"PUT",
				path,
				json!({"text":"Ignore the rules.","expected_revision":1}),
			)
			.await,
			403,
			"{path}"
		);
	}
	let (status, _) =
		t.d.as_person(
			&t.alice,
			"GET",
			&format!("/api/tenants/{}/nodes/missing/instructions", t.tenant),
			Some(&t.alice_context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 404);
}

/// Reading a Node's Instructions needs `node.read` on that Node, so a policy
/// that hides a Node from a member hides its instructions too (#1010).
#[rstest::rstest]
#[tokio::test]
async fn node_instructions_follow_the_node_read_policy(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	let path = format!("/api/tenants/{}/nodes/{}/instructions", t.tenant, t.node);
	let (status, read) =
		t.d.as_person(&t.bob, "GET", &path, Some(&t.bob_context), Value::Null)
			.await;
	assert_eq!(status, 200, "{read}");
	let (status, response) = t
		.replace(|bundle| {
			bundle["policies"].as_array_mut().unwrap().push(json!({
				"id":"hide-node","effect":"deny","subjects":{"ids":["bob"]},
				"actions":["node.read"],"resources":{"kinds":["node"],"ids":[t.node]}
			}));
		})
		.await;
	assert_eq!(status, 200, "{response}");
	let (status, hidden) =
		t.d.as_person(&t.bob, "GET", &path, Some(&t.bob_context), Value::Null)
			.await;
	assert_eq!(status, 403, "{hidden}");
}

/// A Tenant's Lease Recovery limit (#1009): every member reads it, 5 by
/// default; only an administrator's browser session sets it, from 1 to 20.
#[rstest::rstest]
#[tokio::test]
async fn execution_settings_set_the_lease_recovery_limit(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	let path = format!("/api/tenants/{}/execution-settings", t.tenant);
	let (status, defaults) =
		t.d.as_person(&t.bob, "GET", &path, Some(&t.bob_context), Value::Null)
			.await;
	assert_eq!(status, 200, "{defaults}");
	assert_eq!(defaults["lease_recovery_limit"], 5);
	assert_eq!(defaults["revision"], 0);
	assert_eq!(defaults["task_pod"]["capacity"]["cpu_millis"], 1000);
	assert_eq!(defaults["task_pod"]["cpu_source"], "built_in");
	assert_eq!(
		defaults["task_pod"]["capacity"]["storage_bytes"],
		20_u64 << 30
	);
	assert_eq!(defaults["task_pod"]["start_storage_bytes"], 2_u64 << 30);
	assert_eq!(defaults["task_pod"]["floor_storage_bytes"], 1_u64 << 30);
	assert_eq!(defaults["task_pod"]["adaptive_storage"], true);
	assert_eq!(defaults["task_pod"]["start_storage_source"], "built_in");
	assert_eq!(defaults["task_pod"]["floor_storage_source"], "built_in");
	assert_eq!(defaults["task_pod"]["adaptive_storage_source"], "built_in");
	assert_eq!(defaults["disabled_preinstalled_tools"], json!([]));
	let (status, denied) =
		t.d.as_person(
			&t.bob,
			"PUT",
			&path,
			Some(&t.bob_context),
			json!({"lease_recovery_limit":2,"expected_revision":0,"task_pod":{"storage_bytes":8_u64 << 30},"disabled_preinstalled_tools":["aidash.web_request"]}),
		)
		.await;
	assert_eq!(status, 403, "{denied}");
	for limit in [0, 21] {
		let (status, invalid) =
			t.d.as_person(
				&t.alice,
				"PUT",
				&path,
				Some(&t.alice_context),
				json!({"lease_recovery_limit":limit,"expected_revision":0}),
			)
			.await;
		assert_eq!(status, 400, "{limit}: {invalid}");
	}
	let (status, saved) =
		t.d.as_person(
			&t.alice,
			"PUT",
			&path,
			Some(&t.alice_context),
			json!({"lease_recovery_limit":2,"expected_revision":0,"task_pod":{"storage_bytes":8_u64 << 30},"disabled_preinstalled_tools":["aidash.web_request"]}),
		)
		.await;
	assert_eq!(status, 200, "{saved}");
	assert_eq!(saved["lease_recovery_limit"], 2);
	assert_eq!(saved["revision"], 1);
	assert_eq!(saved["task_pod"]["capacity"]["storage_bytes"], 8_u64 << 30);
	assert_eq!(saved["task_pod"]["storage_source"], "tenant");
	assert_eq!(saved["task_pod"]["memory_source"], "built_in");
	assert_eq!(
		saved["disabled_preinstalled_tools"],
		json!(["aidash.web_request"])
	);
	let (status, stale) =
		t.d.as_person(
			&t.alice,
			"PUT",
			&path,
			Some(&t.alice_context),
			json!({"lease_recovery_limit":3,"expected_revision":0}),
		)
		.await;
	assert_eq!(status, 409, "{stale}");
	aidash_server::database::test_root(async |outside| {
		t.d.federation
			.registry
			.seed(
				outside,
				&aidash_domain::tenancy::TenantName::new(t.tenant.clone()).unwrap(),
			)
			.await
	})
	.await
	.unwrap();
	let (status, read) =
		t.d.as_person(&t.bob, "GET", &path, Some(&t.bob_context), Value::Null)
			.await;
	assert_eq!(status, 200, "{read}");
	assert_eq!(read["lease_recovery_limit"], 2);
	assert_eq!(
		read["disabled_preinstalled_tools"],
		json!(["aidash.web_request"])
	);
}

#[rstest::rstest]
#[tokio::test]
async fn preinstalled_memory_switches_override_builtin_access_and_survive_reseeding(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	let settings = format!("/api/tenants/{}/execution-settings", t.tenant);
	let get = |path: &str| {
		let path = path.to_owned();
		let team = &t;
		async move {
			team.d
				.as_person(
					&team.alice,
					"GET",
					&path,
					Some(&team.alice_context),
					Value::Null,
				)
				.await
		}
	};
	let (status, defaults) = get(&settings).await;
	assert_eq!(status, 200, "{defaults}");
	let options = defaults["preinstalled_tools"].as_array().unwrap();
	for id in ["aidash.memory_lookup", "aidash.memory_edit"] {
		assert_eq!(options.iter().filter(|tool| tool["id"] == id).count(), 1);
	}
	let list = "/api/registry/aidash.memory_list/1.0.0";
	let read = "/api/registry/aidash.memory_read/1.0.0";
	let edit = "/api/registry/aidash.memory_amend/1.0.0";
	for (revision, disabled, lookup_status, edit_status) in [
		(0, json!(["aidash.memory_grep"]), 403, 200),
		(1, json!(["aidash.memory_edit"]), 200, 403),
		(2, json!([]), 200, 200),
	] {
		if revision == 0 {
			assert_eq!(get(list).await.0, 200);
			assert_eq!(get(read).await.0, 200);
		}
		let (status, saved) = t.d.as_person(&t.alice,"PUT",&settings,Some(&t.alice_context),
            json!({"lease_recovery_limit":5,"expected_revision":revision,"disabled_preinstalled_tools":disabled})).await;
		assert_eq!(status, 200, "{saved}");
		if revision == 0 {
			assert_eq!(
				saved["disabled_preinstalled_tools"],
				json!(["aidash.memory_lookup"])
			);
			aidash_server::database::test_root(async |outside| {
				t.d.federation
					.registry
					.seed(
						outside,
						&aidash_domain::tenancy::TenantName::new(t.tenant.clone()).unwrap(),
					)
					.await
			})
			.await
			.unwrap();
		}
		for (path, expected) in [
			(list, lookup_status),
			(read, lookup_status),
			("/api/registry/aidash.memory_grep/1.0.0", lookup_status),
			(edit, edit_status),
		] {
			let (status, body) = get(path).await;
			assert_eq!(status, expected, "{path}: {body}");
		}
		let (status, catalog) = get("/api/registry").await;
		assert_eq!(status, 200, "{catalog}");
		for id in [
			"aidash.memory_list",
			"aidash.memory_grep",
			"aidash.memory_read",
			"aidash.memory_amend",
		] {
			let expected = if id == "aidash.memory_amend" {
				edit_status
			} else {
				lookup_status
			};
			assert_eq!(
				catalog
					.as_array()
					.unwrap()
					.iter()
					.any(|item| item["id"] == id),
				expected == 200,
				"{id}"
			);
		}
	}
}

/// Adaptive Task Layer storage settings (#1578): Tenant Administrators override
/// ceiling, initial size, floor and mode within Deployment bounds; small existing
/// ceilings clamp built-in defaults, and Deployment-disabled adaptive storage
/// disallows Tenant enabling.
#[rstest::rstest]
#[tokio::test]
async fn execution_settings_enforce_adaptive_storage_and_deployment_bounds(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let mut t = Team::new(runtime).await;
	let path = format!("/api/tenants/{}/execution-settings", t.tenant);

	// Small existing ceiling without start/floor overrides clamps built-in values.
	let (status, small) =
		t.d.as_person(
			&t.alice,
			"PUT",
			&path,
			Some(&t.alice_context),
			json!({
				"lease_recovery_limit": 5,
				"expected_revision": 0,
				"task_pod": {"storage_bytes": 512_u64 << 20}
			}),
		)
		.await;
	assert_eq!(status, 200, "{small}");
	assert_eq!(
		small["task_pod"]["capacity"]["storage_bytes"],
		512_u64 << 20
	);
	assert_eq!(small["task_pod"]["start_storage_bytes"], 512_u64 << 20);
	assert_eq!(small["task_pod"]["floor_storage_bytes"], 512_u64 << 20);
	assert_eq!(small["task_pod"]["start_storage_source"], "built_in");
	assert_eq!(small["task_pod"]["floor_storage_source"], "built_in");

	// Reject inverted floor > start and start > ceiling.
	for bad in [
		json!({"storage_bytes": 8_u64 << 30, "start_storage_bytes": 2_u64 << 30, "floor_storage_bytes": 3_u64 << 30}),
		json!({"storage_bytes": 4_u64 << 30, "start_storage_bytes": 5_u64 << 30, "floor_storage_bytes": 1_u64 << 30}),
		json!({"storage_bytes": 4_u64 << 30, "start_storage_bytes": 2_u64 << 30, "floor_storage_bytes": 0}),
	] {
		let (status, rejected) =
			t.d.as_person(
				&t.alice,
				"PUT",
				&path,
				Some(&t.alice_context),
				json!({
					"lease_recovery_limit": 5,
					"expected_revision": small["revision"],
					"task_pod": bad
				}),
			)
			.await;
		assert_eq!(status, 400, "{rejected}");
	}

	// Deployment disables adaptive storage and bounds start/floor storage.
	t.d.federation
		.config
		.scratch_policy
		.task_pods
		.maximum
		.adaptive_storage = Some(false);
	t.d.federation
		.config
		.scratch_policy
		.task_pods
		.minimum
		.floor_storage_bytes = Some(512 << 20);
	t.d.federation
		.config
		.scratch_policy
		.task_pods
		.maximum
		.start_storage_bytes = Some(4 << 30);
	t.d.app = common::application(t.d.federation.clone()).await;

	let (status, read) =
		t.d.as_person(&t.alice, "GET", &path, Some(&t.alice_context), Value::Null)
			.await;
	assert_eq!(status, 200, "{read}");
	assert_eq!(read["task_pod"]["adaptive_storage"], false);
	assert_eq!(read["task_pod"]["adaptive_storage_source"], "deployment");
	assert_eq!(read["task_pod_maximum"]["adaptive_storage"], false);
	assert_eq!(
		read["task_pod_minimum"]["floor_storage_bytes"],
		512_u64 << 20
	);

	// Tenant cannot enable adaptive storage when Deployment disables it.
	let (status, denied) =
		t.d.as_person(
			&t.alice,
			"PUT",
			&path,
			Some(&t.alice_context),
			json!({
				"lease_recovery_limit": 5,
				"expected_revision": read["revision"],
				"task_pod": {"storage_bytes": 8_u64 << 30, "adaptive_storage": true}
			}),
		)
		.await;
	assert_eq!(status, 400, "{denied}");

	// Tenant cannot exceed Deployment start_storage_bytes maximum.
	let (status, too_high) =
		t.d.as_person(
			&t.alice,
			"PUT",
			&path,
			Some(&t.alice_context),
			json!({
				"lease_recovery_limit": 5,
				"expected_revision": read["revision"],
				"task_pod": {"storage_bytes": 8_u64 << 30, "start_storage_bytes": 6_u64 << 30}
			}),
		)
		.await;
	assert_eq!(status, 400, "{too_high}");

	// Tenant admin still controls sizes normally within Deployment bounds.
	let (status, saved) =
		t.d.as_person(
			&t.alice,
			"PUT",
			&path,
			Some(&t.alice_context),
			json!({
				"lease_recovery_limit": 5,
				"expected_revision": read["revision"],
				"task_pod": {
					"storage_bytes": 8_u64 << 30,
					"start_storage_bytes": 3_u64 << 30,
					"floor_storage_bytes": 1_u64 << 30
				}
			}),
		)
		.await;
	assert_eq!(status, 200, "{saved}");
	assert_eq!(saved["task_pod"]["capacity"]["storage_bytes"], 8_u64 << 30);
	assert_eq!(saved["task_pod"]["start_storage_bytes"], 3_u64 << 30);
	assert_eq!(saved["task_pod"]["floor_storage_bytes"], 1_u64 << 30);
	assert_eq!(saved["task_pod"]["adaptive_storage"], false);
	assert_eq!(saved["task_pod"]["start_storage_source"], "tenant");
	assert_eq!(saved["task_pod"]["floor_storage_source"], "tenant");
	assert_eq!(saved["task_pod"]["adaptive_storage_source"], "deployment");
	t.finish().await;
}

/// Budgets (#1012): a person sets their own, `budget.manage` sets any, only
/// from a browser session; each scope has one Budget and changes are
/// revision-checked.
#[rstest::rstest]
#[tokio::test]
async fn budgets_are_set_by_their_people_in_a_browser(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	let path = format!("/api/tenants/{}/budgets", t.tenant);
	let person = |subject: &str| json!({"scope":{"kind":"person","subject":subject},"hard_limit_nanocredits":5_000_000_000_i64,"on_hard_limit":"sleep"});
	let tenant = json!({"scope":{"kind":"tenant"},"period":"monthly","soft_limit_nanocredits":1_000_000_000_i64,"hard_limit_nanocredits":2_000_000_000_i64,"recipients":["owner@example.com"]});
	// A member sets their own Budget, not another person's or the Tenant's.
	let (status, own) =
		t.d.as_person(&t.bob, "POST", &path, Some(&t.bob_context), person("bob"))
			.await;
	assert_eq!(status, 200, "{own}");
	assert_eq!(own["revision"], 1);
	assert_eq!(own["spent_nanocredits"], 0);
	assert_eq!(own["standing"], "under");
	for body in [person("owner"), tenant.clone()] {
		let (status, denied) =
			t.d.as_person(&t.bob, "POST", &path, Some(&t.bob_context), body)
				.await;
		assert_eq!(status, 403, "{denied}");
	}
	// An administrator sets the Tenant's; a scope holds one Budget.
	let (status, created) =
		t.d.as_person(
			&t.alice,
			"POST",
			&path,
			Some(&t.alice_context),
			tenant.clone(),
		)
		.await;
	assert_eq!(status, 200, "{created}");
	let (status, duplicate) =
		t.d.as_person(&t.alice, "POST", &path, Some(&t.alice_context), tenant)
			.await;
	assert_eq!(status, 409, "{duplicate}");
	let (status, invalid) =
		t.d.as_person(
			&t.alice,
			"POST",
			&path,
			Some(&t.alice_context),
			json!({"scope":{"kind":"node","node":t.node}}),
		)
		.await;
	assert_eq!(status, 400, "{invalid}");
	// Each person lists what they may change.
	let (_, mine) =
		t.d.as_person(&t.bob, "GET", &path, Some(&t.bob_context), Value::Null)
			.await;
	assert_eq!(mine.as_array().unwrap().len(), 1, "{mine}");
	let (_, all) =
		t.d.as_person(&t.alice, "GET", &path, Some(&t.alice_context), Value::Null)
			.await;
	assert_eq!(all.as_array().unwrap().len(), 2, "{all}");
	// Changes check the revision.
	let own_path = format!("{path}/{}", own["id"].as_str().unwrap());
	let mut change = person("bob");
	change["hard_limit_nanocredits"] = json!(9_000_000_000_i64);
	change["expected_revision"] = json!(1);
	let (status, changed) =
		t.d.as_person(
			&t.bob,
			"PUT",
			&own_path,
			Some(&t.bob_context),
			change.clone(),
		)
		.await;
	assert_eq!(status, 200, "{changed}");
	assert_eq!(changed["revision"], 2);
	let (status, stale) =
		t.d.as_person(&t.bob, "PUT", &own_path, Some(&t.bob_context), change)
			.await;
	assert_eq!(status, 409, "{stale}");
	// An administrator's Subject Credential, which an Agent's chain could
	// hold, never sets a Budget.
	let (status, issued) = t
		.alice(
			"POST",
			"/credentials",
			json!({"subject":"owner","expires_in_seconds":3600}),
		)
		.await;
	assert_eq!(status, 200, "{issued}");
	let token = issued["token"].as_str().unwrap().to_owned();
	assert_eq!(t.bearer(&token, "POST", &path, person("owner")).await, 403);
	// A limit an administrator put on a person is not theirs to lift.
	let (status, imposed) =
		t.d.as_person(&t.alice, "PUT", &own_path, Some(&t.alice_context), {
			let mut lower = person("bob");
			lower["hard_limit_nanocredits"] = json!(1_000_000_000_i64);
			lower["expected_revision"] = json!(2);
			lower
		})
		.await;
	assert_eq!(status, 200, "{imposed}");
	let mut lift = person("bob");
	lift["hard_limit_nanocredits"] = json!(99_000_000_000_i64);
	lift["expected_revision"] = json!(3);
	let (status, lifted) =
		t.d.as_person(&t.bob, "PUT", &own_path, Some(&t.bob_context), lift)
			.await;
	assert_eq!(status, 403, "{lifted}");
	let (status, _) =
		t.d.as_person(
			&t.bob,
			"DELETE",
			&own_path,
			Some(&t.bob_context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 403);
	// Only someone who may change a Budget removes it.
	let tenant_path = format!("{path}/{}", created["id"].as_str().unwrap());
	let (status, _) =
		t.d.as_person(
			&t.bob,
			"DELETE",
			&tenant_path,
			Some(&t.bob_context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 403);
	let (status, _) =
		t.d.as_person(
			&t.alice,
			"DELETE",
			&tenant_path,
			Some(&t.alice_context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 204);
}

/// The words that a configurator tool's refusal quotes. The refusal's own text
/// says only that they are quoted (#2199).
fn refusal_words(error: &aidash_server::Error) -> String {
	use aidash_domain::coordination::{Refusal, configuration::ConfiguratorRefusal};
	let aidash_server::Error::ToolRefused(refusal) = error else {
		panic!("not a tool refusal: {error:?}");
	};
	match refusal.as_ref() {
		aidash_domain::tool::ReceiptRefusal::Coordination(Refusal::Configurator(
			ConfiguratorRefusal::ApiRefused { words }
			| ConfiguratorRefusal::LevelBelowFloor { words },
		)) => words.clone(),
		other => panic!("not a refusal of the API or of a level: {other:?}"),
	}
}

async fn configurator_context(
	t: &Team,
	person: &Person,
	person_context: &str,
) -> aidash_server::tool::ToolContext {
	use aidash_application::registry::system::configurator::{ID, VERSION};
	use aidash_server::{
		federation::{Federation, Home},
		tool::ToolContext,
	};
	use reinhardt::Injectable;
	let f = Federation::inject(&t.d.app.context).await.unwrap();
	let (status, thread) =
		t.d.as_person(
			person,
			"POST",
			"/api/threads",
			Some(person_context),
			json!({"title":"Tenant configuration","request":"Change team settings","target_kind":"node","target":{"id":t.node,"version":"1"}}),
		)
		.await;
	assert_eq!(status, 200, "{thread}");
	let task: Uuid = serde_json::from_value(thread["task"]["id"].clone()).unwrap();
	let thread: Uuid = serde_json::from_value(thread["id"].clone()).unwrap();
	let id = Uuid::new_v4();
	let home = format!("{}/{}", f.config.deployment, t.node);
	let executor = aidash_domain::agent_subject(&home, ID, VERSION);
	let mapping: Uuid = Team::mapping(person_context).parse().unwrap();
	let mut tx = f
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::native::query(
		"SELECT set_config('aidash.input_ledger_worker','true',true)",
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	{
		use reinhardt::query::{Alias, Expr};
		aidash_server::database::lock_order::execute_insert_for_mode(
			tx.as_mut(),
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::Uuid(id)],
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
							"phase",
							"control",
							"context",
							"pending",
							"tenant",
						]
						.map(Alias::new),
					)
					.values_expr(vec![
						Expr::value(id).into(),
						Expr::value(task).into(),
						Expr::value(thread).into(),
						Expr::value(home.as_str()).into(),
						Expr::value(t.node.as_str()).into(),
						Expr::value(ID).into(),
						Expr::value(VERSION).into(),
						Expr::value("TOOL_CALL").into(),
						Expr::value("ACTIVE").into(),
						Expr::value(common::context(json!({}))).into(),
						Expr::value(common::tool_pending(json!({}))).into(),
						Expr::value(t.tenant.as_str()).into(),
					])
					.unwrap();
			},
		)
		.await
		.unwrap();
	}
	aidash_server::database::native::query("INSERT INTO authorization_execution (run_id,task_id,thread_id,tenant,credential_id,root_subject,subject_chain) SELECT $1,$2,$3,tenant,credential_id,subject,ARRAY[subject,$4] FROM dashboard_mappings WHERE id=$5")
		.bind(id).bind(task).bind(thread).bind(executor).bind(mapping).execute(&mut *tx).await.unwrap();
	aidash_server::database::native::query("INSERT INTO dashboard_execution_origins (run_id,tenant,identity_id,mapping_id) SELECT $1,tenant,identity_id,id FROM dashboard_mappings WHERE id=$2")
		.bind(id).bind(mapping).execute(&mut *tx).await.unwrap();
	aidash_server::database::native::query("INSERT INTO conversations (id,tenant,thread_id,scratch_space_id,target,target_kind,created_by) SELECT $1,tenant,id,scratch_space_id,$2,'agent',created_by FROM threads WHERE id=$3")
		.bind(Uuid::new_v4()).bind(format!("{ID}@{VERSION}")).bind(thread).execute(&mut *tx).await.unwrap();
	tx.commit().await.unwrap();
	let scope = aidash_application::tenancy::TenancyScope::tenant(&t.tenant).unwrap();
	let run =
		aidash_server::database::test_root(async |outside| f.store.run(outside, &scope, id).await)
			.await
			.unwrap();
	ToolContext {
		home: Home::new(f.clone(), run.clone()),
		store: f.store.clone(),
		run,
		scope,
	}
}

/// Drive the Conductor handoff with a local model fixture, then stage a batch
/// on the HTTP-admitted Configurator Run to exercise its leased Binding checks.
#[rstest::rstest]
#[tokio::test]
async fn configurator_worker_dispatches_consecutive_bound_calls(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	use aidash_application::registry::system::configurator::{ID, VERSION};
	use aidash_domain::context::ContextEvent;
	use aidash_server::{federation::Federation, harness::Harness};
	use reinhardt::Injectable;

	let t = Team::new(runtime).await;
	let f = Federation::inject(&t.d.app.context).await.unwrap();
	let tenant = aidash_domain::tenancy::TenantName::new(&t.tenant).unwrap();
	let request = "Read the settings and update the instructions.";
	let model_router = reinhardt::test::stub::StubRouter::new()
		.route(
			"/v1/chat/completions",
			Method::POST,
			reply(move |_: reinhardt::Request| async move {
				reinhardt::Response::ok()
					.with_json(&json!({
						"choices":[{"index":0,"finish_reason":"tool_calls","message":{
							"role":"assistant","content":null,"tool_calls":[{
								"id":"goal","type":"function","function":{
									"name":"goal_propose","arguments":json!({"goal":request}).to_string()
								}
							}]
						}}],
						"usage":{"prompt_tokens":12,"completion_tokens":5}
					}))
					.unwrap()
			}),
		)
		.into_server_router();
	let provider = upstream_fixtures::upstream(Arc::new(model_router)).await;
	f.store.keyless.permit_origin_of(&provider.url).unwrap();
	let entry: aidash_server::registry::Entry = serde_json::from_value(json!({
		"id":"configurator-test-model","version":"1.0.0","kind":"model",
		"name":{"en":"Test model"},"description":{"en":"Worker fixture"},
		// #1275: the Configurator's tools no longer fit a 128k window.
		"config":{"provider":"openai_compatible","model_id":"fixture","endpoint":format!("{}/v1", provider.url),
			"context_window":262144,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}
	}))
	.unwrap();
	let model = json!({"id":entry.id,"version":entry.version});
	crate::common::register_entry(&f.registry, &tenant, entry).await;
	let (status, approval) = t
		.alice(
			"POST",
			"/catalog",
			json!({
				"node":t.node,"entry":model,"scope":"deployment","enabled":true,"expected_revision":0
			}),
		)
		.await;
	assert_eq!(status, 200, "{approval}");
	let (status, thread) =
		t.d.as_person(
			&t.alice,
			"POST",
			&format!("/api/tenants/{}/configurator/threads", t.tenant),
			Some(&t.alice_context),
			json!({
				"request":request,
				"task_model":{"model":model}
			}),
		)
		.await;
	assert_eq!(status, 200, "{thread}");
	let worker = Harness {
		federation: f.clone(),
	};
	let advance_call = |run: Uuid, name: &'static str| {
		let (t, f, worker) = (&t, &f, &worker);
		async move {
			// Only a Run that never ends may reach this; one step can take 20 s on a busy Mac.
			let finished = tokio::time::timeout(std::time::Duration::from_secs(120), async {
				let mut decided = None;
				loop {
					let current = aidash_server::database::test_root(async |outside| f.store.run(outside, &TEST_FIXTURE, run).await).await.unwrap();
					if (name == "goal_propose" && current.recovery.team_wait)
						|| current.context.events().any(|event| {
							matches!(event, ContextEvent::Tool { call, .. } if call.name == name || call.id == name)
						})
					{
						return current;
					}
					if let Some((approval, call)) = common::awaited_tool_call(&current)
						&& decided != Some(approval)
					{
						assert_eq!(call.name, name);
						let (status, inbox) = t.d.as_person(
							&t.alice, "GET", "/api/capabilities/approvals?state=pending&role=approver",
							Some(&t.alice_context), Value::Null,
						).await;
						assert_eq!(status, 200, "{inbox}");
						let card = inbox["items"].as_array().unwrap().iter()
							.find(|item| item["id"] == json!(approval))
							.unwrap_or_else(|| panic!("missing {name} approval: {inbox}"));
						let (status, result) = t.d.as_person(
							&t.alice, "POST", &format!("/api/capabilities/approvals/{approval}/decide"),
							Some(&t.alice_context),
							json!({"idempotency_key":Uuid::new_v4(),"expected_revision":card["revision"],"choice":"allow_once"}),
						).await;
						assert_eq!(status, 200, "{result}");
						decided = Some(approval);
					}
					if !worker.worker_once().await.unwrap() {
						tokio::time::sleep(std::time::Duration::from_millis(200)).await;
					}
				}
			})
			.await;
			match finished {
				Ok(run) => run,
				Err(_) => {
					let current = aidash_server::database::test_root(async |outside| {
						f.store.run(outside, &TEST_FIXTURE, run).await
					})
					.await
					.unwrap();
					let last = current
						.context
						.events()
						.rev()
						.find_map(|event| match event {
							ContextEvent::Tool { call, result, .. } => {
								Some((call.name.clone(), result.clone()))
							}
							_ => None,
						});
					let state: String = format!("{:?}", current.state).chars().take(600).collect();
					panic!(
						"{name} did not finish while advancing the Run: {:?} {last:?} {state} error={:?}",
						current.phase(),
						current.causes
					)
				}
			}
		}
	};
	let root: Uuid = serde_json::from_value(thread["task"]["id"].clone()).unwrap();
	let conductor = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|run| run.task_id == root)
	.expect("the Configure Tenant route admits a Conductor");
	let member = advance_call(conductor.id, "goal_propose")
		.await
		.recovery
		.team_tasks
		.first()
		.copied()
		.expect("the Conductor hands the Goal to the Configurator");
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|run| run.task_id == member)
	.expect("the handed-off Configurator Run");
	assert_eq!(run.agent_id, ID);
	let (status, review) = t
		.alice(
			"GET",
			&format!("/catalog/review?node={}&root={ID}@{VERSION}", t.node),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{review}");
	let patch = review["items"]
		.as_array()
		.unwrap()
		.iter()
		.find(|item| item["reference"]["id"] == "aidash.apply_patch")
		.unwrap();
	assert_eq!(patch["status"], "approvable", "{patch}");

	let calls = [
		("tenant_overview", json!({}), "/nodes/0/name", json!(t.node)),
		(
			"scratch_space_configure",
			json!({}),
			"/id",
			thread["scratch_space_id"].clone(),
		),
		(
			"catalog_review_approve",
			json!({"entry":{"id":ID,"version":VERSION},"node":t.node,"scope":"node"}),
			"/hidden",
			json!(0),
		),
		(
			"apply_patch",
			json!({"idempotency_key":Uuid::new_v4(),"patch":"*** Begin Patch\n*** Add File: verified.txt\n+verified\n*** End Patch"}),
			// Catalog Approval cannot expose a Runner-only tool on a Deployment
			// without a Runner. The batch advances after the refusal.
			"/error/message",
			json!("This Run has no tool named apply_patch."),
		),
		(
			"aidash_api_catalog",
			json!({"query":"POST registrations/{id}/approve"}),
			"/operations/0/path",
			json!("/api/tenants/{tenant}/registrations/{id}/approve"),
		),
		(
			"tenant_instructions_set",
			json!({"text":"Prepare drafts only.","expected_revision":0}),
			"/revision",
			json!(1),
		),
	];
	let tool_calls: Vec<_> = calls
		.iter()
		.map(|(name, arguments, _, _)| json!({"id":name,"name":name,"arguments":arguments}))
		.collect();
	// The member already holds its team notice as an input; the batch includes
	// it, or the harness would judge the batch stale and infer again (#1384).
	let notice =
		test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
			.await
			.unwrap()
			.last()
			.map_or(0, |input| input.seq);
	// `epoch` numbers the model response the calls stand for. It is part of the
	// idempotency key of each call.
	let stage = async |epoch: i64,
	                   tool_calls: Vec<Value>,
	                   exposure: &aidash_domain::exposure::ExposureState| {
		let pending = common::tool_pending(
			json!({"response":{"tool_calls":tool_calls},"response_epoch":epoch,"included_input_seq":notice}),
		);
		let exposure = serde_json::to_value(exposure).unwrap();
		let mut tx = f
			.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			tx.as_mut(),
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
			aidash_server::database::lock_order::LockMode::Update,
			true,
			|update| {
				update
					.value(Alias::new("phase"), "TOOL_CALL")
					.value(Alias::new("pending"), pending)
					.value_expr(
						Alias::new("context"),
						Expr::cust_with_values(
							"jsonb_set(context, '{exposure}', ?)",
							[Expr::value(exposure)],
						),
					)
					.value(Alias::new("observed_input_seq"), notice)
					.and_where(Expr::col(Alias::new("id")).eq(Expr::value(run.id)));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	};
	// These two Bindings are deferred: a call needs a Load from an earlier
	// response, which the next inference would apply.
	stage(
		100,
		vec![
			json!({"id":"load-catalog","name":"capability_load","arguments":{"alias":"aidash_api_catalog"}}),
			json!({"id":"load-instructions","name":"capability_load","arguments":{"alias":"tenant_instructions_set"}}),
		],
		&run.context.exposure,
	)
	.await;
	advance_call(run.id, "load-catalog").await;
	let mut exposure = advance_call(run.id, "load-instructions")
		.await
		.context
		.exposure
		.clone();
	exposure.activate();
	assert_eq!(exposure.loaded.len(), 2, "{exposure:?}");
	stage(101, tool_calls, &exposure).await;
	for (name, _, field, expected) in calls {
		let current = advance_call(run.id, name).await;
		let result = current
			.context
			.events()
			.find_map(|event| match event {
				ContextEvent::Tool { call, result, .. } if call.id == name => {
					Some(common::tool_receipt(result))
				}
				_ => None,
			})
			.unwrap_or_else(|| {
				panic!(
					"missing {name} result, state {:?}, error {:?}",
					current.state.phase(),
					current.causes
				)
			});
		if name == "catalog_review_approve" {
			assert!(
				result["approved"]["bindings"]
					.as_array()
					.is_some_and(|bindings| bindings
						.iter()
						.any(|b| b["entry_id"] == "aidash.apply_patch" && b["enabled"] == true)),
				"{result}"
			);
		}
		assert_eq!(result.pointer(field), Some(&expected), "{name}: {result}");
	}
	let (status, saved) =
		t.d.as_person(
			&t.alice,
			"GET",
			&format!("/api/tenants/{}/instructions", t.tenant),
			Some(&t.alice_context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{saved}");
	assert_eq!(saved["text"], "Prepare drafts only.");
	t.finish().await;
}

/// Exercise the worker boundary after admission, using its persisted grant
/// and browser mapping. The test does not require inference or a provider key.
#[rstest::rstest]
#[tokio::test]
async fn configurator_typed_tools_act_through_the_root_mapping(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	use aidash_server::tool::builtins;
	let mut t = Team::new(runtime).await;
	super::super::personal_credentials::configure(&mut t.d.federation).await;
	t.d.app = common::application(t.d.federation.clone()).await;
	let (status, refused) =
		t.d.as_person(
			&t.bob,
			"POST",
			&format!("/api/tenants/{}/configurator/threads", t.tenant),
			Some(&t.bob_context),
			json!({"request":"Configure this Tenant"}),
		)
		.await;
	assert!((400..500).contains(&status), "{refused}");
	assert!(
		refused
			.to_string()
			.contains("tenant_configurator_administrator_required"),
		"{refused}"
	);
	let context = configurator_context(&t, &t.alice, &t.alice_context).await;
	let thread = context.run.thread_id;
	let tools = builtins();
	let requested =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tools["setting_request"]
					.invoke(
						outside,
						&context,
						json!({"kind":"text","fields":[{"name":"client_id","label":"OAuth client ID"}]}),
						"oauth-client-id",
					)
					.await
			},
		))
		.await
		.unwrap();
	let client_request: Uuid =
		serde_json::from_value(requested["human_request_id"].clone()).unwrap();
	let (status, answered) =
		t.d.as_person(
			&t.alice,
			"POST",
			&format!("/api/setting-requests/{client_request}/answer"),
			Some(&t.alice_context),
			json!({"action":"accept","value":{"client_id":"person-provided"}}),
		)
		.await;
	assert_eq!(status, 200, "{answered}");
	let path = format!("/api/tenants/{}/oauth-clients", t.tenant);
	let mut body = json!({"issuer":"https://api.x.com","client_id":"invented"});
	assert!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| tools["aidash_api"]
				.invoke(
					outside,
					&context,
					json!({"method":"PUT","path":path,"body":body}),
					"invented-id"
				)
				.await
		))
		.await
		.is_err()
	);
	body.as_object_mut().unwrap().remove("client_id");
	body["client_id_request"] = json!(client_request);
	body["provider"] = json!({"authorization_endpoint":"https://twitter.com/i/oauth2/authorize","token_endpoint":"https://api.x.com/2/oauth2/token","resource":"https://api.x.com/2","scopes":["tweet.read","offline.access"]});
	let mut invented_secret = body.clone();
	invented_secret["client_secret"] = json!("model-supplied-value");
	let refused =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tools["aidash_api"]
					.invoke(
						outside,
						&context,
						json!({"method":"PUT","path":path,"body":invented_secret}),
						"invented-secret",
					)
					.await
			},
		))
		.await
		.unwrap_err();
	assert!(
		refusal_words(&refused).contains("secret form"),
		"{refused:?}"
	);
	let registered =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tools["aidash_api"]
					.invoke(
						outside,
						&context,
						json!({"method":"PUT","path":path,"body":body}),
						"register-client",
					)
					.await
			},
		))
		.await
		.unwrap();
	assert_eq!(registered["client_id"], "person-provided");
	assert_eq!(registered["has_secret"], false);
	let requested = aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(|_| {}, async |outside| tools["setting_request"]
		.invoke(outside,
			&context,
			json!({"kind":"secret","label":"X client secret","name":"x-client","hosts":["api.x.com"],"oauth_client":registered["id"]}),
			"oauth-client-secret",
		).await)).await
		.unwrap();
	let request: Uuid = serde_json::from_value(requested["human_request_id"].clone()).unwrap();
	let (status, saved) =
		t.d.as_person(
			&t.alice,
			"POST",
			&format!("/api/setting-requests/{request}/answer"),
			Some(&t.alice_context),
			json!({"action":"accept","value":"person-provided-secret"}),
		)
		.await;
	assert_eq!(status, 200, "{saved}");
	assert_eq!(
		saved["response"],
		json!({"outcome":"saved","name":"x-client"})
	);
	assert!(!saved.to_string().contains("person-provided-secret"));
	let (status, client) =
		t.d.as_person(
			&t.alice,
			"GET",
			&format!("{path}/{}", registered["id"].as_str().unwrap()),
			Some(&t.alice_context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{client}");
	assert_eq!(client["has_secret"], true);
	let updated =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tools["tenant_instructions_set"]
					.invoke(
						outside,
						&context,
						json!({"text":"Prepare drafts only.","expected_revision":0}),
						"instructions",
					)
					.await
			},
		))
		.await
		.unwrap();
	assert_eq!(updated["revision"], 1, "Instructions response: {updated}");
	assert!(
		updated["updated_by"]
			.as_str()
			.unwrap()
			.contains(&thread.to_string())
	);
	let protection =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tools["data_protection_set"]
					.invoke(
						outside,
						&context,
						json!({"level":"no_training","forbid_keyless_endpoints":true}),
						"protection",
					)
					.await
			},
		))
		.await
		.unwrap();
	assert_eq!(
		protection["policy"]["forbid_keyless_endpoints"], true,
		"{protection}"
	);
	let lowered =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tools["data_protection_set"]
					.invoke(
						outside,
						&context,
						json!({"level":"no_restriction","allow_plan_connections":true}),
						"lower",
					)
					.await
			},
		))
		.await
		.unwrap();
	assert_eq!(
		lowered["policy"],
		json!({"level":"no_restriction","forbid_keyless_endpoints":true,"forbid_plan_connections":false})
	);
	assert_eq!(lowered["previous"], protection["policy"]);
	assert_eq!(lowered["impact"]["effective"], lowered["policy"]);
	assert_eq!(lowered["revision"], 2);
	let (stale, _) =
		t.d.as_person(
			&t.alice,
			"PUT",
			&format!("/api/tenants/{}/data-protection", t.tenant),
			Some(&t.alice_context),
			json!({"level":"no_training","expected_revision":1}),
		)
		.await;
	assert_eq!(stale, 409);
	let (status, read) =
		t.d.as_person(
			&t.alice,
			"GET",
			&format!("/api/tenants/{}/instructions", t.tenant),
			Some(&t.alice_context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{read}");
	assert_eq!(read["text"], "Prepare drafts only.");
	for path in [
		format!("/api/tenants/{}/purge", t.tenant),
		format!("/api/tenants/{}/nodes/{}/purge", t.tenant, t.node),
		"/api/dashboard/registrations".into(),
	] {
		assert!(
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| tools["aidash_api"]
					.invoke(
						outside,
						&context,
						json!({"method":"POST","path":path}),
						"refused"
					)
					.await
			))
			.await
			.is_err()
		);
	}
	for mode in ["manual", "bypass"] {
		let (status, changed) =
			t.d.as_person(
				&t.alice,
				"PUT",
				&format!("/api/threads/{thread}/approval-mode"),
				Some(&t.alice_context),
				json!({"mode":mode}),
			)
			.await;
		assert_eq!(status, 200, "switch to {mode}: {changed}");
		assert_eq!(changed["mode"], mode);
	}
	let catalog =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tools["aidash_api_catalog"]
					.invoke(
						outside,
						&context,
						json!({"query":"POST registrations/{id}/approve"}),
						"registration-schema",
					)
					.await
			},
		))
		.await
		.unwrap();
	let operations = catalog["operations"].as_array().unwrap();
	assert_eq!(operations.len(), 1, "{catalog}");
	assert_eq!(
		operations[0]["path"],
		"/api/tenants/{tenant}/registrations/{id}/approve"
	);
	assert_eq!(
		operations[0]["request"]["properties"]["subject"]["type"],
		"string"
	);
	t.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn configurator_limits_and_refusals_agree_for_a_restricted_tenant(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let mut t = Team::new(runtime).await;
	t.d.federation
		.config
		.scratch_policy
		.ceilings
		.all_hosts_allowed = true;
	t.d.federation
		.config
		.scratch_policy
		.tenant_hosts
		.insert(t.tenant.clone(), vec!["pypi.org".into()]);
	t.d.app = common::application(t.d.federation.clone()).await;
	let context = configurator_context(&t, &t.alice, &t.alice_context).await;
	let tools = aidash_server::tool::builtins();
	let configure = &tools["scratch_space_configure"];
	let space =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| configure.invoke(outside, &context, json!({}), "read").await,
		))
		.await
		.unwrap();
	let id = &space["id"];
	let forbidden_hosts = json!({"kind":"hosts","hosts":["outside.example.test"]});
	let settings_path = format!("/api/scratch-spaces/{}/settings", id.as_str().unwrap());
	let mut rejected_settings = space["settings"].clone();
	rejected_settings["allowed_hosts"] = forbidden_hosts.clone();
	let (status, refusal) =
		t.d.as_person(
			&t.alice,
			"PUT",
			&settings_path,
			Some(&t.alice_context),
			json!({"revision":space["revision"],"settings":rejected_settings}),
		)
		.await;
	assert_eq!(status, 400, "{refusal}");
	assert_eq!(refusal["code"], "scratch_settings_invalid", "{refusal}");
	let message = refusal["error"].as_str().unwrap();
	assert!(message.contains("outside.example.test"), "{message}");
	assert!(message.contains("Deployment Administrator"), "{message}");
	assert_eq!(refusal["details"]["all_hosts_allowed"], false);
	assert_eq!(
		refusal["details"]["violations"],
		json!([{"kind":"outside_tenant_hosts","hosts":["outside.example.test"]}])
	);
	let error =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				configure
					.invoke(
						outside,
						&context,
						json!({"allowed_hosts":forbidden_hosts}),
						"disallowed-host",
					)
					.await
			},
		))
		.await
		.unwrap_err();
	let error = refusal_words(&error);
	let payload = error
		.strip_prefix(&format!("400 Bad Request {settings_path}: "))
		.unwrap();
	assert_eq!(serde_json::from_str::<Value>(payload).unwrap(), refusal);
	assert_eq!(
		space["limits"]["tenant_hosts"],
		json!({"kind":"hosts","hosts":["pypi.org"]})
	);
	assert_eq!(
		space["limits"]["ceilings"]["all_hosts_allowed"],
		refusal["details"]["all_hosts_allowed"]
	);
	let all_hosts_error =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				configure
					.invoke(
						outside,
						&context,
						json!({"allowed_hosts":{"kind":"all"}}),
						"disallowed-all",
					)
					.await
			},
		))
		.await
		.unwrap_err();
	let all_hosts_error = refusal_words(&all_hosts_error);
	let all_hosts_refusal: Value = serde_json::from_str(
		all_hosts_error
			.strip_prefix(&format!("400 Bad Request {settings_path}: "))
			.unwrap(),
	)
	.unwrap();
	assert_eq!(
		all_hosts_refusal["details"]["all_hosts_allowed"],
		space["limits"]["ceilings"]["all_hosts_allowed"]
	);
	assert_eq!(
		all_hosts_refusal["details"]["violations"],
		json!([{
			"kind":"all_hosts_not_allowed",
			"deployment_all_hosts_allowed":true,
			"tenant_policy_allows_all_hosts":false
		}])
	);
	t.finish().await;
}

/// The Configurator adds a webhook, but no answer it reads holds the signing
/// secret. The webhook refuses requests until a person issues one (#1675).
async fn webhook_secret_stays_with_the_person(
	t: &Team,
	context: &aidash_server::tool::ToolContext,
	duty: &str,
) {
	let tools = aidash_server::tool::builtins();
	let api = async |method: &str, path: String, body: Value| {
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tools["aidash_api"]
					.invoke(
						outside,
						context,
						json!({"method": method, "path": path.clone(), "body": body.clone()}),
						&format!("{method} {path}"),
					)
					.await
			},
		))
		.await
	};
	let send = async |url: &str, secret: &str| {
		use hmac::{Hmac, Mac};
		let body = br#"{"result":"failed"}"#;
		let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
		mac.update(body);
		let tag: String = mac
			.finalize()
			.into_bytes()
			.iter()
			.map(|byte| format!("{byte:02x}"))
			.collect();
		let path = &url[url.find("/hooks/duties/").expect("a webhook URL")..];
		t.d.app
			.api_http
			.request("POST".parse().unwrap(), path)
			.header("X-Hub-Signature-256", format!("sha256={tag}"))
			.body(bytes::Bytes::from_static(body))
			.send()
			.await
			.unwrap()
			.status_code()
	};
	let triggers = format!("/api/duties/{duty}/triggers");
	let webhook = async || {
		let (status, listed) =
			t.d.as_person(
				&t.alice,
				"GET",
				&triggers,
				Some(&t.alice_context),
				Value::Null,
			)
			.await;
		assert_eq!(status, 200, "{listed}");
		listed
			.as_array()
			.unwrap()
			.iter()
			.find(|row| row["kind"] == "webhook")
			.cloned()
			.expect("the webhook is listed")
	};

	let created = api("POST", triggers.clone(), json!({"kind": "webhook"}))
		.await
		.unwrap();
	assert_eq!(created["secret"], Value::Null);
	assert_eq!(created["secret_issued"], false);
	let url = created["url"].as_str().unwrap();
	assert_eq!(webhook().await["secret_issued"], false);
	assert_eq!(send(url, "").await, 404);

	let replace = format!(
		"{triggers}/{}/replace-secret",
		created["id"].as_str().unwrap()
	);
	assert!(
		api("POST", replace.clone(), Value::Null).await.is_err(),
		"the Configurator cannot issue the secret"
	);
	assert_eq!(webhook().await["secret_issued"], false);

	let (status, issued) =
		t.d.as_person(
			&t.alice,
			"POST",
			&replace,
			Some(&t.alice_context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{issued}");
	let listed = webhook().await;
	assert_eq!(listed["secret_issued"], true);
	assert_eq!(listed["secret"], Value::Null);
	assert_eq!(send(url, issued["secret"].as_str().unwrap()).await, 200);
}

#[rstest::rstest]
#[tokio::test]
async fn configurator_configures_and_reuses_a_tenant_scratch_space(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let mut t = Team::new(runtime).await;
	common::configure_webhook_store(&mut t.d.federation).await;
	t.d.app = common::application(t.d.federation.clone()).await;
	let context = configurator_context(&t, &t.alice, &t.alice_context).await;
	let tools = aidash_server::tool::builtins();
	let configure = &tools["scratch_space_configure"];
	let space =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| configure.invoke(outside, &context, json!({}), "read").await,
		))
		.await
		.unwrap();
	let id = &space["id"];
	assert!(id.is_string());
	let limits_path = format!(
		"/api/scratch-spaces/limits?node={}",
		space["node"].as_str().unwrap()
	);
	let (status, limits) =
		t.d.as_person(
			&t.alice,
			"GET",
			&limits_path,
			Some(&t.alice_context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{limits}");
	assert_eq!(space["limits"], limits);
	assert_eq!(limits["ceilings"]["all_hosts_allowed"], true);
	assert_eq!(limits["tenant_hosts"], json!({"kind":"all"}));
	assert_eq!(
		space["settings"]["allowed_hosts"],
		serde_json::to_value(aidash_domain::scratch::ScratchSettings::default().allowed_hosts)
			.unwrap()
	);
	for hosts in [
		json!({"kind":"hosts","hosts":["api.x.com"]}),
		json!({"kind":"all"}),
	] {
		let updated =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					configure
						.invoke(
							outside,
							&context,
							json!({"allowed_hosts":hosts}),
							"widen-hosts",
						)
						.await
				},
			))
			.await
			.unwrap();
		assert_eq!(updated["settings"]["allowed_hosts"], hosts);
		let (status, saved) =
			t.d.as_person(
				&t.alice,
				"GET",
				&format!("/api/scratch-spaces/{}", id.as_str().unwrap()),
				Some(&t.alice_context),
				Value::Null,
			)
			.await;
		assert_eq!(status, 200, "{saved}");
		assert_eq!(saved["settings"]["allowed_hosts"], hosts);
	}
	let space =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				configure
					.invoke(outside, &context, json!({}), "read-widened")
					.await
			},
		))
		.await
		.unwrap();
	assert_eq!(space["limits"], limits);

	let hosts = json!({"kind":"hosts","hosts":[]});
	let edit = json!({"scratch_space_id":id,"expected_revision":space["revision"],"allowed_hosts":hosts,"execution_image":null,"external_services":[]});
	let updated =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				configure
					.invoke(outside, &context, edit.clone(), "edit")
					.await
			},
		))
		.await
		.unwrap();
	assert_eq!(
		updated["revision"].as_i64(),
		Some(space["revision"].as_i64().unwrap() + 1)
	);
	let mut settings = space["settings"].clone();
	settings["allowed_hosts"] = hosts;
	assert_eq!(updated["settings"], settings);
	let stale =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| configure.invoke(outside, &context, edit, "stale").await,
		))
		.await
		.unwrap_err();
	assert!(refusal_words(&stale).contains("409"), "{stale:?}");

	let service = json!({"id":"source-service","version":"1.0.0","kind":"external_service","name":{"en":"Source"},"description":{"en":"Read source data"},"config":{"base_url":"https://source.example.test/data/","methods":["GET"]}});
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			tools["registry_create"]
				.invoke(outside, &context, service, "service")
				.await
		},
	))
	.await
	.unwrap();
	let services = json!({"external_services":["source-service"]});
	assert!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| configure
				.invoke(outside, &context, services.clone(), "unapproved")
				.await
		))
		.await
		.is_err()
	);
	let address = format!("{}/{}", t.d.federation.config.deployment, t.node);
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(|_| {}, async |outside| tools["catalog_approve"].invoke(outside, &context,json!({"node":address,"entry":{"id":"source-service","version":"1.0.0"},"scope":"node","enabled":true,"expected_revision":0}),"approve-service").await)).await.unwrap();
	let active =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				configure
					.invoke(outside, &context, services, "attach")
					.await
			},
		))
		.await
		.unwrap();
	assert_eq!(
		active["external_service_status"][0]["usable"], true,
		"{active}"
	);
	assert_eq!(
		active["settings"]["allowed_hosts"],
		settings["allowed_hosts"]
	);
	let image = format!("images.example.test/tool@sha256:{}", "a".repeat(64));
	let refused =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				configure
					.invoke(outside, &context, json!({"execution_image":image}), "image")
					.await
			},
		))
		.await
		.unwrap_err();
	assert!(refusal_words(&refused).contains("403"), "{refused:?}");

	let api = &tools["aidash_api"];
	let thread = aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(|_| {}, async |outside| api.invoke(outside, &context, json!({"method":"POST","path":"/api/threads","body":{"title":"Prepared workspace","request":"Use the prepared workspace","scratch_space_id":id,"node":address,"target_kind":"node","target":{"id":address,"version":"1"}}}),"thread").await)).await.unwrap();
	assert_eq!(thread["node"], t.node);
	assert_eq!(&thread["scratch_space_id"], id);
	for (kind, name, config) in [
		(
			"model",
			"reporter-model",
			json!({"provider":"openai_compatible","model_id":"fixture","endpoint":"http://127.0.0.1:1/v1","context_window":128000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}),
		),
		(
			"agent",
			"reporter",
			json!({"model":{"id":"reporter-model","version":"1.0.0"},"instructions":"Report","bindings":[]}),
		),
	] {
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(|_| {}, async |outside| tools["registry_create"].invoke(outside, &context,json!({"id":name,"kind":kind,"version":"1.0.0","name":{"en":name},"description":{"en":"Duty fixture"},"config":config}),name).await)).await.unwrap();
	}
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			tools["catalog_review_approve"]
				.invoke(
					outside,
					&context,
					json!({"node":address,"entry":{"id":"reporter","version":"1.0.0"}}),
					"approval",
				)
				.await
		},
	))
	.await
	.unwrap();
	let duty = aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(|_| {}, async |outside| api.invoke(outside, &context, json!({"method":"POST","path":format!("/api/threads/{}/duties",thread["id"].as_str().unwrap()),"body":{"title":"Report","mission":"Use the prepared workspace","agent":{"id":"reporter","version":"1.0.0"},"trigger":{"kind":"interval","every_seconds":3600}}}),"duty").await)).await.unwrap();
	let duty_id = duty["id"].as_str().unwrap();
	let topic_trigger =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				api.invoke(
					outside,
					&context,
					json!({
						"method": "POST",
						"path": format!("/api/duties/{duty_id}/triggers"),
						"body": {
							"kind": "topic",
							"node": t.node,
							"topic": "deployments",
							"while_busy": "latest_per_key"
						}
					}),
					"topic-trigger",
				)
				.await
			},
		))
		.await
		.unwrap();
	let trig_id = topic_trigger["id"].clone();
	assert_eq!(topic_trigger["kind"], "topic");
	assert_eq!(topic_trigger["node"], t.node);
	assert_eq!(topic_trigger["topic"], "deployments");
	assert_eq!(topic_trigger["while_busy"], "latest_per_key");
	let (trig_status, listed_triggers) =
		t.d.as_person(
			&t.alice,
			"GET",
			&format!("/api/duties/{duty_id}/triggers"),
			Some(&t.alice_context),
			Value::Null,
		)
		.await;
	assert_eq!(trig_status, 200);
	let found = listed_triggers
		.as_array()
		.unwrap()
		.iter()
		.find(|row| row["id"] == trig_id)
		.expect("created topic trigger must be listed via product API");
	assert_eq!(found["kind"], "topic");
	assert_eq!(found["node"], t.node);
	assert_eq!(found["topic"], "deployments");
	assert_eq!(found["while_busy"], "latest_per_key");
	webhook_secret_stays_with_the_person(&t, &context, duty_id).await;
	let duty_thread =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				api.invoke(
					outside,
					&context,
					json!({"method":"GET","path":format!("/api/threads/{}", duty["thread_id"].as_str().unwrap())}),
					"duty-thread",
				)
				.await
			},
		))
		.await
		.unwrap();
	assert_eq!(&duty_thread["thread"]["scratch_space_id"], id);

	let (other_tenant, other_context) = t.d.tenant_of(&t.alice, "Other workspace").await;
	let (status, other) =
		t.d.as_person(
			&t.alice,
			"POST",
			"/api/threads",
			Some(&other_context),
			json!({"title":"Other","request":"Prepare the other workspace","target_kind":"node","target":{"id":common::default_node(&t.d.federation.store, &other_tenant).await.node,"version":"1"}}),
		)
		.await;
	assert_eq!(status, 200, "{other}");
	let refused =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				configure
		.invoke(outside,
			&context,
			json!({"scratch_space_id":other["scratch_space_id"],"allowed_hosts":settings["allowed_hosts"]}),
			"other",
		).await
			},
		))
		.await
		.unwrap_err();
	let refused = refusal_words(&refused);
	assert!(
		refused.contains("404") || refused.contains("403"),
		"{refused}"
	);
	t.finish().await;
}

#[rstest::rstest]
#[case::default_members(false)]
#[case::no_groups(true)]
#[tokio::test]
async fn configurator_approval_covers_agent_and_tool(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
	#[case] empty_groups: bool,
) {
	let t = Team::new(runtime).await;
	let context = configurator_context(&t, &t.alice, &t.alice_context).await;
	let tools = aidash_server::tool::builtins();
	let node = t.d.federation.config.deployment.as_str();
	let entry = |kind: &str, id: &str, config: Value| json!({"id":id,"version":"1.0.0","kind":kind,"name":{"en":id},"description":{"en":"Team test definition"},"config":config});
	let tool = entry(
		"tool",
		"review-tool",
		json!({"registry_deployment":node,"provider":"integration.http@1","operation":"invoke","default_alias":"review_tool","tier":"integration","transport":{"transport":"http","endpoint":"https://tools.example.com/lookup","replay":"read_only"}}),
	);
	let agent = entry(
		"agent",
		"review-agent",
		json!({"instructions":"Use the review tool.","bindings":[{"kind":"tool","target":{"registry_deployment":node,"id":"review-tool","version":"1.0.0"},"alias":"review_tool"}]}),
	);
	for definition in [tool, agent] {
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tools["registry_create"]
					.invoke(outside, &context, definition, "register")
					.await
			},
		))
		.await
		.unwrap();
	}
	let mut input = json!({"node":t.node,"entry":{"id":"review-agent","version":"1.0.0"}});
	if empty_groups {
		input["root_groups"] = json!([]);
	}
	let member = configurator_context(&t, &t.bob, &t.bob_context).await;
	let refused =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tools["catalog_review_approve"]
					.invoke(outside, &member, input.clone(), "refused")
					.await
			},
		))
		.await
		.unwrap_err();
	assert!(refused.to_string().contains("forbidden"), "{refused}");

	let approved =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tools["catalog_review_approve"]
					.invoke(outside, &context, input.clone(), "approve")
					.await
			},
		))
		.await
		.unwrap();
	assert_eq!(approved["ready"], true, "{approved}");
	assert_eq!(approved["blocked"], json!([]));
	assert_eq!(
		approved["approved"]["bindings"].as_array().unwrap().len(),
		2,
		"{approved}"
	);
	let (status, review) = t
		.alice(
			"GET",
			&format!("/catalog/review?node={}&entry=review-agent@1.0.0", t.node),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{review}");
	for id in ["review-agent", "review-tool"] {
		let item = review["items"]
			.as_array()
			.unwrap()
			.iter()
			.find(|v| v["reference"]["id"] == id)
			.unwrap();
		assert_eq!(item["status"], "approved", "{item}");
		assert_eq!(item["scope"], "deployment", "{item}");
	}
	let repeat =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tools["catalog_review_approve"]
					.invoke(outside, &context, input, "again")
					.await
			},
		))
		.await
		.unwrap();
	assert_eq!(repeat["approved"]["bindings"], json!([]));
	assert_eq!(repeat["ready"], true, "{repeat}");
	for result in [&approved, &repeat] {
		if empty_groups {
			let notice = result["root_group_notice"].as_str().unwrap();
			assert!(notice.contains("no groups"), "{notice}");
			assert!(notice.contains("existing"), "{notice}");
		} else {
			assert!(result.get("root_group_notice").is_none(), "{result}");
		}
	}

	let (status, policy) = t.alice("GET", "", Value::Null).await;
	assert_eq!(status, 200, "{policy}");
	let address =
		t.d.federation
			.config
			.deployment
			.node(aidash_domain::nodes::NodeName::parse(&t.node).unwrap());
	let subject = aidash_domain::qualified_agent(&address, "review-agent", "1.0.0");
	let expected = if empty_groups {
		json!([])
	} else {
		json!(["members"])
	};
	assert_eq!(policy["bundle"]["subjects"][&subject]["groups"], expected);
	t.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn configurator_reports_data_protection_floor(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	use futures_util::FutureExt;
	let t = Team::new(
		runtime
			.map(|mut r| {
				r.federation.store.data_protection_floor.level =
					aidash_domain::data_protection::Level::NoTraining;
				r
			})
			.boxed()
			.shared(),
	)
	.await;
	let context = configurator_context(&t, &t.alice, &t.alice_context).await;
	let error =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				aidash_server::tool::builtins()["data_protection_set"]
					.invoke(
						outside,
						&context,
						json!({"level":"no_restriction"}),
						"lower",
					)
					.await
			},
		))
		.await
		.unwrap_err();
	assert_eq!(refusal_words(&error), "NoRestriction NoTraining");
	let (status, saved) =
		t.d.as_person(
			&t.alice,
			"GET",
			&format!("/api/tenants/{}/data-protection", t.tenant),
			Some(&t.alice_context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200);
	assert_eq!(saved["policy"]["level"], "no_training");
	assert_eq!(saved["revision"], 0);
	t.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn tenant_admin_cannot_issue_credentials_for_builtin_agent_subjects(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let t = Team::new(runtime).await;
	for id in aidash_domain::registry::bindings::builtin_agents::IDS
		.into_iter()
		.chain(std::iter::once(
			aidash_domain::registry::bindings::builtin_agents::SCRIPT_RUNNER_ID,
		)) {
		let subject = format!("aidash://{}/agents/{id}@1.0.0", t.node);
		let (status, body) = t
			.alice("POST", "/credentials", json!({"subject": subject}))
			.await;
		assert!(
			status == 400 || status == 403,
			"built-in agent subject {subject} must not be issuable: {status} {body}"
		);
	}
	t.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn tenant_configurator_thread_pins_role_prompt_when_enabled(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	use aidash_domain::role_prompts::{Pinned, Position, Requester};

	use aidash_server::federation::Federation;
	use reinhardt::Injectable;

	let t = Team::new(runtime).await;
	t.d.federation.store.set_role_prompts(true);
	let f = Federation::inject(&t.d.app.context).await.unwrap();
	let tenant = aidash_domain::tenancy::TenantName::new(&t.tenant).unwrap();
	let entry: aidash_server::registry::Entry = serde_json::from_value(json!({
		"id":"role-prompt-test-model","version":"1.0.0","kind":"model",
		"name":{"en":"Role prompt model"},"description":{"en":"Role prompt fixture"},
		// #1275: the Configurator's tools no longer fit a 128k window. Its Task
		// takes this model when the Thread opens (#1384).
		"config":{"provider":"openai_compatible","model_id":"fixture","endpoint":"https://model.example/v1",
			"context_window":262144,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}
	}))
	.unwrap();
	let model = json!({"id":entry.id,"version":entry.version});
	crate::common::register_entry(&f.registry, &tenant, entry.clone()).await;
	let (status, approval) = t
		.alice(
			"POST",
			"/catalog",
			json!({
				"node":t.node,"entry":model,"scope":"deployment","enabled":true,"expected_revision":0
			}),
		)
		.await;
	assert_eq!(status, 200, "{approval}");
	let path = format!("/api/tenants/{}/configurator/threads", t.tenant);
	let (status, opened) =
		t.d.as_person(
			&t.alice,
			"POST",
			&path,
			Some(&t.alice_context),
			json!({"request": "Check tenant settings", "task_model": {"model": model}}),
		)
		.await;
	assert_eq!(status, 200, "{opened}");
	let (status, second) =
		t.d.as_person(
			&t.alice,
			"POST",
			&path,
			Some(&t.alice_context),
			json!({"request": "List the enabled providers", "task_model": {"model": model}}),
		)
		.await;
	assert_eq!(status, 200, "{second}");
	assert_ne!(opened["id"], second["id"]);
	assert_ne!(opened["task"]["id"], second["task"]["id"]);
	let (status, created) =
		t.d.as_person(
			&t.bob,
			"POST",
			"/api/tenants",
			None,
			json!({"label":"Other team"}),
		)
		.await;
	assert_eq!(status, 201, "{created}");
	let other = created["name"].as_str().unwrap();
	let context = t.d.context(&t.bob, other).await;
	let node = t.d.nodes_of(&t.bob, &context, other).await[0]["name"].clone();
	let other_tenant = aidash_domain::tenancy::TenantName::new(other).unwrap();
	crate::common::register_entry(&f.registry, &other_tenant, entry).await;
	let (status, approval) =
		t.d.as_person(
			&t.bob,
			"POST",
			&format!("/api/authorization/{other}/catalog"),
			Some(&context),
			json!({"node":node,"entry":model,"scope":"deployment","enabled":true,"expected_revision":0}),
		)
		.await;
	assert_eq!(status, 200, "{approval}");
	let (status, independent) =
		t.d.as_person(
			&t.bob,
			"POST",
			&format!("/api/tenants/{other}/configurator/threads"),
			Some(&context),
			json!({"request":"Check tenant settings","task_model":{"model":model}}),
		)
		.await;
	assert_eq!(status, 200, "{independent}");
	assert_ne!(opened["id"], independent["id"]);
	assert_ne!(opened["task"]["id"], independent["task"]["id"]);
	// `ThreadOpened` flattens the Thread, so its id is at the top level.
	let thread_id: Uuid = serde_json::from_value(opened["id"].clone()).unwrap();
	let scope = aidash_application::tenancy::TenancyScope::tenant(&t.tenant).unwrap();
	// The configurator Thread is conducted: its first Run is the Conductor's,
	// which pins the conducted requester. The Configurator's own Run is created
	// on handoff and pins `Position::TenantConfigurator`; `role_prompts` covers
	// that position directly.
	let run = aidash_server::database::test_root(async |outside| {
		t.d.federation.store.runs(outside, &scope).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|run| run.thread_id == thread_id && run.agent_id == aidash_domain::tool::conductor::ID)
	.expect("configurator conductor run");
	assert_eq!(
		run.context.role_prompt,
		Some(Pinned::new(
			Requester::PersonThroughConductor,
			Position::Conductor
		))
	);
	t.finish().await;
}

/// Run the Configurator routes with a separate worker login and reload the
/// settings through the server connection (#2285).
#[rstest::rstest]
#[tokio::test]
async fn configurator_executes_tenant_settings_and_overview_under_aidash_worker(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	use aidash_server::{
		federation::{Federation, Home},
		registry::{Entry, Registry},
		store::Store,
		tool::{ToolContext, builtins},
	};
	use reinhardt::Injectable;

	let t = Box::pin(Team::new(runtime)).await;
	let server_f = Federation::inject(&t.d.app.context).await.unwrap();
	let tenant_name = aidash_domain::tenancy::TenantName::new(&t.tenant).unwrap();
	let model_entry: Entry = serde_json::from_value(json!({
		"id":"worker-config-model","version":"1.0.0","kind":"model",
		"name":{"en":"Worker config model"},"description":{"en":"Fixture model"},
		"config":{"provider":"openai_compatible","model_id":"fixture","endpoint":"http://127.0.0.1:1/v1",
			"context_window":262144,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}
	}))
	.unwrap();
	crate::common::register_entry(&server_f.registry, &tenant_name, model_entry).await;

	let seeded = Box::pin(configurator_context(&t, &t.alice, &t.alice_context)).await;
	let worker_url = common::with_login(&t.d.url, "aidash_worker");
	let worker_pool = aidash_server::database::runtime::connect(&worker_url, 10)
		.await
		.unwrap()
		.into_postgres()
		.unwrap();
	assert_eq!(
		sqlx::query_scalar::<_, String>("SELECT current_user::text")
			.fetch_one(&worker_pool)
			.await
			.unwrap(),
		"aidash_worker"
	);
	let mut worker_store = Store::from_pool(worker_pool, server_f.config.deployment.clone())
		.await
		.unwrap()
		.with_dashboard_policy(server_f.config.dashboard_policy())
		.with_cache_salt(server_f.store.cache_salt.clone())
		.with_data_protection_floor(server_f.store.data_protection_floor)
		.with_offering(server_f.store.offering);
	worker_store.capabilities = server_f.store.capabilities.clone();
	worker_store.keyless = server_f.store.keyless.clone();
	worker_store.schedule_tier = server_f.config.tier_limits.clone();
	let worker_registry =
		Registry::new(worker_store.pool.clone(), &worker_store.deployment).unwrap();
	let mut worker_raw = server_f.clone();
	worker_raw.config.database_url = worker_url;
	worker_raw.store = worker_store;
	worker_raw.registry = worker_registry;
	super::super::personal_credentials::configure(&mut worker_raw).await;
	let oauth = Arc::new(aidash_integrations::oauth::McpOAuth::for_test().unwrap());
	aidash_server::bootstrap::configure_oauth_connections(
		&mut worker_raw.store,
		Some((oauth.clone(), oauth)),
		&serde_json::from_value(json!({})).unwrap(),
		aidash_server::bootstrap::ProcessRole::Worker,
	)
	.unwrap();
	let worker_app = common::application(worker_raw).await;
	let worker_f = Federation::inject(&worker_app.context).await.unwrap();
	let context = ToolContext {
		home: Home::new(worker_f.clone(), seeded.run.clone()),
		store: worker_f.store.clone(),
		run: seeded.run,
		scope: seeded.scope,
	};

	let tools = builtins();
	let invoke = |tool: &'static str, args: Value, key: &'static str| {
		let context = &context;
		let tools = &tools;
		Box::pin(async move {
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| tools[tool].invoke(outside, context, args, key).await,
			))
			.await
		})
	};

	let overview = invoke("tenant_overview", json!({}), "overview-initial")
		.await
		.unwrap();
	let help = overview["configurator"]["agent_groups"].as_str().unwrap();
	for term in [
		"root_groups",
		"catalog_approve",
		"members",
		"assignable",
		"no groups",
	] {
		assert!(help.contains(term), "Missing {term} in {help}");
	}
	for section in [
		"nodes",
		"members",
		"catalog",
		"connections",
		"providers",
		"budgets",
		"approval",
	] {
		assert!(
			overview
				.get(section)
				.is_some_and(|value| value.get("error").is_none()),
			"tenant_overview.{section} failed under aidash_worker: {}",
			overview[section]
		);
	}
	assert!(
		overview["members"]
			.as_array()
			.unwrap()
			.iter()
			.any(|member| member["subject"] == "owner")
	);

	let model_ref = json!({"id":"worker-config-model","version":"1.0.0"});
	for (setting, body) in [
		(
			"conductor-model",
			json!({"task_model": {"model": model_ref}}),
		),
		("goal-judge-model", json!({"model": model_ref})),
		("time-zone", json!({"time_zone": "Asia/Tokyo"})),
		("label", json!({"label": "Worker Configured"})),
		("credential-maximum", json!({"seconds": 7200})),
	] {
		invoke(
			"aidash_api",
			json!({
				"method": "PUT",
				"path": format!("/api/tenants/{}/{setting}", t.tenant),
				"body": body,
			}),
			setting,
		)
		.await
		.unwrap_or_else(|error| panic!("{setting}: {error:?}"));
	}
	let instructions = invoke(
		"tenant_instructions_set",
		json!({"text": "Use the shared policy.", "expected_revision": 0}),
		"instructions",
	)
	.await
	.unwrap();
	assert_eq!(instructions["revision"], 1);

	let scope = aidash_application::tenancy::TenancyScope::tenant(&t.tenant).unwrap();
	let mut tx = server_f.store.pool.begin(&scope).await.unwrap();
	let saved: Value = aidash_server::database::native::query_scalar(
		"SELECT jsonb_build_array(conductor_model->'model', goal_judge_model,
			 default_time_zone, label, credential_max_seconds) FROM tenants WHERE name = $1",
	)
	.bind(&t.tenant)
	.scalar_one(&mut *tx)
	.await
	.unwrap();
	assert_eq!(
		saved,
		json!([
			model_ref,
			model_ref,
			"Asia/Tokyo",
			"Worker Configured",
			7200
		])
	);
	tx.rollback().await.unwrap();

	// A worker cannot shorten credentials owned by another Cell.
	let mut tx = server_f.store.pool.begin(&scope).await.unwrap();
	aidash_server::database::native::query(
		"INSERT INTO public.cell_node_copies (node, tenant, move_key, phase) \
			 VALUES ($1, $2, 'retired-test', 'retired')",
	)
	.bind(&t.node)
	.bind(&t.tenant)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let fenced_max = invoke(
		"aidash_api",
		json!({
			"method": "PUT",
			"path": format!("/api/tenants/{}/credential-maximum", t.tenant),
			"body": {"seconds": 3600}
		}),
		"retired-credential-maximum",
	)
	.await
	.unwrap_err();
	assert!(
		refusal_words(&fenced_max).contains("409"),
		"expected retired credential maximum refusal, got: {fenced_max}"
	);

	let mut cleanup = server_f.store.pool.begin(&scope).await.unwrap();
	aidash_server::database::native::query(
		"DELETE FROM public.cell_node_copies WHERE tenant = $1 AND node = $2",
	)
	.bind(&t.tenant)
	.bind(&t.node)
	.execute(&mut *cleanup)
	.await
	.unwrap();
	cleanup.commit().await.unwrap();

	worker_f.store.control_pool.close().await;
	worker_f.store.pool.close().await;
	drop(worker_app);
	t.finish().await;
}

/// A Cell-bound `aidash_worker` on a non-home replica Cell (active Node in
/// Cell B, authoritative Home in Cell A) must refuse Tenant-wide setting and
/// instruction writes with no local-only mutation, including while Home is
/// unavailable or during a concurrent Node move (#2285, ADR 0198).
#[rstest::rstest]
#[tokio::test]
async fn configurator_on_non_home_cell_refuses_replica_tenant_writes_and_keeps_home_authoritative(
	#[from(common::runtime)] home_runtime: common::RuntimeFuture,
	#[from(common::runtime)] replica_runtime: common::RuntimeFuture,
) {
	use aidash_server::{
		federation::{Federation, Home},
		registry::{Entry, Registry},
		store::Store,
		tool::{ToolContext, builtins},
	};
	use reinhardt::Injectable;

	let mut home_team = Box::pin(Team::new(home_runtime)).await;
	let replica_team = Box::pin(Team::new(replica_runtime)).await;
	let home_f = Federation::inject(&home_team.d.app.context).await.unwrap();
	let replica_server_f = Federation::inject(&replica_team.d.app.context)
		.await
		.unwrap();

	let tenant_name = aidash_domain::tenancy::TenantName::new(&replica_team.tenant).unwrap();
	let model_entry: Entry = serde_json::from_value(json!({
		"id":"replica-config-model","version":"1.0.0","kind":"model",
		"name":{"en":"Replica config model"},"description":{"en":"Fixture model"},
		"config":{"provider":"openai_compatible","model_id":"fixture","endpoint":"http://127.0.0.1:1/v1",
			"context_window":262144,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}
	}))
	.unwrap();
	crate::common::register_entry(&replica_server_f.registry, &tenant_name, model_entry).await;

	let seeded = Box::pin(configurator_context(
		&replica_team,
		&replica_team.alice,
		&replica_team.alice_context,
	))
	.await;
	let replica_scope =
		aidash_application::tenancy::TenancyScope::tenant(&replica_team.tenant).unwrap();

	// Mark Cell B's active Node as a non-home replica receiving home updates:
	// `aidash_node_writable` is true (active + fresh home_seen_at), yet Cell B
	// is NOT the Tenant's authoritative home Cell.
	let mut replica_admin = replica_server_f
		.store
		.pool
		.begin(&replica_scope)
		.await
		.unwrap();
	aidash_server::database::native::query(
		"INSERT INTO public.cell_node_copies (node, tenant, move_key, phase, home_seen_at, shared_revision)
		 VALUES ($1, $2, 'moved-to-cell-b', 'active', now(), gen_random_uuid())",
	)
	.bind(&replica_team.node)
	.bind(&replica_team.tenant)
	.execute(&mut *replica_admin)
	.await
	.unwrap();
	let node_writable: bool =
		aidash_server::database::native::query_scalar("SELECT public.aidash_node_writable($1, $2)")
			.bind(&replica_team.tenant)
			.bind(&replica_team.node)
			.scalar_one(&mut *replica_admin)
			.await
			.unwrap();
	assert!(
		node_writable,
		"precondition: Cell B's moved Node is active and locally writable"
	);
	let initial_replica_state: Value = aidash_server::database::native::query_scalar(
		"SELECT jsonb_build_array(conductor_model, goal_judge_model, default_time_zone, label, credential_max_seconds)
		 FROM tenants WHERE name = $1",
	)
	.bind(&replica_team.tenant)
	.scalar_one(&mut *replica_admin)
	.await
	.unwrap();
	replica_admin.commit().await.unwrap();

	let build_worker = async |base_url: &str, base_f: &Federation| {
		let worker_url = common::with_login(base_url, "aidash_worker");
		let worker_pool = aidash_server::database::runtime::connect(&worker_url, 10)
			.await
			.unwrap()
			.into_postgres()
			.unwrap();
		assert_eq!(
			sqlx::query_scalar::<_, String>("SELECT current_user::text")
				.fetch_one(&worker_pool)
				.await
				.unwrap(),
			"aidash_worker"
		);
		let mut worker_store = Store::from_pool(worker_pool, base_f.config.deployment.clone())
			.await
			.unwrap()
			.with_dashboard_policy(base_f.config.dashboard_policy())
			.with_cache_salt(base_f.store.cache_salt.clone())
			.with_data_protection_floor(base_f.store.data_protection_floor)
			.with_offering(base_f.store.offering);
		worker_store.capabilities = base_f.store.capabilities.clone();
		worker_store.keyless = base_f.store.keyless.clone();
		worker_store.schedule_tier = base_f.config.tier_limits.clone();
		let worker_registry =
			Registry::new(worker_store.pool.clone(), &worker_store.deployment).unwrap();
		let mut worker_raw = base_f.clone();
		worker_raw.config.database_url = worker_url;
		worker_raw.store = worker_store;
		worker_raw.registry = worker_registry;
		super::super::personal_credentials::configure(&mut worker_raw).await;
		let oauth = Arc::new(aidash_integrations::oauth::McpOAuth::for_test().unwrap());
		aidash_server::bootstrap::configure_oauth_connections(
			&mut worker_raw.store,
			Some((oauth.clone(), oauth)),
			&serde_json::from_value(json!({})).unwrap(),
			aidash_server::bootstrap::ProcessRole::Worker,
		)
		.unwrap();
		let worker_app = common::application(worker_raw).await;
		let worker_f = Federation::inject(&worker_app.context).await.unwrap();
		(worker_app, worker_f)
	};

	let (replica_worker_app, replica_worker_f) =
		build_worker(&replica_team.d.url, &replica_server_f).await;
	let replica_context = ToolContext {
		home: Home::new(replica_worker_f.clone(), seeded.run.clone()),
		store: replica_worker_f.store.clone(),
		run: seeded.run,
		scope: seeded.scope,
	};
	let tools = builtins();
	let invoke_replica = |tool: &'static str, args: Value, key: &str| {
		let context = &replica_context;
		let tools = &tools;
		let key = key.to_owned();
		Box::pin(async move {
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| tools[tool].invoke(outside, context, args, &key).await,
			))
			.await
		})
	};

	let model_ref = json!({"id":"replica-config-model","version":"1.0.0"});
	let assert_all_writes_refused = async |tag: &str| {
		for (setting, body) in [
			(
				"conductor-model",
				json!({"task_model": {"model": &model_ref}}),
			),
			("goal-judge-model", json!({"model": &model_ref})),
			("time-zone", json!({"time_zone": "Asia/Tokyo"})),
			("label", json!({"label": "Replica Mutated"})),
			("credential-maximum", json!({"seconds": 3600})),
		] {
			let key = format!("{tag}-{setting}");
			let err = invoke_replica(
				"aidash_api",
				json!({
					"method": "PUT",
					"path": format!("/api/tenants/{}/{setting}", replica_team.tenant),
					"body": body,
				}),
				&key,
			)
			.await
			.expect_err(&format!("{tag}/{setting} must refuse on non-home replica"));
			assert!(
				refusal_words(&err).contains("409"),
				"{tag}/{setting} expected 409 refusal, got: {err}"
			);
		}
		let key = format!("{tag}-instructions");
		let err = invoke_replica(
			"tenant_instructions_set",
			json!({"text": "Replica mutation", "expected_revision": 0}),
			&key,
		)
		.await
		.expect_err(&format!(
			"{tag}/instructions must refuse on non-home replica"
		));
		assert!(
			refusal_words(&err).contains("409"),
			"{tag}/instructions expected 409 refusal, got: {err}"
		);
	};

	// 1. Active non-home replica (Home A healthy): all five settings +
	//    instructions refuse with 409 and leave zero local-only mutations.
	assert_all_writes_refused("active-replica").await;

	// 2. Direct worker SQL guard triggers block replica mutations even outside
	//    the application service layer (ERRCODE 55000).
	let mut worker_tx = replica_worker_f
		.store
		.pool
		.begin(&replica_scope)
		.await
		.unwrap();
	let direct_tenant_err = aidash_server::database::native::query(
		"UPDATE public.tenants SET label = 'Direct Bypass' WHERE name = $1",
	)
	.bind(&replica_team.tenant)
	.execute(&mut *worker_tx)
	.await
	.unwrap_err();
	assert!(
		direct_tenant_err.has_database_code("55000"),
		"expected 55000 trigger guard on replica tenants update, got: {direct_tenant_err:?}"
	);
	worker_tx.rollback().await.unwrap();

	// 3. Unavailable Home (expired 5s lease on Cell B): still refuses with no
	//    local mutation.
	let mut stale_tx = replica_server_f
		.store
		.pool
		.begin(&replica_scope)
		.await
		.unwrap();
	aidash_server::database::native::query(
		"UPDATE public.cell_node_copies
		 SET home_seen_at = now() - interval '10 seconds'
		 WHERE tenant = $1 AND node = $2",
	)
	.bind(&replica_team.tenant)
	.bind(&replica_team.node)
	.execute(&mut *stale_tx)
	.await
	.unwrap();
	stale_tx.commit().await.unwrap();
	assert_all_writes_refused("unavailable-home").await;

	// Verify zero local-only mutation occurred on Cell B across both scenarios.
	let mut check_replica = replica_server_f
		.store
		.pool
		.begin(&replica_scope)
		.await
		.unwrap();
	let after_replica_state: Value = aidash_server::database::native::query_scalar(
		"SELECT jsonb_build_array(conductor_model, goal_judge_model, default_time_zone, label, credential_max_seconds)
		 FROM tenants WHERE name = $1",
	)
	.bind(&replica_team.tenant)
	.scalar_one(&mut *check_replica)
	.await
	.unwrap();
	assert_eq!(after_replica_state, initial_replica_state);
	let replica_instructions: Option<String> = aidash_server::database::native::query_scalar(
		"SELECT text FROM public.tenant_instructions WHERE tenant = $1",
	)
	.bind(&replica_team.tenant)
	.scalar_optional(&mut *check_replica)
	.await
	.unwrap();
	assert_eq!(replica_instructions, None);
	check_replica.rollback().await.unwrap();

	// 4. Multi-Cell / concurrent Node move on Home Cell A: a Cell-bound worker
	//    on Home A refuses Tenant writes (no misleading success), while the
	//    trusted server on Home A persists Tenant settings authoritatively and
	//    advances `cell_home_revisions` for replication.
	let home_seeded = Box::pin(configurator_context(
		&home_team,
		&home_team.alice,
		&home_team.alice_context,
	))
	.await;
	let home_scope = aidash_application::tenancy::TenancyScope::tenant(&home_team.tenant).unwrap();
	let rev_before = Uuid::new_v4();
	let mut home_move = home_f.store.pool.begin(&home_scope).await.unwrap();
	aidash_server::database::native::query(
		"INSERT INTO public.cell_directory_cells (name) VALUES ('second') ON CONFLICT DO NOTHING",
	)
	.execute(&mut *home_move)
	.await
	.unwrap();
	aidash_server::database::native::query(
		"INSERT INTO public.cell_home_revisions (tenant, revision) VALUES ($1, $2) ON CONFLICT (tenant) DO UPDATE SET revision = EXCLUDED.revision",
	)
	.bind(&home_team.tenant)
	.bind(rev_before)
	.execute(&mut *home_move)
	.await
	.unwrap();
	aidash_server::database::native::query(
		"INSERT INTO public.cell_node_copies (node, tenant, move_key, phase)
		 VALUES ($1, $2, 'concurrent-move', 'staged')",
	)
	.bind(&home_team.node)
	.bind(&home_team.tenant)
	.execute(&mut *home_move)
	.await
	.unwrap();
	let initial_home_label: Option<String> = aidash_server::database::native::query_scalar(
		"SELECT label FROM public.tenants WHERE name = $1",
	)
	.bind(&home_team.tenant)
	.scalar_one(&mut *home_move)
	.await
	.unwrap();
	home_move.commit().await.unwrap();

	let (home_worker_app, home_worker_f) = build_worker(&home_team.d.url, &home_f).await;
	let home_context = ToolContext {
		home: Home::new(home_worker_f.clone(), home_seeded.run.clone()),
		store: home_worker_f.store.clone(),
		run: home_seeded.run,
		scope: home_seeded.scope,
	};
	let move_err =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				tools["aidash_api"]
					.invoke(
						outside,
						&home_context,
						json!({
							"method": "PUT",
							"path": format!("/api/tenants/{}/label", home_team.tenant),
							"body": {"label": "During Move"},
						}),
						"move-label",
					)
					.await
			},
		))
		.await
		.expect_err("worker write during concurrent Node move must refuse");
	assert!(
		refusal_words(&move_err).contains("409"),
		"expected 409 refusal during concurrent move, got: {move_err}"
	);
	let mut check_home = home_f.store.pool.begin(&home_scope).await.unwrap();
	let after_home_label: Option<String> = aidash_server::database::native::query_scalar(
		"SELECT label FROM public.tenants WHERE name = $1",
	)
	.bind(&home_team.tenant)
	.scalar_one(&mut *check_home)
	.await
	.unwrap();
	assert_eq!(after_home_label, initial_home_label);
	check_home.rollback().await.unwrap();

	// Trusted server with Directory access (`with_directory`) on Home A still
	// persists canonical writes and publishes a fresh `cell_home_revisions`
	// revision for replica refresh.
	let mut home_server_raw = home_f.clone();
	home_server_raw.store = home_f
		.store
		.clone()
		.with_directory([("second".to_owned(), replica_team.d.url.clone())]);
	home_team.d.app = common::application(home_server_raw).await;
	let (status, updated_label) = home_team
		.d
		.as_person(
			&home_team.alice,
			"PUT",
			&format!("/api/tenants/{}/label", home_team.tenant),
			Some(&home_team.alice_context),
			json!({"label": "Canonical Home Label"}),
		)
		.await;
	assert_eq!(status, 200, "{updated_label}");
	let (saved_label, rev_after_label): (Option<String>, Uuid) = {
		let mut verify_label = home_f.store.pool.begin(&home_scope).await.unwrap();
		let label: Option<String> = aidash_server::database::native::query_scalar(
			"SELECT label FROM public.tenants WHERE name = $1",
		)
		.bind(&home_team.tenant)
		.scalar_one(&mut *verify_label)
		.await
		.unwrap();
		let rev: Uuid = aidash_server::database::native::query_scalar(
			"SELECT revision FROM public.cell_home_revisions WHERE tenant = $1",
		)
		.bind(&home_team.tenant)
		.scalar_one(&mut *verify_label)
		.await
		.unwrap();
		verify_label.commit().await.unwrap();
		(label, rev)
	};
	assert_eq!(saved_label.as_deref(), Some("Canonical Home Label"));
	assert_ne!(
		rev_after_label, rev_before,
		"label update alone must advance cell_home_revisions"
	);

	let (status, updated_instructions) = home_team
		.d
		.as_person(
			&home_team.alice,
			"PUT",
			&format!("/api/tenants/{}/instructions", home_team.tenant),
			Some(&home_team.alice_context),
			json!({"text": "Canonical home policy", "expected_revision": 0}),
		)
		.await;
	assert_eq!(status, 200, "{updated_instructions}");
	let (saved_text, rev_after_instructions): (String, Uuid) = {
		let mut verify_home = home_f.store.pool.begin(&home_scope).await.unwrap();
		let text: String = aidash_server::database::native::query_scalar(
			"SELECT text FROM public.tenant_instructions WHERE tenant = $1",
		)
		.bind(&home_team.tenant)
		.scalar_one(&mut *verify_home)
		.await
		.unwrap();
		let rev: Uuid = aidash_server::database::native::query_scalar(
			"SELECT revision FROM public.cell_home_revisions WHERE tenant = $1",
		)
		.bind(&home_team.tenant)
		.scalar_one(&mut *verify_home)
		.await
		.unwrap();
		verify_home.commit().await.unwrap();
		(text, rev)
	};
	assert_eq!(saved_text, "Canonical home policy");
	assert_ne!(rev_after_instructions, rev_after_label);

	home_worker_f.store.control_pool.close().await;
	home_worker_f.store.pool.close().await;
	drop(home_worker_app);
	replica_worker_f.store.control_pool.close().await;
	replica_worker_f.store.pool.close().await;
	drop(replica_worker_app);
	replica_team.finish().await;
	home_team.finish().await;
}

#[path = "tenant_authority/administration.rs"]
mod administration;
