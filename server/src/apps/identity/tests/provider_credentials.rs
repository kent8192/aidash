//! Production-router and PostgreSQL proof of Provider Credential isolation and secrecy.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use aidash_application::tenancy::{TEST_FIXTURE, TenancyScope};
use aidash_application::{
	Result,
	provider_authorization::Target,
	provider_credentials::{
		AuthorizationFailure, KeyValidator, Service, Store, Validation,
		testing::KeyMaterialWritePort as _,
	},
};
use aidash_domain::provider_credentials::Provider;
use aidash_server::apps::identity::repositories::provider_credentials::NativeRepository;
use aidash_server::database::test_root;
#[allow(unused_imports)]
use aidash_server_test_support::endpoint as endpoint_fixtures;
#[allow(unused_imports)]
use aidash_server_test_support::native_database;
#[allow(unused_imports)]
use aidash_server_test_support::process_authority;
use async_trait::async_trait;
use endpoint_fixtures::{EndpointFixture, assert_json, endpoint};
use native_database::{DatabaseFixture, database};
use reinhardt::db::orm::execution::convert_values;
use reinhardt::query::{
	Alias, Expr, ExprTrait, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr,
};
use rstest::rstest;
use secrecy::{ExposeSecret, SecretString};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, OnceLock};
use uuid::Uuid;

static LOG: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
struct LogWriter(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for LogWriter {
	fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
		self.0.lock().unwrap().extend_from_slice(b);
		Ok(b.len())
	}
	fn flush(&mut self) -> std::io::Result<()> {
		Ok(())
	}
}
#[ctor::ctor]
fn capture_logs() {
	let log = LOG.get_or_init(Default::default).clone();
	let _ = tracing_subscriber::fmt()
		.with_ansi(false)
		.with_writer(move || LogWriter(log.clone()))
		.try_init();
}
#[derive(Default)]
struct FakeStore {
	secrets: Mutex<std::collections::BTreeMap<String, Vec<String>>>,
	fail_create: bool,
}
#[async_trait]
impl Store for FakeStore {
	fn resource(&self, id: Uuid) -> String {
		format!("fake/{id}")
	}
	async fn create(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_tenant: &str,
		id: Uuid,
	) -> Result<()> {
		if self.fail_create {
			return Err(aidash_application::Error::upstream(
				aidash_application::upstream::Service::SecretStore,
				"create secret",
				"Secret Store unavailable",
			));
		}
		self.secrets
			.lock()
			.unwrap()
			.insert(self.resource(id), vec![]);
		Ok(())
	}
	async fn add_version(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_tenant: &str,
		resource: &str,
		_: &SecretString,
	) -> Result<String> {
		let mut values = self.secrets.lock().unwrap();
		let versions = values.get_mut(resource).unwrap();
		let name = format!("{resource}/versions/{}", versions.len() + 1);
		versions.push(name.clone());
		Ok(name)
	}
	async fn versions(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_tenant: &str,
		resource: &str,
	) -> Result<Vec<String>> {
		Ok(self
			.secrets
			.lock()
			.unwrap()
			.get(resource)
			.cloned()
			.unwrap_or_default())
	}
	async fn disable(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_tenant: &str,
		_: &str,
	) -> Result<()> {
		Ok(())
	}
	async fn destroy(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_tenant: &str,
		_: &str,
	) -> Result<()> {
		Ok(())
	}
	async fn delete(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_tenant: &str,
		resource: &str,
	) -> Result<()> {
		self.secrets.lock().unwrap().remove(resource);
		Ok(())
	}
}
/// The fake provider issues each authorization code's own text as Key Material.
struct CodeIsKey;
#[async_trait]
impl aidash_application::provider_authorization::Exchange for CodeIsKey {
	async fn exchange(&self, _: Provider, code: &str, _: &SecretString) -> Result<SecretString> {
		Ok(code.to_owned().into())
	}
}
struct Validator;
#[async_trait]
impl KeyValidator for Validator {
	async fn validate(&self, _: Provider, _: &SecretString) -> Result<Validation> {
		Ok(Validation {
			warnings: vec!["No spending limit is configured".into()],
		})
	}
}

