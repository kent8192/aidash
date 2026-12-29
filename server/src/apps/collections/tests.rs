//! End-to-end PostgreSQL + real-router integration tests for versioned
//! collections (#1655 V1–V4, lifecycle, quotas, and Node purge).
#![allow(clippy::disallowed_methods)] // Fixtures inspect/backdate rows outside a tenancy scope.

use super::{maintenance, service, tools};
use crate::apps::execution::capabilities::models::capacity_limits::CoreCapacityLimits;
use crate::apps::execution::serializers::preview::PreviewConfig;
use crate::apps::execution::test_database::{DatabaseFixture, DatabaseFuture, database};
use crate::apps::identity::services::node_purge;
use crate::apps::workspaces::services::duty_events;
use crate::authorization::{
	Authorization,
	identity::{Actor, SubjectIdentity},
};
use crate::config::{Config, OidcConfig, settings::ProjectSettings};
use crate::database::classification::node::{Ownership, ownership};
use crate::database::fixture::PoolFixture as _;
use crate::database::test_root;
use crate::federation::Federation;
use crate::registry::Registry;
use crate::store::Store;
use aidash_domain::duties::events::{CreateTrigger, TriggerKind, WhileBusy};
use aidash_domain::nodes::{DeploymentId, NodeName};
use chrono::{Duration, Utc};
use reinhardt::conf::settings::{builder::SettingsBuilder, sources::DefaultSource};
use reinhardt::db::orm::{Model, connection::DatabaseConnectionLease};
use reinhardt::test::fixtures::injection_context;
use reinhardt::test::fixtures::server::{TestServerGuard, test_server_guard};
use rstest::rstest;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use uuid::Uuid;

#[allow(clippy::duplicate_mod)]
#[path = "../execution/tests/run_fixtures.rs"]
mod run_fixtures;

const DEPLOYMENT_ID: &str = "aidash://collections-test";
const OIDC_ORIGIN: &str = "https://127.0.0.1:8080";
const OIDC_ISSUER: &str = "https://accounts.google.com";

fn browser_session_digest(value: impl AsRef<[u8]>) -> Vec<u8> {
	let mut digest = Sha256::new();
	digest.update(b"aidash-browser-session-v2\0");
	digest.update(value.as_ref());
	digest.finalize().to_vec()
}

fn test_settings(database_url: &str) -> ProjectSettings {
	let url = reqwest::Url::parse(database_url).unwrap();
	SettingsBuilder::new()
		.add_source(
			DefaultSource::new()
				.with_value(
					"core",
					json!({
						"secret_key": "collections-test-settings-only",
						"base_dir": env!("CARGO_MANIFEST_DIR"),
						"databases": { "default": {
							"engine": "postgresql",
							"name": url.path().trim_start_matches('/'),
							"host": url.host_str().unwrap(),
							"port": url.port().unwrap(),
							"user": url.username(),
							"password": url.password(),
							"options": url.query_pairs().into_owned().collect::<std::collections::BTreeMap<_, _>>()
						}}
					}),
				)
				.with_value("contacts", json!({}))
				.with_value("migrations", json!({}))
				.with_value("cache", json!({}))
				.with_value("journal_cache", json!({}))
				.with_value("dashboard", json!({}))
				.with_value("provider_credentials", json!({}))
				.with_value("kubernetes", json!({}))
				.with_value("workload", json!({}))
				.with_value("cache_salt", json!({}))
				.with_value("keyless_endpoints", json!({}))
				.with_value("tenancy", json!({}))
				.with_value("demo_data", json!({}))
				.with_value("research_providers", json!({}))
				.with_value("preview", json!({}))
				.with_value("preview_limits", json!({}))
				.with_value("workbench_test_limits", json!({}))
				.with_value("duties", json!({}))
				.with_value("marketplace", json!({}))
				.with_value(
					"deployment",
					json!({
						"id": DEPLOYMENT_ID,
						"endpoint": "http://localhost",
						"background_enabled": false,
						"object_storage_full_percent": 100
					}),
				),
		)
		.build_composed::<ProjectSettings>()
		.expect("valid collections test settings")
}

async fn build_server(
	database: &DatabaseFixture,
	database_url: &str,
	blob_dir: &std::path::Path,
	http: reqwest::Client,
	preview: Option<PreviewConfig>,
) -> (Federation, Arc<TestServerGuard>) {
	let pool = database.pool().await;
	let deployment = DeploymentId::parse(DEPLOYMENT_ID).unwrap();
	let mut store = Store::from_pool(pool.fixture_driver().clone(), deployment.clone())
		.await
		.unwrap()
		.with_cache_salt(Some(crate::tenant_roots::cache_salt()));
	store.capabilities = store.capabilities.clone().with_blob_store(Arc::new(
		aidash_integrations::blob_store::LocalBlobStore::new(blob_dir).unwrap(),
	));
	let registry = Registry::new(pool.fixture_driver().clone(), &deployment).unwrap();
	test_root(async |outside| registry.seed_system(outside).await)
		.await
		.unwrap();
	let federation = Federation {
		sandbox: Default::default(),
		store,
		registry,
		config: Config {
			smtp: None,
			scratch_policy: Default::default(),
			egress_prices: Default::default(),
			credential_max_seconds: 90 * 24 * 60 * 60,
			deployment,
			endpoint: "http://localhost".into(),
			database_url: database_url.to_owned(),
			database_auth_mode: aidash_domain::workload::DatabaseAuthMode::Local,
			expected_database_role: None,
			nats_url: "nats://127.0.0.1:4222".into(),
			web_dir: "web/dist".into(),
			lease_seconds: 30,
			tenancy: aidash_domain::identity::tenancy::TenancyRules::of(
				aidash_domain::offering::Offering::SelfHosted,
			),
			demo_data: false,
			oidc: Some(OidcConfig {
				issuer: OIDC_ISSUER.into(),
				client_id: "aidash".into(),
				client_secret: "test-secret".into(),
				public_origin: OIDC_ORIGIN.into(),
				session_absolute_seconds: 43_200,
				session_idle_seconds: 1_800,
			}),
			sign_in: None,
			marketplace: crate::config::marketplace::MarketplaceSettings {
				endpoint: None,
				connections: Vec::new(),
				poll_seconds: 60,
			},
			common_auth: None,
			common_issuers: None,
			federation: false,
			deployment_key: None,
			tier_limits: Arc::new(aidash_application::ports::nodes::NoTierLimits),
			preview,
			dashboard_origin: "http://localhost:3000".into(),
			transaction_seed_key: [7; 32],
			upload_expiry_seconds: 86_400,
		},
		client: http,
		notify: Arc::new(tokio::sync::Notify::new()),
	}
	.bind_in_process();

	let context = injection_context::default();
	let settings = test_settings(database_url);
	let connection = federation.store.pool.connection();
	let lease = DatabaseConnectionLease::register(connection).unwrap();
	context.set_singleton(lease.handle());
	context.set_singleton(lease);
	context.set_singleton(settings);
	context.set_singleton(federation.clone());
	context.set_singleton(reinhardt::di::KeyedFactoryOutput::<
		reinhardt::di::SelfKey<crate::http::Protection>,
		crate::http::Protection,
	>::new(crate::http::Protection::new(
		crate::http::Settings::default(),
	)));
	context.set_singleton(reinhardt::di::KeyedFactoryOutput::<
		reinhardt::di::SelfKey<crate::sse::Service>,
		crate::sse::Service,
	>::new(crate::sse::Service::new(
		crate::sse::Settings::default(),
	)));
	let server_router = crate::routes()
		.into_server()
		.with_di_context(Arc::new(context));
	let server = test_server_guard(server_router).await;
	(federation, Arc::new(server))
}

#[derive(Clone)]
pub(super) struct BrowserPerson {
	pub(super) secret: String,
	pub(super) context: String,
	pub(super) identity: SubjectIdentity,
}

pub(super) struct TestEnv {
	pub(super) database: DatabaseFixture,
	pub(super) federation: Federation,
	pub(super) server: Arc<TestServerGuard>,
	pub(super) http: reqwest::Client,
	preview: Option<PreviewConfig>,
	_blobs: Arc<tempfile::TempDir>,
}

impl TestEnv {
	pub(super) async fn new(database: DatabaseFixture) -> Self {
		Self::with_preview(database, None).await
	}

	/// A server whose apps have origins of their own.
	pub(super) async fn with_preview(
		database: DatabaseFixture,
		preview: Option<PreviewConfig>,
	) -> Self {
		let http = reqwest::Client::new();
		let blobs = Arc::new(tempfile::tempdir().unwrap());
		let (federation, server) = build_server(
			&database,
			&database.url,
			blobs.path(),
			http.clone(),
			preview.clone(),
		)
		.await;
		Self {
			database,
			federation,
			server,
			http,
			preview,
			_blobs: blobs,
		}
	}

	async fn reopen_store(&mut self) {
		let (federation, server) = build_server(
			&self.database,
			&self.database.url,
			self._blobs.path(),
			self.http.clone(),
			self.preview.clone(),
		)
		.await;
		self.federation = federation;
		self.server = server;
	}

	pub(super) fn driver(&self) -> &sqlx::PgPool {
		self.federation.store.pool.fixture_driver()
	}

	pub(super) async fn seed_tenant_with_policy(
		&self,
		tenant: &str,
		bundle: Value,
	) -> (String, Authorization) {
		self.database.tenant(tenant).await;
		let pool = self.database.pool().await;
		let auth = Authorization { pool };
		auth.replace(
			tenant,
			0,
			serde_json::from_value(bundle).unwrap(),
			"fixture",
		)
		.await
		.unwrap();
		(NodeName::derived(tenant).into_string(), auth)
	}

	pub(super) async fn browser_person(
		&self,
		auth: &Authorization,
		tenant: &str,
		subject: &str,
	) -> BrowserPerson {
		let issued = test_root(async |outside| {
			auth.issue_credential(outside, tenant, subject, 3600, "fixture")
				.await
		})
		.await
		.unwrap();
		let secret = format!("{tenant}-{subject}-{}", Uuid::new_v4().simple());
		let identity_id = Uuid::new_v4();
		let mapping_id = Uuid::new_v4();
		sqlx::query(
			"INSERT INTO dashboard_identities (id, issuer, subject, last_valid_at, verified_email, display_name, display_observed_at) \
			 VALUES ($1, $2, $3, clock_timestamp(), $4, $3, clock_timestamp())",
		)
		.bind(identity_id)
		.bind(OIDC_ISSUER)
		.bind(&secret)
		.bind(format!("{secret}@example.com"))
		.execute(self.driver())
		.await
		.unwrap();
		sqlx::query(
			"INSERT INTO dashboard_sessions (id, token_hash, csrf_hash, identity_id, created_at, last_activity_at, expires_at) \
			 VALUES ($1, $2, $3, $4, clock_timestamp(), clock_timestamp(), clock_timestamp() + interval '12 hours')",
		)
		.bind(Uuid::new_v4())
		.bind(browser_session_digest(secret.as_bytes()))
		.bind(Sha256::digest(secret.as_bytes()).to_vec())
		.bind(identity_id)
		.execute(self.driver())
		.await
		.unwrap();
		sqlx::query(
			"INSERT INTO dashboard_mappings (id, identity_id, tenant, subject, credential_id, enabled, revision) \
			 VALUES ($1, $2, $3, $4, $5, true, 1)",
		)
		.bind(mapping_id)
		.bind(identity_id)
		.bind(tenant)
		.bind(subject)
		.bind(issued.credential.id)
		.execute(self.driver())
		.await
		.unwrap();
		BrowserPerson {
			context: format!("mapping:{tenant}:{mapping_id}"),
			secret,
			identity: SubjectIdentity {
				http_session: None,
				credential_id: issued.credential.id,
				tenant: tenant.to_owned(),
				subject: subject.to_owned(),
			},
		}
	}

	pub(super) async fn replace_policy(&self, auth: &Authorization, tenant: &str, bundle: Value) {
		let current = test_root(async |outside| auth.snapshot(outside, tenant).await)
			.await
			.unwrap();
		auth.replace(
			tenant,
			current.revision,
			serde_json::from_value(bundle).unwrap(),
			"fixture",
		)
		.await
		.unwrap();
	}

	pub(super) async fn create_node(&self, tenant: &str, label: &str) -> String {
		let name = NodeName::derived(&format!("{tenant}-{label}-{}", Uuid::new_v4().simple()));
		sqlx::query(
			"INSERT INTO node_names (name, tenant, created_at) VALUES ($1, $2, clock_timestamp())",
		)
		.bind(name.as_str())
		.bind(tenant)
		.execute(self.driver())
		.await
		.unwrap();
		sqlx::query(
			"INSERT INTO nodes (tenant, name, label, is_default, created_at, created_by_kind) \
			 VALUES ($1, $2, $3, false, clock_timestamp(), 'deployment_administrator')",
		)
		.bind(tenant)
		.bind(name.as_str())
		.bind(label)
		.execute(self.driver())
		.await
		.unwrap();
		name.into_string()
	}

