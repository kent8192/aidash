//! Tenant Deletion, restore, leaving and Personal Tenant re-creation (#239,
//! ADR 0060), over HTTP and PostgreSQL.
use super::*;
use aidash_server::database::test_root;

impl Deployment {
	/// A Tenant `person` creates, and its Tenant Creator's context selector.
	pub(crate) async fn tenant_of(&self, person: &Person, label: &str) -> (String, String) {
		let (status, created) = self
			.as_person(person, "POST", "/api/tenants", None, json!({"label":label}))
			.await;
		assert_eq!(status, 201, "{created}");
		let tenant = created["name"].as_str().unwrap().to_owned();
		let context = self.context(person, &tenant).await;
		(tenant, context)
	}

	async fn delete(&self, person: &Person, context: &str, tenant: &str) -> (u16, Value) {
		self.as_person(
			person,
			"POST",
			&format!("/api/tenants/{tenant}/deletion"),
			Some(context),
			json!({"confirmation":tenant}),
		)
		.await
	}

	async fn restore(&self, person: &Person, context: &str, tenant: &str) -> (u16, Value) {
		self.as_person(
			person,
			"POST",
			&format!("/api/tenants/{tenant}/restore"),
			Some(context),
			Value::Null,
		)
		.await
	}

	async fn session(&self, person: &Person) -> Value {
		let (status, session) = self
			.as_person(person, "GET", "/auth/session", None, Value::Null)
			.await;
		assert_eq!(status, 200, "{session}");
		session
	}

	async fn deletions(&self, tenant: &str, condition: &str) -> i64 {
		sqlx::query_scalar(&format!(
			"SELECT count(*) FROM tenant_deletions WHERE tenant = $1 AND {condition}"
		))
		.bind(tenant)
		.fetch_one(self.federation.store.pool.fixture_driver())
		.await
		.unwrap()
	}
}

fn deleted<'a>(session: &'a Value, tenant: &str) -> Option<&'a Value> {
	session["deleted_tenants"]
		.as_array()
		.unwrap()
		.iter()
		.find(|row| row["tenant"] == tenant)
}