async fn authorize_tenant(f: &EndpointFixture, tenant: &str) {
	endpoint_fixtures::tenant_root(&f.runtime, tenant).await;
	assert_json(f.deployment_administrator.post(&format!("/api/authorization/{tenant}"), &json!({
		"expected_revision":0,"bundle":{"tenant":tenant,"subjects":{"actor":{"kind":"user"},aidash_domain::qualified_agent(&aidash_domain::nodes::NodeAddress::derived(f.runtime.config.deployment.as_str(), tenant),"environment-agent","1.0.0"):{"kind":"agent", "node": aidash_domain::nodes::NodeName::derived(tenant)}},
		"policies":[{"id":"fixture","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}}]}
	}), "json").await.unwrap(),200);
}

/// The Tenant root records that the store tests' credentials reference.
async fn roots(f: &EndpointFixture) {
	for tenant in ["alpha", "beta"] {
		endpoint_fixtures::tenant_root_in(f.runtime.store.pool.fixture_driver(), tenant).await;
	}
}

async fn all_database_text(f: &EndpointFixture) -> String {
	let mut tx = f.database.begin_fixture().await;
	let (sql, values) = Query::select()
		.column(Alias::new("tablename"))
		.from(Alias::new("pg_tables"))
		.and_where(Expr::col("schemaname").eq(Expr::value("public")))
		.build(PostgresQueryBuilder);
	let tables = tx.fetch_all(&sql, convert_values(values)).await.unwrap();
	let mut result = String::new();
	for table in tables {
		let name: String = table.get("tablename").unwrap();
		let (sql, values) = Query::select()
			.expr_as(
				Expr::col(Alias::new("record")).cast_as(Alias::new("text")),
				Alias::new("document"),
			)
			.from_as(Alias::new(&name), Alias::new("record"))
			.build(PostgresQueryBuilder);
		for row in tx.fetch_all(&sql, convert_values(values)).await.unwrap() {
			result.push_str(&row.get::<String>("document").unwrap());
		}
	}
	result
}

#[rstest]
#[tokio::test]
async fn credential_list_paginates_authorized_rows_beyond_the_first_page(
	#[future] endpoint: EndpointFixture,
) {
	use aidash_domain::provider_credentials::{ProviderCredential, State};
	use aidash_server::apps::identity::models::AuthorizationDecision;
	use reinhardt::db::orm::Model;
	async fn decisions(f: &EndpointFixture) -> Vec<AuthorizationDecision> {
		let mut tx = f.database.begin_fixture().await;
		let rows = AuthorizationDecision::objects()
			.filter(AuthorizationDecision::field_tenant().eq("alpha"))
			.filter(AuthorizationDecision::field_subject().eq("alice"))
			.filter(AuthorizationDecision::field_action().eq("provider_credential.read"))
			.order_by(&["sequence"])
			.all_with_executor(tx.as_mut())
			.await
			.unwrap();
		tx.commit().await.unwrap();
		rows
	}
	let mut f = endpoint.await;
	let ids: Vec<_> = (0..203).map(|_| Uuid::now_v7()).collect();
	let bundle = json!({
		"tenant":"alpha",
		"subjects":{"alice":{"kind":"user"}},
		"policies":[{
			"id":"selected-credentials", "effect":"allow",
			"subjects":{"ids":["alice"]},
			"actions":["provider_credential.read"],
			"resources":{"kinds":["provider_credential"],"ids":&ids[200..]}
		}]
	});
	endpoint_fixtures::tenant_root(&f.runtime, "alpha").await;
	assert_json(
		f.deployment_administrator
			.post(
				"/api/authorization/alpha",
				&json!({"expected_revision":0,"bundle":bundle}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	let service = Arc::new(Service {
		repository: Arc::new(NativeRepository {
			pool: f.runtime.store.control_pool.clone(),
			node: f.runtime.store.deployment.to_string(),
		}),
		store: Arc::new(FakeStore::default()),
		validator: Arc::new(Validator),
		exchange: Arc::new(CodeIsKey),
		fingerprint_key: "test-fingerprint-key-that-is-at-least-32-bytes".into(),
		max_per_tenant: ids.len(),
		supplied_keys: false,
	});
	// Seed metadata in chronological order: the first 200 records are denied.
	let created_at = chrono::Utc::now();
	let aidash_application::provider_credentials::ClaimOutcome::Acquired(claim) =
		service.repository.acquire_claim("alpha", 60).await.unwrap()
	else {
		panic!("claim should be acquired");
	};
	for (index, id) in ids.iter().enumerate() {
		service
			.repository
			.insert_fenced(
				"alpha",
				claim,
				ids.len(),
				&ProviderCredential {
					id: *id,
					tenant: "alpha".into(),
					provider: Provider::Openrouter,
					base_url: Provider::Openrouter.base_url().into(),
					secret_resource: format!("fake/{id}"),
					pinned_version: Some(format!("fake/{id}/versions/1")),
					fingerprint: "0123456789abcdef".into(),
					last4: "test".into(),
					key_digest: None,
					key_origin: Default::default(),
					state: State::Active,
					created_at: created_at + chrono::Duration::milliseconds(index as i64),
					rotated_at: None,
					revoked_at: None,
					revision: 1,
				},
			)
			.await
			.unwrap();
	}
	service
		.repository
		.release_claim("alpha", claim)
		.await
		.unwrap();
	f.runtime.store.provider_credentials = Some(service);
	f.context.set_singleton(f.runtime.clone());
	let token = endpoint_fixtures::issued_credential(&f.runtime.store, "alpha", "alice").await;
	let subject = reinhardt::test::fixtures::api_client_from_url(&f.server.url);
	subject
		.set_header(
			"Authorization",
			&format!("Bearer {}", token["token"].as_str().unwrap()),
		)
		.await
		.unwrap();

	// The default dashboard page reaches allowed rows after a full denied batch;
	// offset and limit then refer to the authorized set, without gaps or duplicates.
	for (query, expected) in [
		("", &ids[200..]),
		("?offset=0&limit=2", &ids[200..202]),
		("?offset=2&limit=2", &ids[202..]),
	] {
		let rows = assert_json(
			subject
				.get(&format!("/api/tenants/alpha/provider-credentials{query}"))
				.await
				.unwrap(),
			200,
		);
		let actual: Vec<_> = rows
			.as_array()
			.unwrap()
			.iter()
			.map(|row| Uuid::parse_str(row["id"].as_str().unwrap()).unwrap())
			.collect();
		assert_eq!(actual, expected, "page {query}");
	}
	// An offset beyond the visible set still finalizes exactly one allow/deny
	// audit for every evaluated record before returning the empty page.
	let before = decisions(&f).await.len();
	let empty = assert_json(
		subject
			.get("/api/tenants/alpha/provider-credentials?offset=3&limit=2")
			.await
			.unwrap(),
		200,
	);
	assert_eq!(empty, json!([]));
	let audits = decisions(&f).await;
	let page_audits = &audits[before..];
	assert_eq!(page_audits.len(), ids.len());
	for (index, (decision, id)) in page_audits.iter().zip(&ids).enumerate() {
		assert_eq!(decision.resource_id, id.to_string());
		assert_eq!(decision.decision.0["allowed"], index >= 200);
	}
	// A Deployment Administrator holds no Tenant authority: the same page is refused
	// without naming any credential (#484).
	let refused = f
		.deployment_administrator
		.get("/api/tenants/alpha/provider-credentials?offset=201&limit=2")
		.await
		.unwrap();
	assert_eq!(refused.status_code(), 403, "{}", refused.text());
	for id in &ids[200..] {
		assert!(!refused.text().contains(&id.to_string()));
	}
}

/// A Self-hosted Deployment accepts a pasted key under the same live
/// `provider_credential.create` decision as Provider Authorization, binds it
/// like a connection and records how it arrived (#892).
#[rstest]
#[tokio::test]
async fn pasted_keys_follow_live_policy_and_record_their_origin(
	#[future] endpoint: EndpointFixture,
) {
	let mut f = endpoint.await;
	for (tenant, actions) in [
		(
			"alpha",
			json!([
				"provider_credential.create",
				"provider_credential.read",
				"provider_credential.rotate",
				"provider_credential_binding.read",
				"provider_credential_binding.update"
			]),
		),
		("beta", json!(["provider_credential.read"])),
	] {
		let bundle = json!({"tenant":tenant,"subjects":{"alice":{"kind":"user"}},"policies":[{"id":"provider-access","effect":"allow","subjects":{"ids":["alice"]},"actions":actions,"resources":{"kinds":["provider_credential","provider_credential_binding"]}}]});
		endpoint_fixtures::tenant_root(&f.runtime, tenant).await;
		assert_json(
			f.deployment_administrator
				.post(
					&format!("/api/authorization/{tenant}"),
					&json!({"expected_revision":0,"bundle":bundle}),
					"json",
				)
				.await
				.unwrap(),
			200,
		);
	}
	let service = Arc::new(Service {
		repository: Arc::new(NativeRepository {
			pool: f.runtime.store.control_pool.clone(),
			node: f.runtime.store.deployment.to_string(),
		}),
		store: Arc::new(FakeStore::default()),
		validator: Arc::new(Validator),
		exchange: Arc::new(CodeIsKey),
		fingerprint_key: "test-fingerprint-key-that-is-at-least-32-bytes".into(),
		max_per_tenant: 2,
		supplied_keys: true,
	});
	f.runtime.store.provider_credentials = Some(service.clone());
	f.context.set_singleton(f.runtime.clone());
	let canary = "canary-pasted-provider-key-b2c4";
	let client = |tenant: &'static str| {
		let runtime = f.runtime.clone();
		let url = f.server.url.clone();
		async move {
			let token = endpoint_fixtures::issued_credential(&runtime.store, tenant, "alice").await;
			let client = reinhardt::test::fixtures::api_client_from_url(&url);
			client
				.set_header(
					"Authorization",
					&format!("Bearer {}", token["token"].as_str().unwrap()),
				)
				.await
				.unwrap();
			client
		}
	};
	let alpha = client("alpha").await;
	let created = assert_json(
		alpha
			.post(
				"/api/tenants/alpha/provider-credentials",
				&json!({"provider":"openrouter","key":canary}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	assert!(!created.to_string().contains(canary));
	assert_eq!(created["provider_credential"]["key_origin"], "pasted");
	assert_eq!(created["provider_credential"]["last4"], "b2c4");
	assert!(created["provider_credential"]["key_settings_url"].is_null());
	assert_eq!(created["bound"], true);
	let id = created["provider_credential"]["id"].as_str().unwrap();
	let revision = created["provider_credential"]["revision"].as_i64().unwrap();
	// Half a replacement target is refused before anything is written.
	assert_eq!(
		alpha
			.post(
				"/api/tenants/alpha/provider-credentials",
				&json!({"provider":"openrouter","key":canary,"provider_credential_id":id}),
				"json",
			)
			.await
			.unwrap()
			.status_code(),
		400
	);
	let replaced = assert_json(
		alpha
			.post(
				"/api/tenants/alpha/provider-credentials",
				&json!({"provider":"openrouter","key":"replacement-pasted-key-9e1f","provider_credential_id":id,"expected_revision":revision}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	assert_eq!(replaced["provider_credential"]["id"], id);
	assert_eq!(replaced["provider_credential"]["last4"], "9e1f");
	assert_eq!(replaced["bound"], true);
	// A Plan Connection entry holds no Provider Credential.
	assert_eq!(
		alpha
			.post(
				"/api/tenants/alpha/provider-credentials",
				&json!({"provider":"chatgpt","key":canary}),
				"json",
			)
			.await
			.unwrap()
			.status_code(),
		400
	);
	// Without `provider_credential.create` the paste is refused and stores nothing.
	let beta = client("beta").await;
	let refused = beta
		.post(
			"/api/tenants/beta/provider-credentials",
			&json!({"provider":"openrouter","key":canary}),
			"json",
		)
		.await
		.unwrap();
	assert_eq!(refused.status_code(), 403, "{}", refused.text());
	assert_eq!(service.repository.count("beta").await.unwrap(), 0);
	// Neither may a Deployment Administrator paste into a Tenant (ADR 0102).
	assert_eq!(
		f.deployment_administrator
			.post(
				"/api/tenants/alpha/provider-credentials",
				&json!({"provider":"openrouter","key":canary}),
				"json",
			)
			.await
			.unwrap()
			.status_code(),
		403
	);
}

#[rstest]
#[tokio::test]
async fn lifecycle_api_uses_live_tenant_policy_and_never_persists_or_returns_key_material(
	#[future] endpoint: EndpointFixture,
) {
	let mut f = endpoint.await;
	let schema = serde_json::to_value(schemars::schema_for!(
		aidash_server::apps::identity::serializers::provider_credentials::BindingUpdate
	))
	.unwrap();
	assert!(
		schema["required"]
			.as_array()
			.unwrap()
			.contains(&json!("provider_credential_id"))
	);
	assert_eq!(
		schema["properties"]["provider_credential_id"]["type"],
		json!(["string", "null"])
	);

	let disabled = f
		.deployment_administrator
		.get("/api/tenants/alpha/provider-credentials")
		.await
		.unwrap();
	// The Administrator is refused before the handler reports the feature state.
	assert_eq!(disabled.status_code(), 403);
	for tenant in ["alpha", "beta"] {
		let bundle = json!({"tenant":tenant,"subjects":{"alice":{"kind":"user"}},"policies":[{"id":"provider-access","effect":"allow","subjects":{"ids":["alice"]},"actions":["provider_credential.create","provider_credential.read","provider_credential.rotate","provider_credential.revoke","provider_credential.delete","provider_credential_binding.read","provider_credential_binding.update"],"resources":{"kinds":["provider_credential","provider_credential_binding"]}}]});
		endpoint_fixtures::tenant_root(&f.runtime, tenant).await;
		assert_json(
			f.deployment_administrator
				.post(
					&format!("/api/authorization/{tenant}"),
					&json!({"expected_revision":0,"bundle":bundle}),
					"json",
				)
				.await
				.unwrap(),
			200,
		);
	}
	let service = Arc::new(Service {
		repository: Arc::new(NativeRepository {
			pool: f.runtime.store.control_pool.clone(),
			node: f.runtime.store.deployment.to_string(),
		}),
		store: Arc::new(FakeStore::default()),
		validator: Arc::new(Validator),
		exchange: Arc::new(CodeIsKey),
		fingerprint_key: "test-fingerprint-key-that-is-at-least-32-bytes".into(),
		max_per_tenant: 2,
		supplied_keys: false,
	});
	f.runtime.store.provider_credentials = Some(service.clone());
	f.runtime.registry = f.runtime.registry.clone().with_provider_credentials(true);
	f.context.set_singleton(f.runtime.clone());
	let management = aidash_server::apps::identity::services::provider_credentials::Management {
		runtime: f.runtime.clone(),
	};
	let canary = "canary-provider-key-do-not-persist-a7f91234";
	assert_eq!(service.repository.count("alpha").await.unwrap(), 0);
	let alpha_token =
		endpoint_fixtures::issued_credential(&f.runtime.store, "alpha", "alice").await;
	// Completing an authorization is the Tenant Subject's act, never an Administrator's.
	let alpha_actor = aidash_server::database::test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: f.runtime.store.pool.clone(),
		}
		.authenticate(outside, alpha_token["token"].as_str().unwrap())
		.await
	})
	.await
	.unwrap();
	let created = serde_json::to_value(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			management
				.complete_authorization(
					outside,
					alpha_actor.clone(),
					"alpha".into(),
					Provider::Openrouter,
					Target::Connect { id: Uuid::now_v7() },
					canary,
					&"verifier".into(),
				)
				.await
		}))
		.await
		.unwrap(),
	)
	.unwrap();
	assert!(!created.to_string().contains(canary));
	assert!(!created.to_string().contains("secret_resource"));
	assert!(!created.to_string().contains("pinned_version"));
	assert_eq!(created["warnings"].as_array().unwrap().len(), 1);
	let id = created["provider_credential"]["id"].as_str().unwrap();
	let revision = created["provider_credential"]["revision"].as_i64().unwrap();
	let token = endpoint_fixtures::issued_credential(&f.runtime.store, "beta", "alice").await;
	let subject = reinhardt::test::fixtures::api_client_from_url(&f.server.url);
	subject
		.set_header(
			"Authorization",
			&format!("Bearer {}", token["token"].as_str().unwrap()),
		)
		.await
		.unwrap();
	assert_eq!(
		subject
			.get(&format!("/api/tenants/alpha/provider-credentials/{id}"))
			.await
			.unwrap()
			.status_code(),
		403
	);
	assert_eq!(
		subject
			.get(&format!("/api/tenants/beta/provider-credentials/{id}"))
			.await
			.unwrap()
			.status_code(),
		404
	);
	let alpha_subject = reinhardt::test::fixtures::api_client_from_url(&f.server.url);
	alpha_subject
		.set_header(
			"Authorization",
			&format!("Bearer {}", alpha_token["token"].as_str().unwrap()),
		)
		.await
		.unwrap();
	// Pasted Key Material is accepted only where the Deployment allows it
	// (#892); this service, like Cloud's, does not. No rotate route exists.
	let rotate = alpha_subject
		.post(
			&format!(
				"/api/tenants/alpha/provider-credentials/{}/rotate",
				Uuid::now_v7()
			),
			&json!({"provider":"openrouter", "key":canary, "expected_revision":0}),
			"json",
		)
		.await
		.unwrap();
	assert!(matches!(rotate.status_code(), 404 | 405));
	assert!(!rotate.text().contains(canary));
	let pasted = alpha_subject
		.post(
			"/api/tenants/alpha/provider-credentials",
			&json!({"provider":"openrouter", "key":canary}),
			"json",
		)
		.await
		.unwrap();
	assert_eq!(pasted.status_code(), 409, "{}", pasted.text());
	assert!(!pasted.text().contains(canary));
	assert_eq!(service.repository.count("alpha").await.unwrap(), 1);
	let disclosed = assert_json(
		alpha_subject
			.get(&format!("/api/tenants/alpha/provider-credentials/{id}"))
			.await
			.unwrap(),
		200,
	);
	assert_eq!(disclosed["id"], id);
	assert!(!disclosed.to_string().contains(canary));
	let second = serde_json::to_value(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			management
				.complete_authorization(
					outside,
					alpha_actor.clone(),
					"alpha".into(),
					Provider::Openrouter,
					Target::Connect { id: Uuid::now_v7() },
					canary,
					&"verifier".into(),
				)
				.await
		}))
		.await
		.unwrap(),
	)
	.unwrap();
	assert!(!second.to_string().contains(canary));
	assert!(matches!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			management
				.complete_authorization(
					outside,
					alpha_actor.clone(),
					"alpha".into(),
					Provider::Openrouter,
					Target::Connect { id: Uuid::now_v7() },
					canary,
					&"verifier".into(),
				)
				.await
		}),)
		.await,
		Err(AuthorizationFailure {
			error: aidash_server::Error::Conflict(_),
			key_settings_url: None,
		})
	));
	let malformed = reqwest::Client::new()
		.put(format!(
			"{}/api/tenants/alpha/provider-credential-bindings/openrouter",
			f.server.url
		))
		.bearer_auth(alpha_token["token"].as_str().unwrap())
		.json(&json!({"expected_revision":0}))
		.send()
		.await
		.unwrap();
	assert_eq!(malformed.status().as_u16(), 422);
	assert_eq!(malformed.headers()["cache-control"], "no-store");
	// A Deployment Administrator, by the shared bearer, is refused on every
	// Provider Credential route of the Tenant and changes nothing (#484).
	for (method, path, body) in [
		(
			"GET",
			format!("/api/tenants/alpha/provider-credentials/{id}"),
			Value::Null,
		),
		(
			"PUT",
			"/api/tenants/alpha/provider-credential-bindings/openrouter".to_owned(),
			json!({"provider_credential_id":id,"expected_revision":0}),
		),
		(
			"POST",
			format!("/api/tenants/alpha/provider-credentials/{id}/revoke"),
			json!({"expected_revision":revision}),
		),
		(
			"DELETE",
			format!("/api/tenants/alpha/provider-credentials/{id}"),
			json!({"expected_revision":revision}),
		),
		(
			"GET",
			"/api/tenants/alpha/provider-credential-bindings".to_owned(),
			Value::Null,
		),
		(
			"POST",
			"/api/tenants/alpha/provider-authorizations/openrouter".to_owned(),
			json!({}),
		),
	] {
		let response = reqwest::Client::new()
			.request(method.parse().unwrap(), format!("{}{path}", f.server.url))
			.bearer_auth(&endpoint_fixtures::administrator_token(&f.runtime.store.pool).await)
			.json(&body)
			.send()
			.await
			.unwrap();
		assert_eq!(response.status().as_u16(), 403, "{method} {path}");
		let text = response.text().await.unwrap();
		assert!(
			!text.contains(id) && !text.contains("fingerprint"),
			"{text}"
		);
	}
	let still = assert_json(
		alpha_subject
			.get(&format!("/api/tenants/alpha/provider-credentials/{id}"))
			.await
			.unwrap(),
		200,
	);
	assert_eq!(still["revision"], revision);
	let bound = assert_json(
		alpha_subject
			.put(
				"/api/tenants/alpha/provider-credential-bindings/openrouter",
				&json!({"provider_credential_id":id,"expected_revision":0}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	assert_eq!(bound["revision"], 1);
	let response = alpha_subject
		.put(
			"/api/tenants/alpha/provider-credential-bindings/openrouter",
			&json!({"provider_credential_id":id,"expected_revision":0}),
			"json",
		)
		.await
		.unwrap();
	assert_eq!(response.status_code(), 409);
	let rotated = serde_json::to_value(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			management
				.complete_authorization(
					outside,
					alpha_actor.clone(),
					"alpha".into(),
					Provider::Openrouter,
					Target::Reconnect {
						id: Uuid::parse_str(id).unwrap(),
						expected_revision: revision,
					},
					canary,
					&"verifier".into(),
				)
				.await
		}))
		.await
		.unwrap(),
	)
	.unwrap();
	assert!(!rotated.to_string().contains(canary));
	assert_eq!(rotated["provider_credential"]["revision"], revision + 1);
	assert_eq!(
		alpha_subject
			.post(
				&format!("/api/tenants/alpha/provider-credentials/{id}/revoke"),
				&json!({"expected_revision":revision}),
				"json"
			)
			.await
			.unwrap()
			.status_code(),
		409
	);
	let revoked = assert_json(
		alpha_subject
			.post(
				&format!("/api/tenants/alpha/provider-credentials/{id}/revoke"),
				&json!({"expected_revision":revision+1}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	assert_eq!(revoked["state"], "revoked");
	let response = reqwest::Client::new()
		.delete(format!(
			"{}/api/tenants/alpha/provider-credentials/{id}",
			f.server.url
		))
		.bearer_auth(alpha_token["token"].as_str().unwrap())
		.json(&json!({"expected_revision":revision+2}))
		.send()
		.await
		.unwrap();
	assert_eq!(response.status().as_u16(), 409);
	assert_eq!(response.headers()["cache-control"], "no-store");
	let unbound = assert_json(
		alpha_subject
			.put(
				"/api/tenants/alpha/provider-credential-bindings/openrouter",
				&json!({"provider_credential_id":null,"expected_revision":1}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	assert!(unbound["provider_credential_id"].is_null());
	assert_eq!(unbound["revision"], 2);
	let response = reqwest::Client::new()
		.delete(format!(
			"{}/api/tenants/alpha/provider-credentials/{id}",
			f.server.url
		))
		.bearer_auth(alpha_token["token"].as_str().unwrap())
		.json(&json!({"expected_revision":revision+2}))
		.send()
		.await
		.unwrap();
	assert_eq!(response.status().as_u16(), 200);
	assert_eq!(response.json::<Value>().await.unwrap()["state"], "deleted");
	let own_events = assert_json(alpha_subject.get("/api/events?after=0").await.unwrap(), 200);
	assert!(
		own_events
			.to_string()
			.contains("provider_credential.created")
	);
	assert!(
		own_events
			.to_string()
			.contains("provider_credential_binding.updated")
	);
	let cleanup = own_events["events"]
		.as_array()
		.unwrap()
		.iter()
		.find(|event| {
			event["kind"] == "provider_credential.cleanup_completed" && event["data"]["id"] == id
		})
		.expect("the Tenant's authorized cleanup event must reach polling");
	assert_eq!(cleanup["data"]["state"], "deleted");
	let own_state = assert_json(alpha_subject.get("/api/state").await.unwrap(), 200);
	assert!(own_state["deployment"]["id"].is_string(), "{own_state}");
	assert!(own_state.get("node").is_none(), "{own_state}");
	assert!(
		own_state["events"]
			.as_array()
			.unwrap()
			.iter()
			.any(|event| event["id"] == cleanup["id"])
	);
	// Stream the same stored event through the production Subject SSE route.
	use futures_util::StreamExt as _;
	let response = reqwest::Client::new()
		.get(format!(
			"{}/api/events/stream?after={}",
			f.server.url,
			cleanup["sequence"].as_i64().unwrap() - 1
		))
		.bearer_auth(alpha_token["token"].as_str().unwrap())
		.send()
		.await
		.unwrap();
	assert_eq!(response.status().as_u16(), 200);
	let mut stream = response.bytes_stream();
	let frame = tokio::time::timeout(std::time::Duration::from_secs(5), stream.next())
		.await
		.unwrap()
		.unwrap()
		.unwrap();
	let frame = String::from_utf8_lossy(&frame);
	assert!(frame.contains("provider_credential.cleanup_completed"));
	assert!(frame.contains(id));
	assert!(!frame.contains(canary));
	drop(stream);
	assert!(!own_events.to_string().contains(canary));
	let other_events = assert_json(subject.get("/api/events?after=0").await.unwrap(), 200);
	assert!(!other_events.to_string().contains(id));
	let other_state = assert_json(subject.get("/api/state").await.unwrap(), 200);
	assert!(!other_state["events"].to_string().contains(id));
	// Matching the Tenant is insufficient when Provider Credential read is denied.
	let denied = json!({"tenant":"alpha","subjects":{"alice":{"kind":"user"}},"policies":[]});
	assert_json(
		f.deployment_administrator
			.post(
				"/api/authorization/alpha",
				&json!({"expected_revision":1,"bundle":denied}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	let denied_events = assert_json(alpha_subject.get("/api/events?after=0").await.unwrap(), 200);
	assert!(
		!denied_events
			.to_string()
			.contains(cleanup["id"].as_str().unwrap())
	);
	let denied_state = assert_json(alpha_subject.get("/api/state").await.unwrap(), 200);
	assert!(
		!denied_state["events"]
			.to_string()
			.contains(cleanup["id"].as_str().unwrap())
	);
	let database = all_database_text(&f).await;
	assert!(
		!database.contains(canary),
		"Key Material appeared in PostgreSQL"
	);
	let logs = String::from_utf8(LOG.get().unwrap().lock().unwrap().clone()).unwrap();
	assert!(!logs.contains(canary), "Key Material appeared in logs");
	assert!(database.contains("provider_credential.created"));
	assert!(database.contains("provider_credential.rotated"));
	assert!(database.contains("provider_credential.revoked"));
	// The Tenant Subject's own policy decisions are audited, and no decision claims
	// Deployment Administrator authority over Tenant content (#484).
	assert!(database.contains("provider-access"));
	assert!(!database.contains("authenticated Deployment Administrator authority"));
}

/// Drive search embeds with the Tenant Embedding Model whatever the Agent's own
/// model uses, so admission pins that provider when the Tenant binds it, and
/// the pending model's provider during an Embedding Switch (#1476).
#[rstest]
#[tokio::test]
async fn tenant_embedding_provider_is_pinned_optionally_for_environment_model_admission(
	#[future] endpoint: EndpointFixture,
) {
	use aidash_server::apps::identity::models::provider_credentials::RunProviderCredential as Pin;
	use reinhardt::db::orm::Model;
	use reinhardt::query::OnConflict;
	let mut f = endpoint.await;
	authorize_tenant(&f, "beta").await;
	let service = Arc::new(Service {
		repository: Arc::new(NativeRepository {
			pool: f.runtime.store.control_pool.clone(),
			node: f.runtime.store.deployment.to_string(),
		}),
		store: Arc::new(FakeStore::default()),
		validator: Arc::new(Validator),
		exchange: Arc::new(CodeIsKey),
		fingerprint_key: "test-fingerprint-key-that-is-at-least-32-bytes".into(),
		max_per_tenant: 20,
		supplied_keys: false,
	});
	f.runtime.store.provider_credentials = Some(service.clone());
	f.runtime.registry = f.runtime.registry.clone().with_provider_credentials(true);
	let beta = aidash_domain::tenancy::TenantName::new("beta").unwrap();
	for (kind, id, config) in [
		(
			"model",
			"environment-agent-fixture-model",
			json!({"provider":"openai_compatible","model_id":"fixture","endpoint":"http://127.0.0.1:1/v1","context_window":128000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}),
		),
		(
			"agent",
			"environment-agent",
			json!({"model":{"id":"environment-agent-fixture-model","version":"1.0.0"},"instructions":"Embedding admission fixture","bindings":[],"remove_default":["file_search","file_read","drive_search"]}),
		),
		(
			"embedding",
			"local-embedding",
			json!({"provider":"openai_compatible","endpoint":"http://127.0.0.1:1/v1","model":"fixture","model_version":"1","dimensions":3}),
		),
		(
			"embedding",
			"openrouter-embedding",
			json!({"provider":"openrouter","endpoint":"https://openrouter.ai/api/v1","provider_credential":"openrouter","model":"fixture","model_version":"1","dimensions":3}),
		),
	] {
		test_root(async |outside| f.runtime.registry.register(outside, &beta, serde_json::from_value(json!({"id":id,"version":"1.0.0","kind":kind,"name":{"en":id},"description":{"en":"Embedding admission fixture"},"config":config})).unwrap()).await).await.unwrap();
	}
	f.context.set_singleton(f.runtime.clone());
	for id in ["environment-agent-fixture-model", "environment-agent"] {
		endpoint_fixtures::approve(&f, "beta", id, "1.0.0").await;
	}
	let token = endpoint_fixtures::issued_credential(&f.runtime.store, "beta", "actor").await;
	let actor = reinhardt::test::fixtures::api_client_from_url(&f.server.url);
	actor
		.set_header(
			"Authorization",
			&format!("Bearer {}", token["token"].as_str().unwrap()),
		)
		.await
		.unwrap();
	let thread = f
		.runtime
		.store
		.create_thread(
			&aidash_application::tenancy::TenancyScope::tenant("beta").unwrap(),
			"actor",
			"Drive search pins",
		)
		.await
		.unwrap();
	let local = json!({"id":"local-embedding","version":"1.0.0"});
	let remote = json!({"id":"openrouter-embedding","version":"1.0.0"});
	let select = async |active: &Value, pending: Option<&Value>| {
		let (sql, values) = Query::insert()
			.into_table(Alias::new("tenant_embedding_settings"))
			.columns(["tenant", "active", "pending", "revision", "next_attempt"].map(Alias::new))
			.values_panic([
				Expr::value("beta"),
				Expr::value(active.clone()),
				Expr::value(pending.cloned()),
				Expr::value(1_i64),
				Expr::value(chrono::Utc::now()),
			])
			.on_conflict(
				OnConflict::column(Alias::new("tenant"))
					.update_columns(
						["active", "pending", "revision", "next_attempt"].map(Alias::new),
					)
					.to_owned(),
			)
			.build(PostgresQueryBuilder);
		let mut tx = f.database.begin_fixture().await;
		tx.execute(&sql, convert_values(values)).await.unwrap();
		tx.commit().await.unwrap();
	};
	let claim = async || {
		let task = f
			.runtime
			.store
			.create_task(
				&TEST_FIXTURE,
				thread.id,
				&aidash_domain::NewTask {
					task_model: None,
					title: "Drive search pins".into(),
					description: "Env model, Tenant embedding".into(),
					goal: None,
					requirements: json!({}),
					dependencies: vec![],
					parent_id: None,
				},
				"actor",
				None,
			)
			.await
			.unwrap();
		let claim =
			json!({"revision":task.revision,"agent":{"id":"environment-agent","version":"1.0.0"}});
		let response = actor
			.post(&format!("/api/tasks/{}/claim", task.id), &claim, "json")
			.await
			.unwrap();
		(task.id, response)
	};
	let admit = async || {
		let (task_id, response) = claim().await;
		assert_json(response, 200);
		let run = aidash_server::database::test_root(async |outside| {
			f.runtime.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap()
		.into_iter()
		.find(|run| run.task_id == task_id)
		.unwrap();
		let mut tx = f.database.begin_fixture().await;
		let pins = Pin::objects()
			.filter(Pin::field_run_id().eq(run.id))
			.all_with_executor(tx.as_mut())
			.await
			.unwrap();
		tx.commit().await.unwrap();
		pins.into_iter().map(|pin| pin.provider).collect::<Vec<_>>()
	};
	// Switch to a Provider Credential model in progress, nothing bound: the
	// Run is still admitted, and holds no pin.
	select(&local, Some(&remote)).await;
	assert!(admit().await.is_empty());
	let credential = service
		.create(
			"beta",
			Uuid::now_v7(),
			Provider::Openrouter,
			"beta-embedding-provider-key-5678".into(),
			"actor",
		)
		.await
		.unwrap()
		.provider_credential;
	service
		.bind("beta", Provider::Openrouter, credential.id, 0, "actor")
		.await
		.unwrap();
	// The pending model's provider is pinned so a promotion mid-Run keeps search.
	assert_eq!(admit().await, ["openrouter"]);
	// An active keyless model needs no pin.
	select(&local, None).await;
	assert!(admit().await.is_empty());
	// The active Provider Credential model is pinned.
	select(&remote, None).await;
	assert_eq!(admit().await, ["openrouter"]);

	// Revocation leaves the binding in place. Neither Drive pin is mandatory.
	test_root(async |outside| {
		service
			.revoke(outside, "beta", credential.id, credential.revision, "actor")
			.await
	})
	.await
	.unwrap();
	assert!(admit().await.is_empty());
	select(&local, Some(&remote)).await;
	assert!(admit().await.is_empty());

	// The same provider is mandatory for an explicit Thread index.
	require_thread_embedding(&f, thread.id).await;
	let (_, response) = claim().await;
	let rejected = assert_json(response, 400);
	assert!(rejected.to_string().contains("not active"), "{rejected}");
}

async fn require_thread_embedding(f: &EndpointFixture, thread_id: Uuid) {
	use aidash_server::apps::knowledge::models::SemanticIndexe;
	use reinhardt::db::orm::{Json, Model};
	let mut tx = f.database.begin_fixture().await;
	let index = SemanticIndexe::build()
		.thread_id(thread_id).tenant("beta").revision(1)
		.spec(Json(json!({
			"embedding":{"provider":"openrouter","endpoint":"https://openrouter.ai/api/v1","provider_credential":"openrouter","model":"fixture","model_version":"1","dimensions":3},
			"vector":{"provider":"postgres","endpoint":"local","credential_env":null},
			"enabled":true,"auto_context":true,"max_sources":64,"max_results":10,"max_result_tokens":4096,"max_input_bytes":8192
		})))
		.collection("thread-embedding-fixture").finish();
	SemanticIndexe::objects()
		.insert_with_executor(tx.as_mut(), &index)
		.await
		.unwrap();
	tx.commit().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn thread_embedding_credential_is_pinned_with_environment_model_admission(
	#[future] endpoint: EndpointFixture,
) {
	use aidash_application::provider_access::{Context, ProviderAccess, Source};
	use aidash_server::apps::identity::models::provider_credentials::RunProviderCredential as Pin;
	use reinhardt::db::orm::Model;
	let mut f = endpoint.await;
	authorize_tenant(&f, "beta").await;
	let service = Arc::new(Service {
		repository: Arc::new(NativeRepository {
			pool: f.runtime.store.control_pool.clone(),
			node: f.runtime.store.deployment.to_string(),
		}),
		store: Arc::new(FakeStore::default()),
		validator: Arc::new(Validator),
		exchange: Arc::new(CodeIsKey),
		fingerprint_key: "test-fingerprint-key-that-is-at-least-32-bytes".into(),
		max_per_tenant: 20,
		supplied_keys: false,
	});
	f.runtime.store.provider_credentials = Some(service.clone());
	f.runtime.registry = f.runtime.registry.clone().with_provider_credentials(true);
	for (kind, id, config) in [
		(
			"model",
			"environment-agent-fixture-model",
			json!({"provider":"openai_compatible","model_id":"fixture","endpoint":"http://127.0.0.1:1/v1","context_window":128000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}),
		),
		(
			"agent",
			"environment-agent",
			json!({"model":{"id":"environment-agent-fixture-model","version":"1.0.0"},"instructions":"Embedding admission fixture","bindings":[],"remove_default":["file_search","file_read"]}),
		),
	] {
		test_root(async |outside| f.runtime.registry.register(outside, &aidash_domain::tenancy::TenantName::new("beta").unwrap(), serde_json::from_value(json!({"id":id,"version":"1.0.0","kind":kind,"name":{"en":id},"description":{"en":"Embedding admission fixture"},"config":config})).unwrap()).await).await.unwrap();
	}

	f.context.set_singleton(f.runtime.clone());
	for id in ["environment-agent-fixture-model", "environment-agent"] {
		endpoint_fixtures::approve(&f, "beta", id, "1.0.0").await;
	}
	let token = endpoint_fixtures::issued_credential(&f.runtime.store, "beta", "actor").await;
	let actor = reinhardt::test::fixtures::api_client_from_url(&f.server.url);
	actor
		.set_header(
			"Authorization",
			&format!("Bearer {}", token["token"].as_str().unwrap()),
		)
		.await
		.unwrap();
	let thread = f
		.runtime
		.store
		.create_thread(
			&aidash_application::tenancy::TenancyScope::tenant("beta").unwrap(),
			"actor",
			"BYOK retrieval",
		)
		.await
		.unwrap();
	require_thread_embedding(&f, thread.id).await;
	let task = f
		.runtime
		.store
		.create_task(
			&TEST_FIXTURE,
			thread.id,
			&aidash_domain::NewTask {
				task_model: None,
				title: "Embedding admission".into(),
				description: "Env model, Tenant embedding".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			"actor",
			None,
		)
		.await
		.unwrap();
	let claim_path = format!("/api/tasks/{}/claim", task.id);
	let claim =
		json!({"revision":task.revision,"agent":{"id":"environment-agent","version":"1.0.0"}});
	let rejected = assert_json(actor.post(&claim_path, &claim, "json").await.unwrap(), 400);
	assert!(
		rejected.to_string().contains("binding is missing"),
		"{rejected}"
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.runtime
			.store
			.task(outside, &TEST_FIXTURE, task.id)
			.await)
		.await
		.unwrap()
		.status,
		aidash_domain::TaskStatus::Open
	);
	// The failed admission must roll back its Run as well as every credential pin.
	assert!(
		aidash_server::database::test_root(async |outside| f
			.runtime
			.store
			.runs(outside, &TEST_FIXTURE)
			.await)
		.await
		.unwrap()
		.is_empty()
	);
	let credential = service
		.create(
			"beta",
			Uuid::now_v7(),
			Provider::Openrouter,
			"beta-embedding-provider-key-5678".into(),
			"actor",
		)
		.await
		.unwrap()
		.provider_credential;
	service
		.bind("beta", Provider::Openrouter, credential.id, 0, "actor")
		.await
		.unwrap();
	assert_json(actor.post(&claim_path, &claim, "json").await.unwrap(), 200);
	let run = aidash_server::database::test_root(async |outside| {
		f.runtime.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	let mut tx = f.database.begin_fixture().await;
	let pins = Pin::objects()
		.filter(Pin::field_run_id().eq(run.id))
		.all_with_executor(tx.as_mut())
		.await
		.unwrap();
	assert_eq!(pins.len(), 1);
	assert_eq!(pins[0].tenant, "beta");
	assert_eq!(pins[0].provider, "openrouter");
	assert_eq!(pins[0].provider_credential_id, credential.id);
	tx.commit().await.unwrap();
	let access =
		aidash_server::apps::identity::repositories::provider_credentials::AdmittedAccess {
			store: f.runtime.store.clone(),
		};
	let source = Source::Tenant {
		provider: "openrouter".into(),
	};
	let context = Context {
		data_protection: Default::default(),
		asked_by: None,
		tenant: "beta".into(),
		run: Some(run.id),
		maintenance: None,
		provider_credential_id: None,
		inference: None,
		observation: None,
	};
	// Resolution reaches the deliberately unbound broker, proving it found the
	// admitted embedding pin rather than failing at the Env-only Agent closure.
	assert!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| access
				.resolve(outside, &context, Provider::Openrouter.base_url(), &source)
				.await
		))
		.await
		.unwrap_err()
		.to_string()
		.contains("credential broker not configured")
	);
	service
		.bind("beta", Provider::Openrouter, None, 1, "actor")
		.await
		.unwrap();
	assert!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| access
				.resolve(outside, &context, Provider::Openrouter.base_url(), &source)
				.await
		))
		.await
		.unwrap_err()
		.to_string()
		.contains("credential broker not configured")
	);
	test_root(async |outside| {
		service
			.revoke(outside, "beta", credential.id, credential.revision, "actor")
			.await
	})
	.await
	.unwrap();
	assert!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| access
				.resolve(outside, &context, Provider::Openrouter.base_url(), &source)
				.await
		))
		.await
		.unwrap_err()
		.to_string()
		.contains("not active")
	);
}

#[rstest]
#[tokio::test]
async fn admission_pins_local_tenant_id_and_reloads_state_without_environment_fallback(
	#[future] endpoint: EndpointFixture,
) {
	use aidash_application::provider_access::{Context, ProviderAccess, Source};
	use aidash_server::apps::identity::{
		models::provider_credentials::RunProviderCredential as Pin,
		repositories::provider_credentials::{AdmittedAccess, admit},
	};
	use reinhardt::db::orm::Model;
	let mut f = endpoint.await;
	roots(&f).await;
	authorize_tenant(&f, "beta").await;
	let service = Arc::new(Service {
		repository: Arc::new(NativeRepository {
			pool: f.runtime.store.control_pool.clone(),
			node: f.runtime.store.deployment.to_string(),
		}),
		store: Arc::new(FakeStore::default()),
		validator: Arc::new(Validator),
		exchange: Arc::new(CodeIsKey),
		fingerprint_key: "test-fingerprint-key-that-is-at-least-32-bytes".into(),
		max_per_tenant: 20,
		supplied_keys: false,
	});
	let model: aidash_server::registry::Entry = serde_json::from_value(json!({"id":"tenant-model","version":"1.0.0","kind":"model","name":{"en":"Tenant model"},"description":{"en":"Tenant model"},"config":{"provider":"openrouter","model_id":"test/model","endpoint":"https://openrouter.ai/api/v1","provider_credential":"openrouter","context_window":128000,"provider_max_output_tokens":1024,"modalities":["text"],"cost":{}}})).unwrap();
	assert!(
		test_root(async |outside| f
			.runtime
			.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("beta").unwrap(),
				model.clone()
			)
			.await)
		.await
		.unwrap_err()
		.to_string()
		.contains("Store is not configured")
	);
	f.runtime.store.provider_credentials = Some(service.clone());
	f.runtime.registry = f.runtime.registry.clone().with_provider_credentials(true);
	test_root(async |outside| {
		f.runtime
			.registry
			.register(
				outside,
				&aidash_domain::tenancy::TenantName::new("beta").unwrap(),
				model.clone(),
			)
			.await
	})
	.await
	.unwrap();
	for seconds in [3601_u32, u32::MAX] {
		let mut invalid = model.clone();
		invalid.id = format!("byok-too-long-{seconds}");
		invalid.config["request_timeout_secs"] = json!(seconds);
		assert!(
			test_root(async |outside| f
				.runtime
				.registry
				.register(
					outside,
					&aidash_domain::tenancy::TenantName::new("beta").unwrap(),
					invalid
				)
				.await)
			.await
			.unwrap_err()
			.to_string()
			.contains("at most 3600")
		);
	}
	f.context.set_singleton(f.runtime.clone());
	let actor = reinhardt::test::fixtures::api_client_from_url(&f.server.url);
	let issued = test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: f.runtime.store.pool.clone(),
		}
		.issue_credential(outside, "beta", "actor", 3600, "deployment_administrator")
		.await
	})
	.await
	.unwrap();
	actor
		.set_header("Authorization", &format!("Bearer {}", issued.token))
		.await
		.unwrap();
	let draft = assert_json(actor.post("/api/workbench/drafts", &json!({
		"tenant":"beta","owner":"actor","entry":{
			"id":"","version":"1.0.0","kind":"agent","name":{"en":"Tenant sandbox"},"description":{"en":"Tenant sandbox"},
			"config":{"model":{"id":"tenant-model","version":"1.0.0"},"instructions":"Test admission","bindings":[],"remove_default":["memory_list","memory_grep","memory_read","memory_amend"]}
		}
	}), "json").await.unwrap(),200);
	// Leave enough fixture headroom for the built-in catalog so this request
	// exercises credential admission rather than the independent input bound.
	assert_json(actor.put("/api/workbench/test-limits/beta", &json!({
		"tenant":"beta","max_input_bytes":1000000,
		"max_steps":4,"max_duration_secs":30,"max_concurrent":1,"payload_days":1,"incident_evidence_days":1
	}), "json").await.unwrap(),200);
	let sandbox_path = format!(
		"/api/workbench/drafts/{}/tests",
		draft["id"].as_str().unwrap()
	);
	let rejected = assert_json(
		actor
			.post(
				&sandbox_path,
				&json!({"expected_revision":draft["revision"],"message":"Test the Tenant model"}),
				"json",
			)
			.await
			.unwrap(),
		400,
	);
	assert!(
		rejected
			.to_string()
			.contains("Workbench tests do not support Tenant Provider Credentials"),
		"{rejected}"
	);
	let sessions = assert_json(actor.get(&sandbox_path).await.unwrap(), 200);
	assert_eq!(
		sessions,
		json!([]),
		"rejection must precede sandbox session admission"
	);
	let agent: aidash_server::registry::Entry = serde_json::from_value(json!({"id":"tenant-agent","version":"1.0.0","kind":"agent","name":{"en":"Tenant agent"},"description":{"en":"Tenant agent"},"config":{"bindings":[],"model":{"id":"tenant-model","version":"1.0.0"},"instructions":"Test admission","exposure":{"version":"deferred@1"}}})).unwrap();
	struct Lookup<'a>(&'a aidash_server::registry::Registry);
	#[async_trait]
	impl aidash_application::ports::registry::DefinitionLookup for Lookup<'_> {
		async fn definition(
			&mut self,
			id: &str,
			version: &str,
		) -> Result<aidash_domain::registry::Entry> {
			aidash_server::database::test_root(async |outside| {
				self.0
					.get(
						outside,
						&aidash_domain::tenancy::TenantName::new("beta").unwrap(),
						id,
						version,
					)
					.await
			})
			.await
			.map_err(Into::into)
		}
	}
	let snapshot = aidash_application::registry::bindings::resolve(
		&mut aidash_application::registry::bindings::catalog::LocalCatalog(
			aidash_application::registry::bindings::catalog::LookupCatalog {
				definitions: &mut Lookup(&f.runtime.registry),
				node: f.runtime.config.deployment.as_str(),
			},
		),
		&aidash_server::bootstrap::registry_validation().with_provider_credentials(true),
		aidash_domain::registry::bindings::QualifiedRef {
			registry_deployment: f.runtime.config.deployment.to_string(),
			id: agent.id.clone(),
			version: agent.version.clone(),
		},
		&agent,
		false,
	)
	.await
	.unwrap();
	let a = service
		.create(
			"alpha",
			Uuid::now_v7(),
			Provider::Openrouter,
			"alpha-provider-key-1234".into(),
			"actor",
		)
		.await
		.unwrap()
		.provider_credential;
	let b = service
		.create(
			"beta",
			Uuid::now_v7(),
			Provider::Openrouter,
			"beta-provider-key-5678".into(),
			"actor",
		)
		.await
		.unwrap()
		.provider_credential;
	service
		.bind("alpha", Provider::Openrouter, a.id, 0, "actor")
		.await
		.unwrap();
	let run = Uuid::now_v7();
	let mut tx = f
		.database
		.begin_in(&TenancyScope::tenant("beta").unwrap())
		.await;
	assert!(
		admit(
			tx.as_mut(),
			run,
			"beta",
			&snapshot,
			true,
			aidash_domain::data_protection::Floor::default(),
			&Default::default()
		)
		.await
		.unwrap_err()
		.to_string()
		.contains("binding is missing")
	);
	drop(tx);
	service
		.bind("beta", Provider::Openrouter, b.id, 0, "actor")
		.await
		.unwrap();
	let mut tx = f
		.database
		.begin_in(&TenancyScope::tenant("beta").unwrap())
		.await;
	// `beta` represents the receiving local Tenant, never the sender's Tenant `alpha`.
	admit(
		tx.as_mut(),
		run,
		"beta",
		&snapshot,
		true,
		aidash_domain::data_protection::Floor::default(),
		&Default::default(),
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let access = AdmittedAccess {
		store: f.runtime.store.clone(),
	};
	let source = Source::Tenant {
		provider: "openrouter".into(),
	};
	let mut context = Context {
		data_protection: Default::default(),
		asked_by: None,
		tenant: "beta".into(),
		run: Some(run),
		maintenance: None,
		provider_credential_id: None,
		inference: None,
		observation: None,
	};
	let mut maintenance = Context {
		data_protection: Default::default(),
		asked_by: None,
		tenant: "beta".into(),
		run: None,
		maintenance: None,
		// Supplied IDs cannot select another Tenant's record for maintenance.
		provider_credential_id: Some(a.id),
		inference: None,
		observation: None,
	};
	assert!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| access
				.resolve(
					outside,
					&maintenance,
					Provider::Openrouter.base_url(),
					&source
				)
				.await
		))
		.await
		.unwrap_err()
		.to_string()
		.contains("maintenance purpose")
	);
	maintenance.maintenance =
		Some(aidash_application::provider_access::MaintenancePurpose::MemoryIndexing);
	// Another Tenant's ID differs from this Tenant's binding and is refused.
	assert!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| access
				.resolve(
					outside,
					&maintenance,
					Provider::Openrouter.base_url(),
					&source
				)
				.await
		))
		.await
		.unwrap_err()
		.is_forbidden()
	);
	// This Tenant's own pin reaches the credential broker.
	maintenance.provider_credential_id = Some(b.id);
	let error =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				access
					.resolve(
						outside,
						&maintenance,
						Provider::Openrouter.base_url(),
						&source,
					)
					.await
			},
		))
		.await
		.unwrap_err()
		.to_string();
	assert!(
		error.contains("credential broker not configured"),
		"{error}"
	);
	// Without a pin, maintenance follows the Tenant's current binding.
	maintenance.provider_credential_id = None;
	assert!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| access
				.resolve(
					outside,
					&maintenance,
					Provider::Openrouter.base_url(),
					&source
				)
				.await
		))
		.await
		.unwrap_err()
		.to_string()
		.contains("credential broker not configured")
	);
	assert!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| access
				.resolve(outside, &context, Provider::Openrouter.base_url(), &source)
				.await
		))
		.await
		.unwrap_err()
		.to_string()
		.contains("credential broker not configured")
	);
	let mut unconfigured = AdmittedAccess {
		store: f.runtime.store.clone(),
	};
	unconfigured.store.provider_credentials = None;
	assert!(matches!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(|_| {}, async |outside| unconfigured.check(outside, &context, Provider::Openrouter.base_url(), &source).await)).await,
		Err(aidash_application::Error::Invalid(message)) if message == "Secret Store is not configured"
	));
	context.tenant = "alpha".into();
	// Row-level policies hide beta's pin from alpha, even without a Secret Store.
	for resolver in [&access, &unconfigured] {
		assert!(matches!(
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(|_| {}, async |outside| resolver.resolve(outside, &context, Provider::Openrouter.base_url(), &source).await)).await,
			Err(aidash_application::Error::ProviderUnbound { provider }) if provider == "openrouter"
		));
	}
	context.tenant = "beta".into();
	let rotated = service
		.rotate(
			"beta",
			b.id,
			b.revision,
			"rotated-beta-provider-key-9012".into(),
			"actor",
		)
		.await
		.unwrap()
		.provider_credential;
	assert!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| access
				.resolve(outside, &context, Provider::Openrouter.base_url(), &source)
				.await
		))
		.await
		.unwrap_err()
		.to_string()
		.contains("credential broker not configured")
	);
	let replacement = service
		.create(
			"beta",
			Uuid::now_v7(),
			Provider::Openrouter,
			"replacement-beta-provider-key-4567".into(),
			"actor",
		)
		.await
		.unwrap()
		.provider_credential;
	service
		.bind("beta", Provider::Openrouter, replacement.id, 1, "actor")
		.await
		.unwrap();
	let mut tx = f
		.database
		.begin_in(&TenancyScope::tenant("beta").unwrap())
		.await;
	admit(
		tx.as_mut(),
		run,
		"beta",
		&snapshot,
		true,
		aidash_domain::data_protection::Floor::default(),
		&Default::default(),
	)
	.await
	.unwrap();
	let pins = Pin::objects()
		.filter(Pin::field_run_id().eq(run))
		.all_with_executor(tx.as_mut())
		.await
		.unwrap();
	assert_eq!(pins.len(), 1);
	assert_eq!(pins[0].tenant, "beta");
	assert_eq!(pins[0].provider_credential_id, b.id);
	tx.commit().await.unwrap();
	// Native admission feeds the worker-local issuer, retaining the Run pin and
	// selecting the current mapped-local binding for Run-less maintenance.
	struct Issuer(Arc<Mutex<Vec<(Context, Uuid, String)>>>);
	#[async_trait]
	impl aidash_application::provider_access::TokenIssuer for Issuer {
		async fn mint(
			&self,
			_outside: &mut aidash_application::OutsideTx,
			context: &Context,
			row: &aidash_domain::provider_credentials::ProviderCredential,
		) -> Result<aidash_application::provider_access::Access> {
			self.0
				.lock()
				.unwrap()
				.push((context.clone(), row.id, row.require_active()?.into()));
			Ok(aidash_application::provider_access::Access {
				endpoint: "https://broker.test/api/v1".into(),
				bearer: "fixture-token".into(),
				keyless: None,
			})
		}
	}
	let mints = Arc::new(Mutex::new(Vec::new()));
	f.runtime.store.capability_issuer = Some(Arc::new(Issuer(mints.clone())));
	let enabled = AdmittedAccess {
		store: f.runtime.store.clone(),
	};
	let mut scoped = context.clone();
	scoped.inference = Some(aidash_application::provider_access::Inference {
		provider_tools: vec![],
		model: "test/model".into(),
		operations: vec![aidash_application::provider_access::Operation::Chat],
		max_output_tokens: None,
		cache_breakpoints: false,
		extended_cache_ttl: false,
		call: None,
		hosts: vec![],
	});
	assert_eq!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				enabled
					.resolve(outside, &scoped, Provider::Openrouter.base_url(), &source)
					.await
			},
		))
		.await
		.unwrap()
		.endpoint,
		"https://broker.test/api/v1"
	);
	let mut scoped_maintenance = maintenance.clone();
	scoped_maintenance.inference = scoped.inference.clone();
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| {
			enabled
				.resolve(
					outside,
					&scoped_maintenance,
					Provider::Openrouter.base_url(),
					&source,
				)
				.await
		},
	))
	.await
	.unwrap();
	let current = service.repository.get("beta", b.id).await.unwrap();
	let current_pin = current.require_active().unwrap().to_owned();
	{
		let captured = mints.lock().unwrap();
		assert_eq!(captured.len(), 2);
		assert_eq!(captured[0].0.tenant, "beta");
		assert_eq!(captured[0].0.run, Some(run));
		assert_eq!(
			captured[0].0.inference.as_ref().unwrap().model,
			"test/model"
		);
		assert_eq!(captured[0].1, b.id);
		assert_eq!(captured[0].2, current_pin);
		assert_eq!(captured[1].0.run, None);
		assert_eq!(captured[1].1, replacement.id);
	}
	test_root(async |outside| {
		service
			.revoke(outside, "beta", b.id, rotated.revision, "actor")
			.await
	})
	.await
	.unwrap();
	// Maintenance sees the current replacement, while the Run retains revoked B.
	assert!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| access
				.resolve(
					outside,
					&maintenance,
					Provider::Openrouter.base_url(),
					&source
				)
				.await
		))
		.await
		.unwrap_err()
		.to_string()
		.contains("credential broker not configured")
	);
	assert!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| access
				.resolve(outside, &context, Provider::Openrouter.base_url(), &source)
				.await
		))
		.await
		.unwrap_err()
		.to_string()
		.contains("not active")
	);
	let mut tx = f
		.database
		.begin_in(&TenancyScope::tenant("beta").unwrap())
		.await;
	assert!(
		admit(
			tx.as_mut(),
			run,
			"beta",
			&snapshot,
			true,
			aidash_domain::data_protection::Floor::default(),
			&Default::default()
		)
		.await
		.unwrap_err()
		.to_string()
		.contains("not active")
	);
	drop(tx);
	service
		.bind("beta", Provider::Openrouter, None, 2, "actor")
		.await
		.unwrap();
	let mut tx = f
		.database
		.begin_in(&TenancyScope::tenant("beta").unwrap())
		.await;
	assert!(
		admit(
			tx.as_mut(),
			Uuid::now_v7(),
			"beta",
			&snapshot,
			true,
			aidash_domain::data_protection::Floor::default(),
			&Default::default()
		)
		.await
		.unwrap_err()
		.to_string()
		.contains("binding is missing")
	);
	assert!(
		admit(
			tx.as_mut(),
			Uuid::now_v7(),
			"beta",
			&snapshot,
			false,
			aidash_domain::data_protection::Floor::default(),
			&Default::default()
		)
		.await
		.unwrap_err()
		.to_string()
		.contains("Store is not configured")
	);
}