	pub(super) async fn seed_run(
		&self,
		tenant: &str,
		node: &str,
		owner: &BrowserPerson,
	) -> (Uuid, aidash_domain::Run) {
		let scratch = crate::apps::execution::test_database::fixture_scratch_space(
			self.driver(),
			tenant,
			node,
			&owner.identity.subject,
		)
		.await;
		let thread_id = Uuid::new_v4();
		let task_id = Uuid::new_v4();
		{
			let mut tx = self
				.federation
				.store
				.pool
				.begin(&aidash_application::tenancy::TEST_FIXTURE)
				.await
				.unwrap();
			crate::database::lock_order::execute_fresh_row(
				tx.as_mut(),
				crate::database::lock_order::LockResource::Threads,
				crate::database::lock_order::LockKey::Uuid(thread_id),
				None,
				|insert| {
					insert
						.columns(
							[
								"id",
								"tenant",
								"node",
								"title",
								"revision",
								"scratch_space_id",
								"created_by",
							]
							.map(reinhardt::query::Alias::new),
						)
						.values_panic([
							reinhardt::query::Expr::value(thread_id),
							reinhardt::query::Expr::value(tenant),
							reinhardt::query::Expr::value(node),
							reinhardt::query::Expr::value("Collections"),
							reinhardt::query::Expr::value(1_i64),
							reinhardt::query::Expr::value(scratch),
							reinhardt::query::Expr::value(owner.identity.subject.as_str()),
						]);
				},
			)
			.await
			.unwrap();
			tx.commit().await.unwrap();
		}
		sqlx::query(
			"INSERT INTO authorization_threads (thread_id, tenant, owner_subject) \
			 VALUES ($1, $2, $3)",
		)
		.bind(thread_id)
		.bind(tenant)
		.bind(&owner.identity.subject)
		.execute(self.driver())
		.await
		.unwrap();
		{
			let mut tx = self
				.federation
				.store
				.pool
				.begin(&aidash_application::tenancy::TEST_FIXTURE)
				.await
				.unwrap();
			crate::database::lock_order::execute_fresh_row(
				tx.as_mut(),
				crate::database::lock_order::LockResource::Tasks,
				crate::database::lock_order::LockKey::Uuid(task_id),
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
							]
							.map(reinhardt::query::Alias::new),
						)
						.values_panic([
							reinhardt::query::Expr::value(task_id),
							reinhardt::query::Expr::value(tenant),
							reinhardt::query::Expr::value(thread_id),
							reinhardt::query::Expr::value("Seed"),
							reinhardt::query::Expr::value("Tool run"),
							reinhardt::query::Expr::value("COMPLETED"),
							reinhardt::query::Expr::value(1_i64),
							reinhardt::query::Expr::value(owner.identity.subject.as_str()),
						]);
				},
			)
			.await
			.unwrap();
			tx.commit().await.unwrap();
		}
		let mut row = run_fixtures::run();
		row.tenant = tenant.to_owned();
		row.node = node.parse().unwrap();
		row.thread_id = thread_id;
		row.task_id = task_id;
		row.home_node = format!("{}/{node}", self.federation.store.deployment);
		run_fixtures::insert_run(&self.federation.store.pool, &row).await;
		sqlx::query(
			"INSERT INTO authorization_execution (run_id, task_id, thread_id, tenant, credential_id, root_subject, subject_chain) \
			 VALUES ($1, $2, $3, $4, $5, $6, ARRAY[$6, 'fixture'])",
		)
		.bind(row.id)
		.bind(task_id)
		.bind(thread_id)
		.bind(tenant)
		.bind(owner.identity.credential_id)
		.bind(&owner.identity.subject)
		.execute(self.driver())
		.await
		.unwrap();
		let scope = aidash_application::tenancy::TenancyScope::tenant(tenant).unwrap();
		let run = crate::database::test_root(async |outside| {
			self.federation.store.run(outside, &scope, row.id).await
		})
		.await
		.unwrap();
		(thread_id, run)
	}

	pub(super) async fn seed_duty(
		&self,
		tenant: &str,
		thread_id: Uuid,
		owner: &BrowserPerson,
		title: &str,
		mission: &str,
	) -> Uuid {
		let duty_id = Uuid::new_v4();
		sqlx::query(
			"INSERT INTO duties (id, tenant, thread_id, requester, credential_id, title, mission, procedure, max_lateness_seconds, pause_after_failures, anchor, created_at, updated_at) \
			 VALUES ($1, $2, $3, $4, $5, $6, $7, '', 300, 3, now(), now(), now())",
		)
		.bind(duty_id)
		.bind(tenant)
		.bind(thread_id)
		.bind(&owner.identity.subject)
		.bind(owner.identity.credential_id)
		.bind(title)
		.bind(mission)
		.execute(self.driver())
		.await
		.unwrap();
		duty_id
	}

	pub(super) fn browser_post(
		&self,
		person: &BrowserPerson,
		path: &str,
	) -> reqwest::RequestBuilder {
		self.http
			.post(format!("{}{path}", self.server.url))
			.header("cookie", format!("__Host-aidash-session={}", person.secret))
			.header("origin", OIDC_ORIGIN)
			.header("x-aidash-csrf", person.secret.as_str())
			.header("x-aidash-context", person.context.as_str())
	}

	pub(super) async fn graphql_raw(
		&self,
		person: Option<&BrowserPerson>,
		raw_body: &str,
	) -> (u16, Value) {
		let req = match person {
			Some(person) => self.browser_post(person, "/api/app"),
			None => self.http.post(format!("{}/api/app", self.server.url)),
		};
		let resp = req
			.header("content-type", "application/json")
			.body(raw_body.to_owned())
			.send()
			.await
			.unwrap();
		let status = resp.status().as_u16();
		let bytes = resp.bytes().await.unwrap();
		let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
		(status, body)
	}

	pub(super) async fn graphql(
		&self,
		person: &BrowserPerson,
		query: &str,
		variables: Value,
	) -> Value {
		let payload = json!({
			"query": query,
			"variables": variables,
		});
		let (status, body) = self
			.graphql_raw(Some(person), &serde_json::to_string(&payload).unwrap())
			.await;
		assert_eq!(status, 200, "unexpected HTTP status: {body}");
		body
	}

	pub(super) async fn count(&self, sql: &str) -> i64 {
		sqlx::query_scalar(sql)
			.fetch_one(self.driver())
			.await
			.unwrap()
	}
}

pub(super) fn full_policy(tenant: &str, subjects: &[&str]) -> Value {
	let mut map = serde_json::Map::new();
	for subject in subjects {
		map.insert((*subject).to_owned(), json!({ "kind": "user" }));
	}
	json!({
		"tenant": tenant,
		"subjects": Value::Object(map),
		"policies": [{
			"id": "all",
			"effect": "allow",
			"subjects": { "any": true },
			"actions": ["*"],
			"resources": { "kinds": ["*"] }
		}]
	})
}

fn split_admin_and_reader_policy(tenant: &str, reader_can_read: bool) -> Value {
	let mut policies = vec![json!({
		"id": "alice-all",
		"effect": "allow",
		"subjects": { "ids": ["alice"] },
		"actions": ["*"],
		"resources": { "kinds": ["*"] }
	})];
	if reader_can_read {
		policies.push(json!({
			"id": "bob-read",
			"effect": "allow",
			"subjects": { "ids": ["bob"] },
			"actions": ["node.read"],
			"resources": { "kinds": ["*"] }
		}));
	}
	json!({
		"tenant": tenant,
		"subjects": {
			"alice": { "kind": "user" },
			"bob": { "kind": "user" }
		},
		"policies": policies
	})
}

fn duty_watcher_policy(tenant: &str, bob_can_read_node: bool) -> Value {
	let mut bob_actions = vec!["thread.read", "task.create", "duty.create"];
	if bob_can_read_node {
		bob_actions.push("node.read");
	}
	json!({
		"tenant": tenant,
		"subjects": {
			"alice": { "kind": "user" },
			"bob": { "kind": "user" }
		},
		"policies": [
			{
				"id": "alice-all",
				"effect": "allow",
				"subjects": { "ids": ["alice"] },
				"actions": ["*"],
				"resources": { "kinds": ["*"] }
			},
			{
				"id": "bob-duty-watcher",
				"effect": "allow",
				"subjects": { "ids": ["bob"] },
				"actions": bob_actions,
				"resources": { "kinds": ["*"] }
			}
		]
	})
}

