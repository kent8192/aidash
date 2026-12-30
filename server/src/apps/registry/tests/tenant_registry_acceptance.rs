#![allow(clippy::disallowed_methods)]
#[allow(unused_imports)]
use aidash_server_test_support::endpoint as support;
#[allow(unused_imports)]
use aidash_server_test_support::native_database;
#[allow(unused_imports)]
use aidash_server_test_support::upstream;

use aidash_application::{
	ports::registry::{AgentPluginSource, FetchedPlugin, PluginFetch, PluginImportRequest},
	registry::agent_plugin_import::AgentPluginImport,
	tenancy::TenancyScope,
};
use aidash_domain::agent_plugin::{self, AgentPluginRef, PLUGIN_SCHEMA, PluginFile};
use aidash_domain::identity::tenancy::{ADMINISTRATORS, MEMBERS, initial_policy};
use aidash_domain::policy::{Policy, ResourceSelector, Subject, SubjectKind, SubjectSelector};
use aidash_domain::tenancy::TenantName;
use aidash_server::database::fixture::PoolFixture as _;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use reinhardt::test::APIClient;
use reinhardt::test::fixtures::api_client_from_url;
use rstest::rstest;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use support::{EndpointFixture, assert_json, endpoint, tenant_root};
use uuid::Uuid;

const NODE: &str = "aidash://endpoint-test";