#[rstest]
#[tokio::test]
async fn registry_migration_preserves_current_constraints_in_both_directions(
	#[future] endpoint: EndpointFixture,
) {
	let f = endpoint.await;
	// Constraint DDL needs the table owner; the server role holds only DML.
	let mut tx = f.database.owner_connection.begin().await.unwrap();
	async fn definition(
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
		name: &str,
	) -> String {
		let (sql, values) = Query::select()
			.expr_as(
				SimpleExpr::FunctionCall(
					"pg_get_constraintdef".into_iden(),
					vec![Expr::col("oid").into()],
				),
				Alias::new("definition"),
			)
			.from(Alias::new("pg_constraint"))
			.and_where(Expr::col("conname").eq(Expr::value(name)))
			.build(PostgresQueryBuilder);
		tx.fetch_one(&sql, convert_values(values))
			.await
			.unwrap()
			.get("definition")
			.unwrap()
	}
	async fn apply_asset(
		tx: &mut dyn reinhardt::db::backends::TransactionExecutor,
		connection: &reinhardt::db::backends::DatabaseConnection,
		sql: &str,
	) {
		use reinhardt::db::migrations::{
			Migration, MigrationDirection, Operation, PlannedStatement, ProjectState,
			plan_migration_sql,
		};
		let migration = Migration::new("provider_constraint_proof", "registry")
			.database_only(true)
			.add_operation(Operation::RunSQL {
				sql: sql.into(),
				reverse_sql: None,
			});
		let plan = plan_migration_sql(
			connection,
			&migration,
			&ProjectState::default(),
			MigrationDirection::Forward,
		)
		.await
		.unwrap();
		for statement in plan.statements {
			if let PlannedStatement::Sql(sql) = statement {
				tx.execute(&sql, vec![]).await.unwrap();
			}
		}
	}
	let current = definition(tx.as_mut(), "registry_model_config").await;
	// Unsupported JSONB CHECK DDL simulates a later migration's independent rule.
	// The forward/backward assets must reconstruct the current catalog definition.
	tx.execute(
		"ALTER TABLE registry DROP CONSTRAINT registry_model_config",
		vec![],
	)
	.await
	.unwrap();
	tx.execute(&format!("ALTER TABLE registry ADD CONSTRAINT registry_model_config CHECK (({current_expression}) AND ((metadata #>> '{{config,model_id}}') <> 'future-forbidden'))", current_expression = current.strip_prefix("CHECK (").unwrap().strip_suffix(')').unwrap()), vec![]).await.unwrap();
	let expected = definition(tx.as_mut(), "registry_model_config").await;
	let embedding = definition(tx.as_mut(), "registry_embedding_config").await;
	let agent = definition(tx.as_mut(), "registry_agent_config").await;
	apply_asset(
		tx.as_mut(),
		&f.database.owner_connection,
		include_str!("../../../../migrations/registry/sql/backward/0016_provider_credentials.sql"),
	)
	.await;
	let reversed = definition(tx.as_mut(), "registry_model_config").await;
	assert_eq!(
		reversed,
		expected.replace("'provider_credential'::text, ", "")
	);
	assert!(reversed.contains("future-forbidden"));
	apply_asset(
		tx.as_mut(),
		&f.database.owner_connection,
		include_str!("../../../../migrations/registry/sql/forward/0016_provider_credentials.sql"),
	)
	.await;
	assert_eq!(
		definition(tx.as_mut(), "registry_model_config").await,
		expected
	);
	assert_eq!(
		definition(tx.as_mut(), "registry_embedding_config").await,
		embedding
	);
	assert_eq!(
		definition(tx.as_mut(), "registry_agent_config").await,
		agent
	);
	let semantic = definition(tx.as_mut(), "semantic_indexes_revision").await;
	apply_asset(
		tx.as_mut(),
		&f.database.owner_connection,
		include_str!("../../../../migrations/knowledge/sql/backward/0028_provider_credentials.sql"),
	)
	.await;
	assert_eq!(
		definition(tx.as_mut(), "semantic_indexes_revision").await,
		semantic.replace("'provider_credential'::text, ", "")
	);
	apply_asset(
		tx.as_mut(),
		&f.database.owner_connection,
		include_str!("../../../../migrations/knowledge/sql/forward/0028_provider_credentials.sql"),
	)
	.await;
	assert_eq!(
		definition(tx.as_mut(), "semantic_indexes_revision").await,
		semantic
	);
	tx.rollback().await.unwrap();
}