#[rstest]
#[tokio::test]
async fn v1_tool_writes_survive_store_restart_and_support_sort_aggregate_and_references(
	#[from(database)] database: DatabaseFuture,
) {
	let mut env = TestEnv::new(database.await).await;
	let (node, auth) = env
		.seed_tenant_with_policy("acme", split_admin_and_reader_policy("acme", true))
		.await;
	let alice = env.browser_person(&auth, "acme", "alice").await;
	let bob = env.browser_person(&auth, "acme", "bob").await;
	let (_, run) = env.seed_run("acme", &node, &alice).await;

	// HTTP contract checks on POST /api/app.
	let (status, _) = env
		.graphql_raw(None, r#"{"query":"{ me { tenant subject } }"}"#)
		.await;
	assert_eq!(status, 401);
	let (status, _) = env.graphql_raw(Some(&alice), "{").await;
	assert_eq!(status, 400);
	let (status, _) = env.graphql_raw(Some(&alice), "{}").await;
	assert_eq!(status, 400);

	// Create two unrelated Collections and attach rules via Agent tools.
	let inv_col = test_root(async |outside| {
		tools::execute(
			outside,
			&env.federation,
			&run,
			"k1",
			"collection_create",
			json!({ "node": node, "name": "invoices", "retention_days": 30 }),
		)
		.await
	})
	.await
	.unwrap();
	let ci_col = test_root(async |outside| {
		tools::execute(
			outside,
			&env.federation,
			&run,
			"k2",
			"collection_create",
			json!({ "node": node, "name": "ci_runs" }),
		)
		.await
	})
	.await
	.unwrap();
	assert_ne!(inv_col["id"], ci_col["id"]);

	test_root(async |outside| {
		tools::execute(
			outside,
			&env.federation,
			&run,
			"k3",
			"collection_rule_set",
			json!({
				"node": node, "collection": "invoices", "action": "add",
				"field_path": "code", "rule_kind": "unique"
			}),
		)
		.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		tools::execute(
			outside,
			&env.federation,
			&run,
			"k4",
			"collection_rule_set",
			json!({
				"node": node, "collection": "invoices", "action": "add",
				"field_path": "amount", "rule_kind": "type", "value_type": "integer"
			}),
		)
		.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		tools::execute(
			outside,
			&env.federation,
			&run,
			"k5",
			"collection_rule_set",
			json!({
				"node": node, "collection": "ci_runs", "action": "add",
				"field_path": "invoice_id", "rule_kind": "reference", "target_collection": "invoices"
			}),
		)
		.await
	})
	.await
	.unwrap();

	let inv1 = test_root(async |outside| {
		tools::execute(
			outside,
			&env.federation,
			&run,
			"k6",
			"record_write",
			json!({
				"op": "insert", "node": node, "collection": "invoices",
				"data": { "code": "INV-1", "group": "a", "amount": 100, "priority": 2 }
			}),
		)
		.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		tools::execute(
			outside,
			&env.federation,
			&run,
			"k7",
			"record_write",
			json!({
				"op": "insert", "node": node, "collection": "invoices",
				"data": { "code": "INV-2", "group": "a", "priority": 2, "note": "missing amount" }
			}),
		)
		.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		tools::execute(
			outside,
			&env.federation,
			&run,
			"k8",
			"record_write",
			json!({
				"op": "insert", "node": node, "collection": "invoices",
				"data": { "code": "INV-3", "group": "a", "amount": 50, "priority": 1 }
			}),
		)
		.await
	})
	.await
	.unwrap();
	let ci1 = test_root(async |outside| {
		tools::execute(
			outside,
			&env.federation,
			&run,
			"k9",
			"record_write",
			json!({
				"op": "insert", "node": node, "collection": "ci_runs",
				"data": { "status": "ok", "invoice_id": inv1["id"] }
			}),
		)
		.await
	})
	.await
	.unwrap();

	// Reinitialize Store and HTTP server to verify persistence across restart.
	env.reopen_store().await;

	let me = env
		.graphql(&bob, "{ me { tenant subject } }", json!({}))
		.await;
	assert_eq!(me["data"]["me"]["tenant"], "acme");
	assert_eq!(me["data"]["me"]["subject"], "bob");

	let cols = env
		.graphql(
			&bob,
			"query($node: String!) { collections(node: $node) { name rules { fieldPath kind targetCollectionName valueType } } }",
			json!({ "node": node }),
		)
		.await;
	assert!(cols.get("errors").is_none(), "{cols}");
	assert_eq!(cols["data"]["collections"].as_array().unwrap().len(), 2);

	// Multi-key sort with nulls_last on secondary key `amount`.
	let sorted = env
		.graphql(
			&bob,
			"query($node: String!, $sort: [SortSpecInput!]) { records(node: $node, collectionName: \"invoices\", sort: $sort) { total records { data } } }",
			json!({
				"node": node,
				"sort": [
					{ "field": "priority", "valueType": "INTEGER", "direction": "DESC" },
					{ "field": "amount", "valueType": "INTEGER", "direction": "ASC" }
				]
			}),
		)
		.await;
	assert!(sorted.get("errors").is_none(), "{sorted}");
	assert_eq!(sorted["data"]["records"]["total"], 3);
	let codes: Vec<&str> = sorted["data"]["records"]["records"]
		.as_array()
		.unwrap()
		.iter()
		.map(|r| r["data"]["code"].as_str().unwrap())
		.collect();
	assert_eq!(codes, vec!["INV-1", "INV-2", "INV-3"]);

	let sorted = env
		.graphql(
			&bob,
			"query($node: String!, $sort: [SortSpecInput!]) { records(node: $node, collectionName: \"invoices\", sort: $sort, offset: 1, limit: 1) { total records { data } } }",
			json!({
				"node": node,
				"sort": [
					{ "field": "priority", "valueType": "INTEGER", "direction": "DESC" },
					{ "field": "amount", "valueType": "INTEGER", "direction": "ASC" }
				]
			}),
		)
		.await;
	assert!(sorted.get("errors").is_none(), "{sorted}");
	assert_eq!(sorted["data"]["records"]["total"], 3);
	let codes: Vec<&str> = sorted["data"]["records"]["records"]
		.as_array()
		.unwrap()
		.iter()
		.map(|r| r["data"]["code"].as_str().unwrap())
		.collect();
	assert_eq!(codes, vec!["INV-2"]);

	// Single-key sort + one-level reference expansion.
	let refs = env
		.graphql(
			&bob,
			"query($node: String!) { records(node: $node, collectionName: \"ci_runs\", sort: [{ field: \"status\", valueType: TEXT, direction: ASC }], includeReferences: [\"invoice_id\"]) { records { id } references } }",
			json!({ "node": node }),
		)
		.await;
	assert!(refs.get("errors").is_none(), "{refs}");
	let ci_id = ci1["id"].as_str().unwrap();
	assert_eq!(
		refs["data"]["records"]["references"][ci_id]["invoice_id"]["deleted"],
		false
	);
	assert_eq!(
		refs["data"]["records"]["references"][ci_id]["invoice_id"]["record"]["data"]["code"],
		"INV-1"
	);

	// Aggregate reports skipped count for INV-2 missing `amount`.
	let agg = env
		.graphql(
			&bob,
			"query($node: String!) { aggregateRecords(node: $node, collectionName: \"invoices\", groupBy: [{ field: \"group\", valueType: TEXT }], aggregates: [{ name: \"total_amount\", op: SUM, field: \"amount\", valueType: INTEGER }]) { groups totalCount values skipped } }",
			json!({ "node": node }),
		)
		.await;
	assert!(agg.get("errors").is_none(), "{agg}");
	let row = &agg["data"]["aggregateRecords"][0];
	assert_eq!(row["groups"]["group"], "a");
	assert_eq!(row["totalCount"], 3);
	assert_eq!(row["values"]["total_amount"], 150);
	assert_eq!(row["skipped"]["total_amount"], 1);
}

#[rstest]
#[tokio::test]
async fn v2_concurrency_conflicts_unique_keys_references_and_atomic_batch_rollback(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let (node, auth) = env
		.seed_tenant_with_policy("acme", full_policy("acme", &["alice"]))
		.await;
	let alice = env.browser_person(&auth, "acme", "alice").await;
	let (thread_id, _) = env.seed_run("acme", &node, &alice).await;

	let invoices = test_root(async |outside| {
		service::create_collection(
			outside,
			&env.federation,
			&alice.identity,
			&node,
			"invoices",
			None,
		)
		.await
	})
	.await
	.unwrap();
	let orders = test_root(async |outside| {
		service::create_collection(
			outside,
			&env.federation,
			&alice.identity,
			&node,
			"orders",
			None,
		)
		.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		service::set_rule(
			outside,
			&env.federation,
			&alice.identity,
			&node,
			invoices.id,
			"code",
			&super::repository::CollectionRuleSpec::Unique,
		)
		.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		service::set_rule(
			outside,
			&env.federation,
			&alice.identity,
			&node,
			invoices.id,
			"code",
			&super::repository::CollectionRuleSpec::Required,
		)
		.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		service::set_rule(
			outside,
			&env.federation,
			&alice.identity,
			&node,
			orders.id,
			"invoice_id",
			&super::repository::CollectionRuleSpec::Reference {
				target_collection: super::repository::CollectionRef::Id(invoices.id),
			},
		)
		.await
	})
	.await
	.unwrap();

	let inserted = test_root(async |outside| {
		service::insert_record(
			outside,
			&env.federation,
			&alice.identity,
			&node,
			invoices.id,
			None,
			&json!({ "code": "A-1", "amount": 10 }),
			Vec::new(),
			&service::CallContext::default(),
		)
		.await
	})
	.await
	.unwrap();

	// Race two concurrent updates at version 1.
	let q_update = "mutation($node: String!, $id: ID!, $patch: JSON!) { updateRecord(node: $node, collectionName: \"invoices\", id: $id, expectedVersion: 1, patch: $patch) { version } }";
	let (r1, r2) = tokio::join!(
		env.graphql(
			&alice,
			q_update,
			json!({ "node": node, "id": inserted.id.to_string(), "patch": { "amount": 20 } })
		),
		env.graphql(
			&alice,
			q_update,
			json!({ "node": node, "id": inserted.id.to_string(), "patch": { "amount": 30 } })
		),
	);
	let ok_count = [&r1, &r2]
		.iter()
		.filter(|r| r.get("errors").is_none())
		.count();
	let conflict_count = [&r1, &r2]
		.iter()
		.filter(|r| r["errors"][0]["extensions"]["code"] == "VERSION_CONFLICT")
		.count();
	assert_eq!(ok_count, 1, "r1={r1} r2={r2}");
	assert_eq!(conflict_count, 1, "r1={r1} r2={r2}");

	// Race two concurrent duplicate unique-key inserts.
	let q_insert = "mutation($node: String!, $data: JSON!) { insertRecord(node: $node, collectionName: \"invoices\", data: $data) { version } }";
	let (d1, d2) = tokio::join!(
		env.graphql(
			&alice,
			q_insert,
			json!({ "node": node, "data": { "code": "DUP-1" } })
		),
		env.graphql(
			&alice,
			q_insert,
			json!({ "node": node, "data": { "code": "DUP-1" } })
		),
	);
	assert_eq!(
		[&d1, &d2]
			.iter()
			.filter(|r| r.get("errors").is_none())
			.count(),
		1
	);
	assert_eq!(
		[&d1, &d2]
			.iter()
			.filter(|r| r["errors"][0]["extensions"]["code"] == "DUPLICATE_KEY")
			.count(),
		1
	);

	// Reject broken same-Node reference.
	let broken = env
		.graphql(
			&alice,
			"mutation($node: String!, $data: JSON!) { insertRecord(node: $node, collectionName: \"orders\", data: $data) { version } }",
			json!({ "node": node, "data": { "invoice_id": Uuid::new_v4().to_string() } }),
		)
		.await;
	assert_eq!(
		broken["errors"][0]["extensions"]["code"],
		"BROKEN_REFERENCE"
	);

	// Attach a Duty subscribed to `invoices` to confirm failed batch rolls back duty_events too.
	let duty_id = env
		.seed_duty(
			"acme",
			thread_id,
			&alice,
			"Watch invoices",
			"React to invoice writes",
		)
		.await;
	duty_events::execute(
		&env.federation,
		Actor::Subject(alice.identity.clone()),
		duty_events::Operation::Create(
			duty_id,
			CreateTrigger {
				kind: TriggerKind::DataChange {
					node: node.clone(),
					collection: "invoices".into(),
					filter: None,
				},
				while_busy: WhileBusy::All,
				allow_own_events: false,
			},
		),
	)
	.await
	.unwrap();
	let events_before = env
		.count(&format!(
			"SELECT count(*) FROM duty_events WHERE tenant = 'acme' AND duty_id = '{duty_id}'"
		))
		.await;
	let records_before = env
		.count("SELECT count(*) FROM collection_records WHERE tenant = 'acme'")
		.await;

	// Failing batch: valid insert followed by rule-violating insert (missing required `code`).
	let batch = env
		.graphql(
			&alice,
			"mutation($node: String!, $ops: JSON!) { batchWriteRecords(node: $node, collectionName: \"invoices\", operations: $ops) { changeKind } }",
			json!({
				"node": node,
				"ops": [
					{ "op": "insert", "data": { "code": "SHOULD-ROLLBACK" } },
					{ "op": "insert", "data": { "amount": 99 } }
				]
			}),
		)
		.await;
	assert_eq!(batch["errors"][0]["extensions"]["code"], "RULE_VIOLATION");
	assert!(batch["errors"][0]["extensions"]["details"]["violations"].is_array());

	let events_after = env
		.count(&format!(
			"SELECT count(*) FROM duty_events WHERE tenant = 'acme' AND duty_id = '{duty_id}'"
		))
		.await;
	let records_after = env
		.count("SELECT count(*) FROM collection_records WHERE tenant = 'acme'")
		.await;
	assert_eq!(events_after, events_before);
	assert_eq!(records_after, records_before);
}

#[rstest]
#[tokio::test]
async fn v3_versions_evidence_node_read_revocation_and_tenant_isolation(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let (node_a, auth_a) = env
		.seed_tenant_with_policy("acme", split_admin_and_reader_policy("acme", true))
		.await;
	let (node_b, auth_b) = env
		.seed_tenant_with_policy("beta", full_policy("beta", &["carol"]))
		.await;
	let alice = env.browser_person(&auth_a, "acme", "alice").await;
	let bob = env.browser_person(&auth_a, "acme", "bob").await;
	let carol = env.browser_person(&auth_b, "beta", "carol").await;
	let (_, run) = env.seed_run("acme", &node_a, &alice).await;

	let col = test_root(async |outside| {
		service::create_collection(
			outside,
			&env.federation,
			&alice.identity,
			&node_a,
			"claims",
			None,
		)
		.await
	})
	.await
	.unwrap();
	let evidence_url = "https://example.com/receipt/1";
	let rec = test_root(async |outside| {
		tools::execute(
			outside,
			&env.federation,
			&run,
			"ev1",
			"record_write",
			json!({
				"op": "insert",
				"node": node_a,
				"collection": "claims",
				"data": { "status": "open", "amount": 42 },
				"evidence": [{ "kind": "url", "url": evidence_url }]
			}),
		)
		.await
	})
	.await
	.unwrap();
	let record_id = rec["id"].as_str().unwrap();

	// Bob initially reads prior version + provenance + evidence.
	let versions = env
		.graphql(
			&bob,
			"query($node: String!, $recordId: ID!) { recordVersions(node: $node, collectionName: \"claims\", recordId: $recordId) { version changeKind provenance { changedBy runId } evidence } }",
			json!({ "node": node_a, "recordId": record_id }),
		)
		.await;
	assert!(versions.get("errors").is_none(), "{versions}");
	let v1 = &versions["data"]["recordVersions"][0];
	assert_eq!(v1["version"], 1);
	assert_eq!(v1["changeKind"], "INSERTED");
	assert_eq!(v1["provenance"]["changedBy"], "alice");
	assert_eq!(v1["provenance"]["runId"], run.id.to_string());
	assert_eq!(v1["evidence"][0]["url"], evidence_url);

	// Revoke Bob's node.read -> records, recordVersions, and aggregateRecords all refuse.
	env.replace_policy(
		&auth_a,
		"acme",
		split_admin_and_reader_policy("acme", false),
	)
	.await;
	for (query, vars) in [
		(
			"query($node: String!) { records(node: $node, collectionName: \"claims\") { total } }",
			json!({ "node": node_a }),
		),
		(
			"query($node: String!, $recordId: ID!) { recordVersions(node: $node, collectionName: \"claims\", recordId: $recordId) { version } }",
			json!({ "node": node_a, "recordId": record_id }),
		),
		(
			"query($node: String!) { aggregateRecords(node: $node, collectionName: \"claims\", aggregates: [{ name: \"n\", op: COUNT }]) { totalCount } }",
			json!({ "node": node_a }),
		),
	] {
		let res = env.graphql(&bob, query, vars).await;
		assert_eq!(res["errors"][0]["extensions"]["code"], "FORBIDDEN", "{res}");
	}

	// Second Tenant is completely isolated.
	let beta_cols = env
		.graphql(
			&carol,
			"query($node: String!) { collections(node: $node) { name } }",
			json!({ "node": node_b }),
		)
		.await;
	assert!(beta_cols.get("errors").is_none(), "{beta_cols}");
	assert!(
		beta_cols["data"]["collections"]
			.as_array()
			.unwrap()
			.is_empty()
	);

	let cross_tenant = env
		.graphql(
			&carol,
			"query($node: String!) { collections(node: $node) { name } }",
			json!({ "node": node_a }),
		)
		.await;
	assert!(cross_tenant.get("errors").is_some(), "{cross_tenant}");
	assert!(
		test_root(async |outside| service::get_collection(
			outside,
			&env.federation,
			&carol.identity,
			&node_b,
			&super::repository::CollectionRef::Id(col.id),
		)
		.await)
		.await
		.is_err()
	);
}

#[rstest]
#[tokio::test]
async fn v4_data_change_triggers_are_pointer_only_filtered_and_recheck_node_read(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let (node, auth) = env
		.seed_tenant_with_policy("acme", duty_watcher_policy("acme", true))
		.await;
	let alice = env.browser_person(&auth, "acme", "alice").await;
	let bob = env.browser_person(&auth, "acme", "bob").await;
	let (thread_id, _) = env.seed_run("acme", &node, &bob).await;

	// Bob owns the Duty watching `invoices` on `node`.
	let duty_id = env
		.seed_duty(
			"acme",
			thread_id,
			&bob,
			"Invoice watcher",
			"Observe paid invoices",
		)
		.await;
	let filter = serde_json::from_value(json!({
		"condition": {
			"field": "status",
			"value_type": "text",
			"op": "exact",
			"value": "paid"
		}
	}))
	.unwrap();
	let filtered_trigger = duty_events::execute(
		&env.federation,
		Actor::Subject(bob.identity.clone()),
		duty_events::Operation::Create(
			duty_id,
			CreateTrigger {
				kind: TriggerKind::DataChange {
					node: node.clone(),
					collection: "invoices".into(),
					filter: Some(filter),
				},
				while_busy: WhileBusy::All,
				allow_own_events: false,
			},
		),
	)
	.await
	.unwrap();
	let filtered_trigger_id = Uuid::parse_str(filtered_trigger["id"].as_str().unwrap()).unwrap();
	duty_events::execute(
		&env.federation,
		Actor::Subject(bob.identity.clone()),
		duty_events::Operation::Create(
			duty_id,
			CreateTrigger {
				kind: TriggerKind::DataChange {
					node: node.clone(),
					collection: "invoices".into(),
					filter: None,
				},
				while_busy: WhileBusy::All,
				allow_own_events: false,
			},
		),
	)
	.await
	.unwrap();

	let invoices = test_root(async |outside| {
		service::create_collection(
			outside,
			&env.federation,
			&alice.identity,
			&node,
			"invoices",
			None,
		)
		.await
	})
	.await
	.unwrap();
	let rec = test_root(async |outside| {
		service::insert_record(
			outside,
			&env.federation,
			&alice.identity,
			&node,
			invoices.id,
			None,
			&json!({ "status": "draft", "secret_memo": "confidential-value" }),
			Vec::new(),
			&service::CallContext::default(),
		)
		.await
	})
	.await
	.unwrap();

	// Inspect raw duty_events payload: pointer-only, zero record field values leaked.
	let rows: Vec<(Uuid, Value, String, bool)> = sqlx::query_as(
		"SELECT trigger_id, payload, outcome, payload_visible FROM duty_events WHERE tenant = 'acme' AND duty_id = $1 ORDER BY seq",
	)
	.bind(duty_id)
	.fetch_all(env.driver())
	.await
	.unwrap();
	assert_eq!(rows.len(), 2, "{rows:?}");
	for (_, payload, _, _) in &rows {
		assert_eq!(payload["record_id"], rec.id.to_string());
		assert_eq!(payload["version"], 1);
		let serialized = payload.to_string();
		assert!(!serialized.contains("confidential-value"), "{serialized}");
		assert!(!serialized.contains("draft"), "{serialized}");
	}
	let filtered_row = rows
		.iter()
		.find(|(tid, _, _, _)| *tid == filtered_trigger_id)
		.unwrap();
	assert_eq!(
		filtered_row.2, "filtered",
		"non-matching trigger should be filtered"
	);

	// Correlate with POST /api/app.
	let fetched = env
		.graphql(
			&alice,
			"query($node: String!, $id: ID!) { record(node: $node, collectionName: \"invoices\", id: $id) { id version } }",
			json!({ "node": node, "id": rec.id.to_string() }),
		)
		.await;
	assert_eq!(fetched["data"]["record"]["id"], rec.id.to_string());
	assert_eq!(fetched["data"]["record"]["version"], 1);

	// Revoke Bob's node.read and trigger a matching update -> delivery re-check refuses.
	env.replace_policy(&auth, "acme", duty_watcher_policy("acme", false))
		.await;
	test_root(async |outside| {
		service::update_record(
			outside,
			&env.federation,
			&alice.identity,
			&node,
			invoices.id,
			rec.id,
			1,
			&json!({ "status": "paid" }),
			Vec::new(),
			&service::CallContext::default(),
		)
		.await
	})
	.await
	.unwrap();
	let after_revoke: Vec<(Value, String, bool)> = sqlx::query_as(
		"SELECT payload, outcome, payload_visible FROM duty_events WHERE tenant = 'acme' AND duty_id = $1 AND (payload->>'version')::int = 2",
	)
	.bind(duty_id)
	.fetch_all(env.driver())
	.await
	.unwrap();
	assert_eq!(after_revoke.len(), 2, "{after_revoke:?}");
	for (_, outcome, payload_visible) in after_revoke {
		assert_eq!(outcome, "failed");
		assert!(!payload_visible);
	}

	// Of two equal keyed writes at once, one tells each trigger once.
	let insert = "mutation($n: String!, $data: JSON!, $key: String) { insertRecord(node: $n, collectionName: \"invoices\", data: $data, idempotencyKey: $key) { record { id version } } }";
	let keyed = json!({ "n": node, "data": { "status": "paid" }, "key": "k" });
	let (one, two) = tokio::join!(
		env.graphql(&alice, insert, keyed.clone()),
		env.graphql(&alice, insert, keyed)
	);
	assert!(one.get("errors").is_none(), "{one}");
	assert_eq!(one, two);
	let id = one["data"]["insertRecord"]["record"]["id"]
		.as_str()
		.unwrap();
	let told = format!(
		"SELECT count(*) FROM duty_events WHERE tenant = 'acme' AND payload->>'record_id' = '{id}'"
	);
	assert_eq!(env.count(&told).await, 2);
}

/// A Collection may share its name and fields with the Reports app's (#1868).
/// Retention still ends versions and deleted Records only, never a live one.
#[rstest]
#[tokio::test]
async fn retention_keeps_live_records_of_a_collection_named_measurement(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let (default_node, auth) = env
		.seed_tenant_with_policy("acme", full_policy("acme", &["alice"]))
		.await;
	let alice = env.browser_person(&auth, "acme", "alice").await;
	let namesake = test_root(async |outside| {
		service::create_collection(
			outside,
			&env.federation,
			&alice.identity,
			&default_node,
			"measurement",
			Some(7),
		)
		.await
	})
	.await
	.unwrap();
	let live = test_root(async |outside| {
		service::insert_record(
			outside,
			&env.federation,
			&alice.identity,
			&default_node,
			namesake.id,
			None,
			&json!({
				"indicatorId": "lab-7",
				"value": 1,
				"measuredAt": "2020-01-01T00:00:00Z",
			}),
			Vec::new(),
			&service::CallContext::default(),
		)
		.await
	})
	.await
	.unwrap();
	sqlx::query(
		"UPDATE collection_record_versions SET changed_at = $1 WHERE tenant = 'acme' AND record_id = $2",
	)
	.bind(Utc::now() - Duration::days(400))
	.bind(live.id)
	.execute(env.driver())
	.await
	.unwrap();
	test_root(async |outside| {
		maintenance::sweep_at(outside, &env.federation.store, Utc::now()).await
	})
	.await
	.unwrap();
	for table in [
		"collection_records WHERE deleted_at IS NULL AND id",
		"collection_record_versions WHERE version = 1 AND record_id",
	] {
		assert_eq!(
			env.count(&format!("SELECT count(*) FROM {table} = '{}'", live.id))
				.await,
			1,
			"{table}"
		);
	}
}

#[rstest]
#[tokio::test]
async fn lifecycle_retention_quota_and_node_purge(#[from(database)] database: DatabaseFuture) {
	let env = TestEnv::new(database.await).await;
	let (default_node, auth) = env
		.seed_tenant_with_policy("acme", full_policy("acme", &["alice"]))
		.await;
	let purge_node_name = env.create_node("acme", "Temp").await;
	let alice = env.browser_person(&auth, "acme", "alice").await;
	let (col_id, child_col_id) =
		Box::pin(lifecycle_and_retention_phase(&env, &alice, &default_node)).await;
	Box::pin(delete_restore_and_purge_phase(
		&env,
		&alice,
		&default_node,
		&purge_node_name,
		col_id,
		child_col_id,
	))
	.await;
}

async fn lifecycle_and_retention_phase(
	env: &TestEnv,
	alice: &BrowserPerson,
	default_node: &str,
) -> (Uuid, Uuid) {
	// All 5 collections tables must carry Node("node") ownership for ADR 0083 purge.
	for table in [
		"collections",
		"collection_rules",
		"collection_records",
		"collection_record_versions",
		"collection_unique_values",
	] {
		assert_eq!(
			ownership(table).unwrap(),
			Ownership::Node("node"),
			"{table}"
		);
	}

	// Collection delete / includeDeleted / restore / retention_days pruning.
	let col = test_root(async |outside| {
		service::create_collection(
			outside,
			&env.federation,
			&alice.identity,
			default_node,
			"docs",
			Some(7),
		)
		.await
	})
	.await
	.unwrap();
	let rec = test_root(async |outside| {
		service::insert_record(
			outside,
			&env.federation,
			&alice.identity,
			default_node,
			col.id,
			None,
			&json!({ "title": "v1" }),
			Vec::new(),
			&service::CallContext::default(),
		)
		.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		service::update_record(
			outside,
			&env.federation,
			&alice.identity,
			default_node,
			col.id,
			rec.id,
			1,
			&json!({ "title": "v2" }),
			Vec::new(),
			&service::CallContext::default(),
		)
		.await
	})
	.await
	.unwrap();
	// Backdate version 1 beyond retention_days (7) and verify version 2 stays.
	sqlx::query(
		"UPDATE collection_record_versions SET changed_at = $1 WHERE tenant = 'acme' AND record_id = $2 AND version = 1",
	)
	.bind(Utc::now() - Duration::days(10))
	.bind(rec.id)
	.execute(env.driver())
	.await
	.unwrap();
	test_root(async |outside| {
		maintenance::sweep_at(outside, &env.federation.store, Utc::now()).await
	})
	.await
	.unwrap();
	assert_eq!(
		env.count(&format!(
			"SELECT count(*) FROM collection_record_versions WHERE tenant = 'acme' AND record_id = '{}'",
			rec.id
		))
		.await,
		1
	);

	// Soft-delete record -> reference shows deleted: true; restore -> deleted: false; purge sweep.
	let child_col = test_root(async |outside| {
		service::create_collection(
			outside,
			&env.federation,
			&alice.identity,
			default_node,
			"links",
			None,
		)
		.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		service::set_rule(
			outside,
			&env.federation,
			&alice.identity,
			default_node,
			child_col.id,
			"doc_id",
			&super::repository::CollectionRuleSpec::Reference {
				target_collection: super::repository::CollectionRef::Id(col.id),
			},
		)
		.await
	})
	.await
	.unwrap();
	let link = test_root(async |outside| {
		service::insert_record(
			outside,
			&env.federation,
			&alice.identity,
			default_node,
			child_col.id,
			None,
			&json!({ "doc_id": rec.id.to_string() }),
			Vec::new(),
			&service::CallContext::default(),
		)
		.await
	})
	.await
	.unwrap();
	let del_rec = test_root(async |outside| {
		service::delete_record(
			outside,
			&env.federation,
			&alice.identity,
			default_node,
			col.id,
			rec.id,
			2,
			Vec::new(),
			&service::CallContext::default(),
		)
		.await
	})
	.await
	.unwrap();
	assert!(del_rec.deleted_at.is_some());
	let ref_deleted = env
		.graphql(
			alice,
			"query($node: String!) { records(node: $node, collectionName: \"links\", includeReferences: [\"doc_id\"]) { references } }",
			json!({ "node": default_node }),
		)
		.await;
	assert_eq!(
		ref_deleted["data"]["records"]["references"][link.id.to_string()]["doc_id"]["deleted"],
		true
	);
	let restored_rec = test_root(async |outside| {
		service::restore_record(
			outside,
			&env.federation,
			&alice.identity,
			default_node,
			col.id,
			rec.id,
			Vec::new(),
			&service::CallContext::default(),
		)
		.await
	})
	.await
	.unwrap();
	assert!(restored_rec.deleted_at.is_none());

	// Delete record and sweep past 90 days.
	let del_rec2 = test_root(async |outside| {
		service::delete_record(
			outside,
			&env.federation,
			&alice.identity,
			default_node,
			col.id,
			rec.id,
			restored_rec.version,
			Vec::new(),
			&service::CallContext::default(),
		)
		.await
	})
	.await
	.unwrap();
	assert!(del_rec2.purge_after.is_some());
	test_root(async |outside| {
		maintenance::sweep_at(
			outside,
			&env.federation.store,
			Utc::now() + Duration::days(91),
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(
		env.count(&format!(
			"SELECT count(*) FROM collection_records WHERE tenant = 'acme' AND id = '{}'",
			rec.id
		))
		.await,
		0
	);
	(col.id, child_col.id)
}

async fn delete_restore_and_purge_phase(
	env: &TestEnv,
	alice: &BrowserPerson,
	default_node: &str,
	purge_node_name: &str,
	col_id: Uuid,
	child_col_id: Uuid,
) {
	// Soft-delete collection -> hidden by default, visible with includeDeleted (rules = []), restore, then sweep past 30 days.
	let deleted_col = test_root(async |outside| {
		service::delete_collection(
			outside,
			&env.federation,
			&alice.identity,
			default_node,
			col_id,
		)
		.await
	})
	.await
	.unwrap();
	assert!(deleted_col.deleted_at.is_some());
	let hidden = env
		.graphql(
			alice,
			"query($node: String!) { collections(node: $node) { id } }",
			json!({ "node": default_node }),
		)
		.await;
	assert!(
		!hidden["data"]["collections"]
			.as_array()
			.unwrap()
			.iter()
			.any(|c| c["id"] == col_id.to_string())
	);
	let shown = env
		.graphql(
			alice,
			"query($node: String!) { collections(node: $node, includeDeleted: true) { id rules { id } } }",
			json!({ "node": default_node }),
		)
		.await;
	assert!(shown.get("errors").is_none(), "{shown}");
	test_root(async |outside| {
		service::restore_collection(
			outside,
			&env.federation,
			&alice.identity,
			default_node,
			col_id,
		)
		.await
	})
	.await
	.unwrap();
	// Remove referencing rule on child_col so sweep_at purges `col` cleanly.
	let child_rules = test_root(async |outside| {
		service::list_rules(
			outside,
			&env.federation,
			&alice.identity,
			default_node,
			child_col_id,
		)
		.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		service::remove_rule(
			outside,
			&env.federation,
			&alice.identity,
			default_node,
			child_col_id,
			child_rules[0].id,
		)
		.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		service::delete_collection(
			outside,
			&env.federation,
			&alice.identity,
			default_node,
			col_id,
		)
		.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		maintenance::sweep_at(
			outside,
			&env.federation.store,
			Utc::now() + Duration::days(31),
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(
		env.count(&format!(
			"SELECT count(*) FROM collections WHERE tenant = 'acme' AND id = '{col_id}'"
		))
		.await,
		0
	);

	// Tight retained_bytes quota refuses new insert with QUOTA_EXCEEDED.
	let limit_row = CoreCapacityLimits::build()
		.tenant("acme".to_owned())
		.retained_bytes(Some(16))
		.scratch_capacity_bytes(None)
		.completion_attachment_files(None)
		.completion_attachment_bytes(None)
		.revision(1)
		.updated_at(Utc::now())
		.finish();
	let mut fixture_tx = env.database.begin_fixture().await;
	CoreCapacityLimits::objects()
		.insert_with_executor(&mut *fixture_tx, &limit_row)
		.await
		.unwrap();
	fixture_tx.commit().await.unwrap();
	let quota_err = env
		.graphql(
			alice,
			"mutation($node: String!, $data: JSON!) { insertRecord(node: $node, collectionName: \"links\", data: $data) { version } }",
			json!({ "node": default_node, "data": { "label": "exceeds-tiny-quota-limit-bytes" } }),
		)
		.await;
	assert_eq!(
		quota_err["errors"][0]["extensions"]["code"], "QUOTA_EXCEEDED",
		"{quota_err}"
	);

	// Lift quota, seed collection on secondary Node, and run node_purge (calls rows::validate).
	sqlx::query("DELETE FROM core_capacity_limits WHERE tenant = 'acme'")
		.execute(env.driver())
		.await
		.unwrap();
	let temp_col = test_root(async |outside| {
		service::create_collection(
			outside,
			&env.federation,
			&alice.identity,
			purge_node_name,
			"ephemeral",
			None,
		)
		.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		service::set_rule(
			outside,
			&env.federation,
			&alice.identity,
			purge_node_name,
			temp_col.id,
			"k",
			&super::repository::CollectionRuleSpec::Unique,
		)
		.await
	})
	.await
	.unwrap();
	test_root(async |outside| {
		service::insert_record(
			outside,
			&env.federation,
			&alice.identity,
			purge_node_name,
			temp_col.id,
			None,
			&json!({ "k": "v" }),
			Vec::new(),
			&service::CallContext::default(),
		)
		.await
	})
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO node_deletions (id, tenant, node, deleted_at, deleted_by_kind, purge_after, purge_step, purge_failures) \
		 VALUES ($1, 'acme', $2, clock_timestamp(), 'deployment_administrator', clock_timestamp() + interval '30 days', $3, 0)",
	)
	.bind(Uuid::new_v4())
	.bind(purge_node_name)
	.bind(aidash_domain::nodes::deletion::PurgeStep::FIRST.as_str())
	.execute(env.driver())
	.await
	.unwrap();
	for deletion in
		test_root(async |outside| node_purge::claim(outside, &env.federation.store).await)
			.await
			.unwrap()
	{
		crate::database::run_owner(crate::database::run_root(async |outside| {
			node_purge::purge_node(outside, &env.federation.store, deletion).await
		}))
		.await
		.unwrap();
	}
	assert_eq!(
		env.count(&format!(
			"SELECT count(*) FROM collections WHERE tenant = 'acme' AND node = '{purge_node_name}'"
		))
		.await,
		0
	);
	assert_eq!(
		env.count(&format!(
			"SELECT count(*) FROM collections WHERE tenant = 'acme' AND node = '{default_node}'"
		))
		.await,
		1
	);
}

#[rstest]
#[tokio::test]
async fn records_scoped_reads_include_mutation_projections(
	#[from(database)] database: DatabaseFuture,
) {
	use aidash_domain::app_api::{AppCallerKind, AppTokenClaims, DeclaredEffect, DeclaredEffects};
	let env = TestEnv::new(database.await).await;
	let (node, auth) = env
		.seed_tenant_with_policy("acme", full_policy("acme", &["alice"]))
		.await;
	let alice = env.browser_person(&auth, "acme", "alice").await;
	let (_, run) = env.seed_run("acme", &node, &alice).await;
	let collection = test_root(async |outside| {
		service::create_collection(
			outside,
			&env.federation,
			&alice.identity,
			&node,
			"invoices",
			None,
		)
		.await
	})
	.await
	.unwrap();
	let invoice = test_root(async |outside| {
		service::insert_record(
			outside,
			&env.federation,
			&alice.identity,
			&node,
			collection.id,
			None,
			&json!({"amount":42}),
			vec![],
			&service::CallContext::default(),
		)
		.await
	})
	.await
	.unwrap();
	let request = async |effect, query: &str| {
		let token = super::scope_token::mint(
			&env.federation,
			&AppTokenClaims {
				tenant: "acme".into(),
				subject: "alice".into(),
				caller_kind: AppCallerKind::ScriptRun,
				app_version_id: None,
				app: None,
				placement: None,
				placement_settings: json!({}),
				node: Some(aidash_domain::nodes::NodeName::parse(&node).unwrap()),
				declared_effects: DeclaredEffects::new([effect]),
				run_id: Some(run.id),
				run_task_id: Some(run.task_id),
				duty_id: None,
				script_tool_version: Some("tool@1".into()),
				invocation_id: Some(Uuid::now_v7()),
				exp: (Utc::now() + Duration::minutes(10)).timestamp(),
			},
		)
		.unwrap();
		let variables = json!({
			"n":node,
			"c":collection.id,
			"id":invoice.id,
			"patch":{"code":"accepted"},
			"ops":[{"op":"update","id":invoice.id,"expected_version":1,"patch":{"code":"bad"}}],
		});
		let response = env
			.http
			.post(format!("{}/api/app", env.server.url))
			.bearer_auth(token)
			.json(&json!({"query":query,"variables":variables}))
			.send()
			.await
			.unwrap();
		assert_eq!(response.status().as_u16(), 200);
		response.json::<Value>().await.unwrap()
	};
	for query in [
		r#"mutation($n:String!, $c:ID!, $id:ID!, $patch:JSON!) { updateRecord(node:$n, collectionId:$c, id:$id, expectedVersion:1, patch:$patch) { r:record { ...details } } } fragment details on RecordObject { secret:data }"#,
		r#"mutation($n:String!, $c:ID!, $ops:JSON!) { batchWriteRecords(node:$n, collectionId:$c, operations:$ops) { record { createdBy } } }"#,
		r#"mutation($n:String!) { createCollection(node:$n,name:"draft") { rules { id } } }"#,
	] {
		let denied = request(DeclaredEffect::RecordsWrite, query).await;
		assert_eq!(
			denied["errors"][0]["extensions"]["code"], "FORBIDDEN",
			"{denied}"
		);
	}
	let written = request(
		DeclaredEffect::RecordsWrite,
		r#"mutation($n:String!, $c:ID!, $id:ID!, $patch:JSON!) {
            updateRecord(node:$n, collectionId:$c, id:$id, expectedVersion:1, patch:$patch) {
                version
            }
        }"#,
	)
	.await;
	assert_eq!(written["data"]["updateRecord"]["version"], 2, "{written}");
	let reads = format!(
		"SELECT count(*) FROM app_run_reads WHERE run_id = '{}' AND kind = 'records:read' AND node = '{node}'",
		run.id
	);
	assert_eq!(env.count(&reads).await, 0);
	for _ in 0..2 {
		let result = request(
			DeclaredEffect::RecordsRead,
			r#"query($n:String!, $c:ID!) { records(node:$n,collectionId:$c) { records { data } } }"#,
		)
		.await;
		assert_eq!(
			result["data"]["records"]["records"][0]["data"],
			json!({"amount":42,"code":"accepted"}),
			"{result}"
		);
	}
	assert_eq!(env.count(&reads).await, 1);
	for (allowed, count) in [(true, 1), (false, 3)] {
		let audit = format!(
			"SELECT count(*) FROM app_read_audit WHERE tenant = 'acme' AND node = '{node}' AND viewer = 'alice' AND kind = 'records:read' AND allowed = {allowed}"
		);
		assert_eq!(env.count(&audit).await, count);
	}
}

#[rstest]
#[tokio::test]
async fn a_repeated_record_write_under_one_key_happens_once(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let (node, auth) = env
		.seed_tenant_with_policy("acme", full_policy("acme", &["alice", "bob"]))
		.await;
	let alice = env.browser_person(&auth, "acme", "alice").await;
	let bob = env.browser_person(&auth, "acme", "bob").await;
	test_root(async |outside| {
		service::create_collection(
			outside,
			&env.federation,
			&alice.identity,
			&node,
			"invoices",
			None,
		)
		.await
	})
	.await
	.unwrap();
	const FIELDS: &str = "record { id version data createdBy createdAt updatedAt deletedAt purgeAfter } version changedFields";
	let insert = format!(
		"mutation($n: String!, $data: JSON!, $key: String) {{ insertRecord(node: $n, collectionName: \"invoices\", data: $data, idempotencyKey: $key) {{ {FIELDS} }} }}"
	);
	let update = format!(
		"mutation($n: String!, $id: ID!, $v: Int!, $patch: JSON!, $key: String) {{ updateRecord(node: $n, collectionName: \"invoices\", id: $id, expectedVersion: $v, patch: $patch, idempotencyKey: $key) {{ {FIELDS} }} }}"
	);
	let delete = format!(
		"mutation($n: String!, $id: ID!, $v: Int!, $key: String) {{ deleteRecord(node: $n, collectionName: \"invoices\", id: $id, expectedVersion: $v, idempotencyKey: $key) {{ {FIELDS} }} }}"
	);
	let restore = format!(
		"mutation($n: String!, $id: ID!, $key: String) {{ restoreRecord(node: $n, collectionName: \"invoices\", id: $id, idempotencyKey: $key) {{ {FIELDS} }} }}"
	);
	let batch = "mutation($n: String!, $ops: JSON!, $key: String) { batchWriteRecords(node: $n, collectionName: \"invoices\", operations: $ops, idempotencyKey: $key) { changeKind record { id version data } } }";
	let conflicts = |answer: &Value| {
		assert_eq!(
			answer["errors"][0]["extensions"]["code"], "CONFLICT",
			"{answer}"
		);
	};
	let versions = "SELECT count(*) FROM collection_record_versions WHERE tenant = 'acme'";

	// Two equal inserts at once, then a late one, make one Record.
	let first = json!({ "n": node, "data": { "code": "A-1", "amount": 1.5 }, "key": "k" });
	let (one, two) = tokio::join!(
		env.graphql(&alice, &insert, first.clone()),
		env.graphql(&alice, &insert, first.clone())
	);
	assert!(one.get("errors").is_none(), "{one}");
	assert_eq!(one, two);
	assert_eq!(env.count(versions).await, 1);
	let id = one["data"]["insertRecord"]["record"]["id"].clone();

	conflicts(
		&env.graphql(
			&alice,
			&insert,
			json!({ "n": node, "data": { "code": "A-2" }, "key": "k" }),
		)
		.await,
	);
	// Another person's equal key is another key.
	let of_bob = env.graphql(&bob, &insert, first.clone()).await;
	assert_ne!(
		of_bob["data"]["insertRecord"]["record"]["id"], id,
		"{of_bob}"
	);
	assert_eq!(env.count(versions).await, 2);

	// The answer stays that of the first write after the Record has moved on.
	let change = json!({ "n": node, "id": id, "v": 1, "patch": { "amount": 2 }, "key": "k" });
	let changed = env.graphql(&alice, &update, change.clone()).await;
	assert_eq!(changed["data"]["updateRecord"]["version"], 2, "{changed}");
	let moved_on = env
		.graphql(
			&alice,
			&update,
			json!({ "n": node, "id": id, "v": 2, "patch": { "amount": 3 } }),
		)
		.await;
	assert_eq!(moved_on["data"]["updateRecord"]["version"], 3, "{moved_on}");
	assert_eq!(env.graphql(&alice, &update, change).await, changed);
	assert_eq!(env.graphql(&alice, &insert, first.clone()).await, one);
	// The last patch has the same effect. To accept it would confirm a guess
	// about data the caller may not read.
	for patch in [
		json!({ "amount": 9 }),
		json!({ "code": "A-1" }),
		json!({ "amount": 2, "code": "A-1" }),
	] {
		conflicts(
			&env.graphql(
				&alice,
				&update,
				json!({ "n": node, "id": id, "v": 1, "patch": patch, "key": "k" }),
			)
			.await,
		);
	}

	let removal = json!({ "n": node, "id": id, "v": 3, "key": "k" });
	let removed = env.graphql(&alice, &delete, removal.clone()).await;
	assert!(
		removed["data"]["deleteRecord"]["record"]["purgeAfter"].is_string(),
		"{removed}"
	);
	let revival = json!({ "n": node, "id": id, "key": "k" });
	let revived = env.graphql(&alice, &restore, revival.clone()).await;
	assert_eq!(revived["data"]["restoreRecord"]["version"], 5, "{revived}");
	assert_eq!(env.graphql(&alice, &delete, removal).await, removed);
	assert_eq!(
		env.graphql(&alice, &restore, revival.clone()).await,
		revived
	);
	assert_eq!(env.count(versions).await, 6);

	let operations = json!([
		{ "op": "insert", "data": { "code": "B-1" } },
		{ "op": "update", "id": id, "expected_version": 5, "patch": { "amount": 6 } },
	]);
	let both = json!({ "n": node, "ops": operations, "key": "k" });
	let written = env.graphql(&alice, batch, both.clone()).await;
	assert_eq!(
		written["data"]["batchWriteRecords"][1]["record"]["version"], 6,
		"{written}"
	);
	assert_eq!(env.graphql(&alice, batch, both).await, written);
	let longer = json!([
		operations[0], operations[1],
		{ "op": "insert", "data": { "code": "B-2" } },
	]);
	for other in [json!([operations[0]]), longer] {
		conflicts(
			&env.graphql(
				&alice,
				batch,
				json!({ "n": node, "ops": other, "key": "k" }),
			)
			.await,
		);
	}
	assert_eq!(env.count(versions).await, 8);

	// Nor does an old restore bring back a Record that was deleted again, once
	// retention has pruned the version it made.
	let again = env
		.graphql(
			&alice,
			&delete,
			json!({ "n": node, "id": id, "v": 6, "key": "again" }),
		)
		.await;
	assert_eq!(again["data"]["deleteRecord"]["version"], 7, "{again}");
	sqlx::query("DELETE FROM collection_record_versions WHERE record_id = $1 AND version = 5")
		.bind(Uuid::parse_str(id.as_str().unwrap()).unwrap())
		.execute(env.driver())
		.await
		.unwrap();
	let rewritten = env.count(versions).await;
	conflicts(&env.graphql(&alice, &restore, revival).await);
	assert_eq!(env.count(versions).await, rewritten);

	// Once retention has pruned the first version, a repeat is refused.
	sqlx::query("DELETE FROM collection_record_versions WHERE record_id = $1 AND version = 1")
		.bind(Uuid::parse_str(id.as_str().unwrap()).unwrap())
		.execute(env.driver())
		.await
		.unwrap();
	conflicts(&env.graphql(&alice, &insert, first).await);
	// Nor does an update under its old key and another expected version.
	sqlx::query("DELETE FROM collection_record_versions WHERE record_id = $1 AND version = 2")
		.bind(Uuid::parse_str(id.as_str().unwrap()).unwrap())
		.execute(env.driver())
		.await
		.unwrap();
	let rewritten = env.count(versions).await;
	let newer = json!({ "n": node, "id": id, "v": 7, "patch": { "amount": 2 }, "key": "k" });
	conflicts(&env.graphql(&alice, &update, newer).await);
	assert_eq!(env.count(versions).await, rewritten);

	// A purged Record does not come back under the key that made it, and a new
	// key makes another one.
	let short = json!({ "n": node, "data": { "code": "C-1" }, "key": "short" });
	let made = env.graphql(&alice, &insert, short.clone()).await;
	let short_lived = &made["data"]["insertRecord"]["record"]["id"];
	let gone = json!({ "n": node, "id": short_lived, "v": 1 });
	let gone = env.graphql(&alice, &delete, gone).await;
	assert_eq!(gone["data"]["deleteRecord"]["version"], 2, "{gone}");
	test_root(async |outside| {
		maintenance::sweep_at(
			outside,
			&env.federation.store,
			Utc::now() + Duration::days(aidash_domain::collections::RECORD_RESTORE_DAYS + 1),
		)
		.await
	})
	.await
	.unwrap();
	let made_before = "SELECT count(*) FROM collection_records WHERE data->>'code' = 'C-1'";
	assert_eq!(env.count(made_before).await, 0);
	conflicts(&env.graphql(&alice, &insert, short.clone()).await);
	let other = json!({ "n": node, "data": { "code": "C-2" }, "key": "short" });
	conflicts(&env.graphql(&alice, &insert, other).await);
	assert_eq!(env.count(made_before).await, 0);
	let fresh = json!({ "n": node, "data": { "code": "C-1" }, "key": "fresh" });
	let fresh = env.graphql(&alice, &insert, fresh).await;
	assert!(fresh.get("errors").is_none(), "{fresh}");
	assert_eq!(env.count(made_before).await, 1);

	for key in ["", " ", "a\0b", &"x".repeat(257)] {
		let refused = env
			.graphql(
				&alice,
				&insert,
				json!({ "n": node, "data": {}, "key": key }),
			)
			.await;
		assert_eq!(
			refused["errors"][0]["extensions"]["code"], "INVALID",
			"{refused}"
		);
	}
}

pub(super) async fn wait_for_ungranted_advisory_lock(driver: &sqlx::PgPool, mode: &str) -> bool {
	for _ in 0..40 {
		let waiting: i64 = sqlx::query_scalar(
			"SELECT count(*) FROM pg_locks \
			 WHERE database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
			   AND locktype = 'advisory' \
			   AND mode = $1 \
			   AND NOT granted",
		)
		.bind(mode)
		.fetch_one(driver)
		.await
		.unwrap();
		if waiting > 0 {
			return true;
		}
		tokio::time::sleep(std::time::Duration::from_millis(25)).await;
	}
	false
}

#[rstest]
#[tokio::test]
async fn data_change_subscription_fence_linearizes_registrations_across_both_sides_of_second_select(
	#[from(database)] database: DatabaseFuture,
) {
	use crate::apps::workspaces::repositories::duty_events::test_hooks::{PauseGuard, Point};
	use std::time::Duration;

	let env = TestEnv::new(database.await).await;
	let (node, auth) = env
		.seed_tenant_with_policy("acme", duty_watcher_policy("acme", true))
		.await;
	let alice = env.browser_person(&auth, "acme", "alice").await;
	let bob = env.browser_person(&auth, "acme", "bob").await;
	let (thread_id, _) = env.seed_run("acme", &node, &bob).await;

	// Case 1 & Case 2: writer paused BEFORE and AFTER the second subscriber SELECT
	// (with initially no watching Duty) must hold the per-Collection subscription
	// fence through commit so a concurrent DataChange registration blocks until
	// the write commits rather than completing while the Record is uncommitted.
	for (collection_name, pause_point) in [
		("fence_before_select", Point::BeforeSecondSelect),
		("fence_after_select", Point::AfterSecondSelect),
	] {
		let col = test_root(async |outside| {
			service::create_collection(
				outside,
				&env.federation,
				&alice.identity,
				&node,
				collection_name,
				None,
			)
			.await
		})
		.await
		.unwrap();
		let duty_id = env
			.seed_duty(
				"acme",
				thread_id,
				&bob,
				&format!("Watcher for {collection_name}"),
				"Observe committed record changes",
			)
			.await;

		let mut writer_pause = PauseGuard::arm(pause_point, "acme", &node, collection_name);
		let writer_f = env.federation.clone();
		let writer_id = alice.identity.clone();
		let writer_node = node.clone();
		let writer_task = tokio::spawn(async move {
			test_root(async |outside| {
				service::insert_record(
					outside,
					&writer_f,
					&writer_id,
					&writer_node,
					col.id,
					None,
					&json!({ "phase": "v1" }),
					Vec::new(),
					&service::CallContext::default(),
				)
				.await
			})
			.await
		});
		tokio::time::timeout(Duration::from_secs(10), writer_pause.arrived())
			.await
			.expect("writer should reach pause point");

		let reg_f = env.federation.clone();
		let reg_actor = Actor::Subject(bob.identity.clone());
		let reg_node = node.clone();
		let reg_col = collection_name.to_owned();
		let mut reg_task = tokio::spawn(async move {
			duty_events::execute(
				&reg_f,
				reg_actor,
				duty_events::Operation::Create(
					duty_id,
					CreateTrigger {
						kind: TriggerKind::DataChange {
							node: reg_node,
							collection: reg_col,
							filter: None,
						},
						while_busy: WhileBusy::All,
						allow_own_events: false,
					},
				),
			)
			.await
		});

		assert!(
			wait_for_ungranted_advisory_lock(env.driver(), "ExclusiveLock").await,
			"{collection_name} ({pause_point:?}): trigger registration did not wait on subscription fence"
		);
		assert!(
			tokio::time::timeout(Duration::from_millis(150), &mut reg_task)
				.await
				.is_err(),
			"{collection_name} ({pause_point:?}): trigger registration committed before paused writer"
		);

		// Release writer: v1 commits first, then registration completes.
		writer_pause.release();
		let v1 = tokio::time::timeout(Duration::from_secs(10), writer_task)
			.await
			.expect("writer should finish")
			.unwrap()
			.unwrap();
		assert_eq!(v1.version, 1);

		tokio::time::timeout(Duration::from_secs(10), reg_task)
			.await
			.expect("registration should finish after writer commit")
			.unwrap()
			.unwrap();

		// Because v1 committed before registration completed, v1 has 0 events, and
		// every write committed after registration emits its durable event.
		let events_after_v1 = env
			.count(&format!(
				"SELECT count(*) FROM duty_events WHERE tenant = 'acme' AND duty_id = '{duty_id}'"
			))
			.await;
		assert_eq!(events_after_v1, 0, "{collection_name}");

		let v2 = test_root(async |outside| {
			service::update_record(
				outside,
				&env.federation,
				&alice.identity,
				&node,
				col.id,
				v1.id,
				1,
				&json!({ "phase": "v2" }),
				Vec::new(),
				&service::CallContext::default(),
			)
			.await
		})
		.await
		.unwrap();
		assert_eq!(v2.version, 2);

		let events: Vec<(Value,)> = sqlx::query_as(
			"SELECT payload FROM duty_events WHERE tenant = 'acme' AND duty_id = $1 ORDER BY seq",
		)
		.bind(duty_id)
		.fetch_all(env.driver())
		.await
		.unwrap();
		assert_eq!(events.len(), 1, "{collection_name}: {events:?}");
		assert_eq!(events[0].0["record_id"], v1.id.to_string());
		assert_eq!(events[0].0["version"], 2);
	}

	// Case 3: trigger registration acquires the fence first and pauses after
	// inserting the trigger row (before commit). A concurrent record write must
	// wait on the fence, observe the newly committed trigger, and commit both
	// version 1 and the subscriber's durable event.
	{
		let col_name = "fence_trigger_first";
		let col = test_root(async |outside| {
			service::create_collection(
				outside,
				&env.federation,
				&alice.identity,
				&node,
				col_name,
				None,
			)
			.await
		})
		.await
		.unwrap();
		let duty_id = env
			.seed_duty(
				"acme",
				thread_id,
				&bob,
				"Trigger-first watcher",
				"Must observe concurrent insert after trigger commit",
			)
			.await;

		let mut reg_pause = PauseGuard::arm(Point::AfterTriggerInsert, "acme", &node, col_name);
		let reg_f = env.federation.clone();
		let reg_actor = Actor::Subject(bob.identity.clone());
		let reg_node = node.clone();
		let reg_task = tokio::spawn(async move {
			duty_events::execute(
				&reg_f,
				reg_actor,
				duty_events::Operation::Create(
					duty_id,
					CreateTrigger {
						kind: TriggerKind::DataChange {
							node: reg_node,
							collection: col_name.into(),
							filter: None,
						},
						while_busy: WhileBusy::All,
						allow_own_events: false,
					},
				),
			)
			.await
		});
		tokio::time::timeout(Duration::from_secs(10), reg_pause.arrived())
			.await
			.expect("trigger registration should pause after insert");

		let writer_f = env.federation.clone();
		let writer_id = alice.identity.clone();
		let writer_node = node.clone();
		let mut writer_task = tokio::spawn(async move {
			test_root(async |outside| {
				service::insert_record(
					outside,
					&writer_f,
					&writer_id,
					&writer_node,
					col.id,
					None,
					&json!({ "phase": "after-trigger" }),
					Vec::new(),
					&service::CallContext::default(),
				)
				.await
			})
			.await
		});

		assert!(
			wait_for_ungranted_advisory_lock(env.driver(), "ShareLock").await,
			"writer did not wait on subscription fence held by uncommitted trigger registration"
		);
		assert!(
			tokio::time::timeout(Duration::from_millis(150), &mut writer_task)
				.await
				.is_err(),
			"writer committed before paused trigger registration"
		);

		reg_pause.release();
		tokio::time::timeout(Duration::from_secs(10), reg_task)
			.await
			.expect("registration should commit")
			.unwrap()
			.unwrap();
		let v1 = tokio::time::timeout(Duration::from_secs(10), writer_task)
			.await
			.expect("writer should finish after registration commit")
			.unwrap()
			.unwrap();
		assert_eq!(v1.version, 1);

		let events: Vec<(Value,)> = sqlx::query_as(
			"SELECT payload FROM duty_events WHERE tenant = 'acme' AND duty_id = $1 ORDER BY seq",
		)
		.bind(duty_id)
		.fetch_all(env.driver())
		.await
		.unwrap();
		assert_eq!(
			events.len(),
			1,
			"subscriber missed concurrent write: {events:?}"
		);
		assert_eq!(events[0].0["record_id"], v1.id.to_string());
		assert_eq!(events[0].0["version"], 1);
	}

	// Case 4: rollback emits nothing and unblocks waiting registration.
	{
		let col_name = "fence_rollback";
		let col = test_root(async |outside| {
			service::create_collection(
				outside,
				&env.federation,
				&alice.identity,
				&node,
				col_name,
				None,
			)
			.await
		})
		.await
		.unwrap();
		test_root(async |outside| {
			service::set_rule(
				outside,
				&env.federation,
				&alice.identity,
				&node,
				col.id,
				"code",
				&super::repository::CollectionRuleSpec::Required,
			)
			.await
		})
		.await
		.unwrap();
		let existing_duty = env
			.seed_duty(
				"acme",
				thread_id,
				&bob,
				"Existing rollback watcher",
				"Must receive nothing on rollback",
			)
			.await;
		duty_events::execute(
			&env.federation,
			Actor::Subject(bob.identity.clone()),
			duty_events::Operation::Create(
				existing_duty,
				CreateTrigger {
					kind: TriggerKind::DataChange {
						node: node.clone(),
						collection: col_name.into(),
						filter: None,
					},
					while_busy: WhileBusy::All,
					allow_own_events: false,
				},
			),
		)
		.await
		.unwrap();

		// 4a: batch_write fails on second op -> rolls back record and emits 0 events.
		let err = test_root(async |outside| {
			service::batch_write(
				outside,
				&env.federation,
				&alice.identity,
				&node,
				col.id,
				&[
					super::repository::BatchOp::Insert {
						id: None,
						data: json!({ "code": "OK-1" }),
						evidence: Vec::new(),
					},
					super::repository::BatchOp::Insert {
						id: None,
						data: json!({ "other": 1 }),
						evidence: Vec::new(),
					},
				],
				Vec::new(),
				&service::CallContext::default(),
			)
			.await
		})
		.await
		.unwrap_err();
		assert!(matches!(
			err,
			super::repository::CollectionsError::Domain {
				code: super::repository::CollectionsErrorCode::RuleViolation,
				..
			}
		));
		assert_eq!(
			env.count(&format!(
				"SELECT count(*) FROM collection_records WHERE tenant = 'acme' AND collection_id = '{}'",
				col.id
			))
			.await,
			0
		);
		assert_eq!(
			env.count(&format!(
				"SELECT count(*) FROM duty_events WHERE tenant = 'acme' AND duty_id = '{existing_duty}'"
			))
			.await,
			0
		);

		// 4b: explicit rollback after enqueue_data_changes wrote a duty_event row
		// releases the fence for a waiting registration and leaves 0 records & 0 events.
		let second_duty = env
			.seed_duty(
				"acme",
				thread_id,
				&bob,
				"Waiting rollback watcher",
				"Unblocks when paused writer rolls back",
			)
			.await;
		let mut pause = PauseGuard::arm(Point::AfterSecondSelect, "acme", &node, col_name);
		let rollback_f = env.federation.clone();
		let rollback_id = alice.identity.clone();
		let rollback_node = node.clone();
		let rollback_task = tokio::spawn(async move {
			test_root(async |outside| {
				let mut access = crate::database::native::Open::with(outside, async |opening| {
					service::begin_app_access(&opening, &rollback_f.store, &rollback_id).await
				})
				.await
				.unwrap();
				let meta = super::repository::WriteMeta {
					provenance: aidash_domain::collections::WriteProvenance {
						changed_by: rollback_id.subject.clone(),
						changed_at: Utc::now(),
						run_id: None,
						app_version_id: None,
						script_tool_version: None,
						cause_event_id: None,
					},
					evidence: Vec::new(),
					keyed: None,
				};
				let outcome = super::repository::insert_record(
					&mut **access.tx,
					"acme",
					&rollback_node,
					col.id,
					None,
					&json!({ "code": "WILL-ROLLBACK" }),
					&meta,
					None,
				)
				.await
				.unwrap();
				assert_eq!(outcome.affected_duties, vec![existing_duty]);
				let _ = access
					.finish::<()>(Err(crate::Error::Invalid("intentional rollback".into())))
					.await;
			})
			.await;
		});
		tokio::time::timeout(Duration::from_secs(10), pause.arrived())
			.await
			.expect("rollback writer should pause after second select");

		let reg_f = env.federation.clone();
		let reg_actor = Actor::Subject(bob.identity.clone());
		let reg_node = node.clone();
		let mut reg_task = tokio::spawn(async move {
			duty_events::execute(
				&reg_f,
				reg_actor,
				duty_events::Operation::Create(
					second_duty,
					CreateTrigger {
						kind: TriggerKind::DataChange {
							node: reg_node,
							collection: col_name.into(),
							filter: None,
						},
						while_busy: WhileBusy::All,
						allow_own_events: false,
					},
				),
			)
			.await
		});

		assert!(
			wait_for_ungranted_advisory_lock(env.driver(), "ExclusiveLock").await,
			"registration should wait while writer holds fence before rollback"
		);
		assert!(
			tokio::time::timeout(Duration::from_millis(150), &mut reg_task)
				.await
				.is_err()
		);

		pause.release();
		tokio::time::timeout(Duration::from_secs(10), rollback_task)
			.await
			.unwrap()
			.unwrap();
		tokio::time::timeout(Duration::from_secs(10), reg_task)
			.await
			.unwrap()
			.unwrap()
			.unwrap();

		assert_eq!(
			env.count(&format!(
				"SELECT count(*) FROM collection_records WHERE tenant = 'acme' AND collection_id = '{}'",
				col.id
			))
			.await,
			0
		);
		assert_eq!(
			env.count(&format!(
				"SELECT count(*) FROM duty_events WHERE tenant = 'acme' AND duty_id IN ('{existing_duty}', '{second_duty}')"
			))
			.await,
			0
		);
	}

	// Case 5: deleting a DataChange trigger shares the same per-Collection fence
	// (obeying ADR 0256: AdvisoryDataChangeSubscription -> Duties -> DutyTriggers).
	{
		let col_name = "fence_delete_trigger";
		let col = test_root(async |outside| {
			service::create_collection(
				outside,
				&env.federation,
				&alice.identity,
				&node,
				col_name,
				None,
			)
			.await
		})
		.await
		.unwrap();
		let duty_id = env
			.seed_duty(
				"acme",
				thread_id,
				&bob,
				"Delete-fence watcher",
				"Observe before deletion only",
			)
			.await;
		let created = duty_events::execute(
			&env.federation,
			Actor::Subject(bob.identity.clone()),
			duty_events::Operation::Create(
				duty_id,
				CreateTrigger {
					kind: TriggerKind::DataChange {
						node: node.clone(),
						collection: col_name.into(),
						filter: None,
					},
					while_busy: WhileBusy::All,
					allow_own_events: false,
				},
			),
		)
		.await
		.unwrap();
		let trigger_id = Uuid::parse_str(created["id"].as_str().unwrap()).unwrap();

		let mut writer_pause = PauseGuard::arm(Point::AfterSecondSelect, "acme", &node, col_name);
		let writer_f = env.federation.clone();
		let writer_id = alice.identity.clone();
		let writer_node = node.clone();
		let writer_task = tokio::spawn(async move {
			test_root(async |outside| {
				service::insert_record(
					outside,
					&writer_f,
					&writer_id,
					&writer_node,
					col.id,
					None,
					&json!({ "phase": "before-delete" }),
					Vec::new(),
					&service::CallContext::default(),
				)
				.await
			})
			.await
		});
		tokio::time::timeout(Duration::from_secs(10), writer_pause.arrived())
			.await
			.expect("writer should pause after second select");

		let del_f = env.federation.clone();
		let del_actor = Actor::Subject(bob.identity.clone());
		let mut del_task = tokio::spawn(async move {
			duty_events::execute(
				&del_f,
				del_actor,
				duty_events::Operation::Delete(duty_id, trigger_id),
			)
			.await
		});

		assert!(
			wait_for_ungranted_advisory_lock(env.driver(), "ExclusiveLock").await,
			"DataChange trigger deletion did not wait on subscription fence"
		);
		assert!(
			tokio::time::timeout(Duration::from_millis(150), &mut del_task)
				.await
				.is_err(),
			"DataChange trigger deletion committed before paused writer"
		);

		writer_pause.release();
		let v1 = tokio::time::timeout(Duration::from_secs(10), writer_task)
			.await
			.unwrap()
			.unwrap()
			.unwrap();
		assert_eq!(v1.version, 1);
		tokio::time::timeout(Duration::from_secs(10), del_task)
			.await
			.unwrap()
			.unwrap()
			.unwrap();

		assert_eq!(
			env.count(&format!(
				"SELECT count(*) FROM duty_events WHERE tenant = 'acme' AND duty_id = '{duty_id}'"
			))
			.await,
			1
		);

		// A write after deletion emits no additional event.
		test_root(async |outside| {
			service::update_record(
				outside,
				&env.federation,
				&alice.identity,
				&node,
				col.id,
				v1.id,
				1,
				&json!({ "phase": "after-delete" }),
				Vec::new(),
				&service::CallContext::default(),
			)
			.await
		})
		.await
		.unwrap();
		assert_eq!(
			env.count(&format!(
				"SELECT count(*) FROM duty_events WHERE tenant = 'acme' AND duty_id = '{duty_id}'"
			))
			.await,
			1
		);
	}
}

#[rstest]
#[tokio::test]
async fn multi_alias_graphql_query_never_nests_database_transactions(
	#[from(database)] database: DatabaseFuture,
) {
	let env = TestEnv::new(database.await).await;
	let (node, auth) = env
		.seed_tenant_with_policy("acme", split_admin_and_reader_policy("acme", true))
		.await;
	let alice = env.browser_person(&auth, "acme", "alice").await;
	let alpha = test_root(async |outside| {
		service::create_collection(
			outside,
			&env.federation,
			&alice.identity,
			&node,
			"alpha",
			None,
		)
		.await
	})
	.await
	.unwrap();
	let beta = test_root(async |outside| {
		service::create_collection(
			outside,
			&env.federation,
			&alice.identity,
			&node,
			"beta",
			None,
		)
		.await
	})
	.await
	.unwrap();
	for col in [&alpha, &beta] {
		test_root(async |outside| {
			service::set_rule(
				outside,
				&env.federation,
				&alice.identity,
				&node,
				col.id,
				"name",
				&super::repository::CollectionRuleSpec::Required,
			)
			.await
		})
		.await
		.unwrap();
		test_root(async |outside| {
			service::insert_record(
				outside,
				&env.federation,
				&alice.identity,
				&node,
				col.id,
				None,
				&json!({ "name": col.name.as_str() }),
				Vec::new(),
				&service::CallContext::default(),
			)
			.await
		})
		.await
		.unwrap();
	}

	let before = crate::database::provider_io::nested();
	// Execute directly on this Tokio task so `provider_io::nested()` observes
	// any concurrent database transactions opened by GraphQL resolvers.
	let request = async_graphql::Request::new(
		r#"
		query Batched($node: String!) {
			c0: records(node: $node, collectionName: "alpha") { records { id data } total }
			c1: records(node: $node, collectionName: "beta") { records { id data } total }
			cols: collections(node: $node) { id name rules { id fieldPath kind } }
		}
		"#,
	)
	.variables(async_graphql::Variables::from_json(json!({ "node": node })))
	.data(super::graphql::GraphqlContext::new(
		env.federation.clone(),
		alice.identity.clone(),
		aidash_domain::app_api::AppCallerScope::browser_session(),
		None,
	));
	let response = super::graphql::schema().execute(request).await;
	assert!(
		response.errors.is_empty(),
		"unexpected GraphQL errors: {:?}",
		response.errors
	);
	let body = serde_json::to_value(&response).unwrap();
	assert_eq!(body["data"]["c0"]["total"], 1);
	assert_eq!(body["data"]["c1"]["total"], 1);
	let cols = body["data"]["cols"].as_array().unwrap();
	assert_eq!(cols.len(), 2);
	assert!(
		cols.iter()
			.all(|c| c["rules"].as_array().unwrap().len() == 1)
	);
	assert_eq!(
		crate::database::provider_io::nested(),
		before,
		"multi-alias GraphQL query must not open nested database transactions on one task (#1853)"
	);
}

#[rstest]
#[tokio::test]
async fn durable_scopes_admits_inline_duty_script_from_script_run_row(
	#[from(database)] database: DatabaseFuture,
) {
	use crate::apps::execution::repositories::scope_egress::{DurableScopes, ScratchAuthority};
	use crate::apps::execution::repositories::tools::script::verify_app_token;
	use aidash_application::egress::EgressScopes;
	use aidash_domain::app_api::AppCallerKind;

	let env = TestEnv::new(database.await).await;
	let (node, auth) = env
		.seed_tenant_with_policy("acme", split_admin_and_reader_policy("acme", true))
		.await;
	let alice = env.browser_person(&auth, "acme", "alice").await;
	let (thread_id, run) = env.seed_run("acme", &node, &alice).await;
	let duty_id = env
		.seed_duty("acme", thread_id, &alice, "Measure", "Measure throughput")
		.await;

	// The inline script's child seat Task carries no `started_by_duty`; its
	// `duty_script_runs` row links the Task to the Duty.
	let started_by: Option<Uuid> =
		sqlx::query_scalar("SELECT started_by_duty FROM tasks WHERE id = $1")
			.bind(run.task_id)
			.fetch_one(env.driver())
			.await
			.unwrap();
	assert_eq!(started_by, None);

	let space_id: Uuid = sqlx::query_scalar("SELECT scratch_space_id FROM threads WHERE id = $1")
		.bind(thread_id)
		.fetch_one(env.driver())
		.await
		.unwrap();

	sqlx::query(
		"INSERT INTO duty_script_runs (task_id, tenant, duty_id, role, language, source, stdin, created_at) \
		 VALUES ($1, 'acme', $2, 'watcher', 'python', 'print(\"[]\")', '{}', now())",
	)
	.bind(run.task_id)
	.bind(duty_id)
	.execute(env.driver())
	.await
	.unwrap();

	let authority = Arc::new(ScratchAuthority::new(
		env.federation.store.clone(),
		env.federation.config.scratch_policy.clone(),
	));
	let credential = test_root(async |outside| {
		authority
			.inline_script_credential(outside, "acme", space_id, run.id)
			.await
	})
	.await
	.unwrap();
	let signing_key = [42_u8; 32];
	let scopes = DurableScopes::new(env.federation.store.clone(), authority)
		.with_app_api_signing_key(signing_key.to_vec());

	let admission = scopes
		.admit_app_api(&credential, "POST", "/api/app")
		.await
		.expect("DurableScopes must forward admit_app_api and resolve duty via duty_script_runs");
	let (identity, caller_scope) = verify_app_token(&signing_key, &admission.bearer_token).unwrap();
	assert_eq!(identity.tenant, "acme");
	assert_eq!(identity.subject, "alice");
	assert_eq!(caller_scope.caller_kind, AppCallerKind::InlineScript);
	assert_eq!(caller_scope.duty_id, Some(duty_id));
	assert_eq!(caller_scope.run_task_id, Some(run.task_id));
	scopes
		.app_api_active(&credential)
		.await
		.expect("DurableScopes must forward app_api_active");

	// A duty_script_runs row for a registered Script tool (tool IS NOT NULL)
	// must never be admitted as an inline script.
	sqlx::query(
		"UPDATE duty_script_runs SET tool = 'acme.measure@1.0.0', language = NULL, source = NULL, stdin = NULL \
		 WHERE task_id = $1",
	)
	.bind(run.task_id)
	.execute(env.driver())
	.await
	.unwrap();
	assert!(matches!(
		scopes.admit_app_api(&credential, "POST", "/api/app").await,
		Err(aidash_application::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied
		))
	));
	assert!(matches!(
		scopes.app_api_active(&credential).await,
		Err(aidash_application::Error::ForbiddenBecause(
			aidash_domain::ForbiddenReason::PolicyDenied
		))
	));
}

struct RecordingExecutor<'a> {
	inner: &'a mut dyn reinhardt::db::backends::TransactionExecutor,
	recorded: Vec<(String, usize)>,
}

#[async_trait::async_trait]
impl reinhardt::db::backends::TransactionExecutor for RecordingExecutor<'_> {
	fn fetch_stream_generated<'a>(
		&'a mut self,
		built: (String, reinhardt::query::Values),
		chunk_size: usize,
		context: Option<reinhardt::db::backends::error::PgvectorOperationKind>,
	) -> reinhardt::db::backends::error::Result<reinhardt::db::backends::types::RowStream<'a>> {
		self.inner
			.fetch_stream_generated(built, chunk_size, context)
	}

	async fn execute_generated(
		&mut self,
		built: (String, reinhardt::query::Values),
		context: Option<reinhardt::db::backends::error::PgvectorOperationKind>,
	) -> reinhardt::db::backends::error::Result<reinhardt::db::backends::QueryResult> {
		self.inner.execute_generated(built, context).await
	}

	async fn fetch_one_generated(
		&mut self,
		built: (String, reinhardt::query::Values),
		context: Option<reinhardt::db::backends::error::PgvectorOperationKind>,
	) -> reinhardt::db::backends::error::Result<reinhardt::db::backends::Row> {
		let sql = built.0.clone();
		let row = self.inner.fetch_one_generated(built, context).await?;
		self.recorded.push((sql, 1));
		Ok(row)
	}

	async fn fetch_all_generated(
		&mut self,
		built: (String, reinhardt::query::Values),
		context: Option<reinhardt::db::backends::error::PgvectorOperationKind>,
	) -> reinhardt::db::backends::error::Result<Vec<reinhardt::db::backends::Row>> {
		let sql = built.0.clone();
		let rows = self.inner.fetch_all_generated(built, context).await?;
		self.recorded.push((sql, rows.len()));
		Ok(rows)
	}

	async fn fetch_optional_generated(
		&mut self,
		built: (String, reinhardt::query::Values),
		context: Option<reinhardt::db::backends::error::PgvectorOperationKind>,
	) -> reinhardt::db::backends::error::Result<Option<reinhardt::db::backends::Row>> {
		let sql = built.0.clone();
		let row = self.inner.fetch_optional_generated(built, context).await?;
		self.recorded.push((sql, usize::from(row.is_some())));
		Ok(row)
	}

	async fn __fetch_one_generated(
		&mut self,
		sql: &str,
		values: reinhardt::query::Values,
		backend: reinhardt::db::backends::DatabaseType,
		context: Option<reinhardt::db::backends::error::PgvectorOperationKind>,
	) -> reinhardt::db::backends::error::Result<reinhardt::db::backends::Row> {
		let row = self
			.inner
			.__fetch_one_generated(sql, values, backend, context)
			.await?;
		self.recorded.push((sql.to_owned(), 1));
		Ok(row)
	}

	async fn __fetch_all_generated(
		&mut self,
		sql: &str,
		values: reinhardt::query::Values,
		backend: reinhardt::db::backends::DatabaseType,
		context: Option<reinhardt::db::backends::error::PgvectorOperationKind>,
	) -> reinhardt::db::backends::error::Result<Vec<reinhardt::db::backends::Row>> {
		let rows = self
			.inner
			.__fetch_all_generated(sql, values, backend, context)
			.await?;
		self.recorded.push((sql.to_owned(), rows.len()));
		Ok(rows)
	}

	async fn execute_generated_with_context(
		&mut self,
		sql: &str,
		values: reinhardt::query::Values,
		context: Option<reinhardt::db::backends::error::PgvectorOperationKind>,
	) -> reinhardt::db::backends::error::Result<reinhardt::db::backends::QueryResult> {
		self.inner
			.execute_generated_with_context(sql, values, context)
			.await
	}

	async fn fetch_one_generated_with_context(
		&mut self,
		sql: &str,
		values: reinhardt::query::Values,
		context: Option<reinhardt::db::backends::error::PgvectorOperationKind>,
	) -> reinhardt::db::backends::error::Result<reinhardt::db::backends::Row> {
		let row = self
			.inner
			.fetch_one_generated_with_context(sql, values, context)
			.await?;
		self.recorded.push((sql.to_owned(), 1));
		Ok(row)
	}

	async fn fetch_all_generated_with_context(
		&mut self,
		sql: &str,
		values: reinhardt::query::Values,
		context: Option<reinhardt::db::backends::error::PgvectorOperationKind>,
	) -> reinhardt::db::backends::error::Result<Vec<reinhardt::db::backends::Row>> {
		let rows = self
			.inner
			.fetch_all_generated_with_context(sql, values, context)
			.await?;
		self.recorded.push((sql.to_owned(), rows.len()));
		Ok(rows)
	}

	fn backend(&self) -> reinhardt::db::backends::DatabaseType {
		self.inner.backend()
	}

	fn is_cockroachdb(&self) -> bool {
		self.inner.is_cockroachdb()
	}

	fn row_lock_capabilities(&self) -> reinhardt::db::backends::types::RowLockCapabilities {
		self.inner.row_lock_capabilities()
	}

	fn supports_pgvector_error_hints(&self) -> bool {
		self.inner.supports_pgvector_error_hints()
	}

	async fn __execute_generated(
		&mut self,
		sql: &str,
		values: reinhardt::query::Values,
		backend: reinhardt::db::backends::DatabaseType,
		context: Option<reinhardt::db::backends::error::PgvectorOperationKind>,
	) -> reinhardt::db::backends::error::Result<reinhardt::db::backends::QueryResult> {
		self.inner
			.__execute_generated(sql, values, backend, context)
			.await
	}

	async fn execute(
		&mut self,
		sql: &str,
		params: Vec<reinhardt::db::backends::QueryValue>,
	) -> reinhardt::db::backends::error::Result<reinhardt::db::backends::QueryResult> {
		self.inner.execute(sql, params).await
	}

	async fn execute_with_context(
		&mut self,
		sql: &str,
		params: Vec<reinhardt::db::backends::QueryValue>,
		context: Option<reinhardt::db::backends::error::PgvectorOperationKind>,
	) -> reinhardt::db::backends::error::Result<reinhardt::db::backends::QueryResult> {
		self.inner.execute_with_context(sql, params, context).await
	}

	async fn fetch_one(
		&mut self,
		sql: &str,
		params: Vec<reinhardt::db::backends::QueryValue>,
	) -> reinhardt::db::backends::error::Result<reinhardt::db::backends::Row> {
		let row = self.inner.fetch_one(sql, params).await?;
		self.recorded.push((sql.to_owned(), 1));
		Ok(row)
	}

	async fn fetch_one_with_context(
		&mut self,
		sql: &str,
		params: Vec<reinhardt::db::backends::QueryValue>,
		context: Option<reinhardt::db::backends::error::PgvectorOperationKind>,
	) -> reinhardt::db::backends::error::Result<reinhardt::db::backends::Row> {
		let row = self
			.inner
			.fetch_one_with_context(sql, params, context)
			.await?;
		self.recorded.push((sql.to_owned(), 1));
		Ok(row)
	}

	async fn fetch_all(
		&mut self,
		sql: &str,
		params: Vec<reinhardt::db::backends::QueryValue>,
	) -> reinhardt::db::backends::error::Result<Vec<reinhardt::db::backends::Row>> {
		let rows = self.inner.fetch_all(sql, params).await?;
		self.recorded.push((sql.to_owned(), rows.len()));
		Ok(rows)
	}

	async fn fetch_all_with_context(
		&mut self,
		sql: &str,
		params: Vec<reinhardt::db::backends::QueryValue>,
		context: Option<reinhardt::db::backends::error::PgvectorOperationKind>,
	) -> reinhardt::db::backends::error::Result<Vec<reinhardt::db::backends::Row>> {
		let rows = self
			.inner
			.fetch_all_with_context(sql, params, context)
			.await?;
		self.recorded.push((sql.to_owned(), rows.len()));
		Ok(rows)
	}

	fn fetch_stream<'a>(
		&'a mut self,
		sql: String,
		params: Vec<reinhardt::db::backends::QueryValue>,
		chunk_size: usize,
	) -> reinhardt::db::backends::error::Result<reinhardt::db::backends::types::RowStream<'a>> {
		self.inner.fetch_stream(sql, params, chunk_size)
	}

	fn fetch_stream_with_context<'a>(
		&'a mut self,
		sql: String,
		params: Vec<reinhardt::db::backends::QueryValue>,
		chunk_size: usize,
		context: Option<reinhardt::db::backends::error::PgvectorOperationKind>,
	) -> reinhardt::db::backends::error::Result<reinhardt::db::backends::types::RowStream<'a>> {
		self.inner
			.fetch_stream_with_context(sql, params, chunk_size, context)
	}

	async fn fetch_optional(
		&mut self,
		sql: &str,
		params: Vec<reinhardt::db::backends::QueryValue>,
	) -> reinhardt::db::backends::error::Result<Option<reinhardt::db::backends::Row>> {
		let row = self.inner.fetch_optional(sql, params).await?;
		self.recorded
			.push((sql.to_owned(), usize::from(row.is_some())));
		Ok(row)
	}

	async fn fetch_optional_with_context(
		&mut self,
		sql: &str,
		params: Vec<reinhardt::db::backends::QueryValue>,
		context: Option<reinhardt::db::backends::error::PgvectorOperationKind>,
	) -> reinhardt::db::backends::error::Result<Option<reinhardt::db::backends::Row>> {
		let row = self
			.inner
			.fetch_optional_with_context(sql, params, context)
			.await?;
		self.recorded
			.push((sql.to_owned(), usize::from(row.is_some())));
		Ok(row)
	}

	async fn commit(self: Box<Self>) -> reinhardt::db::backends::error::Result<()> {
		unreachable!("RecordingExecutor borrows an outer transaction")
	}

	async fn rollback(self: Box<Self>) -> reinhardt::db::backends::error::Result<()> {
		unreachable!("RecordingExecutor borrows an outer transaction")
	}

	async fn savepoint(&mut self, name: &str) -> reinhardt::db::backends::error::Result<()> {
		self.inner.savepoint(name).await
	}

	async fn release_savepoint(
		&mut self,
		name: &str,
	) -> reinhardt::db::backends::error::Result<()> {
		self.inner.release_savepoint(name).await
	}

	async fn rollback_to_savepoint(
		&mut self,
		name: &str,
	) -> reinhardt::db::backends::error::Result<()> {
		self.inner.rollback_to_savepoint(name).await
	}
}