async fn tenant(fixture: &EndpointFixture, name: &str) {
	tenant_root(&fixture.runtime, name).await;
	let mut bundle = initial_policy(name, false).unwrap();
	for (subject, groups) in [
		("owner", vec![ADMINISTRATORS]),
		("member", vec![MEMBERS]),
		("reader", vec![]),
	] {
		bundle.subjects.insert(
			subject.into(),
			Subject {
				kind: SubjectKind::User,
				node: None,
				groups: groups.into_iter().map(str::to_owned).collect(),
				roles: BTreeSet::new(),
				attributes: json!({}),
				enabled: true,
				delegated_by: None,
			},
		);
	}
	bundle.policies.push(Policy {
		id: "reader".into(),
		effect: aidash_domain::policy::Effect::Allow,
		subjects: SubjectSelector {
			ids: ["reader".to_owned()].into(),
			..Default::default()
		},
		actions: ["registry.read".to_owned()].into(),
		resources: ResourceSelector {
			kinds: ["*".to_owned()].into(),
			ids: BTreeSet::new(),
		},
		condition: None,
	});
	aidash_application::registry::system::install_subjects(
		&mut bundle,
		&aidash_domain::nodes::NodeAddress::derived(
			fixture.runtime.config.deployment.as_str(),
			name,
		),
	);
	bundle.validate().unwrap();
	assert_json(
		fixture
			.deployment_administrator
			.post(
				&format!("/api/authorization/{name}"),
				&json!({"expected_revision":0,"bundle":bundle}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
}

async fn credential(fixture: &EndpointFixture, tenant: &str, subject: &str) -> Arc<APIClient> {
	// Credentials come from the host, never from Deployment Administrator
	// authority over the Tenant's settings (#484).
	let token = support::subject_credential(&fixture.runtime.store, tenant, subject).await;
	let client = api_client_from_url(&fixture.server.url);
	client
		.set_header("Authorization", &format!("Bearer {token}"))
		.await
		.unwrap();
	Arc::new(client)
}

fn topology(agent: &str) -> Value {
	let team: aidash_domain::topology::Topology = serde_json::from_value(json!({
		"participants":[{"id":"worker","agent":agent,"why":"the acceptance test"}],
		"threads":[],
		"entry_points":["worker"],"exit_points":["worker"],"why_entry_exit":"the acceptance test"
	}))
	.unwrap();
	let playbook = aidash_domain::playbook::Playbook::from_topology(&team, "Acceptance");
	json!({"id":"fixture-team","version":"1.0.0","kind":"playbook","name":{"en":"Fixture team"},
	"description":{"en":"Acceptance"},"schema":{},"config":playbook})
}
fn model(id: &str) -> Value {
	json!({"id":id,"version":"1.0.0","kind":"model","name":{"en":id},"description":{"en":"Acceptance"},"schema":{},
		"config":{"provider":"openai_compatible","model_id":"fixture","endpoint":"http://127.0.0.1:9/v1","context_window":128000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}})
}
fn agent(id: &str, version: &str, model: &str) -> Value {
	json!({"id":id,"version":version,"kind":"agent","name":{"en":id},"description":{"en":"Acceptance"},"schema":{},
		"config":{"model":{"id":model,"version":"1.0.0"},"instructions":"Help","bindings":[],"remove_default":[]}})
}
/// The same agent keeping the Node's default compaction Binding, which needs
/// its Decider approved first (#540).
fn with_default_compaction(mut agent: Value) -> Value {
	agent["config"]["remove_default"] = json!([]);
	agent
}
/// A single-entry catalog request for the default Node of `tenant`.
fn node_approval(tenant: &str, id: &str, version: &str, enabled: bool) -> Value {
	json!({"node":aidash_domain::nodes::NodeName::derived(tenant),"entry":{"id":id,"version":version},"enabled":enabled,"expected_revision":0})
}
/// The versions list, with the approvals of the default Node of `tenant`.
fn versions_path(tenant: &str) -> String {
	format!(
		"/api/registry/versions?node={}",
		aidash_domain::nodes::NodeName::derived(tenant)
	)
}
/// Every row of a versions list, read page by page: the built-in definitions
/// alone can fill the first page of 100.
async fn all_versions(client: &APIClient, path: &str) -> Value {
	let mut versions = Vec::new();
	let mut offset = Some(0);
	while let Some(at) = offset {
		let page = assert_json(
			client.get(&format!("{path}&offset={at}")).await.unwrap(),
			200,
		);
		versions.extend(page["versions"].as_array().unwrap().iter().cloned());
		offset = page["next_offset"].as_u64();
	}
	json!({ "versions": versions })
}
fn approval(id: &str, version: &str, enabled: bool) -> Value {
	json!({"entry":{"id":id,"version":version},"enabled":enabled,"expected_revision":0})
}

#[rstest]
#[tokio::test]
async fn registry_versions_skips_retired_kinds_without_removing_them(
	#[future] endpoint: EndpointFixture,
) {
	let fixture = endpoint.await;
	tenant(&fixture, "acme").await;
	let owner = credential(&fixture, "acme", "owner").await;
	let (status, body) = register(&owner, &model("current-fixture")).await;
	assert_eq!(status, 200, "{body}");
	let db = fixture.runtime.store.pool.fixture_driver();

	// Install a historical row before restoring the upgrade's NOT VALID check.
	let database_owner = native_database::owner_pool(db).await;
	let mut seed = aidash_server::database::scope::begin_fixture_deployment(&database_owner)
		.await
		.unwrap();
	sqlx::query("ALTER TABLE public.registry DROP CONSTRAINT registry_active_kind")
		.execute(&mut *seed)
		.await
		.unwrap();
	let retired = Query::insert()
		.into_table(Alias::new("registry"))
		.columns(["tenant", "id", "version", "kind", "metadata"].map(Alias::new))
		.values_expr(vec![
			Expr::value("acme").into(),
			Expr::value("retired-fixture").into(),
			Expr::value("1.0.0").into(),
			Expr::value("decider").into(),
			Expr::value(json!({
				"id":"retired-fixture", "version":"1.0.0", "kind":"decider",
				"name":{"en":"Historical fixture"}, "description":{"en":"Upgrade fixture"},
				"schema":{}, "config":{}
			}))
			.into(),
		])
		.unwrap()
		.to_string(PostgresQueryBuilder);
	assert_eq!(
		sqlx::query(&retired)
			.execute(&mut *seed)
			.await
			.unwrap()
			.rows_affected(),
		1
	);
	sqlx::query(include_str!(
		"../../../../migrations/registry/sql/forward/0100_registry_kind_check.sql"
	))
	.execute(&mut *seed)
	.await
	.unwrap();
	seed.commit().await.unwrap();

	let versions = all_versions(&owner, &versions_path("acme")).await;
	let entries = versions["versions"].as_array().unwrap();
	assert!(
		entries
			.iter()
			.any(|version| version["entry"]["id"] == "current-fixture")
	);
	assert!(
		entries
			.iter()
			.all(|version| version["entry"]["id"] != "retired-fixture")
	);
	let historical_kind = Query::select()
		.column(Alias::new("kind"))
		.from(Alias::new("registry"))
		.and_where(Expr::col(Alias::new("tenant")).eq("acme"))
		.and_where(Expr::col(Alias::new("id")).eq("retired-fixture"))
		.to_string(PostgresQueryBuilder);
	let kind: String = sqlx::query_scalar(&historical_kind)
		.fetch_one(db)
		.await
		.unwrap();
	assert_eq!(kind, "decider");
}

async fn register(client: &APIClient, entry: &Value) -> (u16, Value) {
	let response = client.post("/api/registry", entry, "json").await.unwrap();
	(
		response.status_code(),
		response.json_value().unwrap_or(Value::Null),
	)
}
async fn approve(client: &APIClient, tenant: &str, approvals: Value) -> (u16, Value) {
	let response = client
		.post(
			&format!("/api/authorization/{tenant}/catalog/approvals"),
			&json!({"node":aidash_domain::nodes::NodeName::derived(tenant),"approvals":approvals}),
			"json",
		)
		.await
		.unwrap();
	(
		response.status_code(),
		response.json_value().unwrap_or(Value::Null),
	)
}
async fn policy(fixture: &EndpointFixture, tenant: &str) -> Value {
	assert_json(
		fixture
			.deployment_administrator
			.get(&format!("/api/authorization/{tenant}"))
			.await
			.unwrap(),
		200,
	)
}
async fn count(fixture: &EndpointFixture, sql: &str, tenant: &str) -> i64 {
	sqlx::query_scalar::<_, i64>(sql)
		.bind(tenant)
		.fetch_one(fixture.runtime.store.pool.fixture_driver())
		.await
		.unwrap()
}

#[rstest]
#[tokio::test]
async fn a_tenant_registers_approves_and_runs_its_own_agent_without_a_deployment_administrator(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let fixture = endpoint.await;
	tenant(&fixture, "acme").await;
	let owner = credential(&fixture, "acme", "owner").await;
	// Act: two versions of one agent and its model, registered by the Tenant.
	for entry in [
		model("model"),
		with_default_compaction(agent("helper", "1.0.0", "model")),
		with_default_compaction(agent("helper", "1.1.0", "model")),
		topology("helper@1.1.0"),
	] {
		let (status, body) = register(&owner, &entry).await;
		assert_eq!(status, 200, "{body}");
	}
	let (refused, message) =
		approve(&owner, "acme", json!([approval("helper", "1.1.0", true)])).await;
	let (approved, bindings) = approve(
		&owner,
		"acme",
		json!([
			approval("helper", "1.1.0", true),
			approval("model", "1.0.0", true),
			approval("fixture-team", "1.0.0", true)
		]),
	)
	.await;
	let response = owner
		.post(
			"/api/threads",
			&json!({
				"request":"Use my agent",
				"playbooks":[{"id":"fixture-team","version":"1.0.0"}],
				"playbook_use":"as_written",
				"task_model":{"model":{"id":"model","version":"1.0.0"}}
			}),
			"json",
		)
		.await
		.unwrap();
	// Assert
	assert_eq!(refused, 400, "{message}");
	assert!(
		message
			.to_string()
			.contains("CATALOG_DEPENDENCY_UNAPPROVED"),
		"{message}"
	);
	assert_eq!(approved, 200, "{bindings}");
	let subject = &policy(&fixture, "acme").await["bundle"]["subjects"][format!(
		"{NODE}/{}/agents/helper@1.1.0",
		aidash_domain::nodes::NodeName::derived("acme")
	)];
	assert_eq!(subject["kind"], "agent");
	assert_eq!(subject["groups"], json!([MEMBERS]));
	assert!(
		subject.get("delegated_by").is_none_or(Value::is_null),
		"{subject}"
	);
	assert_eq!(response.status_code(), 200, "{}", response.text());
	let versions = all_versions(&owner, &versions_path("acme")).await;
	let unapproved = versions["versions"]
		.as_array()
		.unwrap()
		.iter()
		.find(|version| {
			version["entry"]["id"] == "helper" && version["entry"]["version"] == "1.0.0"
		})
		.unwrap();
	assert_eq!(unapproved["approval"], Value::Null);
	assert_eq!(unapproved["needs_approval"], true);
}

#[rstest]
#[tokio::test]
async fn the_versions_list_reports_the_approvals_of_the_node_it_names(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let fixture = endpoint.await;
	tenant(&fixture, "acme").await;
	let owner = credential(&fixture, "acme", "owner").await;
	assert_eq!(register(&owner, &model("model")).await.0, 200);
	assert_eq!(
		register(&owner, &agent("assistant", "1.0.0", "model"))
			.await
			.0,
		200
	);
	// A Node-scoped approval stays on its Node; a Deployment-wide one would be
	// copied to the new Node (#873). A model approval always spans every Node
	// (#1154), so the Node-scoped one is the Agent's.
	let mut node_scoped = approval("assistant", "1.0.0", true);
	node_scoped["scope"] = json!("node");
	assert_eq!(
		approve(
			&owner,
			"acme",
			json!([approval("model", "1.0.0", true), node_scoped])
		)
		.await
		.0,
		200
	);
	// Nodes are administered by a Tenant Administrator Mapping in a browser (#484).
	let administrator = support::browser_mapping(&fixture, "acme", "owner").await;
	let (status, second) = administrator
		.send("POST", "/api/tenants/acme/nodes", json!({"label":"Second"}))
		.await;
	assert_eq!(status, 201, "{second}");
	let second = second["name"].as_str().unwrap();
	let approval_of = |listed: &Value| {
		listed["versions"]
			.as_array()
			.unwrap()
			.iter()
			.find(|version| version["entry"]["id"] == "assistant")
			.unwrap_or_else(|| panic!("the Agent is listed: {listed}"))["approval"]
			.clone()
	};
	// Act
	let default = all_versions(&owner, &versions_path("acme")).await;
	let other = all_versions(&owner, &format!("/api/registry/versions?node={second}")).await;
	let missing = owner.get("/api/registry/versions").await.unwrap();
	// Assert
	assert_eq!(approval_of(&default)["enabled"], true, "{default}");
	assert_eq!(
		approval_of(&other),
		Value::Null,
		"a new Node starts without the other Node's Node-scoped approvals: {other}"
	);
	assert_eq!(missing.status_code(), 400, "{}", missing.text());
	// Selecting a Node outside this Tenant must not fabricate approval subjects.
	tenant(&fixture, "other").await;
	for node in [
		aidash_domain::nodes::NodeName::derived("other"),
		aidash_domain::nodes::NodeName::derived("unowned"),
	] {
		let response = owner
			.get(&format!("/api/registry/versions?node={node}"))
			.await
			.unwrap();
		assert_eq!(response.status_code(), 404, "{}", response.text());
	}
}

#[rstest]
#[tokio::test]
async fn another_tenant_cannot_read_reference_or_approve_the_definition(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let fixture = endpoint.await;
	tenant(&fixture, "acme").await;
	tenant(&fixture, "globex").await;
	let acme = credential(&fixture, "acme", "owner").await;
	let globex = credential(&fixture, "globex", "owner").await;
	assert_eq!(register(&acme, &model("model")).await.0, 200);
	assert_eq!(
		approve(&acme, "acme", json!([approval("model", "1.0.0", true)]))
			.await
			.0,
		200
	);
	// Act
	let read = globex
		.get("/api/registry/model/1.0.0")
		.await
		.unwrap()
		.status_code();
	let (reference, _) = register(&globex, &agent("helper", "1.0.0", "model")).await;
	let (approval_status, _) =
		approve(&globex, "globex", json!([approval("model", "1.0.0", true)])).await;
	let cross = globex
		.post(
			"/api/authorization/acme/catalog",
			&node_approval("acme", "model", "1.0.0", false),
			"json",
		)
		.await
		.unwrap()
		.status_code();
	let listed = all_versions(&globex, &versions_path("globex")).await;
	// Assert
	assert_ne!(read, 200);
	assert_ne!(reference, 200);
	assert_ne!(approval_status, 200);
	assert_eq!(cross, 403);
	assert!(
		listed["versions"]
			.as_array()
			.unwrap()
			.iter()
			.all(|version| version["entry"]["id"] != "model"),
		"{listed}"
	);
	assert_eq!(
		count(
			&fixture,
			"SELECT count(*) FROM registry WHERE tenant = $1 AND id = 'model'",
			"globex"
		)
		.await,
		0
	);
	assert_eq!(register(&globex, &model("model")).await.0, 200);
}

#[rstest]
#[tokio::test]
async fn idempotency_keys_belong_to_a_tenant_and_a_replay_decides_again(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let fixture = endpoint.await;
	tenant(&fixture, "acme").await;
	tenant(&fixture, "globex").await;
	let acme = credential(&fixture, "acme", "owner").await;
	let globex = credential(&fixture, "globex", "owner").await;
	let key = Uuid::new_v4().to_string();
	let unnamed = json!({"id":"","version":"1.0.0","kind":"skill","name":{"en":"Skill"},"description":{"en":"Acceptance"},"schema":{},"config":{"instructions":"Follow"}});
	for client in [&acme, &globex] {
		client.set_header("Idempotency-Key", &key).await.unwrap();
	}
	// Act
	let (first, created) = register(&acme, &unnamed).await;
	let (other_tenant, elsewhere) = register(&globex, &unnamed).await;
	let (replayed, again) = register(&acme, &unnamed).await;
	let mut changed = unnamed.clone();
	changed["config"]["instructions"] = json!("Changed");
	let (conflict, _) = register(&acme, &changed).await;
	let reader = credential(&fixture, "acme", "reader").await;
	reader.set_header("Idempotency-Key", &key).await.unwrap();
	let (denied, _) = register(&reader, &unnamed).await;
	// Assert
	assert_eq!(first, 200, "{created}");
	assert_eq!(other_tenant, 200, "{elsewhere}");
	assert_eq!(replayed, 200);
	assert_eq!(again["id"], created["id"]);
	assert_ne!(elsewhere["id"], Value::Null);
	assert_eq!(conflict, 409);
	assert_eq!(denied, 403);
}

#[rstest]
#[tokio::test]
async fn a_denied_write_leaves_no_definition_request_approval_or_event(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let fixture = endpoint.await;
	tenant(&fixture, "acme").await;
	let reader = credential(&fixture, "acme", "reader").await;
	let member = credential(&fixture, "acme", "member").await;
	reader
		.set_header("Idempotency-Key", &Uuid::new_v4().to_string())
		.await
		.unwrap();
	// Act
	let (registration, _) = register(&reader, &model("model")).await;
	let (registered, _) = register(&member, &model("model")).await;
	let (approval_status, _) =
		approve(&member, "acme", json!([approval("model", "1.0.0", true)])).await;
	let deployment = fixture
		.deployment_administrator
		.post("/api/registry", &model("other"), "json")
		.await
		.unwrap()
		.status_code();
	// Assert
	assert_eq!(registration, 403);
	assert_eq!(registered, 200);
	assert_eq!(approval_status, 403);
	assert_eq!(deployment, 403);
	assert_eq!(
		count(
			&fixture,
			"SELECT count(*) FROM registry_requests WHERE tenant = $1",
			"acme"
		)
		.await,
		0
	);
	assert_eq!(
		count(
			&fixture,
			"SELECT count(*) FROM authorization_catalog WHERE tenant = $1",
			"acme"
		)
		.await,
		0
	);
	assert_eq!(
		count(
			&fixture,
			"SELECT count(*) FROM registry WHERE tenant = $1 AND id = 'other'",
			"acme"
		)
		.await,
		0
	);
	assert!(
		count(
			&fixture,
			"SELECT count(*) FROM authorization_decisions WHERE tenant = $1 AND NOT (decision->>'allowed')::boolean",
			"acme",
		)
		.await
			>= 2
	);
}

#[rstest]
#[tokio::test]
async fn a_sandboxed_built_in_is_usable_only_after_the_tenant_approves_it(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let fixture = endpoint.await;
	tenant(&fixture, "acme").await;
	let owner = credential(&fixture, "acme", "owner").await;
	let versions = all_versions(&owner, &versions_path("acme")).await;
	let bundle = versions["versions"]
		.as_array()
		.unwrap()
		.iter()
		.find(|version| version["entry"]["id"] == "aidash.bundle.apply_patch")
		.unwrap_or_else(|| panic!("the Deployment offers Apply Patch: {versions}"))
		.clone();
	assert_eq!(bundle["needs_approval"], true);
	assert_eq!(bundle["approval"], Value::Null);
	// Act
	let (alone, refusal) = approve(
		&owner,
		"acme",
		json!([approval("aidash.bundle.apply_patch", "1.1.0", true)]),
	)
	.await;
	let (closure, _) = approve(
		&owner,
		"acme",
		json!([
			approval("aidash.bundle.apply_patch", "1.1.0", true),
			approval("aidash.apply_patch", "1.1.0", true)
		]),
	)
	.await;
	// Assert
	assert_eq!(alone, 400, "{refusal}");
	assert_eq!(closure, 200);
}

#[rstest]
#[tokio::test]
async fn agent_groups_need_group_authority_and_approval_never_restores_a_disabled_agent(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange: a member holding `catalog.approve` but not `subject.group.update`.
	let fixture = endpoint.await;
	tenant(&fixture, "acme").await;
	let owner = credential(&fixture, "acme", "owner").await;
	assert_eq!(register(&owner, &model("model")).await.0, 200);
	assert_eq!(
		register(&owner, &agent("helper", "1.0.0", "model")).await.0,
		200
	);
	assert_eq!(
		approve(&owner, "acme", json!([approval("model", "1.0.0", true)]))
			.await
			.0,
		200
	);
	let mut document = policy(&fixture, "acme").await;
	let revision = document["revision"].as_i64().unwrap();
	document["bundle"]["policies"]
		.as_array_mut()
		.unwrap()
		.push(json!({
			"id":"approver","effect":"allow","subjects":{"ids":["member"]},
			"actions":["catalog.approve"],"resources":{"kinds":["*"]}
		}));
	assert_json(
		fixture
			.deployment_administrator
			.post(
				"/api/authorization/acme",
				&json!({"expected_revision":revision,"bundle":document["bundle"]}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	let member = credential(&fixture, "acme", "member").await;
	let mut elevated = approval("helper", "1.0.0", true);
	elevated["groups"] = json!([ADMINISTRATORS]);
	// Act
	let (named, _) = approve(&member, "acme", json!([elevated])).await;
	let (defaulted, _) = approve(&member, "acme", json!([approval("helper", "1.0.0", true)])).await;
	let subject = format!(
		"{NODE}/{}/agents/helper@1.0.0",
		aidash_domain::nodes::NodeName::derived("acme")
	);
	let mut document = policy(&fixture, "acme").await;
	let revision = document["revision"].as_i64().unwrap();
	document["bundle"]["subjects"][&subject]["enabled"] = json!(false);
	assert_json(
		fixture
			.deployment_administrator
			.post(
				"/api/authorization/acme",
				&json!({"expected_revision":revision,"bundle":document["bundle"]}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	let withdrawn = owner
		.post(
			"/api/authorization/acme/catalog",
			&json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"helper","version":"1.0.0"},"enabled":false,"expected_revision":1}),
			"json",
		)
		.await
		.unwrap()
		.status_code();
	let restored = owner
		.post(
			"/api/authorization/acme/catalog",
			&json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":"helper","version":"1.0.0"},"enabled":true,"expected_revision":2}),
			"json",
		)
		.await
		.unwrap()
		.status_code();
	// Assert
	assert_eq!(named, 403);
	assert_eq!(defaulted, 200);
	assert_eq!(withdrawn, 200);
	assert_eq!(restored, 200);
	let after = &policy(&fixture, "acme").await["bundle"]["subjects"][&subject];
	assert_eq!(after["groups"], json!([MEMBERS]));
	assert_eq!(after["enabled"], false);
}

#[rstest]
#[tokio::test]
async fn the_versions_list_decides_each_version_and_shows_agent_subjects_to_approvers(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange: the reader may read the Registry except one model.
	let fixture = endpoint.await;
	tenant(&fixture, "acme").await;
	let owner = credential(&fixture, "acme", "owner").await;
	for entry in [
		model("open"),
		model("secret"),
		agent("helper", "1.0.0", "open"),
	] {
		assert_eq!(register(&owner, &entry).await.0, 200);
	}
	assert_eq!(
		approve(
			&owner,
			"acme",
			json!([
				approval("helper", "1.0.0", true),
				approval("open", "1.0.0", true)
			])
		)
		.await
		.0,
		200
	);
	let mut document = policy(&fixture, "acme").await;
	let revision = document["revision"].as_i64().unwrap();
	document["bundle"]["policies"]
		.as_array_mut()
		.unwrap()
		.push(json!({
			"id":"hide-secret","effect":"deny","subjects":{"ids":["reader"]},
			"actions":["registry.read"],"resources":{"kinds":["model"],"ids":["secret"]}
		}));
	document["bundle"]["policies"]
		.as_array_mut()
		.unwrap()
		.push(json!({
			"id":"approve-registry","effect":"allow","subjects":{"ids":["member"]},
			"actions":["catalog.approve"],"resources":{"kinds":["registry"]}
		}));
	assert_json(
		fixture
			.deployment_administrator
			.post(
				"/api/authorization/acme",
				&json!({"expected_revision":revision,"bundle":document["bundle"]}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	let reader = credential(&fixture, "acme", "reader").await;
	let member = credential(&fixture, "acme", "member").await;
	// Act
	let read = all_versions(&reader, &versions_path("acme")).await;
	let approving = all_versions(&member, &versions_path("acme")).await;
	let administered = all_versions(&owner, &versions_path("acme")).await;
	// Assert
	let find = |page: &Value, id: &str| {
		page["versions"]
			.as_array()
			.unwrap()
			.iter()
			.find(|version| version["entry"]["id"] == id)
			.cloned()
	};
	assert!(find(&read, "open").is_some(), "{read}");
	assert!(find(&read, "secret").is_none(), "{read}");
	assert_eq!(find(&read, "helper").unwrap()["subject"], Value::Null);
	assert_eq!(
		find(&approving, "helper").unwrap()["subject"]["groups"],
		json!([MEMBERS])
	);
	assert!(find(&administered, "secret").is_some());
	assert_eq!(
		find(&administered, "helper").unwrap()["subject"]["groups"],
		json!([MEMBERS])
	);
}

/// An MCP server over streamable HTTP that lists one tool per kind of
/// annotation: a read-only hint, a write hint and none. It counts the requests
/// it receives.
async fn mcp_server(
	requests: Arc<std::sync::atomic::AtomicUsize>,
) -> reinhardt::test::fixtures::server::TestServerGuard {
	let router = reinhardt::test::stub::StubRouter::new()
		.route(
			"/mcp",
			http::Method::POST,
			upstream::reply(move |request: reinhardt::Request| {
				requests.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
				async move {
					let message = request.json::<Value>().unwrap();
					let result = match message["method"].as_str().unwrap() {
						"initialize" => json!({
							"protocolVersion": message["params"]["protocolVersion"],
							"capabilities": {"tools": {}},
							"serverInfo": {"name": "fixture", "version": "1.0.0"}
						}),
						"tools/list" => json!({"tools": [
							{"name":"lookup","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":true}},
							{"name":"write","inputSchema":{"type":"object"},"annotations":{"readOnlyHint":false}},
							{"name":"plain","inputSchema":{"type":"object"}}
						]}),
						_ => return reinhardt::Response::new(reinhardt::StatusCode::ACCEPTED),
					};
					reinhardt::Response::ok()
						.with_json(&json!({"jsonrpc":"2.0","id":message["id"],"result":result}))
						.unwrap()
				}
			}),
		)
		.into_server_router();
	upstream::upstream(Arc::new(router)).await
}

#[rstest]
#[tokio::test]
async fn an_mcp_tool_hint_needs_registry_create_and_stores_nothing(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange: the owner may register definitions, the reader only reads them.
	let fixture = endpoint.await;
	tenant(&fixture, "acme").await;
	let owner = credential(&fixture, "acme", "owner").await;
	let reader = credential(&fixture, "acme", "reader").await;
	let requests = Arc::<std::sync::atomic::AtomicUsize>::default();
	let server = mcp_server(requests.clone()).await;
	let mcp = format!("{}/mcp", server.url);
	let unreachable_endpoint = "http://127.0.0.1:1/mcp";
	// The Deployment permits these private origins; nothing else is reachable.
	for endpoint in [&mcp, unreachable_endpoint] {
		fixture
			.runtime
			.store
			.keyless
			.permit_origin_of(endpoint)
			.unwrap();
	}
	let hint = |client: Arc<APIClient>, endpoint: String, tool: &'static str| async move {
		client
			.post(
				"/api/registry/mcp-tool-hint",
				&json!({"endpoint": endpoint, "tool_name": tool}),
				"json",
			)
			.await
			.unwrap()
	};
	let stored = all_versions(&owner, &versions_path("acme")).await;
	// Act
	let read_only = hint(owner.clone(), mcp.clone(), "lookup").await;
	let writes = hint(owner.clone(), mcp.clone(), "write").await;
	let unannotated = hint(owner.clone(), mcp.clone(), "plain").await;
	let unlisted = hint(owner.clone(), mcp.clone(), "missing").await;
	let not_http = hint(owner.clone(), "ftp://example.com/mcp".into(), "lookup").await;
	let unreachable = hint(owner.clone(), unreachable_endpoint.into(), "lookup").await;
	let reading_only = hint(reader, mcp.clone(), "lookup").await;
	let administrator = hint(
		fixture.deployment_administrator.clone(),
		mcp.clone(),
		"lookup",
	)
	.await;
	let anonymous = hint(fixture.anonymous.clone(), mcp, "lookup").await;
	// Assert
	assert_eq!(assert_json(read_only, 200), json!({"read_only_hint": true}));
	assert_eq!(assert_json(writes, 200), json!({"read_only_hint": false}));
	assert_eq!(
		assert_json(unannotated, 200),
		json!({"read_only_hint": null})
	);
	assert_eq!(
		assert_json(unlisted, 400)["error"],
		"the MCP server lists no tool with that name"
	);
	assert_json(not_http, 400);
	assert_eq!(
		assert_json(unreachable, 400)["error"],
		"the MCP server could not be read",
		"a refused connection must not describe the network behind the URL"
	);
	assert_eq!(reading_only.status_code(), 403, "{}", reading_only.text());
	assert_eq!(administrator.status_code(), 403, "{}", administrator.text());
	assert_eq!(anonymous.status_code(), 401, "{}", anonymous.text());
	assert_eq!(
		all_versions(&owner, &versions_path("acme")).await,
		stored,
		"reading a hint registers and approves nothing"
	);
}

/// The endpoint is the owner's choice and nothing approves it first, so the
/// server reaches only public addresses and the Deployment's permitted origins
/// (ADR 0036), and a refusal reads like an unreachable server.
#[rstest]
#[tokio::test]
async fn an_mcp_tool_hint_reaches_no_private_address_the_deployment_does_not_permit(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange: a loopback MCP server that no permitted origin names.
	let fixture = endpoint.await;
	tenant(&fixture, "acme").await;
	let owner = credential(&fixture, "acme", "owner").await;
	let requests = Arc::<std::sync::atomic::AtomicUsize>::default();
	let server = mcp_server(requests.clone()).await;
	let port = server.url.rsplit(':').next().unwrap().to_owned();
	let aimed = [
		format!("{}/mcp", server.url),
		format!("http://localhost:{port}/mcp"),
		"http://10.0.0.1/mcp".to_owned(),
		"http://169.254.169.254/mcp".to_owned(),
		"http://[::1]/mcp".to_owned(),
	];
	// Act
	let mut refused = Vec::new();
	for endpoint in &aimed {
		let response = owner
			.post(
				"/api/registry/mcp-tool-hint",
				&json!({"endpoint": endpoint, "tool_name": "lookup"}),
				"json",
			)
			.await
			.unwrap();
		refused.push((endpoint, response));
	}
	// Assert
	for (endpoint, response) in refused {
		assert_eq!(
			assert_json(response, 400)["error"],
			"the MCP server could not be read",
			"{endpoint}: a refused address must read like an unreachable server"
		);
	}
	assert_eq!(
		requests.load(std::sync::atomic::Ordering::SeqCst),
		0,
		"the MCP server received a request from an address the Deployment does not permit"
	);
}

#[rstest]
#[tokio::test]
async fn a_changed_read_only_declaration_needs_a_new_version(#[future] endpoint: EndpointFixture) {
	// Arrange
	let fixture = endpoint.await;
	tenant(&fixture, "acme").await;
	let owner = credential(&fixture, "acme", "owner").await;
	let tool = |version: &str, replay: &str| {
		json!({"id":"lookup","version":version,"kind":"tool","name":{"en":"Lookup"},"description":{"en":"Acceptance"},
			"schema":{"type":"object"},
			"config":{"registry_deployment":NODE,"provider":"integration.http@1","operation":"invoke","default_alias":"lookup",
				"tier":"integration","narrow":{},
				"transport":{"transport":"http","endpoint":"https://example.com/lookup","replay":replay}}})
	};
	// Act
	let (first, first_body) = register(&owner, &tool("1.0.0", "unsafe")).await;
	let (declared, declared_body) = register(&owner, &tool("1.0.0", "read_only")).await;
	let (next, next_body) = register(&owner, &tool("1.1.0", "read_only")).await;
	let (repeated, _) = register(&owner, &tool("1.0.0", "unsafe")).await;
	// Assert
	assert_eq!(first, 200, "{first_body}");
	assert_eq!(declared, 409, "{declared_body}");
	assert!(
		declared_body.to_string().contains("immutable"),
		"{declared_body}"
	);
	assert_eq!(next, 200, "{next_body}");
	assert_eq!(repeated, 200, "the unchanged version still registers again");
}

const PLUGIN_SOURCE: &str =
	"https://github.com/acme/tools/tree/0123456789abcdef0123456789abcdef01234567";

fn plugin_files() -> Vec<PluginFile> {
	let file = |path: &str, text: &str| PluginFile {
		path: path.to_owned(),
		bytes: text.as_bytes().to_vec(),
	};
	vec![
		file(
			"plugin.json",
			&json!({"$schema":PLUGIN_SCHEMA,"name":"tools","version":"1.0.0"}).to_string(),
		),
		file(
			"skills/review/SKILL.md",
			"---\nname: review\ndescription: Reviews a diff.\n---\n\nRead the diff first.\n",
		),
		file("skills/review/references/guide.md", "Guide."),
		file("assets/logo.bin", "\u{0}binary"),
	]
}

/// A source that serves one fixed answer and counts how often it is asked.
struct FixedSource {
	answer: PluginFetch,
	calls: Arc<AtomicUsize>,
}

#[async_trait::async_trait]
impl AgentPluginSource for FixedSource {
	async fn fetch(&self, _: PluginImportRequest) -> aidash_application::Result<PluginFetch> {
		self.calls.fetch_add(1, Ordering::SeqCst);
		Ok(self.answer.clone())
	}
}

fn fetched(files: Vec<PluginFile>, source: &str, denied: &[&str]) -> PluginFetch {
	PluginFetch::Fetched(FetchedPlugin {
		entitlement_expires_at: None,
		root: "plugins/tools".into(),
		source: source.to_owned(),
		files,
		denied: denied.iter().map(|path| (*path).to_owned()).collect(),
	})
}

fn import_request() -> PluginImportRequest {
	PluginImportRequest {
		url: "https://github.com/acme/tools".into(),
		plugin_path: None,
	}
}

async fn actor(
	fixture: &EndpointFixture,
	tenant: &str,
	subject: &str,
) -> aidash_server::authorization::identity::Actor {
	// Credentials come from the host, never from Deployment Administrator
	// authority over the Tenant's settings (#484).
	let token = support::subject_credential(&fixture.runtime.store, tenant, subject).await;
	aidash_server::database::test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: fixture.runtime.store.pool.clone(),
		}
		.authenticate(outside, &token)
		.await
	})
	.await
	.unwrap()
}

async fn import_plugin(
	fixture: &EndpointFixture,
	tenant: &str,
	subject: &str,
	answer: PluginFetch,
) -> (
	aidash_server::Result<
		aidash_server::apps::registry::serializers::agent_plugin_import::AgentPluginImportResult,
	>,
	usize,
) {
	let calls = Arc::new(AtomicUsize::new(0));
	let source = AgentPluginImport::new(Arc::new(FixedSource {
		answer,
		calls: calls.clone(),
	}));
	let result = aidash_server::apps::registry::services::agent_plugin_import::import(
		&fixture.runtime,
		&source,
		actor(fixture, tenant, subject).await,
		import_request(),
	)
	.await;
	(result, calls.load(Ordering::SeqCst))
}

fn plugin_agent(id: &str, instructions: &str, plugins: &[AgentPluginRef]) -> Value {
	let mut entry = agent(id, "1.0.0", "model");
	entry["config"]["instructions"] = json!(instructions);
	entry["config"]["agent_plugins"] = json!(plugins);
	entry
}

async fn copies(fixture: &EndpointFixture, tenant: &str) -> i64 {
	count(
		fixture,
		"SELECT count(*) FROM agent_plugin_copies WHERE tenant = $1",
		tenant,
	)
	.await
}

#[rstest]
#[tokio::test]
async fn an_import_keeps_one_immutable_copy_per_digest_and_only_for_a_caller_who_may_register(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let fixture = endpoint.await;
	tenant(&fixture, "acme").await;
	tenant(&fixture, "globex").await;
	let files = plugin_files();
	let loaded = agent_plugin::load(&files).unwrap();
	let later_commit =
		"https://github.com/acme/tools/tree/89abcdef0123456789abcdef0123456789abcdef";
	// Act
	let (denied, denied_calls) = import_plugin(
		&fixture,
		"acme",
		"reader",
		fetched(files.clone(), PLUGIN_SOURCE, &[]),
	)
	.await;
	let (first, _) = import_plugin(
		&fixture,
		"acme",
		"owner",
		fetched(files.clone(), PLUGIN_SOURCE, &["hooks/run.sh"]),
	)
	.await;
	let (again, _) = import_plugin(
		&fixture,
		"acme",
		"owner",
		fetched(files.clone(), later_commit, &[]),
	)
	.await;
	let (chosen, _) = import_plugin(
		&fixture,
		"acme",
		"owner",
		PluginFetch::Choose(vec!["plugins/a".into(), "plugins/b".into()]),
	)
	.await;
	let (elsewhere, _) = import_plugin(
		&fixture,
		"globex",
		"owner",
		fetched(files.clone(), later_commit, &[]),
	)
	.await;
	// Assert: a subject without registry.create causes no fetch and stores nothing.
	assert!(matches!(&denied, Err(error) if error.is_forbidden()));
	assert_eq!(denied_calls, 0);
	// The import returns the reference the Agent definition pins.
	let first = first.unwrap();
	assert_eq!(first.plugins, vec!["plugins/tools"]);
	let selected = first.selected.unwrap();
	assert_eq!(
		selected.reference,
		AgentPluginRef::of(&loaded, PLUGIN_SOURCE)
	);
	assert_eq!(selected.denied, vec!["hooks/run.sh"]);
	// A second import of the same files keeps the stored copy and its source.
	let again = again.unwrap().selected.unwrap();
	assert_eq!(again.reference, selected.reference);
	assert_eq!(copies(&fixture, "acme").await, 1);
	// A repository with several plugins stores nothing.
	let chosen = chosen.unwrap();
	assert_eq!(chosen.plugins, vec!["plugins/a", "plugins/b"]);
	assert!(chosen.selected.is_none());
	assert_eq!(copies(&fixture, "acme").await, 1);
	// Another Tenant keeps its own copy, under its own source.
	let elsewhere = elsewhere.unwrap().selected.unwrap();
	assert_eq!(elsewhere.reference.digest, selected.reference.digest);
	assert_eq!(elsewhere.reference.source, later_commit);
	assert_eq!(copies(&fixture, "globex").await, 1);
	// The row keeps the plugin, every fetched file (text or base64, in path order) and the
	// denied paths of the import that stored it.
	let stored: (Value, Value, Value) = sqlx::query_as(
		"SELECT plugin, files, denied FROM agent_plugin_copies WHERE tenant = 'acme'",
	)
	.fetch_one(fixture.runtime.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(stored.0, serde_json::to_value(&loaded).unwrap());
	assert_eq!(
		stored.1,
		json!([
			{"path":"assets/logo.bin","encoding":"base64","content":"AGJpbmFyeQ=="},
			{"path":"plugin.json","encoding":"utf8","content":String::from_utf8(files[0].bytes.clone()).unwrap()},
			{"path":"skills/review/SKILL.md","encoding":"utf8","content":String::from_utf8(files[1].bytes.clone()).unwrap()},
			{"path":"skills/review/references/guide.md","encoding":"utf8","content":"Guide."}
		])
	);
	assert_eq!(stored.2, json!(["hooks/run.sh"]));
}

#[rstest]
#[tokio::test]
async fn registration_reads_the_stored_copy_and_another_tenant_cannot(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let fixture = endpoint.await;
	tenant(&fixture, "acme").await;
	tenant(&fixture, "globex").await;
	let acme = credential(&fixture, "acme", "owner").await;
	let globex = credential(&fixture, "globex", "owner").await;
	for client in [&acme, &globex] {
		assert_eq!(register(client, &model("model")).await.0, 200);
	}
	let (imported, _) = import_plugin(
		&fixture,
		"acme",
		"owner",
		fetched(plugin_files(), PLUGIN_SOURCE, &[]),
	)
	.await;
	let reference = imported.unwrap().selected.unwrap().reference;
	let mut changed = reference.clone();
	changed.skills.push("deploy".into());
	let mut missing = reference.clone();
	missing.digest = format!("sha256:{}", "0".repeat(64));
	// Act
	let (registered, body) = register(
		&acme,
		&plugin_agent("tooled", "Help", std::slice::from_ref(&reference)),
	)
	.await;
	let (without_instructions, skills_only) = register(
		&acme,
		&plugin_agent("skills-only", "", std::slice::from_ref(&reference)),
	)
	.await;
	let (changed_status, changed_body) =
		register(&acme, &plugin_agent("changed", "Help", &[changed])).await;
	let (missing_status, missing_body) =
		register(&acme, &plugin_agent("missing", "Help", &[missing])).await;
	let (foreign_status, foreign_body) = register(
		&globex,
		&plugin_agent("foreign", "Help", std::slice::from_ref(&reference)),
	)
	.await;
	let digest = reference.digest.clone();
	let read = |tenant: &'static str| {
		let pool = fixture.runtime.store.pool.clone();
		let digest = digest.clone();
		async move {
			let mut tx = pool
				.begin(&TenancyScope::Tenant(TenantName::new(tenant).unwrap()))
				.await
				.unwrap();
			let stored =
				aidash_server::apps::registry::repositories::agent_plugins::get(&mut *tx, &digest)
					.await
					.unwrap();
			tx.rollback().await.unwrap();
			stored
		}
	};
	let (owned, foreign) = (read("acme").await, read("globex").await);
	// The Registry's own scope (the ORM path) decides the same way.
	let mut entry = plugin_agent("orm", "Help", std::slice::from_ref(&reference));
	entry["config"]["exposure"] = json!({"version":"deferred@1"});
	let entry: aidash_server::registry::Entry = serde_json::from_value(entry).unwrap();
	let orm_owned = aidash_server::database::test_root(async |outside| {
		fixture
			.runtime
			.registry
			.validate_references(outside, &TenantName::new("acme").unwrap(), &entry)
			.await
	})
	.await;
	let orm_foreign = aidash_server::database::test_root(async |outside| {
		fixture
			.runtime
			.registry
			.validate_references(outside, &TenantName::new("globex").unwrap(), &entry)
			.await
	})
	.await;
	// Assert
	assert_eq!(registered, 200, "{body}");
	assert_eq!(
		body["config"]["agent_plugins"][0]["digest"],
		json!(reference.digest)
	);
	// A plugin's Skills are loaded on demand, so they are not the Agent's instructions (ADR 0250).
	assert_eq!(without_instructions, 400, "{skills_only}");
	assert!(
		skills_only.to_string().contains("eager Skill Binding"),
		"{skills_only}"
	);
	assert_eq!(changed_status, 409, "{changed_body}");
	assert!(
		changed_body.to_string().contains("AGENT_PLUGIN_CHANGED"),
		"{changed_body}"
	);
	assert_eq!(missing_status, 400, "{missing_body}");
	assert!(
		missing_body.to_string().contains("AGENT_PLUGIN_MISSING"),
		"{missing_body}"
	);
	assert_eq!(foreign_status, 400, "{foreign_body}");
	assert!(
		foreign_body.to_string().contains("AGENT_PLUGIN_MISSING"),
		"{foreign_body}"
	);
	assert_eq!(owned.unwrap().plugin.digest, reference.digest);
	assert!(foreign.is_none());
	orm_owned.unwrap();
	assert!(orm_foreign.is_err());
}

#[rstest]
#[tokio::test]
async fn plugin_import_refuses_unpermitted_servers_before_persisting_the_copy(
	#[future] endpoint: EndpointFixture,
) {
	let fixture = endpoint.await;
	tenant(&fixture, "plugins").await;
	for (n, endpoint) in ["https://10.0.0.5/mcp", "http://127.0.0.1/mcp"]
		.into_iter()
		.enumerate()
	{
		let mut files = plugin_files();
		files.push(PluginFile {path:"mcp.json".into(), bytes:json!({"$schema":agent_plugin::MCP_SCHEMA,"mcpServers":{"remote":{"type":"streamable-http","url":endpoint}}}).to_string().into_bytes()});
		let (result, calls) = import_plugin(
			&fixture,
			"plugins",
			"owner",
			fetched(
				files.clone(),
				"https://github.com/acme/tools/tree/0123456789012345678901234567890123456789",
				&[],
			),
		)
		.await;
		assert_eq!(calls, 1);
		assert!(
			matches!(result,Err(aidash_server::Error::Invalid(ref message)) if message.contains("AGENT_PLUGIN_SERVER_FORBIDDEN")),
			"{result:?}"
		);
		assert_eq!(copies(&fixture, "plugins").await, n as i64);
		fixture
			.runtime
			.store
			.keyless
			.permit_origin_of(endpoint)
			.unwrap();
		let (result, _) = import_plugin(
			&fixture,
			"plugins",
			"owner",
			fetched(
				files,
				"https://github.com/acme/tools/tree/0123456789012345678901234567890123456789",
				&[],
			),
		)
		.await;
		assert!(result.is_ok(), "{result:?}");
	}
	assert_eq!(copies(&fixture, "plugins").await, 2);
}

// Real import + persisted Recall + real claim admission. The stopped upstream
// and removed Connection cannot clear a learned stop or cancel an admitted Run.
#[rstest]
#[tokio::test]
async fn marketplace_copy_is_local_and_recall_survives_disconnect(
	#[future] endpoint: EndpointFixture,
) {
	use aidash_domain::marketplace::distribution::{Artifact, Recall};
	use base64::{Engine as _, engine::general_purpose::STANDARD};
	use reinhardt::{Response, ServerRouter};
	let fixture = endpoint.await;
	tenant(&fixture, "acme").await;
	let acme = credential(&fixture, "acme", "owner").await;
	assert_eq!(register(&acme, &model("model")).await.0, 200);
	let files = plugin_files();
	let digest = agent_plugin::tree_digest(&files);
	let artifact = Artifact {
		entitlement_expires_at: None,
		plugin_id: Uuid::from_u128(1),
		version: "1.0.0".into(),
		digest: digest.clone(),
		files: files
			.iter()
			.map(|file| (file.path.clone(), STANDARD.encode(&file.bytes)))
			.collect(),
	};
	let recall = Recall {
		plugin_id: Uuid::from_u128(1),
		version: "1.0.0".into(),
		digest: digest.clone(),
		reason: "withdrawn".into(),
		recalled_at: chrono::Utc::now(),
	};
	let recalled = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let observed = recalled.clone();
	let calls = Arc::new(AtomicUsize::new(0));
	let personal_identity = Uuid::from_u128(77);
	let (common_authority, account_binding, _account_server) =
		library_account_authority(personal_identity, Uuid::from_u128(99)).await;
	let during_fetch = account_binding.clone();
	let observed_calls = calls.clone();
	let router = Arc::new(
		ServerRouter::new()
			.handler(
				"/api/marketplace/downloads",
				upstream::any_handler(move |_| {
					if observed_calls.fetch_add(1, Ordering::SeqCst) == 0 {
						during_fetch.lock().unwrap().account_id = Uuid::from_u128(99).to_string();
					}
					let artifact = artifact.clone();
					async move { Response::ok().with_json(&artifact).unwrap() }
				}),
			)
			.handler(
				"/api/marketplace/recalls",
				upstream::any_handler(move |_| {
					let recalls = if observed.load(Ordering::SeqCst) {
						vec![recall.clone()]
					} else {
						vec![]
					};
					async move {
						Response::ok()
							.with_json(&json!({"recalls":recalls}))
							.unwrap()
					}
				}),
			),
	);
	let remote = upstream::upstream(router).await;
	let secret = tempfile::NamedTempFile::new().unwrap();
	std::fs::write(secret.path(), "connection-secret").unwrap();
	let mut runtime = fixture.runtime.clone();
	sqlx::query("INSERT INTO dashboard_identities (id,issuer,subject,last_valid_at) VALUES ($1,'personal-upstream','personal',clock_timestamp())").bind(personal_identity).execute(runtime.store.pool.fixture_driver()).await.unwrap();
	sqlx::query("INSERT INTO personal_tenants (identity_id,tenant,created_at) VALUES ($1,'acme',clock_timestamp())").bind(personal_identity).execute(runtime.store.pool.fixture_driver()).await.unwrap();
	runtime.config.common_auth = Some(Arc::new(common_authority));
	runtime.config.marketplace.endpoint = Some(remote.url.clone());
	runtime.config.marketplace.connections =
		vec![aidash_server::config::marketplace::TenantConnection {
			tenant: "acme".into(),
			connection_id: Uuid::from_u128(5),
			owner_account_id: Uuid::from_u128(6),
			owner_tenant_id: None,
			personal_identity_id: Some(personal_identity),
			secret_file: secret.path().to_owned(),
		}];
	let request = || PluginImportRequest {
		url: "marketplace://00000000-0000-0000-0000-000000000001/1.0.0".into(),
		plugin_path: None,
	};
	let source = aidash_server::bootstrap::agent_plugin_import(&runtime.config, "acme").unwrap();
	let denied = aidash_server::apps::registry::services::agent_plugin_import::import(
		&runtime,
		&source,
		actor(&fixture, "acme", "owner").await,
		request(),
	)
	.await;
	assert!(
		matches!(&denied, Err(error) if error.is_forbidden()),
		"expected Personal Library ownership denial; actual={denied:?}; error_display={}",
		denied
			.as_ref()
			.err()
			.map(ToString::to_string)
			.as_deref()
			.unwrap_or("<successful import>")
	);
	assert_eq!(
		calls.load(Ordering::SeqCst),
		0,
		"a matching local Personal Tenant UUID belonging to another common Account must not grant Library import"
	);
	account_binding.lock().unwrap().account_id = Uuid::from_u128(6).to_string();
	let changed = aidash_server::apps::registry::services::agent_plugin_import::import(
		&runtime,
		&source,
		actor(&fixture, "acme", "owner").await,
		request(),
	)
	.await;
	assert!(matches!(changed, Err(error) if error.is_forbidden()));
	assert_eq!(calls.load(Ordering::SeqCst), 1);
	assert_eq!(copies(&fixture, "acme").await, 0);
	account_binding.lock().unwrap().account_id = Uuid::from_u128(6).to_string();
	let source = aidash_server::bootstrap::agent_plugin_import(&runtime.config, "acme").unwrap();
	let imported = aidash_server::apps::registry::services::agent_plugin_import::import(
		&runtime,
		&source,
		actor(&fixture, "acme", "owner").await,
		request(),
	)
	.await
	.unwrap()
	.selected
	.unwrap();
	assert_eq!(copies(&fixture, "acme").await, 1);
	let (collision, _) = import_plugin(
		&fixture,
		"acme",
		"owner",
		fetched(plugin_files(), PLUGIN_SOURCE, &[]),
	)
	.await;
	assert!(
		matches!(collision, Err(aidash_server::Error::Conflict(_))),
		"a GitHub source cannot erase Marketplace provenance"
	);
	assert_eq!(imported.reference.source, request().url);
	let definition = plugin_agent("marketplace-agent", "Help", &[imported.reference]);
	let (status, body) = register(&acme, &definition).await;
	assert_eq!(status, 200, "{body}");
	let entry: aidash_server::registry::Entry = serde_json::from_value(definition).unwrap();
	support::approve_agent(&runtime, "acme", &entry).await;
	// The approval helper creates a bare Agent; this Tenant uses group-based authority.
	let authorization = aidash_server::authorization::Authorization {
		pool: runtime.store.pool.clone(),
	};
	let mut snapshot = aidash_server::database::test_root(async |outside| {
		authorization.snapshot(outside, "acme").await
	})
	.await
	.unwrap();
	let node = support::default_node(&runtime.store, "acme").await;
	let agent_subject = aidash_domain::qualified_agent(&node, &entry.id, &entry.version);
	snapshot
		.bundle
		.subjects
		.get_mut(&agent_subject)
		.unwrap()
		.groups
		.insert(MEMBERS.to_owned());
	authorization
		.replace(
			"acme",
			snapshot.revision,
			snapshot.bundle,
			"deployment_administrator",
		)
		.await
		.unwrap();
	let scope = TenancyScope::tenant("acme").unwrap();
	let thread = runtime
		.store
		.create_thread(&scope, "owner", "Marketplace")
		.await
		.unwrap();
	let task_input: aidash_domain::NewTask = serde_json::from_value(
		json!({"title":"Use copy","description":"Execute installed plugin"}),
	)
	.unwrap();
	let first = runtime
		.store
		.create_task(&scope, thread.id, &task_input, "owner", None)
		.await
		.unwrap();
	let aidash_server::authorization::identity::Actor::Subject(identity) =
		actor(&fixture, "acme", "owner").await
	else {
		panic!("subject")
	};
	let reference = aidash_domain::registry::EntityRef {
		id: entry.id.clone(),
		version: entry.version.clone(),
	};
	aidash_server::authorization::services::execution::claim(
		&runtime,
		&identity,
		first.id,
		first.revision,
		&reference,
	)
	.await
	.unwrap();
	let mut tx = runtime.store.pool.begin(&scope).await.unwrap();
	let plugin_source =
		aidash_domain::agent_plugin::MarketplaceSource::parse(&request().url).unwrap();
	aidash_server::apps::registry::repositories::marketplace_recalls::receipt(
		&mut *tx,
		&plugin_source,
		&digest,
		Some(chrono::Utc::now() - chrono::Duration::seconds(1)),
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let expired = runtime
		.store
		.create_task(&scope, thread.id, &task_input, "owner", None)
		.await
		.unwrap();
	let denied = aidash_server::authorization::services::execution::claim(
		&runtime,
		&identity,
		expired.id,
		expired.revision,
		&reference,
	)
	.await;
	assert!(matches!(&denied, Err(error) if error.is_forbidden()));
	let mut new_version = serde_json::to_value(&entry).unwrap();
	new_version["version"] = json!("2.0.0");
	let (status, body) = register(&acme, &new_version).await;
	assert_eq!(
		status, 403,
		"expired acquisition cannot register new Agent version: {body}"
	);
	aidash_server::apps::registry::services::agent_plugin_import::import(
		&runtime,
		&source,
		actor(&fixture, "acme", "owner").await,
		request(),
	)
	.await
	.unwrap();
	// Renewal must actually unblock a new admission before Recall is learned;
	// otherwise a stale expiry could make the Recall denial pass accidentally.
	aidash_server::authorization::services::execution::claim(
		&runtime,
		&identity,
		expired.id,
		expired.revision,
		&reference,
	)
	.await
	.unwrap();
	recalled.store(true, Ordering::SeqCst);
	aidash_server::database::test_root(async |outside| {
		aidash_server::apps::registry::services::marketplace_recalls::synchronize(outside, &runtime)
			.await
	})
	.await
	.unwrap();
	runtime.config.marketplace.connections.clear();
	drop(remote);
	let second = runtime
		.store
		.create_task(&scope, thread.id, &task_input, "owner", None)
		.await
		.unwrap();
	let rejected = aidash_server::authorization::services::execution::claim(
		&runtime,
		&identity,
		second.id,
		second.revision,
		&reference,
	)
	.await;
	assert!(
		matches!(&rejected, Err(error) if error.is_forbidden()),
		"{rejected:?}"
	);
	let runs = aidash_server::database::test_root(async |outside| {
		runtime.store.runs(outside, &scope).await
	})
	.await
	.unwrap();
	assert_eq!(runs.iter().filter(|run| run.task_id == first.id).count(), 1);
	assert!(!runs.iter().any(|run| run.task_id == second.id));
	assert_eq!(
		copies(&fixture, "acme").await,
		1,
		"Recall retains the installed copy"
	);
}

/// This fixture supplies only authoritative account bindings. Registry's own
/// policy, local Personal Tenant checks and HTTP acquisition remain real.
struct LibraryAccountPeer(
	std::sync::Arc<std::sync::Mutex<aidash_integrations::authentication::proto::ValidityResponse>>,
);
#[reinhardt::grpc::tonic::async_trait]
impl aidash_integrations::authentication::proto::authentication_validity_server::AuthenticationValidity for LibraryAccountPeer {
 async fn validate_interactive(&self,_:reinhardt::grpc::tonic::Request<aidash_integrations::authentication::proto::ValidateInteractiveRequest>)->Result<reinhardt::grpc::tonic::Response<aidash_integrations::authentication::proto::ValidityResponse>,reinhardt::grpc::tonic::Status> { Err(reinhardt::grpc::tonic::Status::unimplemented("not used by Registry account binding")) }
 async fn validate_origin(&self,request:reinhardt::grpc::tonic::Request<aidash_integrations::authentication::proto::ValidateOriginRequest>)->Result<reinhardt::grpc::tonic::Response<aidash_integrations::authentication::proto::ValidityResponse>,reinhardt::grpc::tonic::Status> {
  let response=self.0.lock().unwrap().clone();assert_eq!(request.into_inner().external_identity_id,response.source_identity_id);
  Ok(reinhardt::grpc::tonic::Response::new(response))
 }
}
struct LibraryAccountServer(
	tokio::task::JoinHandle<Result<(), reinhardt::grpc::tonic::transport::Error>>,
);
impl Drop for LibraryAccountServer {
	fn drop(&mut self) {
		self.0.abort();
	}
}
async fn library_account_authority(
	identity: Uuid,
	account: Uuid,
) -> (
	aidash_integrations::authentication::Client,
	std::sync::Arc<std::sync::Mutex<aidash_integrations::authentication::proto::ValidityResponse>>,
	LibraryAccountServer,
) {
	use aidash_integrations::authentication::{
		Client, Settings,
		proto::{ValidityResponse, authentication_validity_server::AuthenticationValidityServer},
	};
	use rcgen::{
		BasicConstraints, CertificateParams, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
	};
	use reinhardt::grpc::{GrpcServerTlsConfig, tonic};
	let mut params = CertificateParams::default();
	params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
	let key = KeyPair::generate().unwrap();
	let ca = params.self_signed(&key).unwrap().pem();
	let issuer = Issuer::new(params, key);
	let leaf = |server| {
		let mut params = CertificateParams::new(vec!["authentication.internal".into()]).unwrap();
		params.extended_key_usages = vec![if server {
			ExtendedKeyUsagePurpose::ServerAuth
		} else {
			ExtendedKeyUsagePurpose::ClientAuth
		}];
		let key = KeyPair::generate().unwrap();
		(
			params.signed_by(&key, &issuer).unwrap().pem(),
			key.serialize_pem(),
		)
	};
	let response = Arc::new(std::sync::Mutex::new(ValidityResponse {
		active: true,
		reason: String::new(),
		source_identity_id: identity.to_string(),
		account_id: account.to_string(),
		suspension_epoch: Some(0),
		source_disable_epoch: 0,
		resumable_suspension_epochs: Vec::new(),
		usable_sign_in_method_count: None,
		source_issuer: "personal-upstream".into(),
		source_subject: "personal".into(),
	}));
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let endpoint = format!("https://{}", listener.local_addr().unwrap());
	let (cert, key) = leaf(true);
	let mut server = GrpcServerTlsConfig::new(cert, key, ca.clone())
		.configure(tonic::transport::Server::builder())
		.unwrap();
	let incoming =
		async_stream::stream! {loop{yield listener.accept().await.map(|(socket,_)|socket);}};
	let running = LibraryAccountServer(tokio::spawn(
		server
			.add_service(AuthenticationValidityServer::new(LibraryAccountPeer(
				response.clone(),
			)))
			.serve_with_incoming(incoming),
	));
	let (cert, key) = leaf(false);
	let client = Client::new(Settings {
		endpoint,
		server_domain: "authentication.internal".into(),
		ca_certificate: ca.into_bytes(),
		client_certificate: cert.into_bytes(),
		client_private_key: key.into_bytes(),
		product_client_id: "cloud-client".into(),
	})
	.unwrap();
	(client, response, running)
}

#[rstest]
#[tokio::test]
async fn builtin_agents_start_on_a_128k_task_model_without_agent_approval(
	#[future] endpoint: EndpointFixture,
) {
	use aidash_application::registry::{bindings::execution::bound_specifications, system::agents};
	use aidash_domain::{context::estimated_tokens, registry::AgentConfig};

	let fixture = endpoint.await;
	tenant(&fixture, "acme").await;
	let owner = credential(&fixture, "acme", "owner").await;
	assert_eq!(register(&owner, &model("model")).await.0, 200);
	assert_eq!(
		approve(&owner, "acme", json!([approval("model", "1.0.0", true)]))
			.await
			.0,
		200
	);
	let node = aidash_domain::nodes::NodeName::derived("acme");
	let versions = all_versions(&owner, &versions_path("acme")).await;
	for id in agents::IDS {
		let version = versions["versions"]
			.as_array()
			.unwrap()
			.iter()
			.find(|version| {
				version["entry"]["id"] == id && version["entry"]["version"] == agents::VERSION
			})
			.unwrap_or_else(|| panic!("{id} is missing from the Tenant Registry"));
		assert_eq!(version["approval"], Value::Null, "{id}");
		assert_eq!(version["needs_approval"], false, "{id}");
		let opened = assert_json(
			owner
				.post(
					"/api/threads",
					&json!({
						"title": "Built-in Agent fixture", "request": "Help with this request",
						"target_kind": "node", "target": {"id": node, "version": "1"},
						"task_model": {"model": {"id":"model","version":"1.0.0"}}
					}),
					"json",
				)
				.await
				.unwrap(),
			200,
		);
		let task = &opened["task"];
		let task_id: Uuid = serde_json::from_value(task["id"].clone()).unwrap();
		let claimed = owner
			.post(
				&format!("/api/tasks/{task_id}/claim"),
				&json!({
					"revision": task["revision"], "agent": {"id": id, "version": agents::VERSION}
				}),
				"json",
			)
			.await
			.unwrap();
		assert_eq!(claimed.status_code(), 200, "{id}: {}", claimed.text());

		let context: Value =
			sqlx::query_scalar("SELECT context FROM task_executions WHERE task_id = $1")
				.bind(task_id)
				.fetch_one(fixture.runtime.store.pool.fixture_driver())
				.await
				.unwrap();
		let context: aidash_domain::context::Context = serde_json::from_value(context).unwrap();
		let snapshot = context.binding_snapshot.unwrap();
		assert_eq!(snapshot.agent.id, id);
		assert_eq!(snapshot.task_model.as_ref().unwrap().model.id, "model");
		let config = AgentConfig::from_snapshot(&snapshot).unwrap();
		let specifications = bound_specifications(&snapshot, |binding, _| {
			Ok(aidash_application::tools::plugin_specification(
				&binding.definition,
				binding.alias.as_deref().unwrap(),
			))
		})
		.unwrap();
		let instructions = &config.instructions;
		let cost = estimated_tokens(
			&json!({"instructions": instructions, "tools": specifications}).to_string(),
		);
		let headroom = aidash_server::bootstrap::registry_validation()
			.bound_prompt_headroom(&snapshot, &Value::Null)
			.unwrap();
		println!(
			"{id}: {cost} estimated tokens across instructions and all resolved ToolSpecs, {headroom} tokens of admitted context headroom"
		);
		assert!(cost < 128_000, "{id}: {cost}");
		assert!(headroom > 0, "{id}");
	}
}

/// One Task whose team is a single recommended Agent seat.
fn one_task_playbook(seat: Value) -> Value {
	json!({
		"description": "Turn a report into a checked summary.",
		"tasks": [{
			"id": "main",
			"deliverable": "A checked summary.",
			"completion_criteria": "The summary cites every claim.",
			"topology": {
				"participants": [seat],

				"threads": [],
				"entry_points": ["worker"],
				"exit_points": ["worker"],
				"why_entry_exit": "The Agent writes and returns the summary."
			}
		}]
	})
}

fn playbook_entry(id: &str, config: Value) -> Value {
	json!({"id":id,"version":"1.0.0","kind":"playbook","name":{"en":id},
		"description":{"en":"A Playbook"},"schema":{},"config":config})
}

/// A Playbook is a decoded document; the Registry refuses one that breaks its
/// own rules and returns every violation with its path (#1497, contract §7).
#[rstest]
#[tokio::test]
async fn the_registry_refuses_an_invalid_playbook_with_its_violations(
	#[future] endpoint: EndpointFixture,
) {
	// Arrange
	let fixture = endpoint.await;
	tenant(&fixture, "acme").await;
	let owner = credential(&fixture, "acme", "owner").await;
	// An either-kind seat may not name a recommendation.
	let config = one_task_playbook(json!({
		"id": "worker", "kind": "any", "ref": "helper@1.1.0", "why": "Writes the summary."
	}));

	// Act
	let (status, body) = register(&owner, &playbook_entry("bad-playbook", config)).await;

	// Assert
	assert_eq!(status, 400, "{body}");
	let violations = body["violations"]
		.as_array()
		.unwrap_or_else(|| panic!("the refusal lists its violations: {body}"));
	let violation = violations
		.iter()
		.find(|violation| violation["code"] == "any_seat_filled")
		.unwrap_or_else(|| panic!("any_seat_filled is listed: {body}"));
	assert_eq!(
		violation["path"],
		"/tasks/main/topology/participants/worker/ref"
	);
	assert_eq!(violation["rule"], "form");
	assert!(
		violation["message"].as_str().unwrap().contains("Open Seat"),
		"{violation}"
	);
}

/// A valid Playbook is stored under the `playbook` kind (#1497, contract §2).
#[rstest]
#[tokio::test]
async fn the_registry_accepts_a_valid_playbook(#[future] endpoint: EndpointFixture) {
	// Arrange
	let fixture = endpoint.await;
	tenant(&fixture, "acme").await;
	let owner = credential(&fixture, "acme", "owner").await;
	let config = one_task_playbook(json!({
		"id": "worker", "kind": "agent", "ref": "aidash.writer-translator@1.0.0", "why": "Writes the summary."
	}));

	// Act
	let (status, body) = register(&owner, &playbook_entry("good-playbook", config)).await;

	// Assert
	assert_eq!(status, 200, "{body}");
	let (status, approved) = approve(
		&owner,
		"acme",
		json!([approval("good-playbook", "1.0.0", true)]),
	)
	.await;
	assert_eq!(status, 200, "{approved}");
	let listed = assert_json(
		owner
			.get("/api/registry?kind=playbook&query=checked%20summary")
			.await
			.unwrap(),
		200,
	);
	assert_eq!(listed[0]["id"], "good-playbook", "{listed}");

	tenant(&fixture, "globex").await;
	let globex = credential(&fixture, "globex", "owner").await;
	let (mismatched_version, _) = approve(
		&owner,
		"acme",
		json!([approval("good-playbook", "2.0.0", true)]),
	)
	.await;
	assert_eq!(mismatched_version, 404);
	let (wrong_tenant, _) = approve(
		&globex,
		"globex",
		json!([approval("good-playbook", "1.0.0", true)]),
	)
	.await;
	assert_eq!(wrong_tenant, 404);
}

fn playbook_file(config: Value) -> Value {
	json!({
		"id":"imported-review","version":"1.0.0","name":{"en":"Imported review"},
		"description":{"en":"A Playbook file."},"config":config,
	})
}

async fn import_file(owner: &APIClient, file: &Value, status: u16) -> Value {
	assert_json(
		owner
			.post("/api/registry/playbooks/import", file, "json")
			.await
			.unwrap(),
		status,
	)
}

/// An omitted version and `latest` mean the same (ADR 0199, #1471, #1498).
#[rstest]
#[case::omitted("helper")]
#[case::latest("helper@latest")]
#[case::exact("helper@1.1.0")]
#[case::builtin_latest("aidash.writer-translator@latest")]
#[tokio::test]
async fn playbook_import_registers_a_draft_with_approved_recommendations(
	#[future] endpoint: EndpointFixture,
	#[case] recommended: &str,
) {
	let fixture = endpoint.await;
	tenant(&fixture, "acme").await;
	let owner = credential(&fixture, "acme", "owner").await;
	assert_eq!(register(&owner, &model("model")).await.0, 200);
	assert_eq!(
		approve(&owner, "acme", json!([approval("model", "1.0.0", true)]))
			.await
			.0,
		200
	);
	assert_eq!(
		register(&owner, &agent("helper", "1.1.0", "model")).await.0,
		200
	);
	assert_eq!(
		approve(&owner, "acme", json!([approval("helper", "1.1.0", true)]))
			.await
			.0,
		200
	);
	let file = playbook_file(one_task_playbook(
		json!({"id":"worker","kind":"agent","ref":recommended,"why":"Writes the summary."}),
	));
	let saved = import_file(&owner, &file, 200).await;
	assert_eq!(saved["id"], "imported-review");
	assert_eq!(saved["config"], file["config"]);
	let versions = all_versions(&owner, &versions_path("acme")).await;
	let draft = versions["versions"]
		.as_array()
		.unwrap()
		.iter()
		.find(|version| version["entry"]["id"] == "imported-review")
		.unwrap();
	assert_eq!(draft["needs_approval"], true);
	assert!(draft["approval"].is_null());
}

/// `latest` never selects a pre-release; only its exact version does (ADR 0199).
#[rstest]
#[case::omitted("helper", 400)]
#[case::latest("helper@latest", 400)]
#[case::exact("helper@1.1.0-rc.1", 200)]
#[tokio::test]
async fn playbook_import_takes_a_pre_release_only_by_its_exact_version(
	#[future] endpoint: EndpointFixture,
	#[case] recommended: &str,
	#[case] status: u16,
) {
	let fixture = endpoint.await;
	tenant(&fixture, "acme").await;
	let owner = credential(&fixture, "acme", "owner").await;
	for (entry, approved) in [
		(model("model"), approval("model", "1.0.0", true)),
		(
			agent("helper", "1.1.0-rc.1", "model"),
			approval("helper", "1.1.0-rc.1", true),
		),
	] {
		assert_eq!(register(&owner, &entry).await.0, 200);
		assert_eq!(approve(&owner, "acme", json!([approved])).await.0, 200);
	}
	let file = playbook_file(one_task_playbook(
		json!({"id":"worker","kind":"agent","ref":recommended,"why":"Writes the summary."}),
	));
	let result = import_file(&owner, &file, status).await;
	if status == 400 {
		assert_eq!(result["violations"][0]["code"], "agent_missing", "{result}");
	}
}

#[rstest]
#[tokio::test]
async fn playbook_import_lists_each_missing_recommendation_and_registers_nothing(
	#[future] endpoint: EndpointFixture,
) {
	let fixture = endpoint.await;
	tenant(&fixture, "acme").await;
	let owner = credential(&fixture, "acme", "owner").await;
	let mut config = one_task_playbook(
		json!({"id":"worker","kind":"agent","ref":"first-missing@1.0.0","why":"Writes the summary."}),
	);
	let mut other = config["tasks"][0].clone();
	other["id"] = json!("review");
	other["topology"]["participants"][0]["ref"] = json!("second-missing");
	config["tasks"].as_array_mut().unwrap().push(other);
	let result = import_file(&owner, &playbook_file(config), 400).await;
	let violations = result["violations"].as_array().unwrap();
	assert_eq!(violations.len(), 2, "{result}");
	for (violation, task) in violations.iter().zip(["main", "review"]) {
		assert_eq!(violation["code"], "agent_missing", "{violation}");
		assert_eq!(
			violation["path"],
			format!("/tasks/{task}/topology/participants/worker/ref")
		);
	}
	let versions = all_versions(&owner, &versions_path("acme")).await;
	assert!(
		!versions["versions"]
			.as_array()
			.unwrap()
			.iter()
			.any(|version| version["entry"]["id"] == "imported-review")
	);
}

#[rstest]
#[tokio::test]
async fn playbook_import_refuses_invalid_documents_with_the_native_rule(
	#[future] endpoint: EndpointFixture,
) {
	let fixture = endpoint.await;
	tenant(&fixture, "acme").await;
	let owner = credential(&fixture, "acme", "owner").await;
	let config = one_task_playbook(json!({
		"id":"worker","kind":"any","ref":"helper@1.0.0","why":"Writes the summary."
	}));
	let result = import_file(&owner, &playbook_file(config), 400).await;
	assert!(
		result["violations"]
			.as_array()
			.unwrap()
			.iter()
			.any(|violation| {
				violation["code"] == "any_seat_filled"
					&& violation["path"] == "/tasks/main/topology/participants/worker/ref"
			}),
		"{result}"
	);
}