async fn postgres_store(
	f: &EndpointFixture,
	current: &str,
	retired: Vec<SecretString>,
) -> Arc<aidash_server::apps::identity::repositories::secret_store::PostgresStore> {
	roots(f).await;
	Arc::new(
		test_root(async |outside| {
			aidash_server::apps::identity::repositories::secret_store::PostgresStore::new(
				outside,
				f.runtime.store.control_pool.clone(),
				current.into(),
				retired,
			)
			.await
		})
		.await
		.unwrap(),
	)
}

#[rstest]
#[tokio::test]
async fn postgres_store_service_lifecycle_resolves_pins_and_never_leaks_canary(
	#[future] endpoint: EndpointFixture,
) {
	use aidash_application::provider_access::{
		Context, KeyMaterialReader, KeylessAccess, ProviderAccess, Source, TenantAccess,
	};
	let f = endpoint.await;
	roots(&f).await;
	let store = postgres_store(&f, &"11".repeat(32), vec![]).await;
	let service = Service {
		repository: Arc::new(NativeRepository {
			pool: f.runtime.store.control_pool.clone(),
			node: f.runtime.store.deployment.to_string(),
		}),
		store: store.clone(),
		validator: Arc::new(Validator),
		exchange: Arc::new(CodeIsKey),
		fingerprint_key: "fingerprint-test-key-at-least-32-bytes".into(),
		max_per_tenant: 20,
		supplied_keys: false,
	};
	let canary = "canary-self-hosted-provider-key-never-persist-157!";
	let row = service
		.create(
			"alpha",
			Uuid::now_v7(),
			Provider::Openrouter,
			canary.into(),
			"actor",
		)
		.await
		.unwrap()
		.provider_credential;
	let resource = store.resource(row.id);
	let old = format!("{resource}/versions/1");
	let access = TenantAccess {
		keyless: KeylessAccess::default(),
		repository: service.repository.clone(),
		reader: Some(store.clone()),
		issuer: None,
	};
	let context = Context {
		tenant: "alpha".into(),
		run: Some(Uuid::now_v7()),
		provider_credential_id: Some(row.id),
		..Default::default()
	};
	let source = Source::Tenant {
		provider: "openrouter".into(),
	};
	assert_eq!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| access
				.resolve(outside, &context, Provider::Openrouter.base_url(), &source)
				.await
		))
		.await
		.unwrap()
		.bearer
		.expose_secret(),
		canary
	);
	assert!(
		aidash_server::database::test_root(async |outside| store
			.read(outside, "beta", &resource, &old)
			.await)
		.await
		.is_err()
	);
	assert!(
		aidash_server::database::test_root(async |outside| store
			.add_version(outside, "beta", &resource, &"other-key".into())
			.await)
		.await
		.is_err()
	);
	assert!(
		aidash_server::database::test_root(async |outside| store
			.create(outside, "alpha", row.id)
			.await)
		.await
		.is_err()
	);
	service
		.rotate(
			"alpha",
			row.id,
			2,
			"replacement-provider-key-157".into(),
			"actor",
		)
		.await
		.unwrap();
	let versions = aidash_server::database::test_root(async |outside| {
		store.versions(outside, "alpha", &resource).await
	})
	.await
	.unwrap();
	let stale = service
		.rotate("alpha", row.id, 2, "stale-provider-key-157".into(), "actor")
		.await;
	assert!(matches!(
		stale,
		Err(aidash_application::Error::Domain(
			aidash_domain::Error::Conflict(_)
		))
	));
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.versions(outside, "alpha", &resource)
			.await)
		.await
		.unwrap(),
		versions
	);
	assert!(
		aidash_server::database::test_root(async |outside| store
			.read(outside, "alpha", &resource, &old)
			.await)
		.await
		.is_err()
	);
	assert_eq!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| access
				.resolve(outside, &context, Provider::Openrouter.base_url(), &source)
				.await
		))
		.await
		.unwrap()
		.bearer
		.expose_secret(),
		"replacement-provider-key-157"
	);
	// Scan all persisted rows while ciphertext exists, not only after deletion.
	let mut persisted = all_database_text(&f).await;
	test_root(async |outside| service.revoke(outside, "alpha", row.id, 3, "actor").await)
		.await
		.unwrap();
	assert!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| access
				.resolve(outside, &context, Provider::Openrouter.base_url(), &source)
				.await
		))
		.await
		.is_err()
	);
	assert!(
		aidash_server::database::test_root(async |outside| store
			.read(
				outside,
				"alpha",
				&resource,
				&format!("{resource}/versions/2")
			)
			.await)
		.await
		.is_err()
	);
	test_root(async |outside| service.delete(outside, "alpha", row.id, 4, "actor").await)
		.await
		.unwrap();
	aidash_server::database::test_root(async |outside| store.disable(outside, "alpha", &old).await)
		.await
		.unwrap();
	aidash_server::database::test_root(async |outside| store.destroy(outside, "alpha", &old).await)
		.await
		.unwrap();
	aidash_server::database::test_root(async |outside| {
		store.delete(outside, "alpha", &resource).await
	})
	.await
	.unwrap();
	assert!(
		aidash_server::database::test_root(async |outside| store
			.versions(outside, "alpha", &resource)
			.await)
		.await
		.unwrap()
		.is_empty()
	);
	use aidash_server::apps::identity::models::secret_store::{Resource, Version};
	use reinhardt::db::orm::Model;
	let mut tx = f.database.begin_fixture().await;
	// Only the name of the deleted resource stays, so nothing can reuse it.
	let resources = Resource::objects()
		.all()
		.all_with_executor(tx.as_mut())
		.await
		.unwrap();
	assert_eq!(resources.len(), 1);
	assert_eq!(resources[0].resource, resource);
	assert!(resources[0].retired_at.is_some());
	assert!(
		Version::objects()
			.all()
			.all_with_executor(tx.as_mut())
			.await
			.unwrap()
			.is_empty()
	);
	tx.commit().await.unwrap();
	persisted.push_str(&all_database_text(&f).await);
	persisted.push_str(&String::from_utf8(LOG.get().unwrap().lock().unwrap().clone()).unwrap());
	use base64::Engine;
	for value in [
		canary.to_owned(),
		canary.bytes().map(|b| format!("{b:02x}")).collect(),
		base64::engine::general_purpose::STANDARD.encode(canary),
	] {
		assert!(!persisted.contains(&value), "canary leaked");
	}
}

/// A cleanup or a change that lost its claim reaches the Store after the next
/// owner. It can neither delete what that owner wrote nor bring back a secret
/// that owner deleted.
/// A deadline over a model call must not drop the transaction that reads the
/// credential (ADR 0234).
#[rstest]
#[tokio::test]
async fn a_deadline_waits_for_the_credential_read_and_keeps_its_owner(
	#[future] endpoint: EndpointFixture,
) {
	use aidash_application::{
		OutsideTx,
		provider_access::{Context, KeylessAccess, ProviderAccess, Source, TenantAccess},
	};
	use std::time::Duration;
	let f = endpoint.await;
	let store = postgres_store(&f, &"44".repeat(32), vec![]).await;
	let access = TenantAccess {
		keyless: KeylessAccess::default(),
		repository: Arc::new(NativeRepository {
			pool: f.runtime.store.control_pool.clone(),
			node: f.runtime.store.deployment.to_string(),
		}),
		reader: Some(store),
		issuer: None,
	};
	// The Tenant has no such credential, which a finished read reports.
	let context = Context {
		tenant: "alpha".into(),
		run: Some(Uuid::now_v7()),
		provider_credential_id: Some(Uuid::now_v7()),
		..Default::default()
	};
	let source = Source::Tenant {
		provider: "openrouter".into(),
	};
	let mut writer = f.runtime.store.pool.fixture_driver().begin().await.unwrap();
	// A credential read takes no lock of its own, so only the table holds it up.
	sqlx::query("LOCK TABLE provider_credentials IN ACCESS EXCLUSIVE MODE")
		.execute(&mut *writer)
		.await
		.unwrap();
	let released = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let release = {
		let released = released.clone();
		tokio::spawn(async move {
			tokio::time::sleep(Duration::from_secs(4)).await;
			released.store(true, std::sync::atomic::Ordering::SeqCst);
			writer.rollback().await.unwrap();
		})
	};
	OutsideTx::with_owner(OutsideTx::with_root(
		|_| {},
		async |outside| {
			let endpoint = Provider::Openrouter.base_url();
			// The read must have opened its transaction before the deadline.
			let _ended = outside
				.deadline(Duration::from_secs(1))
				.run(access.check(outside, &context, endpoint, &source))
				.await;
			assert!(
				released.load(std::sync::atomic::Ordering::SeqCst),
				"the deadline dropped an open transaction"
			);
			assert!(outside.is_usable());
			let next = access.check(outside, &context, endpoint, &source).await;
			assert!(
				matches!(next, Err(aidash_application::Error::NotFound(_))),
				"{next:?}"
			);
		},
	))
	.await;
	release.await.unwrap();
}