#[rstest::rstest]
#[tokio::test]
async fn deletion_removes_administrator_data_access_but_keeps_restore_available(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let carol = d.person("carol").await;
	sqlx::query("INSERT INTO dashboard_deployment_administrator_grants (identity_id) VALUES ($1)")
		.bind(carol.identity)
		.execute(d.federation.store.pool.driver())
		.await
		.unwrap();
	let (tenant, context) = d.tenant_of(&alice, "Deleted data").await;
	let scope = aidash_application::tenancy::TenancyScope::tenant(&tenant).unwrap();
	let thread = d
		.federation
		.store
		.create_thread(&scope, "alice", "Private thread")
		.await
		.unwrap();
	let task = d
		.federation
		.store
		.create_task(
			&scope,
			thread.id,
			&aidash_domain::NewTask {
				task_model: None,
				title: "Private task".into(),
				description: "Deleted Tenant data".into(),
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
	let path = format!("/api/threads/{}", thread.id);
	let tenant_event = test_root(async |outside| {
		d.federation
			.store
			.emit(
				outside,
				&scope,
				None,
				"tenant.fixture",
				json!({"content":"Tenant-only event"}),
			)
			.await
	})
	.await
	.unwrap();
	let (status, body) = d
		.as_person(&alice, "GET", &path, Some(&context), Value::Null)
		.await;
	assert_eq!(status, 200, "{body}");
	// A protected read waits for the same policy lock that deletion owns.
	{
		let mut policy_lock = d.federation.store.pool.begin(&scope).await.unwrap();
		let _: String = aidash_server::database::lock_order::scalar_one(
			policy_lock.as_mut(),
			aidash_server::database::lock_order::LockResource::AuthorizationBundles,
			vec![aidash_server::database::lock_order::LockKey::Text(
				tenant.clone(),
			)],
			aidash_server::database::lock_order::LockMode::Update,
			None,
			reinhardt::query::Query::select()
				.column(reinhardt::query::Alias::new("tenant"))
				.from(reinhardt::query::Alias::new("authorization_bundles"))
				.and_where(
					reinhardt::query::Expr::col("tenant")
						.eq(reinhardt::query::Expr::value(&tenant)),
				)
				.to_owned(),
		)
		.await
		.unwrap();
		let read = d.as_person(&alice, "GET", &path, Some(&context), Value::Null);
		tokio::pin!(read);
		assert!(
			tokio::time::timeout(std::time::Duration::from_millis(250), &mut read)
				.await
				.is_err(),
			"the read must retain a policy lease"
		);
		policy_lock.rollback().await.unwrap();
		let (status, body) = read.await;
		assert_eq!(status, 200, "{body}");
	}
	d.federation
		.store
		.keyless
		.permit_origin_of("http://localhost:9")
		.unwrap();
	let index = json!({"expected_revision":0,"spec":{"vector":{"provider":"postgres","endpoint":"local","credential_env":null},"enabled":true,"auto_context":false,"max_sources":10,"max_results":5,"max_result_tokens":128,"max_input_bytes":256}});
	let (status, body) = d.delete(&alice, &context, &tenant).await;
	assert_eq!(status, 200, "{body}");
	let request = Uuid::new_v4();
	for (method, endpoint, input) in [
		("POST", format!("{path}/semantic/index"), index),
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
			format!("/api/authorization/{tenant}/safety-stops"),
			Value::Null,
		),
		(
			"GET",
			format!("/api/generation/{tenant}/policies"),
			Value::Null,
		),
		(
			"GET",
			format!("/api/generation/{tenant}/requests"),
			Value::Null,
		),
		(
			"GET",
			format!("/api/generation/{tenant}/requests/{request}/spec"),
			Value::Null,
		),
		(
			"GET",
			format!("/api/generation/{tenant}/requests/{request}/history"),
			Value::Null,
		),
		(
			"GET",
			format!("/api/generation/{tenant}/requests/{request}/usage"),
			Value::Null,
		),
		(
			"POST",
			format!("/api/generation/{tenant}/requests/{request}/control"),
			json!({"action":"stop","reason":"Deleted Tenant"}),
		),
	] {
		// The Tenant's own member learns the Tenant is deleted.
		let (status, body) = d
			.as_person(&alice, method, &endpoint, Some(&context), input.clone())
			.await;
		assert_eq!(status, 410, "{method} {endpoint}: {body}");
		// A Deployment Administrator holds no Tenant authority, deleted or not.
		let (status, body) = d
			.as_deployment_administrator(method, &endpoint, input.clone())
			.await;
		assert_eq!(status, 403, "{method} {endpoint}: {body}");
		let (status, body) = d
			.as_person(
				&carol,
				method,
				&endpoint,
				Some("deployment_administrator"),
				input,
			)
			.await;
		assert_eq!(status, 403, "browser {method} {endpoint}: {body}");
	}

	for method in ["GET", "PATCH"] {
		let (status, body) = d
			.as_person(
				&alice,
				method,
				&path,
				Some(&context),
				json!({"revision":thread.revision,"title":"Renamed"}),
			)
			.await;
		assert_eq!(status, 410, "{method}: {body}");
		assert_eq!(body["error"], "tenant_deleted");
		let (status, body) = d
			.as_deployment_administrator(
				method,
				&path,
				json!({"revision":thread.revision,"title":"Renamed"}),
			)
			.await;
		assert_eq!(status, 403, "{method}: {body}");
		let (status, body) = d
			.as_person(
				&carol,
				method,
				&path,
				Some("deployment_administrator"),
				json!({"revision":thread.revision,"title":"Renamed"}),
			)
			.await;
		assert_eq!(status, 403, "browser {method}: {body}");
		assert!(!body.to_string().contains("Private"), "{body}");
	}
	// The Task list is Tenant content: an Administrator is refused, deleted or not.
	let (status, page) = d
		.as_deployment_administrator("GET", "/api/tasks", Value::Null)
		.await;
	assert_eq!(status, 403, "{page}");
	assert!(!page.to_string().contains(&task.id.to_string()), "{page}");
	// The Tenant's own member sees no Task of the deleted Tenant either.
	let (status, page) = d
		.as_person(&alice, "GET", "/api/tasks", Some(&context), Value::Null)
		.await;
	assert!(matches!(status, 200 | 410), "{status} {page}");
	assert!(!page.to_string().contains(&task.id.to_string()), "{page}");
	let (status, state) = d
		.as_deployment_administrator("GET", "/api/state", Value::Null)
		.await;
	assert_eq!(status, 200, "{state}");
	assert!(
		state["threads"]
			.as_array()
			.unwrap()
			.iter()
			.all(|row| row["id"] != thread.id.to_string()),
		"{state}"
	);
	assert!(
		state["events"]
			.as_array()
			.unwrap()
			.iter()
			.all(|row| row["thread_id"] != thread.id.to_string()),
		"{state}"
	);
	assert!(
		state["events"]
			.as_array()
			.unwrap()
			.iter()
			.all(|row| row["id"] != tenant_event.id.to_string()),
		"{state}"
	);

	let (status, body) = d
		.as_deployment_administrator(
			"POST",
			&format!("/api/tenants/{tenant}/restore"),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{body}");
	// The Tenant's audit API reopens with the restore; the member reads again.
	let (status, body) = d
		.as_person(&alice, "GET", &path, Some(&context), Value::Null)
		.await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = d
		.as_person(
			&alice,
			"GET",
			&format!("/api/authorization/{tenant}/decisions"),
			Some(&context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{body}");
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_deleted_tenant_refuses_everyone_until_its_administrator_restores_it(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let bob = d.person("bob").await;
	let (tenant, context) = d.tenant_of(&alice, "Team").await;
	let bob_context = d.admit(&tenant, &bob, "bob", json!(["members"])).await;
	let issued = common::issued_credential(&d.federation.store, &tenant, "bob").await;
	let token = issued["token"].as_str().unwrap().to_owned();
	let (status, invitation) = d
		.as_person(
			&alice,
			"POST",
			&format!("/api/tenants/{tenant}/invitations"),
			Some(&context),
			json!({}),
		)
		.await;
	assert_eq!(status, 201, "{invitation}");
	let (status, bearer_invitation) = d
		.as_deployment_administrator(
			"POST",
			&format!("/api/tenants/{tenant}/invitations"),
			json!({}),
		)
		.await;
	assert_eq!(status, 201, "{bearer_invitation}");
	let bearer_id = Uuid::parse_str(bearer_invitation["id"].as_str().unwrap()).unwrap();
	let issuer: Option<Uuid> =
		sqlx::query_scalar("SELECT issued_by_identity FROM tenant_invitations WHERE id = $1")
			.bind(bearer_id)
			.fetch_one(d.federation.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(issuer, Some(d.host_token().await.identity_id));

	let (status, snapshot) = d
		.as_deployment_administrator("GET", &format!("/api/authorization/{tenant}"), Value::Null)
		.await;
	assert_eq!(status, 200, "{snapshot}");

	// A member may not delete, and the Tenant name must be typed exactly.
	let (status, body) = d.delete(&bob, &bob_context, &tenant).await;
	assert_eq!(status, 403, "{body}");
	let (status, body) = d
		.as_person(
			&alice,
			"POST",
			&format!("/api/tenants/{tenant}/deletion"),
			Some(&context),
			json!({"confirmation":"Team"}),
		)
		.await;
	assert_eq!(status, 400, "{body}");
	let (status, deletion) = d.delete(&alice, &context, &tenant).await;
	assert_eq!(status, 200, "{deletion}");
	let revoked: bool =
		sqlx::query_scalar("SELECT revoked_at IS NOT NULL FROM tenant_invitations WHERE id = $1")
			.bind(bearer_id)
			.fetch_one(d.federation.store.pool.fixture_driver())
			.await
			.unwrap();
	assert!(revoked);
	// Startup reconciliation must leave a deleted Tenant's authority frozen
	// and must not prevent a later restore.
	test_root(async |outside| d.federation.registry.seed_system(outside).await)
		.await
		.unwrap();
	assert_eq!(deletion["deleted_by_kind"], "tenant_administrator");
	let deleted_at: chrono::DateTime<chrono::Utc> =
		serde_json::from_value(deletion["deleted_at"].clone()).unwrap();
	let purge_after: chrono::DateTime<chrono::Utc> =
		serde_json::from_value(deletion["purge_after"].clone()).unwrap();
	assert_eq!(purge_after - deleted_at, chrono::Duration::days(30));
	for (method, path) in [
		("GET", format!("/api/authorization/{tenant}/decisions")),
		("GET", format!("/api/authorization/{tenant}/credentials")),
		(
			"POST",
			format!(
				"/api/authorization/{tenant}/credentials/{}/revoke",
				issued["credential"]["id"].as_str().unwrap()
			),
		),
	] {
		// The Tenant's own member sees it closed; an Administrator holds no Tenant authority.
		let (status, body) = d
			.as_person(&alice, method, &path, Some(&context), Value::Null)
			.await;
		assert_eq!(status, 410, "{method} {path}: {body}");
		let (status, body) = d
			.as_deployment_administrator(method, &path, Value::Null)
			.await;
		assert_eq!(status, 403, "{method} {path}: {body}");
	}

	// Every way in is refused: the members' browsers learn why, while a
	// Subject Credential sees what an unknown Tenant would.
	for (person, context) in [(&alice, &context), (&bob, &bob_context)] {
		let (status, body) = d
			.as_person(person, "GET", "/api/session", Some(context), Value::Null)
			.await;
		assert_eq!(status, 410, "{body}");
		assert_eq!(body["error"], "tenant_deleted");
	}
	let (status, _, _) = d
		.send("GET", "/api/session", None, None, Some(&token), Value::Null)
		.await;
	assert_eq!(status, 401);
	let (status, body) = d.delete(&alice, &context, &tenant).await;
	assert_eq!(status, 410, "{body}");
	// The policy stays as it was deleted, even for a Deployment Administrator.
	let (status, body) = d
		.as_deployment_administrator(
			"POST",
			&format!("/api/authorization/{tenant}"),
			json!({"expected_revision":snapshot["revision"],"bundle":snapshot["bundle"]}),
		)
		.await;
	assert_eq!(status, 410, "{body}");
	// The pending Invitation is revoked, and no restore revives it.
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM tenant_invitations WHERE tenant = '{tenant}' AND revoked_at IS NULL AND redeemed_at IS NULL"
		))
		.await,
		0
	);

	// The switcher no longer offers the Tenant; only Alice may restore it.
	let session = d.session(&bob).await;
	assert!(
		session["mappings"].as_array().unwrap().is_empty(),
		"{session}"
	);
	assert_eq!(deleted(&session, &tenant).unwrap()["restorable"], false);
	let session = d.session(&alice).await;
	assert_eq!(deleted(&session, &tenant).unwrap()["restorable"], true);
	let (status, body) = d.restore(&bob, &bob_context, &tenant).await;
	assert_eq!(status, 403, "{body}");
	assert_eq!(d.deletions(&tenant, "restored_at IS NULL").await, 1);

	let allows = format!(
		"SELECT count(*) FROM authorization_decisions WHERE tenant = '{tenant}' AND action = '{}' AND (decision->>'allowed')::boolean",
		aidash_domain::identity::tenancy::TENANT_DELETE
	);
	let before = d.count(&allows).await;
	let (status, body) = d.restore(&alice, &context, &tenant).await;
	assert_eq!(status, 200, "{body}");
	// The check before the external retirement leaves no decision of its own.
	assert_eq!(d.count(&allows).await, before + 1);
	assert_eq!(
		d.deletions(&tenant, "restored_by_kind = 'tenant_administrator'")
			.await,
		1
	);
	for (person, context) in [(&alice, &context), (&bob, &bob_context)] {
		let (status, body) = d
			.as_person(person, "GET", "/api/session", Some(context), Value::Null)
			.await;
		assert_eq!(status, 200, "{body}");
	}
	let (status, _, _) = d
		.send("GET", "/api/session", None, None, Some(&token), Value::Null)
		.await;
	assert_eq!(status, 200);
	// The ordinary Tenant audit API reopens with the restore.
	let (status, body) = d
		.as_person(
			&alice,
			"GET",
			&format!("/api/authorization/{tenant}/decisions"),
			Some(&context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{body}");
	let (status, invitation_preview) = d
		.as_person(
			&bob,
			"POST",
			"/auth/invitations/inspect",
			None,
			json!({"tenant":tenant,"secret":invitation["secret"]}),
		)
		.await;
	assert_eq!(status, 404, "{invitation_preview}");
	// A restored Tenant can be deleted again, which starts a new grace period.
	let (status, body) = d.delete(&alice, &context, &tenant).await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(d.deletions(&tenant, "true").await, 2);
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM dashboard_administration_history WHERE tenant = '{tenant}' AND action IN ('tenant.delete','tenant.restore')"
		))
		.await,
		3
	);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn one_tenants_administrator_neither_deletes_nor_restores_another(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let carol = d.person("carol").await;
	let (team, alice_context) = d.tenant_of(&alice, "Team").await;
	let (other, carol_context) = d.tenant_of(&carol, "Other").await;
	let alice_mapping = alice_context.rsplit(':').next().unwrap().to_owned();
	let carol_mapping = carol_context.rsplit(':').next().unwrap().to_owned();

	// Alice's Mapping acts only in her own Tenant, however the request names it.
	let (status, body) = d.delete(&alice, &alice_context, &other).await;
	assert_eq!(status, 403, "{body}");
	let forged = format!("mapping:{other}:{alice_mapping}");
	let (status, body) = d.delete(&alice, &forged, &other).await;
	assert_eq!(status, 403, "{body}");
	assert_eq!(d.deletions(&other, "true").await, 0);

	let (status, body) = d.delete(&carol, &carol_context, &other).await;
	assert_eq!(status, 200, "{body}");
	for context in [
		alice_context.clone(),
		forged,
		// Carol's own Mapping, presented by Alice's session.
		format!("mapping:{other}:{carol_mapping}"),
	] {
		let (status, body) = d.restore(&alice, &context, &other).await;
		assert_eq!(status, 403, "{context}: {body}");
	}
	assert_eq!(d.deletions(&other, "restored_at IS NULL").await, 1);
	assert!(deleted(&d.session(&alice).await, &other).is_none());
	// Alice's own Tenant is untouched.
	assert_eq!(d.deletions(&team, "true").await, 0);
	let (status, body) = d
		.as_person(
			&alice,
			"GET",
			"/api/session",
			Some(&alice_context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{body}");
	d.finish().await;
}

/// Restoring takes the policy exclusively, which stops the Tenant's work. A
/// member whose Mapping cannot restore must not cause that (#2243).
#[rstest::rstest]
#[tokio::test]
async fn a_member_who_cannot_restore_does_not_wait_for_the_tenants_work(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let bob = d.person("bob").await;
	let (team, _) = d.tenant_of(&alice, "Team").await;
	let member = d.admit(&team, &bob, "member", json!([])).await;
	let scope = aidash_application::tenancy::TenancyScope::tenant(&team).unwrap();
	// Work holds the policy shared until it commits.
	let mut work = d.federation.store.pool.begin(&scope).await.unwrap();
	let _: String = aidash_server::database::lock_order::scalar_one(
		work.as_mut(),
		aidash_server::database::lock_order::LockResource::AuthorizationBundles,
		vec![aidash_server::database::lock_order::LockKey::Text(
			team.clone(),
		)],
		aidash_server::database::lock_order::LockMode::Share,
		None,
		reinhardt::query::Query::select()
			.column(reinhardt::query::Alias::new("tenant"))
			.from(reinhardt::query::Alias::new("authorization_bundles"))
			.and_where(
				reinhardt::query::Expr::col("tenant").eq(reinhardt::query::Expr::value(&team)),
			)
			.to_owned(),
	)
	.await
	.unwrap();

	let (status, body) = tokio::time::timeout(
		std::time::Duration::from_secs(10),
		d.restore(&bob, &member, &team),
	)
	.await
	.expect("the refusal does not wait for the Tenant's work");

	assert_eq!(status, 403, "{body}");
	work.rollback().await.unwrap();
	d.finish().await;
}

/// The policy lock makes a Tenant's work wait, so somebody without the grant is
/// refused before it (#2243).
#[rstest::rstest]
#[tokio::test]
async fn a_person_without_the_grant_never_waits_for_a_deleted_tenants_policy(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let mallory = d.person("mallory").await;
	let (team, context) = d.tenant_of(&alice, "Team").await;
	let (status, body) = d.delete(&alice, &context, &team).await;
	assert_eq!(status, 200, "{body}");
	let scope = aidash_application::tenancy::TenancyScope::tenant(&team).unwrap();
	let mut holder = d.federation.store.pool.begin(&scope).await.unwrap();
	let _: String = aidash_server::database::lock_order::scalar_one(
		holder.as_mut(),
		aidash_server::database::lock_order::LockResource::AuthorizationBundles,
		vec![aidash_server::database::lock_order::LockKey::Text(
			team.clone(),
		)],
		aidash_server::database::lock_order::LockMode::Update,
		None,
		reinhardt::query::Query::select()
			.column(reinhardt::query::Alias::new("tenant"))
			.from(reinhardt::query::Alias::new("authorization_bundles"))
			.and_where(
				reinhardt::query::Expr::col("tenant").eq(reinhardt::query::Expr::value(&team)),
			)
			.to_owned(),
	)
	.await
	.unwrap();

	let (status, body) = tokio::time::timeout(
		std::time::Duration::from_secs(10),
		d.restore(&mallory, "deployment_administrator", &team),
	)
	.await
	.expect("the refusal does not wait for the policy");

	assert_eq!(status, 403, "{body}");
	holder.rollback().await.unwrap();
	assert_eq!(d.deletions(&team, "restored_at IS NULL").await, 1);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn only_a_deployment_administrator_restores_a_tenant_one_deleted(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let (tenant, context) = d.tenant_of(&alice, "Team").await;
	let operator = d.person("tenant-deletion-operator").await;
	let issued = d.issue_host_token(&operator).await;
	let path = format!("/api/tenants/{tenant}/deletion");
	let input = json!({"confirmation": tenant});
	let (status, body) = d
		.as_person(
			&operator,
			"POST",
			&path,
			Some("deployment_administrator"),
			input.clone(),
		)
		.await;
	assert_eq!(status, 403, "{body}");
	let (status, body, _) = d
		.send("POST", &path, None, None, Some(&issued.token), input)
		.await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(body["deleted_by_kind"], "deployment_administrator");
	assert_eq!(
		deleted(&d.session(&alice).await, &tenant).unwrap()["restorable"],
		false
	);
	let (status, body) = d.restore(&alice, &context, &tenant).await;
	assert_eq!(status, 409, "{body}");
	let (status, listed) = d
		.as_deployment_administrator("GET", "/api/tenants", Value::Null)
		.await;
	assert_eq!(status, 200, "{listed}");
	let row = listed
		.as_array()
		.unwrap()
		.iter()
		.find(|row| row["name"] == tenant.as_str())
		.unwrap();
	assert_eq!(
		row["deletion"]["deleted_by_kind"],
		"deployment_administrator"
	);
	let (status, body) = d
		.as_deployment_administrator(
			"POST",
			&format!("/api/tenants/{tenant}/restore"),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = d
		.as_person(&alice, "GET", "/api/session", Some(&context), Value::Null)
		.await;
	assert_eq!(status, 200, "{body}");
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn leaving_keeps_an_administrator_and_a_returning_member_gets_only_the_invitations_groups(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let mut d = Deployment::new(runtime, open_rules()).await;
	let store = super::super::personal_credentials::configure(&mut d.federation).await;
	d.app.context.set_singleton(d.federation.clone());
	let alice = d.person("alice").await;
	let bob = d.person("bob").await;
	let (tenant, context) = d.tenant_of(&alice, "Team").await;
	let bob_context = d
		.admit(&tenant, &bob, "bob", json!(["administrators"]))
		.await;
	let leave = format!("/api/tenants/{tenant}/leave");
	let contents = super::super::personal_credentials::seed(&d.federation, &tenant, "bob").await;
	let retained = super::super::personal_credentials::seed(&d.federation, &tenant, "alice").await;

	// Bob leaves; his administrator group stays on the subject but no
	// enabled Mapping reaches it.
	let (status, body) = d
		.as_person(&bob, "POST", &leave, Some(&bob_context), Value::Null)
		.await;
	assert_eq!(status, 204, "{body}");
	assert!(d.context_or_none(&bob, &tenant).await.is_none());
	super::super::personal_credentials::assert_present(store.as_ref(), &tenant, &contents, false)
		.await;
	super::super::personal_credentials::assert_present(store.as_ref(), &tenant, &retained, true)
		.await;
	// Alice is now the last administrator and may not leave.
	let (status, body) = d
		.as_person(&alice, "POST", &leave, Some(&context), Value::Null)
		.await;
	assert_eq!(status, 409, "{body}");

	// Bob returns through an Invitation for members only.
	let (status, invitation) = d
		.as_person(
			&alice,
			"POST",
			&format!("/api/tenants/{tenant}/invitations"),
			Some(&context),
			json!({"groups":["members"],"join_directly":false}),
		)
		.await;
	assert_eq!(status, 201, "{invitation}");
	let (status, request) = d
		.as_person(
			&bob,
			"POST",
			"/auth/invitations/redeem",
			None,
			json!({"tenant":tenant,"secret":invitation["secret"]}),
		)
		.await;
	assert_eq!(status, 200, "{request}");
	let (status, approved) = d
		.as_person(
			&alice,
			"POST",
			&format!(
				"/api/tenants/{tenant}/registrations/{}/approve",
				request["id"].as_str().unwrap()
			),
			Some(&context),
			json!({"subject":"bob","groups":["members"]}),
		)
		.await;
	assert_eq!(status, 200, "{approved}");
	let (_, snapshot) = d
		.as_deployment_administrator("GET", &format!("/api/authorization/{tenant}"), Value::Null)
		.await;
	assert_eq!(
		snapshot["bundle"]["subjects"]["bob"]["groups"],
		json!(["members"])
	);
	let bob_context = d.context(&bob, &tenant).await;
	let (status, body) = d
		.as_person(
			&bob,
			"PUT",
			&format!("/api/tenants/{tenant}/label"),
			Some(&bob_context),
			json!({"label":"Mine"}),
		)
		.await;
	assert_eq!(status, 403, "{body}");
	assert_eq!(
		d.count(&format!(
			"SELECT count(*) FROM dashboard_administration_history WHERE tenant = '{tenant}' AND action = 'tenant.leave'"
		))
		.await,
		1
	);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_deleted_personal_tenant_is_replaced_only_on_request(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(
		runtime,
		TenancyRules {
			personal_tenants: true,
			..TenancyRules::of(Offering::SelfHosted)
		},
	)
	.await;
	let alice = d.person("alice").await;
	let session = d.session(&alice).await;
	let old = session["mappings"][0]["tenant"]
		.as_str()
		.unwrap()
		.to_owned();
	let context = d.context(&alice, &old).await;
	let (status, body) = d.delete(&alice, &context, &old).await;
	assert_eq!(status, 200, "{body}");

	// Signing in again creates nothing; Alice may ask for a new one.
	let session = d.session(&alice).await;
	assert!(
		session["mappings"].as_array().unwrap().is_empty(),
		"{session}"
	);
	assert_eq!(session["personal_tenant_deleted"], true);
	assert_eq!(deleted(&session, &old).unwrap()["personal"], true);
	assert_eq!(
		d.count("SELECT count(*) FROM tenants WHERE personal").await,
		1
	);
	let (status, created) = d
		.as_person(&alice, "POST", "/api/tenants/personal", None, Value::Null)
		.await;
	assert_eq!(status, 201, "{created}");
	let new = created["name"].as_str().unwrap().to_owned();
	assert_ne!(new, old);
	let session = d.session(&alice).await;
	assert_eq!(session["mappings"][0]["tenant"], new.as_str());
	assert_eq!(session["mappings"][0]["personal"], true);
	assert_eq!(session["personal_tenant_deleted"], false);
	let (status, body) = d
		.as_person(&alice, "POST", "/api/tenants/personal", None, Value::Null)
		.await;
	assert_eq!(status, 409, "{body}");

	// The old one can still be restored, but it is no longer her Personal Tenant.
	let (status, body) = d.restore(&alice, &context, &old).await;
	assert_eq!(status, 200, "{body}");
	let session = d.session(&alice).await;
	let restored = session["mappings"]
		.as_array()
		.unwrap()
		.iter()
		.find(|mapping| mapping["tenant"] == old.as_str())
		.unwrap();
	assert_eq!(restored["personal"], false);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn deletion_stops_the_tenants_runs_and_a_restore_cancels_them(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let (tenant, context) = d.tenant_of(&alice, "Team").await;
	let (status, thread) = d
		.as_person(
			&alice,
			"POST",
			"/api/threads",
			Some(&context),
			json!({"title":"Work","request":"keep working","target_kind":"node","target":{"id":common::default_node(&d.federation.store, &tenant).await.node,"version":"1"}}),
		)
		.await;
	assert_eq!(status, 200, "{thread}");
	let task: Uuid = serde_json::from_value(thread["task"]["id"].clone()).unwrap();
	let thread: Uuid = serde_json::from_value(thread["id"].clone()).unwrap();
	// A Run of the Tenant as a worker would hold it, recorded directly.
	let pool = d.federation.store.pool.fixture_driver();
	let run = Uuid::new_v4();
	let mut tx = d
		.federation
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::native::query(
		"SELECT set_config('aidash.input_ledger_worker', 'true', true)",
	)
	.execute(tx.as_mut())
	.await
	.unwrap();
	aidash_server::database::lock_order::execute_insert_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run)],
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
				.from_subquery(
					Query::select()
						.expr(Expr::value(run))
						.expr(Expr::value(task))
						.expr(Expr::value(thread))
						.expr(Expr::cust_with_values(
							"? || '/' || node",
							[Expr::value(d.federation.config.deployment.as_str())],
						))
						.column(Alias::new("node"))
						.expr(Expr::value("agent"))
						.expr(Expr::value("1.0.0"))
						.expr(Expr::value("THINKING"))
						.expr(Expr::value("ACTIVE"))
						.expr(Expr::cust("'{}'::jsonb"))
						.expr(Expr::cust("'{}'::jsonb"))
						.column(Alias::new("tenant"))
						.from(Alias::new("threads"))
						.and_where(Expr::col("id").eq(Expr::value(thread)))
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	aidash_server::database::native::query(
		"INSERT INTO authorization_execution (run_id, task_id, thread_id, tenant, credential_id, root_subject, subject_chain) \
		 SELECT $1, $2, $3, $4, credential_id, subject, ARRAY[subject, 'agent'] FROM dashboard_mappings WHERE tenant = $4",
	)
	.bind(run)
	.bind(task)
	.bind(thread)
	.bind(&tenant)
	.execute(tx.as_mut())
	.await
	.unwrap();
	let question = Uuid::new_v4();
	aidash_server::database::native::query(
		"INSERT INTO human_requests (id, tenant, thread_id, run_id, kind, prompt, request_key) \
		 VALUES ($1, $2, $3, $4, 'QUESTION', 'Continue?', 'pending-question')",
	)
	.bind(question)
	.bind(&tenant)
	.bind(thread)
	.bind(run)
	.execute(tx.as_mut())
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let scope = aidash_application::tenancy::TenancyScope::tenant(&tenant).unwrap();
	// A blocked mutation must keep deletion's policy fence until its effect commits.
	for (table, id, endpoint, input) in [
		(
			"task_executions",
			run,
			format!("/api/executions/{run}/management"),
			json!({"tenant":tenant,"action":"pause","expected_control_revision":0,"reason":"Deployment Administrator cleanup"}),
		),
		(
			"tasks",
			task,
			format!("/api/tasks/{task}/abandon"),
			json!({"revision":0,"reason":"Deployment Administrator cleanup"}),
		),
	] {
		if table == "tasks" {
			d.federation
				.store
				.pool
				.atomic(&scope, async |tx| {
					aidash_server::database::lock_order::execute_update_for_mode(
						tx,
						aidash_server::database::lock_order::LockResource::Tasks,
						vec![aidash_server::database::lock_order::LockKey::Uuid(task)],
						aidash_server::database::lock_order::LockMode::Update,
						true,
						|update| {
							update
								.value(Alias::new("status"), "FAILED")
								.and_where(Expr::col("id").eq(Expr::value(task)));
						},
					)
					.await?;
					Ok(())
				})
				.await
				.unwrap();
		}
		let resource = aidash_server::database::lock_order::LockResource::from_table(table)
			.expect("core table");
		// The mutation runs in this task, which may hold no transaction (ADR 0224),
		// so the row is held by a task of its own.
		let (locked, holder) = tokio::sync::oneshot::channel::<i32>();
		let (release, released) = tokio::sync::oneshot::channel::<()>();
		let row_lock = tokio::spawn({
			let (pool, scope) = (d.federation.store.pool.clone(), scope.clone());
			async move {
				let mut tx = pool.begin(&scope).await.unwrap();
				let pid = aidash_server::database::native::query_scalar(
					&Query::select()
						.expr(Expr::cust("pg_backend_pid()"))
						.to_string(PostgresQueryBuilder),
				)
				.scalar_one(&mut *tx)
				.await
				.unwrap();
				let _: Uuid = aidash_server::database::lock_order::scalar_one(
					tx.as_mut(),
					resource,
					vec![aidash_server::database::lock_order::LockKey::Uuid(id)],
					aidash_server::database::lock_order::LockMode::Update,
					None,
					Query::select()
						.column(Alias::new("id"))
						.from(Alias::new(table))
						.and_where(Expr::col("id").eq(Expr::value(id)))
						.to_owned(),
				)
				.await
				.unwrap();
				locked.send(pid).unwrap();
				released.await.unwrap();
				tx.rollback().await.unwrap();
			}
		});
		let pid = holder.await.expect("the row is locked");
		// Safety Stop is a Deployment administration route; abandoning a Task is
		// the Tenant member's act (#484).
		let operation = async {
			if table == "tasks" {
				d.as_person(&alice, "POST", &endpoint, Some(&context), input)
					.await
			} else {
				d.as_deployment_administrator_keyed(&endpoint, Uuid::new_v4(), input)
					.await
			}
		};
		tokio::pin!(operation);
		tokio::select! {
			result = &mut operation => panic!("mutation did not wait for its row: {result:?}"),
			() = common::wait_for_blocked(&d.federation.store.pool, pid, 1) => {},
		}
		let mut deletion_fence = tokio::spawn({
			let (pool, scope, tenant) = (
				d.federation.store.pool.clone(),
				scope.clone(),
				tenant.clone(),
			);
			async move {
				let mut tx = pool.begin(&scope).await.unwrap();
				aidash_server::database::lock_order::scalar_one::<String>(
					tx.as_mut(),
					aidash_server::database::lock_order::LockResource::AuthorizationBundles,
					vec![aidash_server::database::lock_order::LockKey::Text(
						tenant.clone(),
					)],
					aidash_server::database::lock_order::LockMode::Update,
					None,
					Query::select()
						.column(Alias::new("tenant"))
						.from(Alias::new("authorization_bundles"))
						.and_where(Expr::col("tenant").eq(Expr::value(&tenant)))
						.to_owned(),
				)
				.await
				.unwrap();
				tx.rollback().await.unwrap();
			}
		});
		assert!(
			tokio::time::timeout(std::time::Duration::from_millis(250), &mut deletion_fence)
				.await
				.is_err(),
			"{endpoint} released its policy fence before mutation"
		);
		release.send(()).unwrap();
		row_lock.await.unwrap();
		let (status, body) = operation.await;
		assert_eq!(status, 200, "{endpoint}: {body}");
		deletion_fence.await.unwrap();
	}
	let state = || async {
		sqlx::query_as::<_, (String, Option<String>)>(
			"SELECT control, causes->'current_wait'->>'detail' FROM task_executions WHERE id = $1",
		)
		.bind(run)
		.fetch_one(pool)
		.await
		.unwrap()
	};

	let interventions = || async {
		sqlx::query_as::<_, (String, String)>(
			"SELECT state, kind FROM run_interventions WHERE run_id = $1 ORDER BY generation",
		)
		.bind(run)
		.fetch_all(pool)
		.await
		.unwrap()
	};
	let before = interventions().await;
	assert_eq!(before, vec![("open".into(), "safety_stop".into())]);
	let (status, body) = d.delete(&alice, &context, &tenant).await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(interventions().await, before);
	let marker: Uuid = sqlx::query_scalar(
		"SELECT (pending->>'tenant_deletion')::uuid FROM task_executions WHERE id = $1",
	)
	.bind(run)
	.fetch_one(pool)
	.await
	.unwrap();
	assert!(!marker.is_nil());
	// Paused, so no worker reclaims a Run whose authority is now refused.
	assert_eq!(
		state().await,
		("PAUSED".into(), Some("tenant deleted".into()))
	);
	let (status, body) = d.restore(&alice, &context, &tenant).await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(
		interventions().await,
		vec![("resolved".into(), "safety_stop".into())]
	);
	// Restoring brings the data back, never the work.
	assert_eq!(
		state().await,
		("CANCELLED".into(), Some("tenant deleted".into()))
	);
	let closed: (Option<Value>, Option<String>) =
		sqlx::query_as("SELECT response, answered_by FROM human_requests WHERE id = $1")
			.bind(question)
			.fetch_one(pool)
			.await
			.unwrap();
	assert_eq!(
		closed,
		(
			Some(json!({"answered":false,"reason":"run_ended"})),
			Some("system".into())
		),
	);
	d.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn deletion_records_marker_and_restore_resolves_interventions(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let (tenant, context) = d.tenant_of(&alice, "Team").await;
	let (status, thread) = d
		.as_person(
			&alice,
			"POST",
			"/api/threads",
			Some(&context),
			json!({"title":"Work","request":"keep working","target_kind":"node","target":{"id":common::default_node(&d.federation.store, &tenant).await.node,"version":"1"}}),
		)
		.await;
	assert_eq!(status, 200, "{thread}");
	let task: Uuid = serde_json::from_value(thread["task"]["id"].clone()).unwrap();
	let thread: Uuid = serde_json::from_value(thread["id"].clone()).unwrap();
	let pool = d.federation.store.pool.fixture_driver();
	let run = Uuid::new_v4();
	let node: String = sqlx::query_scalar("SELECT node FROM threads WHERE id = $1")
		.bind(thread)
		.fetch_one(pool)
		.await
		.unwrap();
	let mut tx = d
		.federation
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	aidash_server::database::native::query(
		"SELECT set_config('aidash.input_ledger_worker', 'true', true)",
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	aidash_server::database::lock_order::execute_fresh_row(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		aidash_server::database::lock_order::LockKey::Uuid(run),
		None,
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
					.map(reinhardt::query::Alias::new),
				)
				.values_panic([
					reinhardt::query::Expr::value(run),
					reinhardt::query::Expr::value(task),
					reinhardt::query::Expr::value(thread),
					reinhardt::query::Expr::value(format!(
						"{}/{node}",
						d.federation.config.deployment.as_str()
					)),
					reinhardt::query::Expr::value(node.as_str()),
					reinhardt::query::Expr::value("agent"),
					reinhardt::query::Expr::value("1.0.0"),
					reinhardt::query::Expr::value("THINKING"),
					reinhardt::query::Expr::value("ACTIVE"),
					reinhardt::query::Expr::value(json!({})),
					reinhardt::query::Expr::value(json!({})),
					reinhardt::query::Expr::value(tenant.as_str()),
				]);
		},
	)
	.await
	.unwrap();
	aidash_server::database::native::query(
		"INSERT INTO authorization_execution (run_id, task_id, thread_id, tenant, credential_id, root_subject, subject_chain) \
		 SELECT $1, $2, $3, $4, credential_id, subject, ARRAY[subject, 'agent'] FROM dashboard_mappings WHERE tenant = $4",
	)
	.bind(run)
	.bind(task)
	.bind(thread)
	.bind(&tenant)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let (status, body) = d
		.as_deployment_administrator_keyed(
			&format!("/api/executions/{run}/management"),
			Uuid::new_v4(),
			json!({"tenant":tenant,"action":"pause","expected_control_revision":0,"reason":"Safety Stop"}),
		)
		.await;
	assert_eq!(status, 200, "{body}");
	let interventions = || async {
		sqlx::query_as::<_, (String, String)>(
			"SELECT state, kind FROM run_interventions WHERE run_id = $1 ORDER BY generation",
		)
		.bind(run)
		.fetch_all(pool)
		.await
		.unwrap()
	};
	assert_eq!(
		interventions().await,
		vec![("open".into(), "safety_stop".into())]
	);
	let (status, body) = d.delete(&alice, &context, &tenant).await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(
		interventions().await,
		vec![("open".into(), "safety_stop".into())]
	);
	let marker: Uuid = sqlx::query_scalar(
		"SELECT (pending->>'tenant_deletion')::uuid FROM task_executions WHERE id = $1",
	)
	.bind(run)
	.fetch_one(pool)
	.await
	.unwrap();
	assert!(!marker.is_nil());
	// Change diagnostic text to confirm restore depends on the typed marker, not RunCauses.
	{
		let mut tx = d
			.federation
			.store
			.pool
			.begin(&aidash_application::tenancy::TEST_FIXTURE)
			.await
			.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::Uuid(run)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value_expr(
						reinhardt::query::Alias::new("causes"),
						reinhardt::query::Expr::cust(
							r#"jsonb_set(causes, '{current_wait,detail}', '"unrelated"'::jsonb, true)"#,
						),
					)
					.and_where(
						reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
							.eq(reinhardt::query::Expr::value(run)),
					);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	let (status, body) = d.restore(&alice, &context, &tenant).await;
	assert_eq!(status, 200, "{body}");
	let control: String = sqlx::query_scalar("SELECT control FROM task_executions WHERE id = $1")
		.bind(run)
		.fetch_one(pool)
		.await
		.unwrap();
	assert_eq!(control, "CANCELLED");
	assert_eq!(
		interventions().await,
		vec![("resolved".into(), "safety_stop".into())]
	);
	d.finish().await;
}

#[path = "deletion/purge.rs"]
mod purge;

#[path = "deletion/restoration.rs"]
mod restoration;

/// Disabling one of several enabled mappings keeps personal contents. Removing
/// the final mapping reaches the same retirement hook as leaving the Tenant.
#[rstest::rstest]
#[tokio::test]
async fn only_disabling_the_last_mapping_destroys_personal_credentials(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	let mut d = Deployment::new(runtime, open_rules()).await;
	let store = super::super::personal_credentials::configure(&mut d.federation).await;
	d.app.context.set_singleton(d.federation.clone());
	let creator = d.person("creator").await;
	let alice = d.person("alice").await;
	let alternate = d.person("alternate").await;
	let (tenant, _) = d.tenant_of(&creator, "Team").await;
	let first = d.admit(&tenant, &alice, "alice", json!(["members"])).await;
	let second = d
		.admit(&tenant, &alternate, "alice", json!(["members"]))
		.await;
	let contents = super::super::personal_credentials::seed(&d.federation, &tenant, "alice").await;
	for (context, retained) in [(first, true), (second, false)] {
		let mapping = context.rsplit(':').next().unwrap();
		let (status, body) = d
			.as_deployment_administrator(
				"POST",
				&format!("/api/dashboard/mappings/{mapping}/disable"),
				json!({"expected_revision":1}),
			)
			.await;
		assert_eq!(status, 204, "{body}");
		super::super::personal_credentials::assert_present(
			store.as_ref(),
			&tenant,
			&contents,
			retained,
		)
		.await;
	}
	d.finish().await;
}

/// Leaving stops the person's Schedules, and Tenant Deletion stops the rest;
/// a restore leaves them stopped (#557 decisions 3 and 22, ADR 0134).
#[rstest::rstest]
#[tokio::test]
async fn leaving_and_tenant_deletion_stop_schedules_and_a_restore_leaves_them_stopped(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	// Arrange: Alice and Bob each hold a Schedule in the Tenant.
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let bob = d.person("bob").await;
	let (tenant, context) = d.tenant_of(&alice, "Team").await;
	let bob_context = d.admit(&tenant, &bob, "bob", json!(["members"])).await;
	let scope = aidash_application::tenancy::TenancyScope::tenant(&tenant).unwrap();
	let thread = d
		.federation
		.store
		.create_thread(&scope, "alice", "Reports")
		.await
		.unwrap();
	let schedule = |registrant: &'static str| {
		let (tenant, pool) = (
			tenant.clone(),
			d.federation.store.pool.fixture_driver().clone(),
		);
		async move {
			let id = Uuid::new_v4();
			sqlx::query(
				"INSERT INTO duties (id, tenant, thread_id, requester, credential_id, title, mission, procedure, agent_id, agent_version, trigger, max_lateness_seconds, pause_after_failures, anchor, next_scheduled_at, next_fire_at, consecutive_failures, revision, created_at, updated_at) \
				 VALUES ($1, $2, $3, $4, $5, 'Weekly', 'Report', '', 'reporter', '1.0.0', '{\"kind\":\"interval\",\"every_seconds\":3600}', 3600, 3, now(), now() + interval '1 hour', now() + interval '1 hour', 0, 0, now(), now())",
			)
			.bind(id)
			.bind(&tenant)
			.bind(thread.id)
			.bind(registrant)
			.bind(Uuid::new_v4())
			.execute(&pool)
			.await
			.unwrap();
			id
		}
	};
	let alices = schedule("alice").await;
	let bobs = schedule("bob").await;
	let halt = |id: Uuid| {
		let pool = d.federation.store.pool.fixture_driver().clone();
		async move {
			sqlx::query_scalar::<_, Option<String>>("SELECT halt FROM duties WHERE id = $1")
				.bind(id)
				.fetch_one(&pool)
				.await
				.unwrap()
		}
	};
	// Act: Bob leaves.
	let (status, body) = d
		.as_person(
			&bob,
			"POST",
			&format!("/api/tenants/{tenant}/leave"),
			Some(&bob_context),
			Value::Null,
		)
		.await;
	// Assert: his Schedule waits for a successor at once; Alice's runs on.
	assert_eq!(status, 204, "{body}");
	assert_eq!(halt(bobs).await.as_deref(), Some("requester_left"));
	assert_eq!(halt(alices).await, None);
	// Act: the Tenant is deleted, then restored.
	let (status, body) = d.delete(&alice, &context, &tenant).await;
	assert_eq!(status, 200, "{body}");
	assert_eq!(halt(alices).await.as_deref(), Some("tenant_deleted"));
	assert_eq!(halt(bobs).await.as_deref(), Some("requester_left"));
	let (status, body) = d.restore(&alice, &context, &tenant).await;
	assert_eq!(status, 200, "{body}");
	// Assert: nothing resumes with the restore.
	assert_eq!(halt(alices).await.as_deref(), Some("tenant_deleted"));
	assert_eq!(halt(bobs).await.as_deref(), Some("requester_left"));
	d.finish().await;
}

/// A Schedule runs on its Registrant's Mapping credential, whichever
/// credential registered it: it keeps firing after the API token it was
/// registered with expires, and stops only when the Mapping is disabled
/// (#557, ADR 0134).
#[rstest::rstest]
#[tokio::test]
async fn a_schedule_runs_on_the_registrants_mapping_and_outlives_the_token_it_was_registered_with(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) {
	use aidash_server::apps::workspaces::services::duties::pass;
	// Arrange: Bob, a member, can start an Agent of the Tenant.
	let d = Deployment::new(runtime, open_rules()).await;
	let alice = d.person("alice").await;
	let bob = d.person("bob").await;
	let (tenant, context) = d.tenant_of(&alice, "Team").await;
	let bob_context = d.admit(&tenant, &bob, "bob", json!(["members"])).await;
	let name = aidash_domain::tenancy::TenantName::new(&tenant).unwrap();
	aidash_server::database::test_root(async |outside| {
		d.federation.registry.seed(outside, &name).await
	})
	.await
	.unwrap();
	let mut entries = vec![];
	for (kind, key, config) in [
		(
			"model",
			"reporter-model",
			json!({"provider":"openai_compatible","model_id":"fixture","endpoint":"http://127.0.0.1:1/v1","context_window":128000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}),
		),
		(
			"agent",
			"reporter",
			json!({"model":{"id":"reporter-model","version":"1.0.0"},"instructions":"Report","bindings":[],"remove_default":[]}),
		),
	] {
		let entry: aidash_server::registry::Entry = serde_json::from_value(json!({"id":key,"version":"1.0.0","kind":kind,"name":{"en":key},"description":{"en":"Schedule fixture"},"schema":{},"config":config})).unwrap();
		crate::common::register_entry(&d.federation.registry, &name, entry.clone()).await;
		entries.push(entry);
	}
	{
		// The Tenant's Agents may act; the people keep the initial policy.
		let authorization = aidash_server::authorization::Authorization {
			pool: d.federation.store.pool.clone(),
		};
		let snapshot = aidash_server::database::test_root(async |outside| {
			authorization.snapshot(outside, &tenant).await
		})
		.await
		.unwrap();
		let mut bundle = serde_json::to_value(&snapshot.bundle).unwrap();
		bundle["policies"].as_array_mut().unwrap().push(json!({"id":"fixture-agents","effect":"allow","subjects":{"kinds":["agent"]},"actions":["*"],"resources":{"kinds":["*"]}}));
		authorization
			.replace(
				&tenant,
				snapshot.revision,
				serde_json::from_value(bundle).unwrap(),
				"deployment_administrator",
			)
			.await
			.unwrap();
	}
	common::approve_agent(&d.federation, &tenant, &entries[1]).await;
	// Bob issues an API token through their Mapping and registers with it.
	let (status, issued) = d
		.as_person(
			&bob,
			"POST",
			&format!("/api/authorization/{tenant}/credentials"),
			Some(&bob_context),
			json!({"subject":"bob"}),
		)
		.await;
	assert_eq!(status, 200, "{issued}");
	let token = issued["token"].as_str().unwrap().to_owned();
	let token_id: Uuid = serde_json::from_value(issued["credential"]["id"].clone()).unwrap();
	let (status, thread, _) = d
		.send(
			"POST",
			"/api/threads",
			None,
			None,
			Some(&token),
			json!({"title":"Reports","request":"Prepare reports","target_kind":"node","target":{"id":common::default_node(&d.federation.store, &tenant).await.node,"version":"1"}}),
		)
		.await;
	assert_eq!(status, 200, "{thread}");
	let thread = thread["id"]
		.as_str()
		.or(thread["thread"]["id"].as_str())
		.unwrap()
		.to_owned();
	let (status, schedule, _) = d
		.send(
			"POST",
			&format!("/api/threads/{thread}/duties"),
			None,
			None,
			Some(&token),
			json!({"title":"Weekly","mission":"Report","agent":{"id":"reporter","version":"1.0.0"},"trigger":{"kind":"interval","every_seconds":3600}}),
		)
		.await;
	assert_eq!(status, 200, "{schedule}");
	let id: Uuid = serde_json::from_value(schedule["id"].clone()).unwrap();
	let pool = d.federation.store.pool.fixture_driver().clone();
	let (credential, mapping_credential): (Uuid, Uuid) = sqlx::query_as(
		"SELECT s.credential_id, m.credential_id FROM duties s JOIN dashboard_mappings m ON m.tenant = s.tenant AND m.subject = s.requester WHERE s.id = $1",
	)
	.bind(id)
	.fetch_one(&pool)
	.await
	.unwrap();
	// Assert: the Schedule holds Bob's Mapping credential, not the token's.
	assert_eq!(credential, mapping_credential);
	assert_ne!(credential, token_id);
	let make_due = || {
		let pool = pool.clone();
		async move {
			sqlx::query(
				"UPDATE duties SET anchor = now() - interval '1 day' - interval '90 seconds', next_scheduled_at = now() - interval '90 seconds', next_fire_at = now() - interval '90 seconds' WHERE id = $1",
			)
			.bind(id)
			.execute(&pool)
			.await
			.unwrap();
		}
	};
	// Act: the token expires, and the tick comes.
	sqlx::query("UPDATE authorization_credentials SET created_at = now() - interval '2 days', expires_at = now() - interval '1 minute' WHERE id = $1")
		.bind(token_id)
		.execute(&pool)
		.await
		.unwrap();
	make_due().await;
	let fired = test_root(async |outside| pass(outside, &d.federation, chrono::Utc::now()).await)
		.await
		.unwrap();
	// Assert: it fired as Bob.
	assert_eq!(fired.started.len(), 1, "{fired:?}");
	assert!(fired.stopped.is_empty(), "{fired:?}");
	// Act: an administrator disables Bob's Mapping.
	let (status, mappings) = d
		.as_person(
			&alice,
			"GET",
			&format!("/api/tenants/{tenant}/mappings"),
			Some(&context),
			Value::Null,
		)
		.await;
	assert_eq!(status, 200, "{mappings}");
	let mapping = mappings
		.as_array()
		.unwrap()
		.iter()
		.find(|mapping| mapping["subject"] == "bob")
		.unwrap()
		.clone();
	let (status, body) = d
		.as_person(
			&alice,
			"POST",
			&format!(
				"/api/tenants/{tenant}/mappings/{}/disable",
				mapping["id"].as_str().unwrap()
			),
			Some(&context),
			json!({"expected_revision": mapping["revision"]}),
		)
		.await;
	assert!((200..300).contains(&status), "{status}: {body}");
	// Assert: the Schedule waits for a successor.
	let halt: Option<String> = sqlx::query_scalar("SELECT halt FROM duties WHERE id = $1")
		.bind(id)
		.fetch_one(&pool)
		.await
		.unwrap();
	assert_eq!(halt.as_deref(), Some("requester_left"));
	d.finish().await;
}