#[rstest]
#[tokio::test]
async fn multi_key_sort_paginates_in_postgresql_with_stable_nulls_last_semantics(
	#[from(database)] database: DatabaseFuture,
) {
	use aidash_domain::collections::{
		FieldCondition, FieldPath, FieldValueType, FilterExpr, LookupOp, SortDirection, SortSpec,
	};

	let env = TestEnv::new(database.await).await;
	let (node, auth) = env
		.seed_tenant_with_policy("acme", split_admin_and_reader_policy("acme", true))
		.await;
	let alice = env.browser_person(&auth, "acme", "alice").await;
	let bob = env.browser_person(&auth, "acme", "bob").await;

	let ledger = test_root(async |outside| {
		service::create_collection(
			outside,
			&env.federation,
			&alice.identity,
			&node,
			"ledger",
			None,
		)
		.await
	})
	.await
	.unwrap();

	let base_time = Utc::now() - Duration::hours(2);
	let insert_at = async |data: Value, offset_secs: i64| -> Uuid {
		let rec = test_root(async |outside| {
			service::insert_record(
				outside,
				&env.federation,
				&alice.identity,
				&node,
				ledger.id,
				None,
				&data,
				Vec::new(),
				&service::CallContext::default(),
			)
			.await
		})
		.await
		.unwrap();
		let ts = base_time + Duration::seconds(offset_secs);
		let mut tx = env
			.federation
			.store
			.pool
			.begin(&aidash_application::tenancy::TenancyScope::tenant("acme").unwrap())
			.await
			.unwrap();
		let mut row = super::models::RecordRow::objects()
			.filter(super::models::RecordRow::field_tenant().eq("acme".to_owned()))
			.filter(super::models::RecordRow::field_node().eq(node.clone()))
			.filter(super::models::RecordRow::field_collection_id().eq(ledger.id))
			.filter(super::models::RecordRow::field_id().eq(rec.id))
			.all_with_executor(tx.as_mut())
			.await
			.unwrap()
			.pop()
			.expect("inserted RecordRow");
		row.created_at = ts;
		super::models::RecordRow::objects()
			.save_with_executor(tx.as_mut(), &row)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		rec.id
	};

	// 8 non-matching rows with higher priorities that MUST be excluded by the filter.
	for i in 0..8 {
		insert_at(
			json!({ "code": format!("OTHER-{i}"), "group": "other", "priority": 999, "amount": i }),
			i,
		)
		.await;
	}

	// 24 matching rows covering:
	// - distinct primary DESC (30, 20, 10)
	// - distinct and tied secondary ASC (including distinct created_at AND identical created_at -> id ASC)
	// - mixed null, missing, and invalid types (string, bool, fractional float) -> NULLS LAST
	let p30_a10 = insert_at(
		json!({ "code": "P30-A10", "group": "target", "priority": 30, "amount": 10 }),
		100,
	)
	.await;
	let p30_a20 = insert_at(
		json!({ "code": "P30-A20", "group": "target", "priority": 30, "amount": 20 }),
		101,
	)
	.await;
	let p30_a30 = insert_at(
		json!({ "code": "P30-A30", "group": "target", "priority": 30, "amount": 30 }),
		102,
	)
	.await;

	let p20_a10 = insert_at(
		json!({ "code": "P20-A10", "group": "target", "priority": 20, "amount": 10 }),
		110,
	)
	.await;
	// Tied primary (20) + tied secondary (20): early created_at, two identical created_at (id ASC), late created_at.
	let p20_a20_early = insert_at(
		json!({ "code": "P20-A20-EARLY", "group": "target", "priority": 20, "amount": 20 }),
		120,
	)
	.await;
	let p20_a20_same_1 = insert_at(
		json!({ "code": "P20-A20-SAME-1", "group": "target", "priority": 20, "amount": 20 }),
		125,
	)
	.await;
	let p20_a20_same_2 = insert_at(
		json!({ "code": "P20-A20-SAME-2", "group": "target", "priority": 20, "amount": 20 }),
		125,
	)
	.await;
	let p20_a20_late = insert_at(
		json!({ "code": "P20-A20-LATE", "group": "target", "priority": 20, "amount": 20 }),
		130,
	)
	.await;
	let (same_first_id, same_first_code, same_second_id, same_second_code) =
		if p20_a20_same_1 < p20_a20_same_2 {
			(
				p20_a20_same_1,
				"P20-A20-SAME-1",
				p20_a20_same_2,
				"P20-A20-SAME-2",
			)
		} else {
			(
				p20_a20_same_2,
				"P20-A20-SAME-2",
				p20_a20_same_1,
				"P20-A20-SAME-1",
			)
		};
	let p20_a30_1 = insert_at(
		json!({ "code": "P20-A30-1", "group": "target", "priority": 20, "amount": 30 }),
		140,
	)
	.await;
	let p20_a30_2 = insert_at(
		json!({ "code": "P20-A30-2", "group": "target", "priority": 20, "amount": 30 }),
		141,
	)
	.await;
	// Invalid/null/missing secondary `amount` under priority 20 -> all NULLS LAST ordered by created_at ASC.
	let p20_anull = insert_at(
		json!({ "code": "P20-ANULL", "group": "target", "priority": 20, "amount": null }),
		150,
	)
	.await;
	let p20_astr = insert_at(
		json!({ "code": "P20-ASTR", "group": "target", "priority": 20, "amount": "not-int" }),
		151,
	)
	.await;
	let p20_abool = insert_at(
		json!({ "code": "P20-ABOOL", "group": "target", "priority": 20, "amount": true }),
		152,
	)
	.await;
	let p20_afrac = insert_at(
		json!({ "code": "P20-AFRAC", "group": "target", "priority": 20, "amount": 12.5 }),
		153,
	)
	.await;
	let p20_amiss = insert_at(
		json!({ "code": "P20-AMISS", "group": "target", "priority": 20 }),
		154,
	)
	.await;

	let p10_a10 = insert_at(
		json!({ "code": "P10-A10", "group": "target", "priority": 10, "amount": 10 }),
		160,
	)
	.await;
	let p10_a20 = insert_at(
		json!({ "code": "P10-A20", "group": "target", "priority": 10, "amount": 20 }),
		161,
	)
	.await;
	let p10_a30 = insert_at(
		json!({ "code": "P10-A30", "group": "target", "priority": 10, "amount": 30 }),
		162,
	)
	.await;
	let p10_amiss = insert_at(
		json!({ "code": "P10-AMISS", "group": "target", "priority": 10 }),
		163,
	)
	.await;

	// Invalid/null/missing primary `priority` -> all NULLS LAST, then ordered by valid `amount` ASC, NULLS LAST, created_at ASC.
	let pnull_a5 = insert_at(
		json!({ "code": "PNULL-A5", "group": "target", "priority": null, "amount": 5 }),
		170,
	)
	.await;
	let pstr_a15 = insert_at(
		json!({ "code": "PSTR-A15", "group": "target", "priority": "bad-prio", "amount": 15 }),
		171,
	)
	.await;
	let pbool_a15 = insert_at(
		json!({ "code": "PBOOL-A15", "group": "target", "priority": false, "amount": 15 }),
		172,
	)
	.await;
	let pfrac_abad = insert_at(
		json!({ "code": "PFRAC-ABAD", "group": "target", "priority": 9.5, "amount": "bad-amt" }),
		173,
	)
	.await;
	let pmiss_anull = insert_at(
		json!({ "code": "PMISS-ANULL", "group": "target", "amount": null }),
		174,
	)
	.await;

	let expected: Vec<(Uuid, &str)> = vec![
		(p30_a10, "P30-A10"),
		(p30_a20, "P30-A20"),
		(p30_a30, "P30-A30"),
		(p20_a10, "P20-A10"),
		(p20_a20_early, "P20-A20-EARLY"),
		(same_first_id, same_first_code),
		(same_second_id, same_second_code),
		(p20_a20_late, "P20-A20-LATE"),
		(p20_a30_1, "P20-A30-1"),
		(p20_a30_2, "P20-A30-2"),
		(p20_anull, "P20-ANULL"),
		(p20_astr, "P20-ASTR"),
		(p20_abool, "P20-ABOOL"),
		(p20_afrac, "P20-AFRAC"),
		(p20_amiss, "P20-AMISS"),
		(p10_a10, "P10-A10"),
		(p10_a20, "P10-A20"),
		(p10_a30, "P10-A30"),
		(p10_amiss, "P10-AMISS"),
		(pnull_a5, "PNULL-A5"),
		(pstr_a15, "PSTR-A15"),
		(pbool_a15, "PBOOL-A15"),
		(pfrac_abad, "PFRAC-ABAD"),
		(pmiss_anull, "PMISS-ANULL"),
	];
	assert_eq!(expected.len(), 24);

	let filter = FilterExpr::Condition(FieldCondition {
		field: FieldPath::parse("group").unwrap(),
		value_type: Some(FieldValueType::Text),
		op: LookupOp::Exact,
		value: Some(json!("target")),
		values: None,
		range: None,
	});
	let sort = vec![
		SortSpec {
			field: FieldPath::parse("priority").unwrap(),
			value_type: FieldValueType::Integer,
			direction: SortDirection::Desc,
		},
		SortSpec {
			field: FieldPath::parse("amount").unwrap(),
			value_type: FieldValueType::Integer,
			direction: SortDirection::Asc,
		},
	];

	// 1. Walk every page via the actual GraphQL endpoint and verify repeated page ordering.
	let gql_query = "query($node: String!, $filter: JSON, $sort: [SortSpecInput!], $limit: Int, $offset: Int) { records(node: $node, collectionName: \"ledger\", filter: $filter, sort: $sort, limit: $limit, offset: $offset) { total records { id data } } }";
	let gql_sort = json!([
		{ "field": "priority", "valueType": "INTEGER", "direction": "DESC" },
		{ "field": "amount", "valueType": "INTEGER", "direction": "ASC" }
	]);
	let gql_filter = serde_json::to_value(&filter).unwrap();
	let mut observed: Vec<(Uuid, String)> = Vec::new();
	let mut page_5_5_ids: Vec<Uuid> = Vec::new();
	for (offset, expected_len) in [(0, 5), (5, 5), (10, 5), (15, 5), (20, 4)] {
		let resp = env
			.graphql(
				&bob,
				gql_query,
				json!({
					"node": node,
					"filter": gql_filter,
					"sort": gql_sort,
					"limit": 5,
					"offset": offset
				}),
			)
			.await;
		assert!(resp.get("errors").is_none(), "{resp}");
		assert_eq!(resp["data"]["records"]["total"], 24);
		let recs = resp["data"]["records"]["records"].as_array().unwrap();
		assert_eq!(recs.len(), expected_len, "offset {offset}: {resp}");
		for rec in recs {
			let id = Uuid::parse_str(rec["id"].as_str().unwrap()).unwrap();
			let code = rec["data"]["code"].as_str().unwrap().to_owned();
			if offset == 5 {
				page_5_5_ids.push(id);
			}
			observed.push((id, code));
		}
	}
	let expected_owned: Vec<(Uuid, String)> = expected
		.iter()
		.map(|(id, code)| (*id, (*code).to_owned()))
		.collect();
	assert_eq!(observed, expected_owned);

	// Repeated page query must produce identical order and IDs.
	let repeated = env
		.graphql(
			&bob,
			gql_query,
			json!({
				"node": node,
				"filter": gql_filter,
				"sort": gql_sort,
				"limit": 5,
				"offset": 5
			}),
		)
		.await;
	assert!(repeated.get("errors").is_none(), "{repeated}");
	let repeated_ids: Vec<Uuid> = repeated["data"]["records"]["records"]
		.as_array()
		.unwrap()
		.iter()
		.map(|r| Uuid::parse_str(r["id"].as_str().unwrap()).unwrap())
		.collect();
	assert_eq!(repeated_ids, page_5_5_ids);

	// 2. Capture actual generated SQL and observed fetched-row count from the native
	// DB executor on the same 24-row filtered set (offset=5, limit=5).
	let mut tx = env
		.federation
		.store
		.pool
		.begin(&aidash_application::tenancy::TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	let mut recorder = RecordingExecutor {
		inner: tx.as_mut(),
		recorded: Vec::new(),
	};
	let (rows, total) = super::query_builder::execute_record_query(
		&mut recorder,
		"acme",
		&node,
		ledger.id,
		Some(&filter),
		&sort,
		5,
		5,
		false,
	)
	.await
	.unwrap();
	let recorded = recorder.recorded;
	tx.rollback().await.unwrap();

	assert_eq!(total, 24);
	let db_page_ids: Vec<Uuid> = rows.iter().map(|r| r.id).collect();
	assert_eq!(db_page_ids, page_5_5_ids);

	// Count runs separately (1 row), and the paginated SELECT fetches only the 5 page rows.
	assert_eq!(
		recorded.len(),
		2,
		"expected separate count + paginated page query: {recorded:?}"
	);
	let (count_sql, count_rows) = &recorded[0];
	assert!(
		count_sql.to_ascii_uppercase().contains("COUNT("),
		"first query must be COUNT(*): {count_sql}"
	);
	assert_eq!(*count_rows, 1);

	let (page_sql, page_rows) = &recorded[1];
	assert_eq!(
		*page_rows, 5,
		"PostgreSQL must return only page size (5) rows, not all 24 matching rows: {page_sql}"
	);
	let upper = page_sql.to_ascii_uppercase();
	let order_pos = upper
		.find("ORDER BY")
		.unwrap_or_else(|| panic!("missing ORDER BY in generated SQL: {page_sql}"));
	let limit_pos = upper
		.find("LIMIT")
		.unwrap_or_else(|| panic!("missing LIMIT in generated SQL: {page_sql}"));
	let offset_pos = upper
		.find("OFFSET")
		.unwrap_or_else(|| panic!("missing OFFSET in generated SQL: {page_sql}"));
	assert!(
		order_pos < limit_pos && limit_pos < offset_pos,
		"expected ORDER BY ... LIMIT ... OFFSET ... in generated SQL: {page_sql}"
	);
	let order_clause = &upper[order_pos..limit_pos];
	let k0_pos = order_clause
		.find("\"SORT_KEY_0\" DESC NULLS LAST")
		.unwrap_or_else(|| panic!("missing primary sort_key_0 DESC NULLS LAST: {page_sql}"));
	let k1_pos = order_clause
		.find("\"SORT_KEY_1\" ASC NULLS LAST")
		.unwrap_or_else(|| panic!("missing secondary sort_key_1 ASC NULLS LAST: {page_sql}"));
	let created_pos = order_clause
		.find("\"CREATED_AT\" ASC")
		.unwrap_or_else(|| panic!("missing created_at ASC tie-break: {page_sql}"));
	let id_pos = order_clause
		.find("\"ID\" ASC")
		.unwrap_or_else(|| panic!("missing id ASC tie-break: {page_sql}"));
	assert!(
		k0_pos < k1_pos && k1_pos < created_pos && created_pos < id_pos,
		"unexpected ORDER BY key sequence in generated SQL: {page_sql}"
	);
}