#[rstest]
#[tokio::test]
async fn postgres_store_refuses_the_late_calls_of_an_expired_owner(
	#[future] endpoint: EndpointFixture,
) {
	use aidash_application::Error;
	use aidash_application::provider_access::KeyMaterialReader;
	let f = endpoint.await;
	let store = postgres_store(&f, &"33".repeat(32), vec![]).await;
	let id = Uuid::now_v7();
	let resource = store.plan_resource(id);
	aidash_server::database::test_root(async |outside| {
		store.create_plan(outside, "alpha", id).await
	})
	.await
	.unwrap();
	let old = aidash_server::database::test_root(async |outside| {
		store
			.add_version(outside, "alpha", &resource, &"first-owner-key".into())
			.await
	})
	.await
	.unwrap();
	// The expired owner destroyed what it had listed; then it was reconnected.
	aidash_server::database::test_root(async |outside| store.destroy(outside, "alpha", &old).await)
		.await
		.unwrap();
	let new = aidash_server::database::test_root(async |outside| {
		store
			.add_version(outside, "alpha", &resource, &"second-owner-key".into())
			.await
	})
	.await
	.unwrap();
	let late =
		test_root(async |outside| store.delete_emptied(outside, "alpha", &resource).await).await;
	assert!(matches!(late, Err(Error::Conflict(_))), "{late:?}");
	let kept = aidash_server::database::test_root(async |outside| {
		store.read(outside, "alpha", &resource, &new).await
	})
	.await
	.unwrap();
	assert_eq!(kept.expose_secret(), "second-owner-key");

	let id = Uuid::now_v7();
	let client = store.oauth_client_resource(id);
	test_root(async |outside| store.create_oauth_client(outside, "alpha", id).await)
		.await
		.unwrap();
	// An interrupted write continues with the resource it created.
	test_root(async |outside| store.create_oauth_client(outside, "alpha", id).await)
		.await
		.unwrap();
	aidash_server::database::test_root(async |outside| {
		store.delete(outside, "alpha", &client).await
	})
	.await
	.unwrap();
	let late =
		test_root(async |outside| store.create_oauth_client(outside, "alpha", id).await).await;
	assert!(matches!(late, Err(Error::Conflict(_))), "{late:?}");
	let late = aidash_server::database::test_root(async |outside| {
		store
			.add_version(outside, "alpha", &client, &"late-client-secret".into())
			.await
	})
	.await;
	assert!(matches!(late, Err(Error::Conflict(_))), "{late:?}");
	assert!(
		aidash_server::database::test_root(async |outside| store
			.versions(outside, "alpha", &client)
			.await)
		.await
		.unwrap()
		.is_empty()
	);

	// A deletion that comes before the create it raced with also wins.
	let id = Uuid::now_v7();
	aidash_server::database::test_root(async |outside| {
		store
			.delete(outside, "alpha", &store.oauth_client_resource(id))
			.await
	})
	.await
	.unwrap();
	let late =
		test_root(async |outside| store.create_oauth_client(outside, "alpha", id).await).await;
	assert!(matches!(late, Err(Error::Conflict(_))), "{late:?}");
}

#[rstest]
#[tokio::test]
async fn postgres_store_reports_database_outages_as_retryable_and_rejections_as_invalid(
	#[future] endpoint: EndpointFixture,
) {
	use aidash_application::provider_access::KeyMaterialReader;
	let f = endpoint.await;
	let store = postgres_store(&f, &"11".repeat(32), vec![]).await;
	let id = Uuid::now_v7();
	let resource = store.resource(id);
	aidash_server::database::test_root(async |outside| store.create(outside, "alpha", id).await)
		.await
		.unwrap();
	let version = aidash_server::database::test_root(async |outside| {
		store
			.add_version(outside, "alpha", &resource, &"outage-provider-key".into())
			.await
	})
	.await
	.unwrap();
	// A wrong Tenant or missing pin is a permanent admission/state failure.
	for (tenant, pin) in [
		("beta", version.clone()),
		("alpha", format!("{resource}/versions/9")),
	] {
		let error = aidash_server::database::test_root(async |outside| {
			store.read(outside, tenant, &resource, &pin).await
		})
		.await
		.unwrap_err();
		assert!(
			matches!(error, aidash_application::Error::Invalid(_)),
			"{error:?}"
		);
	}
	// Semantic indexing retries outside failures; a database outage must not
	// permanently fail indexing or execution work.
	f.runtime.store.control_pool.close().await;
	let error = aidash_server::database::test_root(async |outside| {
		store.read(outside, "alpha", &resource, &version).await
	})
	.await
	.unwrap_err();
	assert!(
		matches!(error, aidash_application::Error::Upstream(_)),
		"{error:?}"
	);
}

#[rstest]
#[case::version("alpha", true)]
#[case::record("alpha", false)]
#[case::tenant("beta", false)]
#[tokio::test]
async fn postgres_store_rejects_ciphertext_copied_to_another_identity(
	#[future] endpoint: EndpointFixture,
	#[case] destination_tenant: &str,
	#[case] same_resource: bool,
) {
	use aidash_application::provider_access::KeyMaterialReader;
	use aidash_server::apps::identity::models::secret_store::Version;
	use reinhardt::db::orm::Model;
	let f = endpoint.await;
	let store = postgres_store(&f, &"22".repeat(32), vec![]).await;
	let a = Uuid::now_v7();
	aidash_server::database::test_root(async |outside| store.create(outside, "alpha", a).await)
		.await
		.unwrap();
	let a_resource = store.resource(a);
	let source = aidash_server::database::test_root(async |outside| {
		store
			.add_version(outside, "alpha", &a_resource, &"source-provider-key".into())
			.await
	})
	.await
	.unwrap();
	let resource = if same_resource || destination_tenant == "beta" {
		a_resource.clone()
	} else {
		let b = Uuid::now_v7();
		aidash_server::database::test_root(async |outside| {
			store.create(outside, destination_tenant, b).await
		})
		.await
		.unwrap();
		store.resource(b)
	};
	let dest = if destination_tenant == "beta" {
		// Isolate Tenant binding: keep the resource and version unchanged.
		source.clone()
	} else {
		aidash_server::database::test_root(async |outside| {
			store
				.add_version(
					outside,
					destination_tenant,
					&resource,
					&"destination-provider-key".into(),
				)
				.await
		})
		.await
		.unwrap()
	};
	let mut tx = f.database.begin_fixture().await;
	let rows = Version::objects()
		.order_by(&["created_at"])
		.all_with_executor(tx.as_mut())
		.await
		.unwrap();
	let mut copied = rows[if destination_tenant == "beta" { 0 } else { 1 }].clone();
	copied.tenant = destination_tenant.into();
	copied.nonce = rows[0].nonce.clone();
	copied.ciphertext = rows[0].ciphertext.clone();
	let saved = Version::objects()
		.save_with_executor(tx.as_mut(), &copied)
		.await;
	if destination_tenant == "beta" {
		// The composite (tenant, resource) key already refuses a version that
		// names another Tenant than its resource (#265), before any read can.
		let error = saved.expect_err("a version cannot move to another Tenant");
		assert!(
			error.to_string().contains("credential_store_resource_fk"),
			"{error}"
		);
		drop(tx);
		assert_eq!(
			aidash_server::database::test_root(async |outside| store
				.read(outside, "alpha", &a_resource, &source)
				.await)
			.await
			.unwrap()
			.expose_secret(),
			"source-provider-key"
		);
		return;
	}
	saved.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.read(outside, destination_tenant, &resource, &dest)
			.await)
		.await
		.unwrap_err()
		.to_string(),
		"Secret Store cannot read the pinned version"
	);
	if destination_tenant == "alpha" {
		assert_eq!(
			aidash_server::database::test_root(async |outside| store
				.read(outside, "alpha", &a_resource, &source)
				.await)
			.await
			.unwrap()
			.expose_secret(),
			"source-provider-key"
		);
	}
}

#[rstest]
#[tokio::test]
async fn postgres_store_key_registry_handles_concurrent_boot_rotation_wrong_key_and_tampering(
	#[future] endpoint: EndpointFixture,
) {
	use aidash_application::provider_access::KeyMaterialReader;
	use aidash_server::apps::identity::{
		models::secret_store::RegisteredKey, repositories::secret_store::PostgresStore,
	};
	use reinhardt::db::orm::Model;
	let f = endpoint.await;
	roots(&f).await;
	let pool = f.runtime.store.control_pool.clone();
	let old = "33".repeat(32);
	let new = "44".repeat(32);
	let (a, b) = tokio::join!(
		async {
			tokio::spawn({
				let (pool, old) = (pool.clone(), old.clone());
				async move {
					test_root(async |outside| {
						PostgresStore::new(outside, pool.clone(), old.clone().into(), vec![]).await
					})
					.await
				}
			})
			.await
			.unwrap()
		},
		test_root(async |outside| PostgresStore::new(
			outside,
			pool.clone(),
			old.clone().into(),
			vec![]
		)
		.await)
	);
	let a = a.unwrap();
	b.unwrap();
	let id = Uuid::now_v7();
	aidash_server::database::test_root(async |outside| a.create(outside, "alpha", id).await)
		.await
		.unwrap();
	let resource = a.resource(id);
	let first = aidash_server::database::test_root(async |outside| {
		a.add_version(outside, "alpha", &resource, &"first-provider-key".into())
			.await
	})
	.await
	.unwrap();
	assert!(
		test_root(async |outside| PostgresStore::new(
			outside,
			pool.clone(),
			"55".repeat(32).into(),
			vec![]
		)
		.await)
		.await
		.err()
		.unwrap()
		.to_string()
		.contains("does not match")
	);
	let mut tx = f.database.connection.begin().await.unwrap();
	assert_eq!(
		RegisteredKey::objects()
			.all()
			.all_with_executor(tx.as_mut())
			.await
			.unwrap()
			.len(),
		1
	);
	tx.commit().await.unwrap();
	let rotated = test_root(async |outside| {
		PostgresStore::new(
			outside,
			pool.clone(),
			new.clone().into(),
			vec![old.clone().into()],
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| rotated
			.read(outside, "alpha", &resource, &first)
			.await)
		.await
		.unwrap()
		.expose_secret(),
		"first-provider-key"
	);
	let second = aidash_server::database::test_root(async |outside| {
		rotated
			.add_version(outside, "alpha", &resource, &"second-provider-key".into())
			.await
	})
	.await
	.unwrap();
	let retired_removed = test_root(async |outside| {
		PostgresStore::new(outside, pool.clone(), new.clone().into(), vec![]).await
	})
	.await
	.unwrap();
	assert!(
		aidash_server::database::test_root(async |outside| retired_removed
			.read(outside, "alpha", &resource, &first)
			.await)
		.await
		.is_err()
	);
	assert!(
		String::from_utf8(LOG.get().unwrap().lock().unwrap().clone())
			.unwrap()
			.contains("versions use an unconfigured Master Key")
	);
	aidash_server::database::test_root(async |outside| {
		retired_removed.disable(outside, "alpha", &first).await
	})
	.await
	.unwrap();
	aidash_server::database::test_root(async |outside| {
		retired_removed.destroy(outside, "alpha", &first).await
	})
	.await
	.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| retired_removed
			.read(outside, "alpha", &resource, &second)
			.await)
		.await
		.unwrap()
		.expose_secret(),
		"second-provider-key"
	);
	aidash_server::database::test_root(async |outside| {
		retired_removed.delete(outside, "alpha", &resource).await
	})
	.await
	.unwrap();
	let mut tx = f.database.connection.begin().await.unwrap();
	let rows = RegisteredKey::objects()
		.all()
		.all_with_executor(tx.as_mut())
		.await
		.unwrap();
	let mut row = rows[0].clone();
	row.check_ciphertext[0] ^= 1;
	RegisteredKey::objects()
		.save_with_executor(tx.as_mut(), &row)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	assert!(
		test_root(
			async |outside| PostgresStore::new(outside, pool, new.into(), vec![old.into()]).await
		)
		.await
		.err()
		.unwrap()
		.to_string()
		.contains("check failed")
	);
}

#[rstest]
#[tokio::test]
async fn postgres_store_allocates_monotonic_versions_even_after_destroy(
	#[future] endpoint: EndpointFixture,
) {
	let f = endpoint.await;
	let store = postgres_store(&f, &"66".repeat(32), vec![]).await;
	let id = Uuid::now_v7();
	aidash_server::database::test_root(async |outside| store.create(outside, "alpha", id).await)
		.await
		.unwrap();
	let resource = store.resource(id);
	let first = SecretString::from("first-key");
	let other = SecretString::from("other-key");
	let add = |key: SecretString| {
		let (store, resource) = (store.clone(), resource.clone());
		tokio::spawn(aidash_server::database::test_root(async move |outside| {
			store.add_version(outside, "alpha", &resource, &key).await
		}))
	};
	let (a, b) = tokio::join!(add(first), add(other));
	let mut values = vec![a.unwrap().unwrap(), b.unwrap().unwrap()];
	values.sort();
	assert_eq!(
		values,
		vec![
			format!("{resource}/versions/1"),
			format!("{resource}/versions/2")
		]
	);
	aidash_server::database::test_root(async |outside| {
		store.destroy(outside, "alpha", &values[1]).await
	})
	.await
	.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.versions(outside, "alpha", &resource)
			.await)
		.await
		.unwrap(),
		vec![values[0].clone()]
	);
	use aidash_application::provider_access::KeyMaterialReader;
	assert!(
		aidash_server::database::test_root(async |outside| store
			.read(outside, "alpha", &resource, &values[1])
			.await)
		.await
		.is_err()
	);
	aidash_server::database::test_root(async |outside| {
		store.destroy(outside, "alpha", &values[1]).await
	})
	.await
	.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.add_version(outside, "alpha", &resource, &"third-key".into())
			.await)
		.await
		.unwrap(),
		format!("{resource}/versions/3")
	);
}

#[test]
fn store_settings_validate_shape_without_loading_keys() {
	use aidash_server::apps::identity::serializers::provider_credentials::Settings;
	use reinhardt::conf::settings::{fragment::SettingsValidation, profile::Profile};
	let current = json!({"file":"/definitely-missing/aidash157-master-key"});
	let fingerprint = json!({"env":"AIDASH_PROVIDER_FINGERPRINT_KEY"});
	let valid = json!({"fingerprint_key":fingerprint,"store":{"kind":"postgres","master_key":current,"retired_master_keys":[{"env":"AIDASH_PROVIDER_STORE_MASTER_KEY_OLD"}]}});
	serde_json::from_value::<Settings>(valid.clone())
		.unwrap()
		.validate(&Profile::parse("local"))
		.unwrap();
	for source in [
		json!({}),
		json!({"env":"AIDASH_SECRET_MASTER"}),
		json!({"file":"/tmp/key","env":"AIDASH_PROVIDER_KEY"}),
		// Skill imports forward these to `gh`, which authenticates to GitHub with them.
		json!({"env":"GH_TOKEN"}),
		json!({"env":"GITHUB_TOKEN"}),
		json!({"env":"GH_ENTERPRISE_TOKEN"}),
		json!({"env":"HTTPS_PROXY"}),
	] {
		let mut value = valid.clone();
		value["store"]["master_key"] = source.clone();
		assert!(
			serde_json::from_value::<Settings>(value)
				.unwrap()
				.validate(&Profile::parse("local"))
				.is_err()
		);
		let cloud = json!({"fingerprint_key":source,"store":{"kind":"secret_manager","byok_project_id":"byok-project","environment_id":"local"}});
		assert!(
			serde_json::from_value::<Settings>(cloud)
				.unwrap()
				.validate(&Profile::parse("local"))
				.is_err()
		);
	}
	let mut no_fingerprint = valid.clone();
	no_fingerprint
		.as_object_mut()
		.unwrap()
		.remove("fingerprint_key");
	assert!(
		serde_json::from_value::<Settings>(no_fingerprint)
			.unwrap()
			.validate(&Profile::parse("local"))
			.is_err()
	);
	let mut brokered = valid;
	brokered["broker"] = json!({"endpoint":"https://broker.example.test/api/v1"});
	assert!(
		serde_json::from_value::<Settings>(brokered)
			.unwrap()
			.validate(&Profile::parse("local"))
			.unwrap_err()
			.to_string()
			.contains("a Credential Broker serves only an Enterprise Secret Store")
	);
	let mut tenant_brokered = json!({"store":{"kind":"postgres","master_key":{"env":"AIDASH_PROVIDER_STORE_MASTER_KEY"}}});
	tenant_brokered["tenant_secret_broker"] = json!({"endpoint":"https://broker.example.test"});
	assert!(
		serde_json::from_value::<Settings>(tenant_brokered)
			.unwrap()
			.validate(&Profile::parse("local"))
			.unwrap_err()
			.to_string()
			.contains("a Tenant Secret Broker serves only an Enterprise Secret Store")
	);
}

#[test]
fn tenant_secrets_are_offered_only_where_the_store_can_hold_them() {
	use aidash_server::apps::identity::serializers::provider_credentials::Settings;
	let fingerprint = json!({"env":"AIDASH_PROVIDER_FINGERPRINT_KEY"});
	// A PostgreSQL Store reads Tenant Secrets locally.
	let postgres = json!({"fingerprint_key":fingerprint.clone(),"store":{"kind":"postgres","master_key":{"env":"AIDASH_PROVIDER_STORE_MASTER_KEY"}}});
	assert!(
		serde_json::from_value::<Settings>(postgres)
			.unwrap()
			.offers_tenant_secrets()
	);
	// A Secret Manager Store is write-only: without its broker, Tenant
	// Secrets stay unavailable.
	let cloud = json!({"fingerprint_key":fingerprint,"store":{"kind":"secret_manager","byok_project_id":"byok-project","environment_id":"local"}});
	assert!(
		!serde_json::from_value::<Settings>(cloud.clone())
			.unwrap()
			.offers_tenant_secrets()
	);
	let mut brokered = cloud;
	brokered["tenant_secret_broker"] = json!({
		"endpoint":"https://broker.example.test",
		"issuer":"aidash-server",
		"audience":"local-tsec",
		"kid":"kms/tenant-secret"
	});
	assert!(
		serde_json::from_value::<Settings>(brokered)
			.unwrap()
			.offers_tenant_secrets()
	);
	// No Store at all offers none.
	assert!(
		!serde_json::from_value::<Settings>(json!({}))
			.unwrap()
			.offers_tenant_secrets()
	);
}

#[rstest]
#[tokio::test]
async fn bootstrap_loads_trimmed_keys_and_fails_closed_without_valid_key_sources(
	#[future] endpoint: EndpointFixture,
) {
	use aidash_server::apps::identity::serializers::provider_credentials::Settings;
	let mut f = endpoint.await;
	let dir = tempfile::tempdir().unwrap();
	let master = dir.path().join("master");
	let fingerprint = dir.path().join("fingerprint");
	std::fs::write(&fingerprint, "   fingerprint-root-at-least-32-bytes-157\n").unwrap();
	let shape = json!({"fingerprint_key":{"file":fingerprint},"store":{"kind":"postgres","master_key":{"file":master}}});
	let settings: Settings = serde_json::from_value(shape.clone()).unwrap();
	assert!(
		test_root(async |outside| {
			aidash_server::bootstrap::configure_provider_credentials(
				outside,
				&mut f.runtime.store,
				&settings,
			)
			.await
		})
		.await
		.unwrap_err()
		.to_string()
		.contains("Master Key file is missing or unreadable")
	);
	for malformed in ["", "short", &"gg".repeat(32)] {
		std::fs::write(&master, malformed).unwrap();
		assert!(
			test_root(async |outside| {
				aidash_server::bootstrap::configure_provider_credentials(
					outside,
					&mut f.runtime.store,
					&settings,
				)
				.await
			})
			.await
			.unwrap_err()
			.to_string()
			.contains("64 hex characters")
		);
	}
	std::fs::write(&master, format!("  {}\n", "77".repeat(32))).unwrap();
	test_root(async |outside| {
		aidash_server::bootstrap::configure_provider_credentials(
			outside,
			&mut f.runtime.store,
			&settings,
		)
		.await
	})
	.await
	.unwrap();
	assert!(f.runtime.store.provider_credentials.is_some());
	assert!(f.runtime.store.provider_key_material_reader.is_some());
	assert_eq!(
		f.runtime
			.store
			.provider_credentials
			.as_ref()
			.unwrap()
			.fingerprint_key
			.expose_secret(),
		"fingerprint-root-at-least-32-bytes-157"
	);
	std::fs::write(&master, "88".repeat(32)).unwrap();
	assert!(
		test_root(async |outside| {
			aidash_server::bootstrap::configure_provider_credentials(
				outside,
				&mut f.runtime.store,
				&settings,
			)
			.await
		})
		.await
		.unwrap_err()
		.to_string()
		.contains("does not match")
	);
	let mut missing_env = shape;
	missing_env["store"]["master_key"] =
		json!({"env": format!("AIDASH_PROVIDER_STORE_MISSING_{}", Uuid::new_v4().simple())});
	let settings: Settings = serde_json::from_value(missing_env).unwrap();
	assert!(
		test_root(async |outside| {
			aidash_server::bootstrap::configure_provider_credentials(
				outside,
				&mut f.runtime.store,
				&settings,
			)
			.await
		})
		.await
		.unwrap_err()
		.to_string()
		.contains("Master Key environment variable is missing")
	);

	let cloud: Settings = serde_json::from_value(json!({"fingerprint_key":{"file":fingerprint},"store":{"kind":"secret_manager","byok_project_id":"fixture-byok","environment_id":"local"}})).unwrap();
	assert_eq!(
		test_root(async |outside| {
			aidash_server::bootstrap::configure_provider_credentials(
				outside,
				&mut f.runtime.store,
				&cloud,
			)
			.await
		})
		.await
		.unwrap_err()
		.to_string(),
		"the Community build has no secret_manager Secret Store; it needs the Enterprise build"
	);
}

const MANAGE_CASE_BUDGET: std::time::Duration = std::time::Duration::from_secs(180);

// One deadline covers fixture startup, setup, assertions, and every manage child.
struct ManageCase {
	name: &'static str,
	started: tokio::time::Instant,
	deadline: tokio::time::Instant,
}

impl ManageCase {
	fn new(name: &'static str) -> Self {
		let started = tokio::time::Instant::now();
		Self {
			name,
			started,
			deadline: started + MANAGE_CASE_BUDGET,
		}
	}

	async fn stage<T>(&self, stage: &str, future: impl std::future::Future<Output = T>) -> T {
		let started = tokio::time::Instant::now();
		let result = tokio::time::timeout_at(self.deadline, future).await.unwrap_or_else(|_| {
			panic!("{}: {stage} exceeded the shared {MANAGE_CASE_BUDGET:?} case budget (stage elapsed {:?}, case elapsed {:?})", self.name, started.elapsed(), self.started.elapsed())
		});
		eprintln!(
			"{}: {stage} completed (stage elapsed {:?}, case elapsed {:?})",
			self.name,
			started.elapsed(),
			self.started.elapsed()
		);
		result
	}

	async fn output(
		&self,
		stage: &str,
		command: &mut tokio::process::Command,
	) -> std::process::Output {
		let started = tokio::time::Instant::now();
		let child = command
			.stdin(std::process::Stdio::null())
			.stdout(std::process::Stdio::piped())
			.stderr(std::process::Stdio::piped())
			.kill_on_drop(true)
			.spawn()
			.unwrap_or_else(|error| panic!("{}: cannot spawn {stage}: {error}", self.name));
		let pid = child.id().expect("newly spawned manage child has a PID");
		eprintln!(
			"{}: {stage} started (PID {pid}, case elapsed {:?})",
			self.name,
			self.started.elapsed()
		);
		let output = tokio::time::timeout_at(self.deadline, child.wait_with_output())
			.await
			.unwrap_or_else(|_| panic!("{}: {stage} PID {pid} exceeded the shared {MANAGE_CASE_BUDGET:?} case budget (stage elapsed {:?}, case elapsed {:?})", self.name, started.elapsed(), self.started.elapsed()))
			.unwrap_or_else(|error| panic!("{}: cannot wait for {stage} PID {pid}: {error}", self.name));
		eprintln!(
			"{}: {stage} PID {pid} completed (stage elapsed {:?}, case elapsed {:?})",
			self.name,
			started.elapsed(),
			self.started.elapsed()
		);
		output
	}
}

#[rstest]
#[tokio::test]
async fn manage_migrate_does_not_load_configured_store_keys(#[future] database: DatabaseFixture) {
	let case = ManageCase::new("migrate without configured store keys");
	let f = case.stage("database fixture", database).await;
	case.stage("migrate setup and assertions", async {
		let dir = tempfile::tempdir().unwrap();
		std::fs::write(
			dir.path().join("base.toml"),
			r#"
[core]
secret_key = "migration-fixture-secret-key-not-for-production"
[deployment]
id = "aidash://migration-fixture"
endpoint = "http://127.0.0.1:1"
[provider_credentials]
fingerprint_key = { env = "AIDASH_PROVIDER_MISSING_FINGERPRINT_157" }
[provider_credentials.store]
kind = "postgres"
master_key = { file = "/definitely-missing/aidash157-master-key" }
"#,
		)
		.unwrap();
		let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_manage"));
		command
			.arg("migrate")
			.env("DATABASE_URL", &f.owner_url)
			.env("REINHARDT_SETTINGS_DIR", dir.path())
			.env("REINHARDT_ENV", "local")
			.envs(process_authority::environment(&f.owner_url, dir.path()))
			.env_remove("AIDASH_PROVIDER_MISSING_FINGERPRINT_157");
		let output = case.output("manage migrate", &mut command).await;
		assert!(
			output.status.success(),
			"{}\n{}",
			String::from_utf8_lossy(&output.stdout),
			String::from_utf8_lossy(&output.stderr)
		);
	})
	.await;
}

fn recovery_settings(f: &EndpointFixture, dir: &std::path::Path, current: &str) {
	std::fs::write(dir.join("master"), format!("  {current}\n")).unwrap();
	std::fs::write(
		dir.join("fingerprint"),
		" fingerprint-root-at-least-32-bytes-157\n",
	)
	.unwrap();
	std::fs::write(
		dir.join("base.toml"),
		format!(
			r#"[core]
secret_key = "recovery-fixture-secret-key-not-for-production-at-least-50-bytes-157"
[deployment]
id = "{}"
endpoint = "http://127.0.0.1:8080"
[provider_credentials]
fingerprint_key = {{ file = {:?} }}
[provider_credentials.store]
kind = "postgres"
master_key = {{ file = {:?} }}
"#,
			f.runtime.store.deployment,
			dir.join("fingerprint"),
			dir.join("master")
		),
	)
	.unwrap();
}

async fn recovery_command(
	case: &ManageCase,
	f: &EndpointFixture,
	dir: &std::path::Path,
	execute: bool,
) -> std::process::Output {
	let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_manage"));
	command.arg("secret-store-recovery");
	if execute {
		command.arg("--execute");
	}
	command
		.env("DATABASE_URL", &f.database.url)
		.env("REINHARDT_SETTINGS_DIR", dir)
		.env("REINHARDT_ENV", "local");
	case.output(
		if execute {
			"recovery execute"
		} else {
			"recovery dry-run"
		},
		&mut command,
	)
	.await
}

async fn recovery_snapshot(f: &EndpointFixture) -> Value {
	let mut tx = f.database.begin_fixture().await;
	let mut snapshot = serde_json::Map::new();
	for name in [
		"credential_store_resources",
		"credential_store_versions",
		"credential_store_keys",
		"provider_credentials",
		"provider_credential_bindings",
		"events",
	] {
		let (sql, values) = Query::select()
			.expr_as(
				Expr::col(Alias::new("record")).cast_as(Alias::new("text")),
				Alias::new("document"),
			)
			.from_as(Alias::new(name), Alias::new("record"))
			.build(PostgresQueryBuilder);
		let mut rows: Vec<String> = tx
			.fetch_all(&sql, convert_values(values))
			.await
			.unwrap()
			.into_iter()
			.map(|r| r.get("document").unwrap())
			.collect();
		rows.sort();
		snapshot.insert(name.into(), json!(rows));
	}
	tx.commit().await.unwrap();
	Value::Object(snapshot)
}

fn real_service(
	f: &EndpointFixture,
	store: Arc<aidash_server::apps::identity::repositories::secret_store::PostgresStore>,
) -> Service {
	Service {
		repository: Arc::new(NativeRepository {
			pool: f.runtime.store.control_pool.clone(),
			node: f.runtime.store.deployment.to_string(),
		}),
		store,
		validator: Arc::new(Validator),
		exchange: Arc::new(CodeIsKey),
		fingerprint_key: "fingerprint-root-at-least-32-bytes-157".into(),
		max_per_tenant: 20,
		supplied_keys: false,
	}
}

#[rstest]
#[case::total(false)]
#[case::partial(true)]
#[tokio::test]
async fn recovery_dry_run_and_execute_cover_total_partial_and_mixed_key_loss(
	#[future] endpoint: EndpointFixture,
	#[case] partial: bool,
) {
	let case = ManageCase::new(if partial {
		"partial key loss"
	} else {
		"total key loss"
	});
	let f = case.stage("endpoint fixture", endpoint).await;
	case.stage(
		"recovery setup and assertions",
		recovery_loss_case(&case, f, partial),
	)
	.await;
}

async fn recovery_loss_case(case: &ManageCase, f: EndpointFixture, partial: bool) {
	use aidash_domain::provider_credentials::State;
	use aidash_server::apps::identity::models::secret_store::{RegisteredKey, Version};
	use reinhardt::db::orm::Model;
	let lost = "91".repeat(32);
	let current = "92".repeat(32);
	let old_store = postgres_store(&f, &lost, vec![]).await;
	let old_service = real_service(&f, old_store.clone());
	let alpha = old_service
		.create(
			"alpha",
			Uuid::now_v7(),
			Provider::Openrouter,
			"lost-alpha-material-157".into(),
			"actor",
		)
		.await
		.unwrap()
		.provider_credential;
	let beta = old_service
		.create(
			"beta",
			Uuid::now_v7(),
			Provider::Openrouter,
			"lost-beta-material-157".into(),
			"actor",
		)
		.await
		.unwrap()
		.provider_credential;
	let resource = old_store.resource(alpha.id);
	// Recovery must reach lost-key pins beyond the bounded reconciliation page.
	let mut expected_revocations =
		vec![("alpha".to_owned(), alpha.id), ("beta".to_owned(), beta.id)];
	for index in 0..24 {
		let tenant = format!("lost-page-{index:02}");
		endpoint_fixtures::tenant_root_in(f.runtime.store.pool.fixture_driver(), &tenant).await;
		let row = old_service
			.create(
				&tenant,
				Uuid::now_v7(),
				Provider::Openrouter,
				"lost-page-material-157".into(),
				"actor",
			)
			.await
			.unwrap()
			.provider_credential;
		expected_revocations.push((tenant, row.id));
	}
	let expected_tenants: std::collections::BTreeSet<_> = expected_revocations
		.iter()
		.map(|(tenant, _)| tenant.clone())
		.collect();
	let mut unaffected = None;
	let mut known_before = Vec::<Version>::new();
	let mut known_keys_before = Vec::<RegisteredKey>::new();
	if partial {
		let known_store = postgres_store(&f, &current, vec![lost.clone().into()]).await;
		let known_service = real_service(&f, known_store.clone());
		known_service
			.rotate(
				"alpha",
				alpha.id,
				2,
				"known-alpha-material-157".into(),
				"actor",
			)
			.await
			.unwrap();
		old_service
			.rotate(
				"alpha",
				alpha.id,
				3,
				"lost-alpha-rotated-157".into(),
				"actor",
			)
			.await
			.unwrap();
		// A configured-key orphan must be disabled by normal Revocation but retained intact.
		aidash_server::database::test_root(async |outside| {
			known_store
				.add_version(
					outside,
					"alpha",
					&resource,
					&"known-orphan-material-157".into(),
				)
				.await
		})
		.await
		.unwrap();
		endpoint_fixtures::tenant_root_in(f.runtime.store.pool.fixture_driver(), "gamma").await;
		let gamma = known_service
			.create(
				"gamma",
				Uuid::now_v7(),
				Provider::Openrouter,
				"known-gamma-material-157".into(),
				"actor",
			)
			.await
			.unwrap()
			.provider_credential;
		unaffected = Some(
			serde_json::to_value(
				known_service
					.repository
					.get("gamma", gamma.id)
					.await
					.unwrap(),
			)
			.unwrap(),
		);
		let mut tx = f.database.begin_fixture().await;
		known_before = Version::objects()
			.all()
			.all_with_executor(tx.as_mut())
			.await
			.unwrap()
			.into_iter()
			.filter(|row| {
				row.resource == resource && (row.version == 2 || row.version == 4)
					|| row.tenant == "gamma"
			})
			.collect();
		let known_id = &known_before[0].key_id;
		known_keys_before = RegisteredKey::objects()
			.filter(RegisteredKey::field_key_id().eq(known_id))
			.all_with_executor(tx.as_mut())
			.await
			.unwrap();
		tx.commit().await.unwrap();
	} else {
		let error = test_root(async |outside| {
			aidash_server::apps::identity::repositories::secret_store::PostgresStore::new(
				outside,
				f.runtime.store.control_pool.clone(),
				current.clone().into(),
				vec![],
			)
			.await
		})
		.await
		.err()
		.unwrap();
		assert!(error.to_string().contains("manage secret-store-recovery"));
	}
	let dir = tempfile::tempdir().unwrap();
	recovery_settings(&f, dir.path(), &current);
	let before = recovery_snapshot(&f).await;
	let affected_count = expected_revocations.len();
	let counts = json!({"affected_tenants":affected_count,"affected_provider_credentials":affected_count,"affected_plan_connections":0,"version_rows":affected_count + usize::from(partial),"key_registry_rows":1});
	let mut tx = f.database.begin_fixture().await;
	let mut private_values = Vec::new();
	for row in Version::objects()
		.all()
		.all_with_executor(tx.as_mut())
		.await
		.unwrap()
	{
		private_values.push(row.key_id);
		for bytes in [row.nonce, row.ciphertext] {
			private_values.push(bytes.iter().map(|b| format!("{b:02x}")).collect::<String>());
			private_values.push(serde_json::to_string(&bytes).unwrap());
		}
	}
	for row in RegisteredKey::objects()
		.all()
		.all_with_executor(tx.as_mut())
		.await
		.unwrap()
	{
		private_values.push(row.key_id);
		for bytes in [row.check_nonce, row.check_ciphertext] {
			private_values.push(bytes.iter().map(|b| format!("{b:02x}")).collect::<String>());
			private_values.push(serde_json::to_string(&bytes).unwrap());
		}
	}
	tx.commit().await.unwrap();
	for execute in [false, true] {
		let output = recovery_command(case, &f, dir.path(), execute).await;
		assert!(
			output.status.success(),
			"{}",
			String::from_utf8_lossy(&output.stderr)
		);
		assert_eq!(
			serde_json::from_slice::<Value>(&output.stdout).unwrap(),
			counts
		);
		let printed = format!(
			"{}{}",
			String::from_utf8_lossy(&output.stdout),
			String::from_utf8_lossy(&output.stderr)
		);
		for forbidden in [
			&lost,
			&current,
			"lost-alpha-material-157",
			"lost-beta-material-157",
			"lost-page-material-157",
		] {
			assert!(!printed.contains(forbidden));
		}
		for forbidden in &private_values {
			assert!(!printed.contains(forbidden));
		}
		for table in ["credential_store_versions", "credential_store_keys"] {
			for row in before[table].as_array().unwrap() {
				// Full persisted rows (including ciphertext, nonces and identifiers) never print.
				assert!(!printed.contains(row.as_str().unwrap()));
			}
		}
		if !execute {
			assert_eq!(recovery_snapshot(&f).await, before);
		}
	}
	for (tenant, id) in expected_revocations {
		let row = old_service.repository.get(&tenant, id).await.unwrap();
		assert_eq!(row.state, State::Revoked);
		assert_eq!(
			row.revision,
			if tenant == "alpha" && partial { 5 } else { 3 }
		);
	}
	let mut tx = f.database.begin_fixture().await;
	let remaining = Version::objects()
		.all()
		.all_with_executor(tx.as_mut())
		.await
		.unwrap();
	assert_eq!(remaining.len(), if partial { 3 } else { 0 });
	for before in &known_before {
		let after = remaining
			.iter()
			.find(|r| r.resource == before.resource && r.version == before.version)
			.unwrap();
		if before.tenant == "gamma" {
			assert_eq!(
				serde_json::to_value(after).unwrap(),
				serde_json::to_value(before).unwrap()
			);
		} else {
			assert_eq!(after.state, "disabled");
			let mut expected = serde_json::to_value(before).unwrap();
			if before.state == "enabled" {
				assert!(after.disabled_at.is_some());
				expected["state"] = json!("disabled");
				expected["disabled_at"] = json!(after.disabled_at);
			}
			assert_eq!(serde_json::to_value(after).unwrap(), expected);
		}
	}
	let keys = RegisteredKey::objects()
		.all()
		.all_with_executor(tx.as_mut())
		.await
		.unwrap();
	assert_eq!(
		serde_json::to_value(&keys).unwrap(),
		serde_json::to_value(&known_keys_before).unwrap()
	);
	let (sql, values) = Query::select()
		.expr_as(
			Expr::col("data").cast_as(Alias::new("text")),
			Alias::new("data"),
		)
		.from(Alias::new("events"))
		.and_where(Expr::col("kind").eq(Expr::value("provider_credential.revoked")))
		.build(PostgresQueryBuilder);
	let events = tx.fetch_all(&sql, convert_values(values)).await.unwrap();
	assert_eq!(events.len(), affected_count);
	let mut tenants = std::collections::BTreeSet::new();
	for event in events {
		let data: Value = serde_json::from_str(&event.get::<String>("data").unwrap()).unwrap();
		assert_eq!(data["actor"], "secret-store-recovery");
		assert_eq!(data["state"], "revoked");
		tenants.insert(data["tenant"].as_str().unwrap().to_owned());
	}
	assert_eq!(tenants, expected_tenants);
	tx.commit().await.unwrap();
	assert_eq!(
		recovery_snapshot(&f).await["credential_store_resources"],
		before["credential_store_resources"]
	);
	if let Some(before) = unaffected {
		assert_eq!(
			serde_json::to_value(
				old_service
					.repository
					.get(
						"gamma",
						serde_json::from_value(before["id"].clone()).unwrap(),
					)
					.await
					.unwrap()
			)
			.unwrap(),
			before
		);
	}
	// Recovery never registers the replacement; ordinary startup now can.
	let recovered = postgres_store(&f, &current, vec![]).await;
	endpoint_fixtures::tenant_root_in(f.runtime.store.pool.fixture_driver(), "reconnected").await;
	let fresh = real_service(&f, recovered.clone())
		.create(
			"reconnected",
			Uuid::now_v7(),
			Provider::Openrouter,
			"reconnected-provider-material-157".into(),
			"oauth-callback",
		)
		.await
		.unwrap()
		.provider_credential;
	use aidash_application::provider_access::KeyMaterialReader;
	assert_eq!(
		aidash_server::database::test_root(async |outside| recovered
			.read(
				outside,
				"reconnected",
				&recovered.resource(fresh.id),
				&format!("{}/versions/1", recovered.resource(fresh.id))
			)
			.await)
		.await
		.unwrap()
		.expose_secret(),
		"reconnected-provider-material-157"
	);
	let output = recovery_command(case, &f, dir.path(), true).await;
	assert!(output.status.success());
	assert_eq!(
		serde_json::from_slice::<Value>(&output.stdout).unwrap(),
		json!({"affected_tenants":0,"affected_provider_credentials":0,"affected_plan_connections":0,"version_rows":0,"key_registry_rows":0})
	);
}

#[rstest]
#[case::current(false)]
#[case::retired(true)]
#[tokio::test]
async fn recovery_refuses_tampered_configured_key_checks_without_mutation(
	#[future] endpoint: EndpointFixture,
	#[case] retired: bool,
) {
	let case = ManageCase::new(if retired {
		"tampered retired key"
	} else {
		"tampered current key"
	});
	let f = case.stage("endpoint fixture", endpoint).await;
	case.stage(
		"recovery setup and assertions",
		recovery_tampered_case(&case, f, retired),
	)
	.await;
}

async fn recovery_tampered_case(case: &ManageCase, f: EndpointFixture, retired: bool) {
	use aidash_server::apps::identity::models::secret_store::RegisteredKey;
	use reinhardt::db::orm::Model;
	let lost = "93".repeat(32);
	let current = "94".repeat(32);
	let old = postgres_store(&f, &lost, vec![]).await;
	real_service(&f, old)
		.create(
			"alpha",
			Uuid::now_v7(),
			Provider::Openrouter,
			"tamper-lost-material-157".into(),
			"actor",
		)
		.await
		.unwrap();
	let mut tx = f.database.connection.begin().await.unwrap();
	let old_id = RegisteredKey::objects()
		.all()
		.all_with_executor(tx.as_mut())
		.await
		.unwrap()[0]
		.key_id
		.clone();
	tx.commit().await.unwrap();
	postgres_store(&f, &current, vec![lost.clone().into()]).await;
	let mut tx = f.database.connection.begin().await.unwrap();
	for mut row in RegisteredKey::objects()
		.all()
		.all_with_executor(tx.as_mut())
		.await
		.unwrap()
	{
		if (row.key_id == old_id) == retired {
			row.check_ciphertext[0] ^= 1;
			RegisteredKey::objects()
				.save_with_executor(tx.as_mut(), &row)
				.await
				.unwrap();
		}
	}
	tx.commit().await.unwrap();
	let dir = tempfile::tempdir().unwrap();
	recovery_settings(&f, dir.path(), &current);
	if retired {
		std::fs::write(dir.path().join("retired"), lost).unwrap();
		let settings = std::fs::read_to_string(dir.path().join("base.toml")).unwrap();
		std::fs::write(
			dir.path().join("base.toml"),
			format!(
				"{settings}retired_master_keys = [{{ file = {:?} }}]\n",
				dir.path().join("retired")
			),
		)
		.unwrap();
	}
	let before = recovery_snapshot(&f).await;
	for execute in [false, true] {
		let output = recovery_command(case, &f, dir.path(), execute).await;
		assert!(!output.status.success());
		assert!(String::from_utf8_lossy(&output.stderr).contains("Master Key check failed"));
		assert_eq!(recovery_snapshot(&f).await, before);
	}
}

#[rstest]
#[tokio::test]
async fn recovery_requires_postgres_and_valid_key_sources(#[future] endpoint: EndpointFixture) {
	let case = ManageCase::new("invalid recovery settings");
	let f = case.stage("endpoint fixture", endpoint).await;
	case.stage(
		"recovery setup and assertions",
		recovery_invalid_settings_case(&case, f),
	)
	.await;
}

async fn recovery_invalid_settings_case(case: &ManageCase, f: EndpointFixture) {
	let dir = tempfile::tempdir().unwrap();
	let before = recovery_snapshot(&f).await;
	for shape in [
		"[provider_credentials]\n",
		"[provider_credentials]\nfingerprint_key = { env = \"AIDASH_PROVIDER_MISSING_157\" }\n[provider_credentials.store]\nkind = \"secret_manager\"\nbyok_project_id = \"byok-project\"\nenvironment_id = \"local\"\n",
	] {
		recovery_settings(&f, dir.path(), &"95".repeat(32));
		let text = std::fs::read_to_string(dir.path().join("base.toml")).unwrap();
		std::fs::write(
			dir.path().join("base.toml"),
			format!(
				"{}{}",
				text.split("[provider_credentials]").next().unwrap(),
				shape
			),
		)
		.unwrap();
		let output = recovery_command(case, &f, dir.path(), false).await;
		assert!(!output.status.success());
		assert!(String::from_utf8_lossy(&output.stderr).contains("requires a PostgreSQL Store"));
	}
	for key in [None, Some("malformed")] {
		recovery_settings(&f, dir.path(), &"95".repeat(32));
		if let Some(value) = key {
			std::fs::write(dir.path().join("master"), value).unwrap();
		} else {
			std::fs::remove_file(dir.path().join("master")).unwrap();
		}
		for execute in [false, true] {
			let output = recovery_command(case, &f, dir.path(), execute).await;
			assert!(!output.status.success());
			assert!(
				String::from_utf8_lossy(&output.stderr).contains(if key.is_some() {
					"64 hex characters"
				} else {
					"Master Key file is missing"
				})
			);
		}
	}
	assert_eq!(recovery_snapshot(&f).await, before);
}

#[rstest]
#[tokio::test]
async fn native_cleanup_inventory_is_bounded_ordered_and_includes_revocations(
	#[future] endpoint: EndpointFixture,
) {
	use aidash_application::provider_credentials::{RECONCILIATION_BATCH_SIZE, Repository};
	use aidash_domain::provider_credentials::{ProviderCredential, State};
	let f = endpoint.await;
	roots(&f).await;
	let repository = NativeRepository {
		pool: f.runtime.store.control_pool.clone(),
		node: f.runtime.store.deployment.to_string(),
	};
	let mut expected = Vec::new();
	for tenant in ["alpha", "beta"] {
		let aidash_application::provider_credentials::ClaimOutcome::Acquired(claim) =
			repository.acquire_claim(tenant, 60).await.unwrap()
		else {
			panic!("claim should be acquired");
		};
		for ordinal in 0..18 {
			let id = Uuid::now_v7();
			let state = [
				State::Pending,
				State::Active,
				State::Revoked,
				State::Deleted,
			][ordinal % 4];
			let cleanup_pending = state == State::Deleted && ordinal % 8 == 3;
			if state != State::Deleted || cleanup_pending {
				expected.push(id);
			}
			repository
				.insert_fenced(
					tenant,
					claim,
					100,
					&ProviderCredential {
						id,
						tenant: tenant.into(),
						provider: Provider::Openrouter,
						base_url: Provider::Openrouter.base_url().into(),
						secret_resource: format!("fake/{id}"),
						pinned_version: if state == State::Pending
							|| (state == State::Deleted && !cleanup_pending)
						{
							None
						} else {
							Some(format!("fake/{id}/versions/1"))
						},
						fingerprint: "0123456789abcdef".into(),
						last4: "test".into(),
						key_digest: None,
						key_origin: Default::default(),
						state,
						created_at: chrono::Utc::now(),
						rotated_at: None,
						revoked_at: if state == State::Revoked {
							Some(chrono::Utc::now())
						} else {
							None
						},
						revision: 1,
					},
				)
				.await
				.unwrap();
		}
		repository.release_claim(tenant, claim).await.unwrap();
	}
	expected.sort();
	let first = repository
		.reconciliation_candidates(None, usize::MAX)
		.await
		.unwrap();
	assert_eq!(first.len(), RECONCILIATION_BATCH_SIZE);
	assert!(first.iter().any(|row| row.state == State::Pending));
	assert!(first.iter().any(|row| row.state == State::Revoked));
	assert!(first.iter().any(|row| row.state == State::Deleted));
	let second = repository
		.reconciliation_candidates(first.last().map(|row| row.id), usize::MAX)
		.await
		.unwrap();
	let actual: Vec<_> = first.into_iter().chain(second).map(|row| row.id).collect();
	assert_eq!(actual, expected);
	assert_eq!(
		repository
			.reconciliation_candidates(expected.last().copied(), 25)
			.await
			.unwrap()
			.len(),
		0
	);
}

#[rstest]
#[tokio::test]
async fn subject_mutations_return_committed_results_when_decision_audit_fails(
	#[future] endpoint: EndpointFixture,
) {
	use aidash_server::{
		apps::identity::{
			models::AuthorizationDecision, services::provider_credentials::Management,
		},
		authorization::Authorization,
	};
	use reinhardt::{db::orm::Model, query::TableConstraint};
	let mut f = endpoint.await;
	let bundle = json!({"tenant":"alpha","subjects":{"alice":{"kind":"user"}},"policies":[{"id":"provider-access","effect":"allow","subjects":{"ids":["alice"]},"actions":["provider_credential.create","provider_credential.read","provider_credential.rotate","provider_credential.revoke","provider_credential.delete","provider_credential_binding.read","provider_credential_binding.update"],"resources":{"kinds":["provider_credential","provider_credential_binding"]}}]});
	endpoint_fixtures::tenant_root(&f.runtime, "alpha").await;
	assert_json(
		f.deployment_administrator
			.post(
				"/api/authorization/alpha",
				&json!({"expected_revision":0,"bundle":bundle}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	let issued = endpoint_fixtures::issued_credential(&f.runtime.store, "alpha", "alice").await;
	let token = issued["token"].as_str().unwrap();
	let actor = aidash_server::database::test_root(async |outside| {
		Authorization {
			pool: f.runtime.store.pool.clone(),
		}
		.authenticate(outside, token)
		.await
	})
	.await
	.unwrap();
	let subject = reinhardt::test::fixtures::api_client_from_url(&f.server.url);
	subject
		.set_header("Authorization", &format!("Bearer {token}"))
		.await
		.unwrap();
	let store = Arc::new(FakeStore::default());
	let service = Arc::new(Service {
		repository: Arc::new(NativeRepository {
			pool: f.runtime.store.control_pool.clone(),
			node: f.runtime.store.deployment.to_string(),
		}),
		store: store.clone(),
		validator: Arc::new(Validator),
		exchange: Arc::new(CodeIsKey),
		fingerprint_key: "test-fingerprint-key-that-is-at-least-32-bytes".into(),
		max_per_tenant: 2,
		supplied_keys: false,
	});
	f.runtime.store.provider_credentials = Some(service.clone());
	f.context.set_singleton(f.runtime.clone());
	let management = Management {
		runtime: f.runtime.clone(),
	};
	// A typed CHECK fails only the later authorization-decision append. The
	// lifecycle and binding transactions, including their own events, commit.
	let statement = Query::alter_table()
		.table(Alias::new("authorization_decisions"))
		.add_constraint(TableConstraint::Check {
			name: Some(Alias::new("fixture_provider_audit_failure").into_iden()),
			expr: Expr::col("action").is_not_in([
				"provider_credential.create",
				"provider_credential.rotate",
				"provider_credential.revoke",
				"provider_credential.delete",
				"provider_credential_binding.update",
			]),
		})
		.to_string(PostgresQueryBuilder);
	// Only the table owner can add a constraint; the server role holds DML.
	let mut tx = f.database.owner_connection.begin().await.unwrap();
	tx.execute(&statement, vec![]).await.unwrap();
	tx.commit().await.unwrap();
	let created =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			management
				.complete_authorization(
					outside,
					actor.clone(),
					"alpha".into(),
					Provider::Openrouter,
					Target::Connect { id: Uuid::now_v7() },
					"valid-provider-key-1234",
					&"verifier".into(),
				)
				.await
		}))
		.await
		.unwrap()
		.provider_credential;
	let id = created.id;
	assert_eq!(created.revision, 2);
	let rotated =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			management
				.complete_authorization(
					outside,
					actor,
					"alpha".into(),
					Provider::Openrouter,
					Target::Reconnect {
						id,
						expected_revision: created.revision,
					},
					"rotated-provider-key-5678",
					&"verifier".into(),
				)
				.await
		}))
		.await
		.unwrap()
		.provider_credential;
	assert_eq!(rotated.revision, 3);
	let binding = assert_json(
		subject
			.put(
				"/api/tenants/alpha/provider-credential-bindings/openrouter",
				&json!({"expected_revision":0,"provider_credential_id":id}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	assert_eq!(binding["revision"], 1);
	let revoke_path = format!("/api/tenants/alpha/provider-credentials/{id}/revoke");
	let revoked = assert_json(
		subject
			.post(
				&revoke_path,
				&json!({"expected_revision":rotated.revision}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	assert_eq!(revoked["state"], "revoked");
	assert_eq!(revoked["revision"], 4);
	assert_eq!(
		subject
			.post(
				&revoke_path,
				&json!({"expected_revision":rotated.revision}),
				"json"
			)
			.await
			.unwrap()
			.status_code(),
		409
	);
	let delete_path = format!("/api/tenants/alpha/provider-credentials/{id}");
	let client = reqwest::Client::new();
	let response = client
		.delete(format!("{}{delete_path}", f.server.url))
		.bearer_auth(token)
		.json(&json!({"expected_revision":4}))
		.send()
		.await
		.unwrap();
	assert_eq!(response.status().as_u16(), 409);
	assert_eq!(response.headers()["cache-control"], "no-store");
	let unbound = assert_json(
		subject
			.put(
				"/api/tenants/alpha/provider-credential-bindings/openrouter",
				&json!({"expected_revision":1,"provider_credential_id":null}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	assert_eq!(unbound["revision"], 2);
	let response = client
		.delete(format!("{}{delete_path}", f.server.url))
		.bearer_auth(token)
		.json(&json!({"expected_revision":4}))
		.send()
		.await
		.unwrap();
	assert_eq!(response.status().as_u16(), 200);
	assert_eq!(response.headers()["cache-control"], "no-store");
	let deleted = response.json::<Value>().await.unwrap();
	assert_eq!(deleted["state"], "deleted");
	assert_eq!(deleted["revision"], 5);
	let tombstone = service.repository.get("alpha", id).await.unwrap();
	assert_eq!(tombstone.pinned_version, None);
	assert!(tombstone.require_active().is_err());
	assert!(store.secrets.lock().unwrap().is_empty());
	let mut tx = f.database.begin_fixture().await;
	let decisions = AuthorizationDecision::objects()
		.filter(AuthorizationDecision::field_subject().eq("alice"))
		.all_with_executor(tx.as_mut())
		.await
		.unwrap();
	tx.commit().await.unwrap();
	assert!(
		decisions
			.iter()
			.all(|decision| !decision.action.starts_with("provider_credential"))
	);
	let persisted = all_database_text(&f).await;
	for event in [
		"provider_credential.created",
		"provider_credential.rotated",
		"provider_credential.revoked",
		"provider_credential.deleted",
		"provider_credential.cleanup_completed",
		"provider_credential_binding.updated",
	] {
		assert!(persisted.contains(event), "missing committed event {event}");
	}
	let log = String::from_utf8_lossy(&LOG.get().unwrap().lock().unwrap()).into_owned();
	assert!(log.contains("Provider Credential mutation audit could not be finalized"));
}

#[rstest]
#[tokio::test]
async fn failed_subject_creates_preserve_the_operation_error_and_durable_allow_audit(
	#[future] endpoint: EndpointFixture,
) {
	use aidash_domain::provider_credentials::State;
	use aidash_server::{
		apps::identity::{
			models::AuthorizationDecision, services::provider_credentials::Management,
		},
		authorization::Authorization,
	};
	use reinhardt::db::orm::Model;
	struct RejectedValidator;
	#[async_trait]
	impl KeyValidator for RejectedValidator {
		async fn validate(&self, _: Provider, _: &SecretString) -> Result<Validation> {
			Err(aidash_application::Error::Invalid(
				"Provider Credential validation rejected".into(),
			))
		}
	}
	let f = endpoint.await;
	let bundle = json!({"tenant":"alpha","subjects":{"alice":{"kind":"user"}},"policies":[{"id":"provider-create","effect":"allow","subjects":{"ids":["alice"]},"actions":["provider_credential.create"],"resources":{"kinds":["provider_credential"]}}]});
	endpoint_fixtures::tenant_root(&f.runtime, "alpha").await;
	assert_json(
		f.deployment_administrator
			.post(
				"/api/authorization/alpha",
				&json!({"expected_revision":0,"bundle":bundle}),
				"json",
			)
			.await
			.unwrap(),
		200,
	);
	let issued = endpoint_fixtures::issued_credential(&f.runtime.store, "alpha", "alice").await;
	let actor = aidash_server::database::test_root(async |outside| {
		Authorization {
			pool: f.runtime.store.pool.clone(),
		}
		.authenticate(outside, issued["token"].as_str().unwrap())
		.await
	})
	.await
	.unwrap();
	let mut seen = std::collections::BTreeSet::new();
	for fail_store in [false, true] {
		let store = Arc::new(FakeStore {
			fail_create: fail_store,
			..Default::default()
		});
		let validator: Arc<dyn KeyValidator> = if fail_store {
			Arc::new(Validator)
		} else {
			Arc::new(RejectedValidator)
		};
		let service = Arc::new(Service {
			repository: Arc::new(NativeRepository {
				pool: f.runtime.store.control_pool.clone(),
				node: f.runtime.store.deployment.to_string(),
			}),
			store: store.clone(),
			validator,
			exchange: Arc::new(CodeIsKey),
			fingerprint_key: "test-fingerprint-key-that-is-at-least-32-bytes".into(),
			max_per_tenant: 20,
			supplied_keys: false,
		});
		let mut runtime = f.runtime.clone();
		runtime.store.provider_credentials = Some(service.clone());
		let management = Management { runtime };
		let canary = "failed-create-key-material-canary-9a72";
		let failure = aidash_server::database::run_owner(aidash_server::database::run_root(
			async |outside| {
				management
					.complete_authorization(
						outside,
						actor.clone(),
						"alpha".into(),
						Provider::Openrouter,
						Target::Connect { id: Uuid::now_v7() },
						canary,
						&"verifier".into(),
					)
					.await
			},
		))
		.await
		.unwrap_err();
		// The provider already issued the key, so its settings page survives.
		assert!(failure.key_settings_url.is_some());
		let error = failure.error;
		if fail_store {
			assert!(
				matches!(error, aidash_server::Error::Upstream(ref failure) if failure.to_string() == "Secret Store unavailable")
			);
		} else {
			assert!(
				matches!(error, aidash_server::Error::Invalid(ref message) if message == "Provider Credential validation rejected")
			);
		}
		let rows = service.repository.list("alpha", 0, 200).await.unwrap();
		let row = rows.iter().find(|row| !seen.contains(&row.id)).unwrap();
		assert_eq!(
			row.state,
			if fail_store {
				State::Pending
			} else {
				State::Deleted
			}
		);
		assert_eq!(row.revision, if fail_store { 1 } else { 2 });
		assert_eq!(row.pinned_version, None);
		assert!(row.require_active().is_err());
		seen.insert(row.id);
		assert!(store.secrets.lock().unwrap().is_empty());
		let mut tx = f.database.begin_fixture().await;
		let decisions = AuthorizationDecision::objects()
			.filter(AuthorizationDecision::field_subject().eq("alice"))
			.filter(AuthorizationDecision::field_action().eq("provider_credential.create"))
			.order_by(&["sequence"])
			.all_with_executor(tx.as_mut())
			.await
			.unwrap();
		tx.commit().await.unwrap();
		assert_eq!(decisions.len(), seen.len());
		let decision = decisions.last().unwrap();
		assert_eq!(decision.resource_id, row.id.to_string());
		assert_eq!(decision.decision.0["allowed"], true);
		assert!(!all_database_text(&f).await.contains(canary));
	}
}

/// The real PostgreSQL namespace, lifecycle and metadata projection share no
/// plaintext with API responses, another Tenant or the database's JSON views.
#[rstest]
#[tokio::test]
async fn tenant_secrets_are_host_bound_write_only_and_purged_with_their_tenant(
	#[future] endpoint: EndpointFixture,
) {
	use aidash_application::tenant_secrets::{Put, Service as SecretService};
	let f = endpoint.await;
	let encrypted = postgres_store(&f, &"11".repeat(32), vec![]).await;
	let service = SecretService {
		repository: Arc::new(
			aidash_server::apps::identity::repositories::tenant_secrets::NativeRepository {
				pool: f.runtime.store.control_pool.clone(),
			},
		),
		store: encrypted.clone(),
		reader: Some(encrypted.clone()),
		calls: None,
		fingerprint_key: Some("tenant-secret-fingerprint-at-least-32-bytes".into()),
		max_per_tenant: 64,
	};
	let canary = "tenant-secret-canary-never-in-storage-or-output-296";
	let created = aidash_server::database::test_root(async |outside| {
		service
			.put(
				outside,
				"alpha",
				"image-key",
				Put {
					expected_revision: 0,
					value: Some(canary.into()),
					hosts: Some(vec!["api.example.test".into()]),
				},
				"actor",
			)
			.await
	})
	.await
	.unwrap();
	assert_eq!(
		service
			.resolve_value("alpha", "image-key", "https://api.example.test/upload")
			.await
			.unwrap()
			.expose_secret(),
		canary
	);
	for (tenant, endpoint) in [
		("beta", "https://api.example.test/upload"),
		("alpha", "https://another.example.test/upload"),
	] {
		let error = service
			.resolve_value(tenant, "image-key", endpoint)
			.await
			.unwrap_err();
		assert!(error.to_string().contains("secret_unavailable"));
	}
	let metadata = serde_json::to_string(&created).unwrap();
	assert!(!metadata.contains(canary));
	assert!(!metadata.contains("secret_resource"));
	assert!(!all_database_text(&f).await.contains(canary));
	let changed = aidash_server::database::test_root(async |outside| {
		service
			.put(
				outside,
				"alpha",
				"image-key",
				Put {
					expected_revision: created.revision,
					value: Some("replacement-tenant-secret-296".into()),
					hosts: None,
				},
				"actor",
			)
			.await
	})
	.await
	.unwrap();
	assert_ne!(created.fingerprint, changed.fingerprint);
	assert_eq!(
		service
			.resolve_value("alpha", "image-key", "https://api.example.test/")
			.await
			.unwrap()
			.expose_secret(),
		"replacement-tenant-secret-296"
	);
	test_root(async |outside| {
		service
			.delete(outside, "alpha", "image-key", changed.revision, "actor")
			.await
	})
	.await
	.unwrap();
	assert!(
		service
			.resolve_value("alpha", "image-key", "https://api.example.test/")
			.await
			.unwrap_err()
			.to_string()
			.contains("secret_unavailable")
	);
	assert!(service.list("alpha").await.unwrap().is_empty());
	aidash_server::database::test_root(async |outside| {
		service
			.put(
				outside,
				"alpha",
				"image-key",
				Put {
					expected_revision: 0,
					value: Some("second-secret-296".into()),
					hosts: Some(vec!["api.example.test".into()]),
				},
				"actor",
			)
			.await
	})
	.await
	.unwrap();
	assert_eq!(
		test_root(async |outside| service.purge_tenant(outside, "alpha").await)
			.await
			.unwrap(),
		2
	);
	assert!(service.list("alpha").await.unwrap().is_empty());
	assert!(!all_database_text(&f).await.contains("second-secret-296"));
}

#[rstest]
#[tokio::test]
async fn tenant_secret_http_management_refuses_other_tenants_and_deployment_administrators(
	#[future] endpoint: EndpointFixture,
) {
	let mut f = endpoint.await;
	for tenant in ["alpha", "beta"] {
		authorize_tenant(&f, tenant).await;
	}
	let encrypted = postgres_store(&f, &"22".repeat(32), vec![]).await;
	f.runtime.store.tenant_secrets = Some(Arc::new(aidash_application::tenant_secrets::Service {
		repository: Arc::new(
			aidash_server::apps::identity::repositories::tenant_secrets::NativeRepository {
				pool: f.runtime.store.control_pool.clone(),
			},
		),
		store: encrypted.clone(),
		reader: Some(encrypted),
		calls: None,
		fingerprint_key: Some("tenant-secret-fingerprint-at-least-32-bytes".into()),
		max_per_tenant: 64,
	}));
	f.context.set_singleton(f.runtime.clone());
	let auth = aidash_server::authorization::Authorization {
		pool: f.runtime.store.pool.clone(),
	};
	let alpha = test_root(async |outside| {
		auth.issue_credential(outside, "alpha", "actor", 3600, "deployment_administrator")
			.await
	})
	.await
	.unwrap()
	.token;
	let beta = test_root(async |outside| {
		auth.issue_credential(outside, "beta", "actor", 3600, "deployment_administrator")
			.await
	})
	.await
	.unwrap()
	.token;
	let client = reqwest::Client::new();
	let url = format!("{}/api/tenants/alpha/secrets/image-key", f.server.url);
	let response=client.put(&url).bearer_auth(&alpha).json(&json!({"expected_revision":0,"value":"http-tenant-secret-canary-296","hosts":["api.example.test"]})).send().await.unwrap();
	assert_eq!(response.status().as_u16(), 200);
	assert_eq!(response.headers()["cache-control"], "no-store");
	let metadata: Value = response.json().await.unwrap();
	assert_eq!(metadata["name"], "image-key");
	assert_eq!(metadata["last4"], "-296");
	assert!(metadata.get("value").is_none());
	// Both transport contracts reach real Registry persistence with the Secret
	// name; an endpoint outside its recorded hosts is refused before insertion.
	let registry = f.runtime.registry.clone().with_tenant_secrets(true);
	let tenant = aidash_domain::tenancy::TenantName::new("alpha").unwrap();
	for transport in ["http", "mcp"] {
		let mut config = json!({"transport":transport,"endpoint":"https://api.example.test/rpc","replay":"unsafe","secret":"image-key"});
		if transport == "mcp" {
			config["tool_name"] = json!("lookup");
		}
		let mut tool: aidash_domain::registry::Entry = serde_json::from_value(json!({
			"id":format!("secret-{transport}"),"version":"1.0.0","kind":"tool",
			"name":{"en":"Secret transport"},"description":{"en":"Native transport fixture"},
			"config":{"registry_deployment":f.runtime.store.deployment.to_string(),"provider":format!("integration.{transport}@1"),"operation":"invoke","default_alias":"lookup","tier":"integration","transport":config}
		})).unwrap();
		test_root(async |outside| registry.register(outside, &tenant, tool.clone()).await)
			.await
			.unwrap();
		assert_eq!(
			aidash_server::database::test_root(async |outside| registry
				.get(outside, &tenant, &tool.id, &tool.version)
				.await)
			.await
			.unwrap()
			.config["transport"]["secret"],
			"image-key"
		);
		tool.id = format!("refused-{transport}");
		tool.config["transport"]["endpoint"] = json!("https://other.example.test/rpc");
		assert!(
			test_root(async |outside| registry.register(outside, &tenant, tool).await)
				.await
				.is_err()
		);
	}
	for token in [
		&beta,
		&endpoint_fixtures::administrator_token(&f.runtime.store.pool).await,
	] {
		let response = client.get(&url).bearer_auth(token).send().await.unwrap();
		assert_eq!(response.status().as_u16(), 403);
		let response = client
			.put(&url)
			.bearer_auth(token)
			.json(&json!({"expected_revision":metadata["revision"],"hosts":["another.test"]}))
			.send()
			.await
			.unwrap();
		assert_eq!(response.status().as_u16(), 403);
	}
	let response = client.get(&url).bearer_auth(&alpha).send().await.unwrap();
	assert_eq!(response.status().as_u16(), 200);
	assert_eq!(
		response.json::<Value>().await.unwrap()["hosts"],
		json!(["api.example.test"])
	);
	for value in [alpha.clone(), format!("Bearer {alpha}")] {
		let refused = client
			.put(&url)
			.bearer_auth(&alpha)
			.json(&json!({
				"expected_revision": metadata["revision"], "value": value
			}))
			.send()
			.await
			.unwrap();
		assert_eq!(refused.status().as_u16(), 400);
		let reason = refused.text().await.unwrap();
		assert!(reason.contains("cannot hold an Aidash Subject Credential"));
		assert!(!reason.contains(&alpha));
	}
	let updated = client
		.put(&url)
		.bearer_auth(&alpha)
		.json(&json!({
			"expected_revision": metadata["revision"], "hosts":["new.example.test"]
		}))
		.send()
		.await
		.unwrap();
	assert_eq!(updated.status().as_u16(), 200);
	let updated: Value = updated.json().await.unwrap();
	assert_eq!(updated["fingerprint"], metadata["fingerprint"]);
	assert_eq!(updated["hosts"], json!(["new.example.test"]));
	let secrets = f.runtime.store.tenant_secrets.as_ref().unwrap();
	assert_eq!(
		secrets
			.resolve_value("alpha", "image-key", "https://new.example.test/path")
			.await
			.unwrap()
			.expose_secret(),
		"http-tenant-secret-canary-296"
	);
	assert!(
		secrets
			.resolve_value("alpha", "image-key", "https://api.example.test/path")
			.await
			.unwrap_err()
			.to_string()
			.contains("secret_unavailable")
	);
	let snapshot =
		aidash_server::database::test_root(async |outside| auth.snapshot(outside, "alpha").await)
			.await
			.unwrap();
	let mut bundle = serde_json::to_value(snapshot.bundle).unwrap();
	bundle["policies"] = json!([{"id":"use-only","effect":"allow","subjects":{"any":true},"actions":["secret.use"],"resources":{"kinds":["secret"]}}]);
	auth.replace(
		"alpha",
		snapshot.revision,
		serde_json::from_value(bundle).unwrap(),
		"deployment_administrator",
	)
	.await
	.unwrap();
	let response = client.get(&url).bearer_auth(&alpha).send().await.unwrap();
	assert_eq!(
		response.status().as_u16(),
		200,
		"secret.use permits metadata reads"
	);
	for method in [reqwest::Method::PUT, reqwest::Method::DELETE] {
		let response = client
			.request(method, &url)
			.bearer_auth(&alpha)
			.json(&json!({"expected_revision":updated["revision"]}))
			.send()
			.await
			.unwrap();
		assert_eq!(
			response.status().as_u16(),
			403,
			"secret.use grants no management authority"
		);
	}
	assert!(
		!all_database_text(&f)
			.await
			.contains("http-tenant-secret-canary-296")
	);
}

/// Tenant Secret management keeps the Tenant quota and the revision contract:
/// a second name is a conflict, a stale revision cannot replace the value,
/// an empty change and an unprintable value are invalid, and a missing name
/// is not found. No response carries the value (ADR 0051).
#[rstest]
#[tokio::test]
async fn tenant_secret_management_enforces_quota_revisions_and_value_rules(
	#[future] endpoint: EndpointFixture,
) {
	let mut f = endpoint.await;
	authorize_tenant(&f, "alpha").await;
	let encrypted = postgres_store(&f, &"33".repeat(32), vec![]).await;
	f.runtime.store.tenant_secrets = Some(Arc::new(aidash_application::tenant_secrets::Service {
		repository: Arc::new(
			aidash_server::apps::identity::repositories::tenant_secrets::NativeRepository {
				pool: f.runtime.store.control_pool.clone(),
			},
		),
		store: encrypted.clone(),
		reader: Some(encrypted),
		calls: None,
		fingerprint_key: Some("tenant-secret-fingerprint-at-least-32-bytes".into()),
		max_per_tenant: 1,
	}));
	f.context.set_singleton(f.runtime.clone());
	let auth = aidash_server::authorization::Authorization {
		pool: f.runtime.store.pool.clone(),
	};
	let token = test_root(async |outside| {
		auth.issue_credential(outside, "alpha", "actor", 3600, "deployment_administrator")
			.await
	})
	.await
	.unwrap()
	.token;
	let client = reqwest::Client::new();
	let base = format!("{}/api/tenants/alpha/secrets", f.server.url);
	let url = |name: &str| format!("{base}/{name}");
	let body =
		|value: &str| json!({"expected_revision":0,"value":value,"hosts":["api.example.test"]});

	let response = client
		.put(url("image-key"))
		.bearer_auth(&token)
		.json(&body("first-tenant-secret"))
		.send()
		.await
		.unwrap();
	assert_eq!(response.status().as_u16(), 200);
	assert_eq!(response.headers()["cache-control"], "no-store");
	let first: Value = response.json().await.unwrap();
	assert_eq!(first["revision"], 2);
	assert_eq!(first["last4"], "cret");
	assert!(first.get("value").is_none());

	// The Tenant holds one Tenant Secret; a second name is a conflict.
	let response = client
		.put(url("second-key"))
		.bearer_auth(&token)
		.json(&body("second-tenant-secret"))
		.send()
		.await
		.unwrap();
	assert_eq!(response.status().as_u16(), 409);
	let refused = response.text().await.unwrap();
	assert!(refused.contains("quota"), "{refused}");

	// A new name without a value is refused before it counts against the quota.
	let response = client
		.put(url("third-key"))
		.bearer_auth(&token)
		.json(&json!({"expected_revision":0,"hosts":["api.example.test"]}))
		.send()
		.await
		.unwrap();
	assert_eq!(response.status().as_u16(), 400);
	let refused = response.text().await.unwrap();
	assert!(refused.contains("needs a value"), "{refused}");

	// A stale revision cannot replace the current value.
	let response = client
		.put(url("image-key"))
		.bearer_auth(&token)
		.json(&json!({"expected_revision":0,"value":"stale-tenant-secret"}))
		.send()
		.await
		.unwrap();
	assert_eq!(response.status().as_u16(), 409);
	let refused = response.text().await.unwrap();
	assert!(refused.contains("stale"), "{refused}");
	let response = client
		.get(url("image-key"))
		.bearer_auth(&token)
		.send()
		.await
		.unwrap();
	assert_eq!(response.status().as_u16(), 200);
	let current: Value = response.json().await.unwrap();
	assert_eq!(current["last4"], "cret", "the stale value was not stored");
	assert_eq!(current["revision"], 2);

	// Hosts may change on their own, but an empty change is refused.
	let response = client
		.put(url("image-key"))
		.bearer_auth(&token)
		.json(&json!({"expected_revision":first["revision"],"hosts":["new.example.test"]}))
		.send()
		.await
		.unwrap();
	assert_eq!(response.status().as_u16(), 200);
	let updated: Value = response.json().await.unwrap();
	assert_eq!(updated["hosts"], json!(["new.example.test"]));
	assert_eq!(updated["revision"], 3);
	let response = client
		.put(url("image-key"))
		.bearer_auth(&token)
		.json(&json!({"expected_revision":updated["revision"]}))
		.send()
		.await
		.unwrap();
	assert_eq!(response.status().as_u16(), 400);
	let refused = response.text().await.unwrap();
	assert!(refused.contains("nothing to change"), "{refused}");

	// A value outside the printable single-line contract is refused.
	let response = client
		.put(url("image-key"))
		.bearer_auth(&token)
		.json(&json!({"expected_revision":updated["revision"],"value":"line\nbreak"}))
		.send()
		.await
		.unwrap();
	assert_eq!(response.status().as_u16(), 400);
	let refused = response.text().await.unwrap();
	assert!(refused.contains("printable ASCII"), "{refused}");

	// A name that does not exist is not found, and the list stays metadata-only.
	let response = client
		.get(url("missing-key"))
		.bearer_auth(&token)
		.send()
		.await
		.unwrap();
	assert_eq!(response.status().as_u16(), 404);
	let response = client.get(&base).bearer_auth(&token).send().await.unwrap();
	assert_eq!(response.status().as_u16(), 200);
	let listed: Value = response.json().await.unwrap();
	assert_eq!(listed.as_array().unwrap().len(), 1, "{listed}");
	assert_eq!(listed[0]["name"], "image-key");
	assert!(!listed.to_string().contains("canary"), "{listed}");
	assert!(
		!listed.to_string().contains("first-tenant-secret"),
		"{listed}"
	);
}

#[path = "provider_credentials/host_access.rs"]
mod host_access;
