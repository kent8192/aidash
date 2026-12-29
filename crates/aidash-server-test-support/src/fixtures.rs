use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use aidash_server::{
	authorization::{Authorization, identity::Actor},
	config::Config,
	domain::qualified_agent,
	federation::Federation,
	registry::{EntityRef, Registry},
	store::Store,
};
use reinhardt::db::backends::{DatabaseConnection, dialect::PostgresBackend};
use reinhardt::query::{ExprTrait as _, QueryStatementBuilder as _};
use reinhardt::test::fixtures::http_client;
use serde_json::{Value, json};
use sqlx::postgres::PgPoolOptions;
use std::{path::PathBuf, sync::Arc};
use uuid::Uuid;

/// A loaded runner stretches correct requests past the shipped 30 s budget, and
/// the gateway then answers 504 instead of the request's own result. Raise the
/// budget once per test binary, before any fixture reads the environment.
#[ctor::ctor]
fn relax_the_request_budget() {
	// Sound because this runs before `main`, so no other thread reads it yet.
	unsafe { std::env::set_var("AIDASH_HTTP_TIMEOUT_SECONDS", "300") };
	// A covered build runs slower, so give a Home command the same room.
	unsafe { std::env::set_var("AIDASH_FEDERATION_HOME_TIMEOUT_SECONDS", "120") };
}

/// Name the built-in apps by an absolute path. The server looks for them beside its
/// working directory, and the tests of the Enterprise build start two levels down.
#[ctor::ctor]
fn name_the_builtin_apps() {
	if std::env::var_os("AIDASH_BUILTIN_APPS_DIR").is_none() {
		let directory = concat!(env!("CARGO_MANIFEST_DIR"), "/../../apps/builtin");
		// Sound because this runs before `main`, so no other thread reads it yet.
		unsafe { std::env::set_var("AIDASH_BUILTIN_APPS_DIR", directory) };
	}
}

/// What a tool itself said in a stored result: the `data` of a success, or the words an
/// error quotes (an object when a refused receipt was quoted whole, `{"error": …}`
/// otherwise). An error that quotes nothing is returned as stored.
#[allow(dead_code)] // Only suites that read a Run's tool results use it.
pub fn tool_receipt(stored: &Value) -> Value {
	if !aidash_domain::agent_result::is_error(stored) {
		return aidash_domain::agent_result::payload(stored).clone();
	}
	let error = &stored["error"];
	let Some(text) = error["quotes"][0]["text"].as_str() else {
		return stored.clone();
	};
	match serde_json::from_str::<Value>(text) {
		Ok(violations @ Value::Array(_)) if error["code"] == "change_not_applied" => {
			json!({"violations": violations})
		}
		_ => json!({"error": text}),
	}
}

/// Put an HTTP protocol stub behind the same mutual TLS boundary as a Runner.
#[allow(dead_code)] // Shared by integration binaries with and without a Runner.
pub async fn runner_stub(
	mut profile: aidash_server::capabilities::Profile,
) -> (
	aidash_server::capabilities::Runtime,
	aidash_integrations::runner::fixture::Fixture,
) {
	let runner = profile.runner.as_mut().expect("Runner stub profile");
	let fixture = aidash_integrations::runner::fixture::Fixture::new(&runner.endpoint).await;
	runner.endpoint.clone_from(&fixture.endpoint);
	let runtime = aidash_server::capabilities::Runtime::new(profile)
		.unwrap()
		.with_runner_tls(fixture.tls());
	(runtime, fixture)
}

/// Simulate another Pod seeding the same version in the fixture Tenant.
#[allow(dead_code)] // Shared by the Conductor and Execution Pod integration tests.
pub async fn store_other_build_declaration(store: &Store, entry: &aidash_domain::registry::Entry) {
	use aidash_application::tenancy::TEST_FIXTURE;
	use aidash_server::apps::registry::models::Definition;
	use reinhardt::db::orm::{Model, OrmExecutor, execution::convert_values};
	use reinhardt::query::{
		Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	};
	let (sql, values) = Query::update()
		.table(Alias::new(Definition::table_name()))
		.value(Alias::new("metadata"), Expr::value(json!(entry)))
		.and_where(Expr::col("tenant").eq("acme"))
		.and_where(Expr::col("id").eq(Expr::value(&entry.id)))
		.and_where(Expr::col("version").eq(Expr::value(&entry.version)))
		.build(PostgresQueryBuilder);
	store
		.pool
		.atomic(&TEST_FIXTURE, async |tx| {
			assert_eq!(
				tx.execute(&sql, convert_values(values))
					.await?
					.rows_affected,
				1
			);
			Ok(())
		})
		.await
		.unwrap();
}

/// Save the Run's changed Outage Wait as its worker would.
async fn save_outage_wait(
	tx: &mut aidash_server::database::native::Transaction,
	run: &aidash_domain::Run,
) {
	let pending = run
		.worker_snapshot(aidash_domain::run_state::RunEventKind::OutageWaiting)
		.unwrap()
		.pending;
	let updated = aidash_server::database::lock_order::execute_update_for_mode(
		&mut **tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value("pending", pending)
				.and_where(
					reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(run.id)),
				)
				.and_where(
					reinhardt::query::Expr::cust(
						"set_config('aidash.input_ledger_worker','true',true)",
					)
					.eq("true"),
				);
		},
	)
	.await
	.unwrap();
	assert_eq!(updated, 1);
}

/// Send a Run that waits for another Run's retry to the Outage's gate now. The
/// wait forgets its Outage, so the scheduler does not hold it until its turn.
#[allow(dead_code)] // Shared by the Provider and Context Compaction journeys.
pub async fn wake_outage_member(store: &Store, run: &mut aidash_domain::Run) {
	use aidash_domain::{RunState, WaitingState};

	let RunState::Waiting(wait) = &mut run.state else {
		panic!("expected a Provider wait: {run:?}");
	};
	let WaitingState::Outage {
		wake_at, outage_id, ..
	} = wait.as_mut()
	else {
		panic!("expected a Provider Outage Wait: {wait:?}");
	};
	*wake_at = chrono::Utc::now();
	*outage_id = None;
	let mut tx = store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	save_outage_wait(&mut tx, run).await;
	tx.commit().await.unwrap();
}

/// Advance the Run and its elected Provider retry without sleeping.
#[allow(dead_code)] // Shared by the Provider and Plan Connection journeys.
pub async fn advance_provider_retry(store: &Store, run: &mut aidash_domain::Run, at_bound: bool) {
	use aidash_application::tenancy::TEST_FIXTURE;
	use aidash_domain::{RunState, WaitingState};

	let RunState::Waiting(wait) = &mut run.state else {
		panic!("expected a Provider wait: {run:?}");
	};
	let WaitingState::Outage {
		started_at,
		wake_at,
		cause,
		..
	} = wait.as_mut()
	else {
		panic!("expected a Provider Outage Wait: {wait:?}");
	};
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	// The scheduler uses PostgreSQL time and the gate uses the server clock.
	let database_now: chrono::DateTime<chrono::Utc> =
		aidash_server::database::native::query_scalar("SELECT CLOCK_TIMESTAMP()")
			.scalar_one(&mut *tx)
			.await
			.unwrap();
	let now = database_now.min(chrono::Utc::now());
	*wake_at = now;
	if at_bound {
		*started_at = now - aidash_domain::run_state::OUTAGE_BOUND;
	}
	let (started_at, cause) = (*started_at, cause.clone());
	// The Run's row comes before its Outage in the lock order.
	save_outage_wait(&mut tx, run).await;
	let row = aidash_server::database::lock_order::query_one(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::DependencyOutages,
		vec![aidash_server::database::lock_order::LockKey::All],
		aidash_server::database::lock_order::LockMode::Update,
		None,
		reinhardt::query::Query::select()
			.columns(["id", "state"])
			.from("dependency_outages")
			.and_where(reinhardt::query::Expr::col("kind").eq("Provider"))
			.and_where(
				reinhardt::query::Expr::cust("state #>> '{open,representative}'")
					.eq(run.id.to_string()),
			)
			.to_owned(),
	)
	.await
	.unwrap();
	let outage_id: String = row.try_get("id").unwrap();
	let mut outage: Value = row.try_get("state").unwrap();
	assert_eq!(outage["open"]["reason"].as_str(), cause.as_deref());
	outage["open"]["due"] = json!(now);
	if at_bound {
		outage["open"]["started"] = json!(started_at);
		outage["open"]["joined"][run.id.to_string()] = json!(started_at);
	}
	let updated = aidash_server::database::native::query(
		&reinhardt::query::Query::update()
			.table("dependency_outages")
			.value("state", outage)
			.and_where(reinhardt::query::Expr::col("id").eq(outage_id))
			.to_string(reinhardt::query::PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	assert_eq!(updated.rows_affected(), 1);
	tx.commit().await.unwrap();
}

/// Wait until database work is blocked by this fixture's lock, including a
/// waiter queued behind another blocked transaction.
#[allow(dead_code)] // Only concurrency regressions need a database lock barrier.
pub async fn wait_for_blocked(pool: &aidash_server::database::native::Pool, pid: i32, count: i64) {
	use aidash_application::tenancy::TEST_FIXTURE;
	use reinhardt::query::{
		Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
	};
	let query = Query::select()
		.expr(Expr::cust("COUNT(*)"))
		.from(Alias::new("pg_stat_activity"))
		.and_where(SimpleExpr::CustomWithExpr(
			"? = ANY(pg_blocking_pids(pid)) OR EXISTS (SELECT 1 FROM unnest(pg_blocking_pids(pid)) AS blocker WHERE ? = ANY(pg_blocking_pids(blocker)))".into(),
			vec![Expr::value(pid).into(), Expr::value(pid).into()],
		))
		.to_string(PostgresQueryBuilder);
	tokio::time::timeout(std::time::Duration::from_secs(10), async {
		loop {
			let blocked: i64 = pool
				.atomic(&TEST_FIXTURE, async |tx| {
					aidash_server::database::native::query_scalar(&query)
						.scalar_one(tx)
						.await
				})
				.await
				.unwrap();
			if blocked >= count {
				break;
			}
			tokio::time::sleep(std::time::Duration::from_millis(20)).await;
		}
	})
	.await
	.expect("the HTTP operation reached the fixture's database lock");
}

#[allow(dead_code)] // Browser-authentication suites seed current-format sessions directly.
pub fn browser_session_digest(value: impl AsRef<[u8]>) -> Vec<u8> {
	use sha2::Digest as _;

	let mut digest = sha2::Sha256::new();
	digest.update(b"aidash-browser-session-v2\0");
	digest.update(value.as_ref());
	digest.finalize().to_vec()
}

use crate::application;
pub use crate::duty_tools;
pub use crate::environment;
pub use crate::federation as peering;
pub use crate::nats::{CertifiedNats, certified_nats};
use crate::peer;
use crate::postgres;
pub use crate::postgres::{admin_pool, owner_pool, with_login};
pub use crate::upstream as upstream_fixtures;
#[allow(unused_imports)] // Each binary uses only its required fixture constructors.
pub use application::{
	ApplicationFixture, ApplicationFuture, RouterTransform, TestApplication, application,
	application_with, application_with_event_streams, application_with_settings,
	direct_application, native_application, streaming_http_client,
};
#[allow(unused_imports)] // Worker-process fixtures share this settings module.
pub use application::{process_settings, settings_for};
#[allow(unused_imports)] // Only suites whose tests have hung use the whole-test backstop.
pub use environment::TEST_BOUND;
#[allow(unused_imports)] // Sixteen-Node acceptance cases need a separate connection budget.
pub use environment::isolated_test_environment;
pub use environment::{TestEnvironment, test_environment};
#[allow(unused_imports)] // Only federation suites consume fixed-origin application fixtures.
pub use peer::{FixedServerGuard as PeerServerGuard, PeerFixture, PeerFuture, native_peer};

use crate::browser_context;

/// A Tenant Administrator acting through a browser Mapping, in an application
/// whose browser sign-in is on (#484). See [`browser_context::BrowserMapping`].
#[allow(dead_code)] // Only suites that administer a Tenant over HTTP build one.
pub struct BrowserMapping {
	pub app: TestApplication,
	/// The id of the credential the Mapping is bound to.
	pub credential: String,
	inner: browser_context::BrowserMapping,
}

#[allow(dead_code)]
impl BrowserMapping {
	pub async fn new(f: &Federation, tenant: &str, subject: &str) -> Self {
		let app = application(browser_context::configured(f)).await;
		let inner =
			browser_context::BrowserMapping::on(f, &app.context, app.client(), tenant, subject)
				.await;
		Self {
			credential: inner.credential.clone(),
			app,
			inner,
		}
	}

	pub async fn send(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
		self.inner.send(method, path, body).await
	}

	/// The request headers of this browser context.
	pub fn headers(&self) -> Vec<(&'static str, String)> {
		self.inner.headers()
	}
}

/// Sends a Node lifecycle change (`default`, `deletion`, `restore`, create or
/// relabel) as `tenant`'s Tenant Administrator through a browser Mapping. A
/// Deployment Administrator only purges a deleted Node (ADR 0083, ADR 0102).
#[allow(dead_code)]
pub async fn administer_node(
	f: &Federation,
	tenant: &str,
	path: &str,
	body: Value,
) -> (u16, Value) {
	BrowserMapping::new(f, tenant, "alice")
		.await
		.send("POST", path, body)
		.await
}

/// Sets a Peer Mapping of `tenant` as the host, the way fixtures and `manage`
/// do (#484). A Tenant Administrator may enable one only for a service or
/// agent subject's credential, and no HTTP route writes one for a person's.
#[allow(dead_code)]
pub async fn set_peer_mapping(
	f: &Federation,
	tenant: &str,
	_subject: &str,
	body: Value,
) -> (u16, Value) {
	let input = serde_json::from_value(body).expect("a Peer Mapping input");
	match aidash_server::apps::identity::services::peer::write(f, tenant, input).await {
		Ok(mapping) => (
			200,
			serde_json::to_value(mapping).expect("the Peer Mapping serializes"),
		),
		Err(error) => {
			let message = error.to_string();
			(
				error.http_response().status.as_u16(),
				json!({"error": message}),
			)
		}
	}
}

use crate::administrator;
#[allow(unused_imports)] // Most suites need only the bearer token.
pub use administrator::issued_administrator;
#[allow(unused_imports)]
pub use administrator::{administrator_token, administrator_token_for_issuer};

/// A Deployment Administrator acting through a browser session, in an
/// application whose browser sign-in is on (#484).
#[allow(dead_code)] // Only refusal regressions build a browser administrator.
pub struct BrowserAdministrator {
	pub app: TestApplication,
	inner: browser_context::BrowserAdministrator,
}

#[allow(dead_code)]
impl BrowserAdministrator {
	pub async fn new(f: &Federation) -> Self {
		let app = application(browser_context::configured(f)).await;
		let inner = browser_context::BrowserAdministrator::on(f, &app.context, app.client()).await;
		Self { app, inner }
	}

	pub async fn send(&self, method: &str, path: &str, body: Value) -> (u16, Value) {
		self.inner.send(method, path, body).await
	}

	/// The request headers of this browser context, for SSE reads.
	pub fn headers(&self) -> Vec<(&'static str, String)> {
		self.inner.headers()
	}
}
/// Claim a Run for a fixture that starts below worker admission.
#[allow(dead_code)] // Only Usage Record and inference progress fixtures dispatch at this boundary.
pub async fn lease_entered_run(store: &Store, worker: Uuid) -> aidash_server::domain::Run {
	let run = store.lease_run(worker, 30).await.unwrap().unwrap();
	sqlx::query(
		"INSERT INTO stints
		 (id, tenant, run_id, agent_id, agent_version, node, started_at, lease_owner)
		 SELECT $1, tenant, id, agent_id, agent_version, node, now(), lease_owner
		 FROM task_executions WHERE id = $2 AND lease_owner = $3
		 ON CONFLICT DO NOTHING",
	)
	.bind(Uuid::new_v4())
	.bind(run.id)
	.bind(worker)
	.execute(store.pool.fixture_driver())
	.await
	.unwrap();
	run
}

use crate::tenant_roots;
#[allow(unused_imports)] // Only suites that issue the first Subject Credential use it.
pub use tenant_roots::issued_credential;
#[allow(unused_imports)] // Only suites that create Tenants under fixed names use these.
pub use tenant_roots::{
	admitted_run, approve_agent, approve_agent_on, default_node, deliver_task, local_run,
	register_entry, registry_entry, remote_run, remote_run_in, replace_policy, second_node_in,
	subject_claim, subject_credential, tenant_root, tenant_root_in, tenant_scope, tenant_token,
};

#[allow(dead_code)] // Header-sensitive browser and peer tests share this request dispatcher.
pub async fn http_response(
	app: &TestApplication,
	method: &str,
	path: &str,
	headers: &[(&str, &str)],
	body: &[u8],
) -> reinhardt::test::TestResponse {
	let client = &(app.client());
	let mut request = client
		.request(method.parse().unwrap(), path)
		.body(bytes::Bytes::copy_from_slice(body));
	for (name, value) in headers {
		request = request.header(*name, *value);
	}
	request.send().await.unwrap()
}

#[allow(dead_code)] // Shared fixtures are used by different integration-test binaries.
pub async fn request(
	app: &TestApplication,
	token: &str,
	method: &str,
	path: &str,
	value: Value,
) -> (u16, Value) {
	let mut request = app
		.api_http
		.request(method.parse().unwrap(), path)
		.header("Authorization", format!("Bearer {token}"));
	if matches!(method, "POST" | "PUT" | "PATCH") || (method == "DELETE" && !value.is_null()) {
		request = request.json(&value);
	}
	let response = request.send().await.unwrap();
	json_response(method, path, response.status_code(), response.body())
}

// Keep the subject explicit at every call. The shared request fixture owns
// authorization, body selection and response decoding for every verb.
#[allow(dead_code)] // Each integration binary uses a different subset of verbs.
impl TestApplication {
	pub fn get_as(&self, token: &str, path: &str) -> impl Future<Output = (u16, Value)> {
		request(self, token, "GET", path, Value::Null)
	}

	pub fn post_as(
		&self,
		token: &str,
		path: &str,
		value: Value,
	) -> impl Future<Output = (u16, Value)> {
		request(self, token, "POST", path, value)
	}

	pub fn put_as(
		&self,
		token: &str,
		path: &str,
		value: Value,
	) -> impl Future<Output = (u16, Value)> {
		request(self, token, "PUT", path, value)
	}

	pub fn patch_as(
		&self,
		token: &str,
		path: &str,
		value: Value,
	) -> impl Future<Output = (u16, Value)> {
		request(self, token, "PATCH", path, value)
	}

	pub fn delete_as(
		&self,
		token: &str,
		path: &str,
		value: Value,
	) -> impl Future<Output = (u16, Value)> {
		request(self, token, "DELETE", path, value)
	}
}

/// Sends one tus 1.0 request (ADR 0168) with the Subject token.
#[allow(dead_code)] // Shared fixtures are used by different integration-test binaries.
pub async fn tus_request(
	app: &TestApplication,
	token: &str,
	method: &str,
	path: &str,
	headers: &[(&str, &str)],
	body: &[u8],
) -> reinhardt::test::TestResponse {
	let mut request = app
		.api_http
		.request(method.parse().unwrap(), path)
		.header("Authorization", format!("Bearer {token}"))
		.header("Tus-Resumable", "1.0.0")
		.body(bytes::Bytes::copy_from_slice(body));
	for (name, value) in headers {
		request = request.header(*name, *value);
	}
	request.send().await.unwrap()
}

/// `Upload-Metadata` for a file name, media type and the SHA-256 of `bytes`.
#[allow(dead_code)] // Shared fixtures are used by different integration-test binaries.
pub fn tus_metadata(filename: &str, media_type: &str, bytes: &[u8]) -> String {
	use base64::Engine as _;
	let encode = |value: &str| base64::engine::general_purpose::STANDARD.encode(value);
	format!(
		"filename {},filetype {},sha256 {}",
		encode(filename),
		encode(media_type),
		encode(&aidash_server::capabilities::objects::digest(bytes))
	)
}

/// Uploads `bytes` through tus 1.0 in parts of at most `part` bytes and
/// returns the upload id.
#[allow(dead_code)] // Shared fixtures are used by different integration-test binaries.
pub async fn tus_upload_in_parts(
	app: &TestApplication,
	token: &str,
	filename: &str,
	media_type: &str,
	bytes: &[u8],
	part: usize,
) -> Uuid {
	let length = bytes.len().to_string();
	let metadata = tus_metadata(filename, media_type, bytes);
	let created = tus_request(
		app,
		token,
		"POST",
		"/api/uploads",
		&[("Upload-Length", &length), ("Upload-Metadata", &metadata)],
		&[],
	)
	.await;
	assert_eq!(
		created.status_code(),
		201,
		"{}",
		String::from_utf8_lossy(created.body())
	);
	let location = created.header("Location").unwrap().to_owned();
	let id: Uuid = location
		.strip_prefix("/api/uploads/")
		.unwrap()
		.parse()
		.unwrap();
	let mut offset = 0;
	while offset < bytes.len() {
		let end = (offset + part.max(1)).min(bytes.len());
		let at = offset.to_string();
		let response = tus_request(
			app,
			token,
			"PATCH",
			&location,
			&[
				("Upload-Offset", &at),
				("Content-Type", "application/offset+octet-stream"),
			],
			&bytes[offset..end],
		)
		.await;
		assert_eq!(
			response.status_code(),
			204,
			"{}",
			String::from_utf8_lossy(response.body())
		);
		assert_eq!(
			response.header("Upload-Offset"),
			Some(end.to_string().as_str())
		);
		offset = end;
	}
	id
}

/// Uploads `bytes` through tus 1.0 in one part and returns the upload id.
#[allow(dead_code)] // Shared fixtures are used by different integration-test binaries.
pub async fn tus_upload(
	app: &TestApplication,
	token: &str,
	filename: &str,
	media_type: &str,
	bytes: &[u8],
) -> Uuid {
	tus_upload_in_parts(app, token, filename, media_type, bytes, bytes.len()).await
}

/// Uploads `bytes` and attaches them to `thread`; the body is the attachment.
#[allow(dead_code)] // Shared fixtures are used by different integration-test binaries.
pub async fn tus_attach(
	app: &TestApplication,
	token: &str,
	thread: &str,
	filename: &str,
	media_type: &str,
	bytes: &[u8],
) -> (u16, Value) {
	let upload_id = tus_upload(app, token, filename, media_type, bytes).await;
	request(
		app,
		token,
		"POST",
		&format!("/api/threads/{thread}/attachments"),
		serde_json::json!({"upload_id": upload_id}),
	)
	.await
}

/// Uploads `bytes` and makes them a Reference file. The body is the
/// `ReferenceAdded` answer: `reference`, `reused` and `attachment`.
#[allow(dead_code)] // Shared fixtures are used by different integration-test binaries.
pub async fn tus_reference(
	app: &TestApplication,
	token: &str,
	filename: &str,
	media_type: &str,
	bytes: &[u8],
) -> (u16, Value) {
	let upload_id = tus_upload(app, token, filename, media_type, bytes).await;
	request(
		app,
		token,
		"POST",
		"/api/references",
		serde_json::json!({"upload_id": upload_id}),
	)
	.await
}

/// Every row of `GET /api/registry/versions` for `node`, read page by page: the
/// built-in definitions alone can fill the first page of 100.
#[allow(dead_code)] // Shared fixtures are used by different integration-test binaries.
pub async fn registry_versions(app: &TestApplication, token: &str, node: &str) -> (u16, Value) {
	let mut versions = Vec::new();
	let mut offset = Some(0);
	while let Some(at) = offset {
		let (status, page) = request(
			app,
			token,
			"GET",
			&format!("/api/registry/versions?node={node}&offset={at}"),
			Value::Null,
		)
		.await;
		if status != 200 {
			return (status, page);
		}
		versions.extend(page["versions"].as_array().unwrap().iter().cloned());
		offset = page["next_offset"].as_u64();
	}
	(200, serde_json::json!({ "versions": versions }))
}

#[allow(dead_code)] // Shared fixtures are used by different integration-test binaries.
pub async fn get(app: &TestApplication, token: &str, path: &str) -> (u16, Value) {
	request(app, token, "GET", path, Value::Null).await
}

#[allow(dead_code)] // Shared fixtures are used by different integration-test binaries.
pub async fn post(app: &TestApplication, token: &str, path: &str, body: Value) -> (u16, Value) {
	request(app, token, "POST", path, body).await
}

#[allow(dead_code)] // Shared fixtures are used by different integration-test binaries.
pub fn expect(response: (u16, Value), expected: u16) -> Value {
	let (status, body) = response;
	assert_eq!(status, expected, "{body}");
	body
}

/// Registers `other`'s default Node of `other_tenant` at `local`'s default Node
/// of `tenant`, through the registration route with the Deployment
/// Administrator's token. `other` must be serving, because the route fetches
/// its `/.well-known/aidash`.
#[allow(dead_code)]
pub async fn register_default_node(
	local: (&Federation, &TestApplication, &str),
	other: (&Federation, &str),
) {
	let (f, _app, tenant) = local;
	let (other, other_tenant) = other;
	let node = default_node(&f.store, tenant).await;
	let other_node = default_node(&other.store, other_tenant).await;
	peering::permit(f, &other.config.endpoint);
	let (status, body) = BrowserMapping::new(f, tenant, "alice")
		.await
		.send(
			"POST",
			&peering::registration_path(tenant, node.node.as_str()),
			peering::registration(
				&other_node.to_string(),
				Some((&other.config.endpoint, &peering::key_id(other))),
			),
		)
		.await;
	assert_eq!(status, 200, "{body}");
}

/// Registers the default Node of `source_tenant`, another Tenant of this
/// Deployment, at `tenant`'s default Node, and returns the registered address.
#[allow(dead_code)]
pub async fn register_local_node(
	f: &Federation,
	_app: &TestApplication,
	tenant: &str,
	source_tenant: &str,
) -> aidash_domain::nodes::NodeAddress {
	tenant_root(f, source_tenant).await;
	let node = default_node(&f.store, tenant).await;
	let source = default_node(&f.store, source_tenant).await;
	let (status, body) = BrowserMapping::new(f, tenant, "alice")
		.await
		.send(
			"POST",
			&peering::registration_path(tenant, node.node.as_str()),
			peering::registration(&source.to_string(), None),
		)
		.await;
	assert_eq!(status, 200, "{body}");
	source
}

/// Registers `other`'s default Node at `local`'s although `other` serves
/// nothing, so the registration only lets `local` accept it: its endpoint is
/// a stand-in that answers the identity request and nothing else.
#[allow(dead_code)]
pub async fn register_sender_only(
	local: (&Federation, &TestApplication, &str),
	other: (&Federation, &str),
) {
	let (f, _, tenant) = local;
	let (other, other_tenant) = other;
	let stand_in =
		peering::Remote::standing_in(other.config.deployment.as_str(), peering::key_of(other))
			.await;
	let node = default_node(&f.store, tenant).await;
	let other_node = default_node(&other.store, other_tenant).await;
	peering::permit(f, &stand_in.endpoint);
	let (status, body) = BrowserMapping::new(f, tenant, "alice")
		.await
		.send(
			"POST",
			&peering::registration_path(tenant, node.node.as_str()),
			stand_in.registration(other_node.node.as_str()),
		)
		.await;
	assert_eq!(status, 200, "{body}");
}

/// Replaces the registration at `local`'s default Node of `tenant` for `other`'s
/// default Node, which currently holds `revision`, with one that is `enabled`.
/// A disabling request keeps what the registration pinned; an enabling one
/// pins what `other` publishes now.
#[allow(dead_code)]
pub async fn set_node_enabled(
	local: (&Federation, &TestApplication, &str),
	other: (&Federation, &str),
	enabled: bool,
	revision: i64,
) {
	let (f, _, tenant) = local;
	let (other, other_tenant) = other;
	let node = default_node(&f.store, tenant).await;
	let other_node = default_node(&other.store, other_tenant).await;
	let mut body = peering::registration(
		&other_node.to_string(),
		Some((&other.config.endpoint, &peering::key_id(other))),
	);
	body["enabled"] = json!(enabled);
	body["expected_revision"] = json!(revision);
	let (status, response) = BrowserMapping::new(f, tenant, "alice")
		.await
		.send(
			"POST",
			&peering::registration_path(tenant, node.node.as_str()),
			body,
		)
		.await;
	assert_eq!(status, 200, "{response}");
}

/// Replaces the registration at `local`'s default Node of `tenant` for `other`'s
/// default Node, which currently holds `revision`, so it addresses `endpoint`.
/// The Deployment at `endpoint` must publish `other`'s key.
#[allow(dead_code)]
pub async fn repoint_node(
	local: (&Federation, &TestApplication, &str),
	other: (&Federation, &str),
	endpoint: &str,
	revision: i64,
) {
	let (f, _, tenant) = local;
	let (other, other_tenant) = other;
	let node = default_node(&f.store, tenant).await;
	let other_node = default_node(&other.store, other_tenant).await;
	peering::permit(f, endpoint);
	let mut body = peering::registration(
		&other_node.to_string(),
		Some((endpoint, &peering::key_id(other))),
	);
	body["expected_revision"] = json!(revision);
	let (status, response) = BrowserMapping::new(f, tenant, "alice")
		.await
		.send(
			"POST",
			&peering::registration_path(tenant, node.node.as_str()),
			body,
		)
		.await;
	assert_eq!(status, 200, "{response}");
}

/// A stand-in Deployment that `tenant`'s default Node of the receiving
/// Deployment accepts, and the Node of it that sends.
#[allow(dead_code)]
pub struct Source {
	pub remote: peering::Remote,
	pub node: String,
	pub receiver: aidash_domain::nodes::NodeAddress,
}

#[allow(dead_code)]
impl Source {
	/// The address of the sending Node.
	pub fn address(&self) -> String {
		self.remote.node(&self.node)
	}
}

/// Registers a Node of the stand-in Deployment `deployment` at `tenant`'s
/// default Node, through the registration route.
#[allow(dead_code)]
pub async fn register_source(
	f: &Federation,
	_app: &TestApplication,
	deployment: &str,
	tenant: &str,
) -> Source {
	let remote = peering::Remote::start(deployment).await;
	let node = aidash_domain::nodes::NodeName::derived(&format!("{deployment}-sender")).to_string();
	let receiver = default_node(&f.store, tenant).await;
	peering::permit(f, &remote.endpoint);
	let (status, body) = BrowserMapping::new(f, tenant, "alice")
		.await
		.send(
			"POST",
			&peering::registration_path(tenant, receiver.node.as_str()),
			remote.registration(&node),
		)
		.await;
	assert_eq!(status, 200, "{body}");
	Source {
		remote,
		node,
		receiver,
	}
}

/// `local`'s Tenant maps `subject` of the Node `source` (a Tenant of `other`'s
/// Deployment) to a new credential of its own `subject`.
#[allow(dead_code)]
pub async fn map_subject(
	local: (&Federation, &TestApplication, &str),
	other: (&Federation, &str),
	subject: &str,
) {
	let (f, _, tenant) = local;
	let (other, other_tenant) = other;
	// The host issues the credential and writes the Peer Mapping, as fixtures
	// and `manage` do: no HTTP route maps a person's subject for a peer (#484).
	let issued = issued_credential(&f.store, tenant, subject).await;
	let (status, mapping) = set_peer_mapping(
		f,
		tenant,
		subject,
		json!({
			"node":default_node(&f.store, tenant).await.node,
			"source_node":default_node(&other.store, other_tenant).await,
			"source_subject":subject,"credential_id":issued["credential"]["id"],
			"enabled":true,"expected_revision":0,
		}),
	)
	.await;
	assert_eq!(status, 200, "{mapping}");
}

/// What the participant at `node` receives for `manifest` (ADR 0151): sealed
/// with the seed the coordinator stored, or with a fixed seed when no
/// coordinator admitted it.
#[allow(dead_code)]
pub async fn share(
	coordinator: &Federation,
	manifest: &aidash_server::transactions::Manifest,
	node: &str,
) -> aidash_server::transactions::Share {
	let seed = aidash_server::database::test_root(async |outside| {
		aidash_server::transactions::coordinator::status(outside, coordinator, manifest.id).await
	})
	.await
	.map(|status| status.seed)
	.unwrap_or_else(|_| "5e".repeat(32));
	manifest.share(&seed, node).unwrap()
}

/// Both fixture Deployments register the other's default Node, so each accepts
/// and addresses the other. Both serve their routes.
#[allow(dead_code)]
pub async fn register_pair(
	a: (&Federation, &TestApplication, &str),
	b: (&Federation, &TestApplication, &str),
) {
	register_default_node(a, (b.0, b.2)).await;
	register_default_node(b, (a.0, a.2)).await;
}

/// A request to `receiver`'s routes from `from`'s default Node of
/// `from_tenant`, as `subject`, signed with `from`'s Deployment Key. `path` is
/// the full path of the route, which starts with `/federation/v0.1`.
#[allow(dead_code)]
pub async fn peer_request(
	app: &TestApplication,
	from: (&Federation, &str),
	receiver: &aidash_domain::nodes::NodeAddress,
	subject: &str,
	path: &str,
	input: Value,
) -> (u16, Value) {
	let (f, tenant) = from;
	let node = default_node(&f.store, tenant).await;
	let body = input.to_string();
	let target = path
		.strip_prefix("/federation/v0.1")
		.expect("a federation route");
	let token = peering::token(
		f.config
			.deployment_key
			.as_deref()
			.expect("the fixture Deployment holds a key"),
		f.config.deployment.as_str(),
		&node.to_string(),
		&receiver.to_string(),
		subject,
		("POST", target, body.as_bytes()),
	)
	.await;
	let client = app.client();
	let mut request = client
		.request(http::Method::POST, path)
		.body(bytes::Bytes::copy_from_slice(body.as_bytes()))
		.header(http::header::CONTENT_TYPE, "application/json");
	for (name, value) in peering::peer_headers(&token) {
		request = request.header(name, value);
	}
	let response = request.send().await.unwrap();
	(
		response.status_code(),
		serde_json::from_slice(response.body()).unwrap_or(Value::Null),
	)
}

fn json_response(method: &str, path: &str, status: u16, body: &[u8]) -> (u16, Value) {
	if method == "HEAD" || matches!(status, 204 | 205 | 304) {
		assert!(body.is_empty(), "bodyless response for {method} {path}");
		(status, Value::Null)
	} else {
		(
			status,
			serde_json::from_slice(body).unwrap_or_else(|error| {
				panic!(
					"JSON endpoint response for {method} {path} ({status}): {error}: {}",
					String::from_utf8_lossy(&body[..body.len().min(512)])
				)
			}),
		)
	}
}

#[allow(dead_code)] // Explicit teardown Acts close resources before lifecycle assertions.
pub async fn cleanup(f: Federation, url: &str, database: &str) {
	f.store.control_pool.close().await;
	f.store.pool.close().await;
	cleanup_database(url, database).await;
}

#[allow(dead_code)] // The persistence-only suite shares the same database lifecycle.
pub async fn cleanup_database(_url: &str, database: &str) {
	assert!(database.starts_with("execution_"));
	assert!(
		database
			.bytes()
			.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
	);
	// TestEnvironment owns the entire disposable postmaster. Retain isolated
	// databases until its container is dropped: DROP DATABASE broadcasts a
	// process barrier even to other databases and can block behind concurrent
	// PGroonga index initialization. Callers close their process-owned pools;
	// container teardown removes every fixture database together.
}

#[allow(dead_code)]
pub fn policy(deployment: &str) -> Value {
	let agent = qualified_agent(
		&tenant_roots::fixture_node(deployment, "acme"),
		"research",
		"1.0.0",
	);
	// Peer flows still name the executing Node by its Deployment id (#241).
	let peer_agent = aidash_domain::agent_subject(deployment, "research", "1.0.0");
	json!({"tenant":"acme","subjects":{"alice":{"kind":"user"},agent:{"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme")},peer_agent:{"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme")}},
        "policies":[{"id":"approved-work","effect":"allow","subjects":{"any":true},"actions":["*"],"resources":{"kinds":["*"]}},
            // A wildcard never grants calling a Tenant's tool without approval.
            {"id":"call-unapproved","effect":"allow","subjects":{"any":true},"actions":["tool.call_unapproved"],"resources":{"kinds":["tool"]}}]})
}

/// Prepare fixture definitions and an unassigned Root Task for manual admission.
#[allow(dead_code)]
pub async fn bootstrap(
	f: &Federation,
	app: &TestApplication,
	endpoint: &str,
) -> (Value, String, Uuid) {
	bootstrap_with_context(f, app, endpoint, false).await
}
#[allow(dead_code)]
pub async fn bootstrap_with_context(
	f: &Federation,
	app: &TestApplication,
	endpoint: &str,
	semantic: bool,
) -> (Value, String, Uuid) {
	bootstrap_with_resources(f, app, endpoint, semantic, false).await
}
#[allow(dead_code)]
pub async fn bootstrap_with_area(
	f: &Federation,
	app: &TestApplication,
	endpoint: &str,
) -> (Value, String, Uuid) {
	bootstrap_with_resources(f, app, endpoint, false, true).await
}
async fn bootstrap_with_resources(
	f: &Federation,
	app: &TestApplication,
	endpoint: &str,
	semantic: bool,
	files: bool,
) -> (Value, String, Uuid) {
	bootstrap_with_policy(
		f,
		app,
		endpoint,
		semantic,
		files,
		false,
		policy(f.config.deployment.as_str()),
	)
	.await
}
/// Like [`bootstrap`], under a policy that grants no direct permission to call a
/// Tenant's tool, so every such call waits for a Tool call approval.
#[allow(dead_code)]
pub async fn bootstrap_requiring_tool_call_approval(
	f: &Federation,
	app: &TestApplication,
	endpoint: &str,
) -> (Value, String, Uuid) {
	let mut policy = policy(f.config.deployment.as_str());
	require_tool_call_approval(&mut policy);
	bootstrap_with_policy(f, app, endpoint, false, false, false, policy).await
}
/// Like [`bootstrap_requiring_tool_call_approval`], and the Agent also binds
/// `http-read` as `plugin_1`: its version declares the one operation read-only,
/// and the endpoint's `/read` route serves it. `plugin_0` still asks.
#[allow(dead_code)]
pub async fn bootstrap_with_read_only_tool(
	f: &Federation,
	app: &TestApplication,
	endpoint: &str,
) -> (Value, String, Uuid) {
	let mut policy = policy(f.config.deployment.as_str());
	require_tool_call_approval(&mut policy);
	bootstrap_with_policy(f, app, endpoint, false, false, true, policy).await
}
/// Narrow `approved-work` so that no subject may call a Tenant's tool without a
/// Tool call approval: agents keep every action, and users keep what members
/// have, including approving the tool calls of their own Runs (ADR 0075).
#[allow(dead_code)]
pub fn require_tool_call_approval(policy: &mut Value) {
	let resources = policy["policies"][0]["resources"].clone();
	policy["policies"][0]["subjects"] = json!({"kinds":["agent"]});
	let policies = policy["policies"].as_array_mut().unwrap();
	policies.retain(|policy| policy["id"] != "call-unapproved");
	policies.push(json!({"id":"member-work","effect":"allow","subjects":{"kinds":["user"]},"actions":aidash_domain::identity::tenancy::MEMBER_ACTIONS,"resources":resources}));
	policies.push(json!({"id":"member-tool-call-approval","effect":"allow","subjects":{"kinds":["user"]},"actions":["capability.approve"],"resources":{"kinds":["tool", "sampling"]}}));
}
/// The Tool call approval the Run waits for, with the call it asks about.
#[allow(dead_code)]
pub fn awaited_tool_call(
	run: &aidash_server::domain::Run,
) -> Option<(Uuid, aidash_domain::provider::ToolCall)> {
	use aidash_domain::{RunState, WaitingState, run_state::ApprovalRef};
	let RunState::Waiting(waiting) = &run.state else {
		return None;
	};
	let WaitingState::Approval {
		approval: ApprovalRef::Capability { approval_id },
		resume,
	} = waiting.as_ref()
	else {
		return None;
	};
	Some((
		*approval_id,
		resume.response.tool_calls[resume.cursor].clone(),
	))
}
/// Decide the pending Tool call approval `approval` as the approver `token`
/// names, through the same list and decision API the dashboard uses.
/// `choice` is `allow_once`, `allow_run` or `deny`; an `allow_run` lasts ten minutes.
#[allow(dead_code)]
pub async fn decide_tool_call(
	app: &TestApplication,
	token: &str,
	approval: Uuid,
	choice: &str,
) -> (u16, Value) {
	let (status, inbox) = request(
		app,
		token,
		"GET",
		"/api/capabilities/approvals?state=pending&role=approver",
		Value::Null,
	)
	.await;
	assert_eq!(status, 200, "{inbox}");
	let card = inbox["items"]
		.as_array()
		.unwrap()
		.iter()
		.find(|item| item["id"] == json!(approval))
		.unwrap_or_else(|| panic!("approval {approval} is not pending for this approver: {inbox}"));
	assert_eq!(card["kind"], "tool_call", "{card}");
	let mut decision = json!({"idempotency_key":Uuid::new_v4(),"expected_revision":card["revision"],"choice":choice});
	if choice == "allow_run" {
		decision["targets"] = card["targets"].clone();
		decision["expires_at"] = json!(chrono::Utc::now() + chrono::Duration::minutes(10));
	}
	request(
		app,
		token,
		"POST",
		&format!("/api/capabilities/approvals/{approval}/decide"),
		decision,
	)
	.await
}

const DEFAULT_CONTEXT_WINDOW: usize = 128_000;

/// Put every tool of an Agent in the Exposure set of its Runs. A model loads a
/// deferred tool in an earlier request, and a scripted tool call has none.
pub fn expose_every_tool(deployment: &str, config: &mut Value) {
	expose_tools(
		deployment,
		config,
		aidash_domain::registry::bindings::DEFAULT_TOOLS,
	);
}

/// [`expose_every_tool`] without the default tools another Node never runs. An
/// Agent that names one of those itself cannot be delegated to another Node.
fn expose_remote_tools(deployment: &str, config: &mut Value) {
	use aidash_domain::tool::{ToolReach, builtin_contract};
	let remote: Vec<_> = aidash_domain::registry::bindings::DEFAULT_TOOLS
		.iter()
		.copied()
		.filter(|name| {
			builtin_contract(name).is_some_and(|contract| contract.reach != ToolReach::Never)
		})
		.collect();
	expose_tools(deployment, config, &remote);
}

fn expose_tools(deployment: &str, config: &mut Value, names: &[&str]) {
	use aidash_domain::registry::bindings::{Binding, QualifiedRef};
	let removed = config["remove_default"].as_array().cloned();
	let removed = removed.unwrap_or_default();
	let bindings = config["bindings"]
		.as_array_mut()
		.expect("a test Agent lists its Bindings");
	for name in names {
		let target = QualifiedRef::builtin(deployment, name);
		if !removed.contains(&json!(name))
			&& !bindings
				.iter()
				.any(|binding| binding["target"]["id"] == target.id)
		{
			bindings.push(json!(Binding::tool(target)));
		}
	}
	for binding in bindings {
		if binding["kind"] == "tool" {
			binding["exposure"] = json!("eager");
		}
	}
}

async fn bootstrap_environment(
	f: &Federation,
	app: &TestApplication,
	(endpoint, context_window): (&str, usize),
	semantic: bool,
	files: bool,
	read_only_tool: bool,
	policy: Value,
) -> (Value, String) {
	let deployment_administrator = &administrator_token(&f.store.pool).await;
	tenant_root(f, "acme").await;
	// A fixture that already wrote the Tenant's policy, such as a federated
	// pair, is replaced at the revision it holds.
	let revision: i64 =
		sqlx::query_scalar("SELECT revision FROM authorization_bundles WHERE tenant = 'acme'")
			.fetch_optional(f.store.pool.fixture_driver())
			.await
			.unwrap()
			.unwrap_or(0);
	// The conducted path runs the built-in Conductor, whose subject the policy
	// must install before its delegation can be admitted.
	let mut bundle: aidash_domain::policy::PolicyBundle =
		serde_json::from_value(policy.clone()).unwrap();
	aidash_application::registry::system::install_subjects(
		&mut bundle,
		&tenant_roots::fixture_node(f.config.deployment.as_str(), "acme"),
	);
	let policy = serde_json::to_value(bundle).unwrap();
	let (status, snapshot) = request(
		app,
		deployment_administrator,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":revision,"bundle":policy}),
	)
	.await;
	assert_eq!(status, 200, "initial policy: {snapshot}");
	let mut agent_bindings = vec![
		json!({"kind":"tool","target":{"registry_deployment":f.config.deployment,"id":"http","version":"1.0.0"},"alias":"plugin_0","narrow":{}}),
	];
	if read_only_tool {
		agent_bindings.push(json!({"kind":"tool","target":{"registry_deployment":f.config.deployment,"id":"http-read","version":"1.0.0"},"alias":"plugin_1","narrow":{}}));
	}
	if semantic {
		agent_bindings.push(json!({"kind":"source","target":{"registry_deployment":f.config.deployment,"id":"fixture-thread-retrieval","version":"1.0.0"},"narrow":{}}));
	}
	let mut agent = json!({"model":{"id":"model","version":"1.0.0"},"instructions":"Test approved work","bindings":agent_bindings,"remove_default":if files {json!([])} else {json!(["file_search","file_read"])} });
	expose_remote_tools(f.config.deployment.as_str(), &mut agent);
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let authorization = Authorization {
		pool: f.store.pool.clone(),
	};
	let approve = async |id: &str| {
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			authorization
				.set_catalog(
					outside,
					"acme",
					&tenant_roots::fixture_node_name("acme"),
					&EntityRef {
						id: id.into(),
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
	};
	// The model fixture is a Keyless endpoint on loopback (ADR 0036). An
	// unreachable fixture address stays permitted so it keeps failing to connect.
	f.store.keyless.permit_origin_of(endpoint).unwrap();
	let mut definitions = vec![
		(
			"model",
			"model",
			json!({"provider":"openai_compatible","model_id":"fixture","endpoint":format!("{endpoint}/v1"),"context_window":context_window,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}),
		),
		(
			"tool",
			"http",
			json!({"registry_deployment":f.config.deployment,"provider":"integration.http@1","operation":"invoke","default_alias":"plugin_0","tier":"integration","transport":{"transport":"http","endpoint":format!("{endpoint}/effect"),"replay":"idempotent"}}),
		),
		("agent", "research", agent),
	];
	if read_only_tool {
		definitions.insert(
			2,
			(
				"tool",
				"http-read",
				json!({"registry_deployment":f.config.deployment,"provider":"integration.http@1","operation":"invoke","default_alias":"plugin_1","tier":"integration","transport":{"transport":"http","endpoint":format!("{endpoint}/read"),"replay":"read_only"}}),
			),
		);
	}
	if semantic {
		definitions.insert(
			1,
			(
				"source",
				"fixture-thread-retrieval",
				json!({"schema_version":1,"source":{"adapter":"workspace_retrieval"}}),
			),
		);
	}
	for (kind, id, config) in definitions {
		let entry = json!({"id":id,"version":"1.0.0","kind":kind,"name":{"en":id},"description":{"en":"fixture"},"capabilities":[],"languages":["en"],"schema":{"type":"object"},"config":config});
		test_root(async |outside| {
			f.registry
				.register(outside, &tenant, serde_json::from_value(entry).unwrap())
				.await
		})
		.await
		.unwrap();
		approve(id).await;
	}
	// The first Subject Credential of a Tenant comes from the host, never from
	// administrator authority over HTTP (#484, #301).
	let token = subject_credential(&f.store, "acme", "alice").await;
	(policy, token)
}
async fn bootstrap_with_policy(
	f: &Federation,
	app: &TestApplication,
	endpoint: &str,
	semantic: bool,
	files: bool,
	read_only_tool: bool,
	policy: Value,
) -> (Value, String, Uuid) {
	let (policy, token) = bootstrap_environment(
		f,
		app,
		(endpoint, DEFAULT_CONTEXT_WINDOW),
		semantic,
		files,
		read_only_tool,
		policy,
	)
	.await;
	let node = tenant_roots::fixture_node_name("acme");
	let (status, opened) = post(
		app,
		&token,
		"/api/threads",
		json!({"title":"Research","request":"Use approved tools","target_kind":"node",
			"target":{"id":node,"version":"1"}}),
	)
	.await;
	assert_eq!(status, 200, "{opened}");
	let task = serde_json::from_value(opened["task"]["id"].clone()).unwrap();
	(policy, token, task)
}

/// Open a Node Thread and assign its Root Task to the approved fixture Agent.
#[allow(dead_code)] // Shared with suites that do not start an Agent.
pub async fn start_agent_on_node(
	app: &TestApplication,
	token: &str,
	tenant: &str,
	title: &str,
	request: &str,
	goal: Option<&str>,
	agent: &str,
) -> Uuid {
	start_agent_version_on_node(app, token, tenant, title, request, goal, (agent, "1.0.0")).await
}

/// [`start_agent_on_node`] for the version of an Agent that a test registered.
#[allow(dead_code)]
pub async fn start_agent_version_on_node(
	app: &TestApplication,
	token: &str,
	tenant: &str,
	title: &str,
	request: &str,
	goal: Option<&str>,
	(agent, version): (&str, &str),
) -> Uuid {
	let node = aidash_domain::nodes::NodeName::derived(tenant);
	let (status, opened) = post(
		app,
		token,
		"/api/threads",
		json!({
			"title":title,"request":request,"goal":goal,"target_kind":"node",
			"target":{"id":node,"version":"1"}
		}),
	)
	.await;
	assert_eq!(status, 200, "{opened}");
	let task = &opened["task"];
	let task_id: Uuid = serde_json::from_value(task["id"].clone()).unwrap();
	let (status, claimed) = post(
		app,
		token,
		&format!("/api/tasks/{task_id}/claim"),
		json!({"revision":task["revision"],"agent":{"id":agent,"version":version}}),
	)
	.await;
	assert_eq!(status, 200, "{claimed}");
	task_id
}

/// Set up an unassigned Root Task with the requested Agent resources.
#[allow(dead_code)]
pub async fn bootstrap_unassigned(
	f: &Federation,
	app: &TestApplication,
	endpoint: &str,
	semantic: bool,
	files: bool,
) -> (Value, String, Uuid) {
	bootstrap_with_resources(f, app, endpoint, semantic, files).await
}

/// Insert a second Root Task in a stored Thread for tests of legacy data.
#[allow(dead_code)]
pub async fn seed_thread_root(
	store: &Store,
	tenant: &str,
	thread: Uuid,
	owner: &str,
	title: &str,
	description: &str,
) -> aidash_domain::Task {
	use aidash_application::tenancy::TenancyScope;
	store
		.create_task(
			&TenancyScope::tenant(tenant).unwrap(),
			thread,
			&aidash_domain::NewTask {
				task_model: None,
				title: title.into(),
				description: description.into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: None,
			},
			owner,
			None,
		)
		.await
		.unwrap()
}

/// The fixture policy and a subject token, without opening a Thread.
#[allow(dead_code)]
pub async fn bootstrap_subject(
	f: &Federation,
	app: &TestApplication,
	endpoint: &str,
) -> (Value, String) {
	bootstrap_subject_with_window(f, app, endpoint, DEFAULT_CONTEXT_WINDOW).await
}

#[allow(dead_code)]
pub async fn bootstrap_subject_with_window(
	f: &Federation,
	app: &TestApplication,
	endpoint: &str,
	context_window: usize,
) -> (Value, String) {
	bootstrap_environment(
		f,
		app,
		(endpoint, context_window),
		false,
		false,
		false,
		policy(f.config.deployment.as_str()),
	)
	.await
}

/// Start the retirement path for an Agent the caller already registered.
#[allow(dead_code)]
pub async fn start_conducted_handoff(
	f: &Federation,
	token: &str,
	agent: &EntityRef,
	task_model: Option<aidash_server::domain::TaskModel>,
	title: &str,
	request: &str,
	goal: &str,
) -> aidash_server::authorization::services::execution::testing::ConductedHandoff {
	let reference = fixture_topology(f, agent).await;
	let Actor::Subject(identity) = aidash_server::database::test_root(async |outside| {
		(Authorization {
			pool: f.store.pool.clone(),
		})
		.authenticate(outside, token)
		.await
	})
	.await
	.unwrap() else {
		panic!("the fixture token is not a subject");
	};
	aidash_server::authorization::services::execution::testing::start_conducted_handoff(
		f, &identity, title, request, goal, &reference, task_model, None,
	)
	.await
	.unwrap()
}

/// The fallible form of [`start_research_handoff`], for the tests that
/// assert a refused admission leaves no Thread behind.
#[allow(dead_code)]
pub async fn try_start_research_handoff(
	f: &Federation,
	token: &str,
	title: &str,
	request: &str,
	goal: &str,
) -> aidash_server::Result<
	aidash_server::authorization::services::execution::testing::ConductedHandoff,
> {
	let reference = fixture_topology(
		f,
		&EntityRef {
			id: "research".into(),
			version: "1.0.0".into(),
		},
	)
	.await;
	let Actor::Subject(identity) = aidash_server::database::test_root(async |outside| {
		(Authorization {
			pool: f.store.pool.clone(),
		})
		.authenticate(outside, token)
		.await
	})
	.await
	.unwrap() else {
		panic!("the fixture token is not a subject");
	};
	aidash_server::authorization::services::execution::testing::start_conducted_handoff(
		f,
		&identity,
		title,
		request,
		goal,
		&reference,
		Some(aidash_server::domain::TaskModel {
			model: EntityRef {
				id: "model".into(),
				version: "1.0.0".into(),
			},
			reasoning_effort: None,
		}),
		None,
	)
	.await
}

/// Start the retirement path for the fixture's `research@1.0.0` and
/// `model@1.0.0`, which `bootstrap` registered and approved.
#[allow(dead_code)]
pub async fn start_research_handoff(
	f: &Federation,
	token: &str,
	title: &str,
	request: &str,
	goal: &str,
) -> aidash_server::authorization::services::execution::testing::ConductedHandoff {
	try_start_research_handoff(f, token, title, request, goal)
		.await
		.unwrap()
}

/// The one-Agent Topology the retirement fixture starts from, registered and
/// approved on the fixture Node.
#[allow(dead_code)]
pub async fn fixture_topology(f: &Federation, agent: &EntityRef) -> EntityRef {
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	// A fresh id per call: a test may start twice, and each start approves its
	// own topology at catalog revision zero.
	let reference = EntityRef {
		id: format!("fixture-team-{}-{}", agent.id, Uuid::new_v4().simple()),
		version: "1.0.0".into(),
	};
	let document = json!({
		"participants":[{"id":"worker","agent":format!("{}@{}",agent.id,agent.version),
			"why":"The fixture's one-Agent team"}],
		"threads":[],
		"entry_points":["worker"],"exit_points":["worker"],"why_entry_exit":"The one Agent is the whole team"
	});
	let team: aidash_domain::topology::Topology = serde_json::from_value(document).unwrap();
	let playbook = aidash_domain::playbook::Playbook::from_topology(&team, "Fixture team");
	let entry = json!({"id":reference.id,"version":reference.version,"kind":"playbook",
		"name":{"en":reference.id},"description":{"en":"Fixture team"},"config":playbook});
	test_root(async |outside| {
		f.registry
			.register(outside, &tenant, serde_json::from_value(entry).unwrap())
			.await
	})
	.await
	.unwrap();
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		Authorization {
			pool: f.store.pool.clone(),
		}
		.set_catalog(
			outside,
			"acme",
			&tenant_roots::fixture_node_name("acme"),
			&reference,
			0,
			true,
			"deployment_administrator",
		)
		.await
	}))
	.await
	.unwrap();
	reference
}

/// Start the retirement path: a conducted Thread from the fixture's saved
/// one-Agent Topology, its Goal written, and the Agent handed the work.
#[allow(dead_code)]
pub async fn bootstrap_conducted(
	f: &Federation,
	app: &TestApplication,
	endpoint: &str,
	agent: Option<&EntityRef>,
	task_model: Option<aidash_server::domain::TaskModel>,
) -> (
	Value,
	String,
	aidash_server::authorization::services::execution::testing::ConductedHandoff,
) {
	let (policy, token) = bootstrap_environment(
		f,
		app,
		(endpoint, DEFAULT_CONTEXT_WINDOW),
		false,
		false,
		false,
		policy(f.config.deployment.as_str()),
	)
	.await;
	let agent = agent.cloned().unwrap_or(EntityRef {
		id: "research".into(),
		version: "1.0.0".into(),
	});
	let reference = fixture_topology(f, &agent).await;
	let Actor::Subject(identity) = aidash_server::database::test_root(async |outside| {
		(Authorization {
			pool: f.store.pool.clone(),
		})
		.authenticate(outside, &token)
		.await
	})
	.await
	.unwrap() else {
		panic!("the fixture token is not a subject");
	};
	let task_model = task_model.or(Some(aidash_server::domain::TaskModel {
		model: EntityRef {
			id: "model".into(),
			version: "1.0.0".into(),
		},
		reasoning_effort: None,
	}));
	let handoff =
		aidash_server::authorization::services::execution::testing::start_conducted_handoff(
			f,
			&identity,
			"Approved task",
			"Use approved tools",
			"Use approved tools",
			&reference,
			task_model,
			None,
		)
		.await
		.unwrap_or_else(|error| panic!("conducted handoff failed: {error:?}"));
	(policy, token, handoff)
}

pub use crate::process_authority;

/// Explicit native process settings for the fixture's isolated database.
#[allow(dead_code)]
pub fn native_process_environment(
	f: &Federation,
	database_url: &str,
	directory: &std::path::Path,
	mode: &str,
	worker_count: usize,
) -> Vec<(&'static str, String)> {
	let server = match mode {
		"server" => true,
		"worker" | "runworker" => false,
		other => panic!("unsupported fixture process {other}"),
	};
	let mut broker = reqwest::Url::parse(&f.config.nats_url).unwrap();
	let (database, mut env) = if server {
		(
			database_url.to_owned(),
			process_authority::environment(database_url, directory),
		)
	} else {
		let database = with_login(database_url, "aidash_worker");
		let identity = process_authority::certificate_directory(&database).unwrap();
		let broker_identity = broker
			.query_pairs()
			.find(|(key, _)| key == "workload_dir")
			.map(|(_, path)| {
				std::path::Path::new(path.as_ref())
					.parent()
					.unwrap()
					.join("worker")
			});
		if let Some(worker) = broker_identity {
			broker.set_query(None);
			broker
				.query_pairs_mut()
				.append_pair("workload_dir", &worker.to_string_lossy());
		}
		(
			database,
			vec![(
				"AIDASH_WORKLOAD_DIR",
				identity.to_string_lossy().into_owned(),
			)],
		)
	};
	let mut settings = settings_for(&database);
	settings.deployment.id = f.config.deployment.to_string();
	settings.deployment.endpoint = f.config.endpoint.clone();

	settings.deployment.nats_url = broker.to_string();
	settings.deployment.web_dir = f.config.web_dir.clone();
	settings.deployment.background_enabled = true;
	settings.deployment.worker_count = worker_count;
	settings.dashboard.oidc = f.config.oidc.clone();
	// A child process must reach the same Keyless fixtures (ADR 0036).
	settings.keyless_endpoints.permitted_private_origins = f.store.keyless.permitted_origins();
	settings.deployment.hosted_model_origins = f.store.keyless.hosted_origins();
	peering::configure_process(&mut settings, f);
	let destination = directory.join(format!("settings-{}", Uuid::new_v4()));
	std::fs::create_dir_all(&destination).unwrap();
	std::fs::write(destination.join("base.toml"), process_settings(&settings)).unwrap();
	let listen = reqwest::Url::parse(&f.config.endpoint)
		.unwrap()
		.socket_addrs(|| None)
		.unwrap();
	assert_eq!(listen.len(), 1, "fixture must advertise one local listener");
	env.extend([
		("DATABASE_URL", database),
		("NATS_URL", broker.to_string()),
		// Multi-process fixtures need bounded executors even on high-core hosts.
		("TOKIO_WORKER_THREADS", "2".into()),
		(
			"REINHARDT_SETTINGS_DIR",
			destination.to_string_lossy().into_owned(),
		),
		("REINHARDT_ENV", "container".into()),
		("AIDASH_LISTEN", listen[0].to_string()),
	]);
	env
}
#[allow(dead_code)]
pub fn native_process_args(_f: &Federation, mode: &str) -> Vec<String> {
	vec![mode.to_owned()]
}

/// Every migration of the installed build: Community's, then the build's own.
/// Cached once per process per migration-root set (ADR 0269).
pub async fn native_migrations() -> Vec<reinhardt::db::migrations::Migration> {
	let roots = active_migration_roots();
	crate::migrations::load_cached_migrations(&roots)
		.await
		.migrations
		.as_ref()
		.clone()
}

pub fn active_migration_roots() -> Vec<PathBuf> {
	let server = PathBuf::from(aidash_server::bootstrap::build::Build::COMMUNITY.manifest_dir);
	aidash_server::bootstrap::build::current().migration_roots(&server)
}

pub fn fixture_cache_salt() -> aidash_integrations::inference::CacheSaltKeys {
	aidash_integrations::inference::CacheSaltKeys::new(
		&[aidash_integrations::inference::CacheSaltKey {
			version: 1,
			secret: "fixture-cache-salt-secret".into(),
		}],
		1,
	)
	.unwrap()
}

/// A Store on the server role's URL, after migrating the same database as its owner.
#[allow(dead_code)]
pub async fn native_store(database_url: &str, node: &str) -> Store {
	let owner = sqlx::PgPool::connect(&postgres::with_login(database_url, postgres::OWNER))
		.await
		.unwrap();
	let connection = DatabaseConnection::new(Arc::new(PostgresBackend::new(owner.clone())));
	let migrations = native_migrations().await;
	postgres::apply_migrations(connection, &migrations).await;
	owner.close().await;
	let pool = aidash_server::database::runtime::connect(database_url, 12)
		.await
		.unwrap()
		.into_postgres()
		.unwrap();
	Store::from_pool(
		pool,
		aidash_domain::nodes::DeploymentId::parse(node).unwrap(),
	)
	.await
	.unwrap()
	.with_cache_salt(Some(fixture_cache_salt()))
}

use crate::native_request;
#[allow(unused_imports)]
pub use native_request::{captured_context, chat_media_parts};

use crate::state;
#[allow(unused_imports)] // Shared fixture exports vary by integration target.
pub use state::{context, pending, tool_call, tool_pending};

use environment::EnvironmentFuture;
use futures_util::{
	FutureExt,
	future::{BoxFuture, Shared},
};
use rstest::fixture;

pub type DatabaseFuture = Shared<BoxFuture<'static, Arc<ExecutionDatabase>>>;
pub type RuntimeFuture = Shared<BoxFuture<'static, RuntimeFixture>>;

pub struct ExecutionDatabase {
	storage: tempfile::TempDir,
	/// The server role's pool, which row-level security binds.
	pub pool: sqlx::PgPool,
	/// The server role's URL.
	pub url: String,
	/// The owner's URL, for migrations and fixture-only DDL.
	#[allow(dead_code)]
	pub owner_url: String,
	pub schema: String,
	environment: Arc<TestEnvironment>,
}

impl Drop for ExecutionDatabase {
	fn drop(&mut self) {
		if !self.environment.is_isolated() {
			postgres::schedule_database_drop(
				self.environment.database_url.clone(),
				self.schema.clone(),
			);
		}
	}
}

#[derive(Clone)]
#[allow(dead_code)] // Shared integration binaries independently use each runtime value.
pub struct RuntimeFixture {
	pub federation: Federation,
	pub url: String,
	pub schema: String,
	/// A native child process's port, retained through asynchronous fixture setup.
	pub process_listener: Option<Arc<std::sync::Mutex<Option<std::net::TcpListener>>>>,
	pub runner_fixture: Option<Arc<aidash_integrations::runner::fixture::Fixture>>,
	_database: Arc<ExecutionDatabase>,
}

impl RuntimeFixture {
	/// The disposable services that also bound this runtime's fixture stages.
	pub fn environment(&self) -> Arc<TestEnvironment> {
		self._database.environment.clone()
	}

	/// The owner's URL, for migration SQL a test applies itself.
	#[allow(dead_code)] // Only targets that replay a migration's data change use it.
	pub fn owner_url(&self) -> &str {
		&self._database.owner_url
	}

	/// Project values while this fixture retains its disposable infrastructure.
	#[allow(dead_code)] // Database-only and process-only targets do not unpack HTTP runtime state.
	pub fn parts(&self) -> (Federation, String, String) {
		(
			self.federation.clone(),
			self.url.clone(),
			self.schema.clone(),
		)
	}
}

#[fixture]
pub fn execution_database(
	test_environment: EnvironmentFuture,
	#[default("execution")] prefix: &str,
	#[default(12)] max_connections: u32,
) -> DatabaseFuture {
	let prefix = prefix.to_owned();
	async move {
		let environment = test_environment.await;

		let database = format!("{prefix}_{}", Uuid::new_v4().simple());
		let roots = active_migration_roots();
		let logins = if environment.is_isolated() {
			// Isolated durable environments retain full migration execution directly on
			// the dedicated container (ADR 0269).
			let logins = environment
				.bounded_setup(
					format!("create the fixture database {database}"),
					postgres::prepare_database(&environment.database_url, &database),
				)
				.await;
			environment
				.bounded_setup(format!("migrate the fixture database {database}"), async {
					let owner = PgPoolOptions::new()
						.max_connections(2)
						.connect(&logins.owner_url)
						.await
						.unwrap();
					let cached = crate::migrations::load_cached_migrations(&roots).await;
					postgres::apply_migrations(
						DatabaseConnection::new(Arc::new(PostgresBackend::new(owner.clone()))),
						&cached.migrations,
					)
					.await;
					owner.close().await;
				})
				.await;
			logins
		} else {
			// Ordinary tests clone an on-demand migrated template database with
			// `STRATEGY FILE_COPY` (ADR 0269).
			environment
				.bounded_setup(
					format!("clone template database for {database}"),
					crate::migrations::provision_cloned_database(
						&environment.database_url,
						&roots,
						&database,
					),
				)
				.await
		};
		let url = logins.server_url;
		// The server's own pool: it confirms that a cancelled step's transaction
		// has ended when the connection comes back, which the step waits for.
		let mut named = reqwest::Url::parse(&url).unwrap();
		named
			.query_pairs_mut()
			.append_pair("application_name", &database);
		let pool = environment
			.bounded_setup(
				format!("connect the server pool to {database}"),
				aidash_server::database::runtime::connect(named.as_str(), max_connections),
			)
			.await
			.unwrap()
			.into_postgres()
			.unwrap();
		Arc::new(ExecutionDatabase {
			storage: tempfile::tempdir().unwrap(),
			pool,
			url,
			owner_url: logins.owner_url,
			schema: database,
			environment,
		})
	}
	.boxed()
	.shared()
}

/// Install the PostgreSQL Secret Store only for suites that exercise webhooks.
#[allow(dead_code)]
pub async fn configure_webhook_store(f: &mut Federation) {
	f.store.duty_webhook_secrets = Some(Arc::new(
		test_root(async |outside| {
			aidash_server::apps::identity::repositories::secret_store::PostgresStore::new(
				outside,
				f.store.control_pool.clone(),
				secrecy::SecretString::from("1f".repeat(32)),
				Vec::new(),
			)
			.await
		})
		.await
		.unwrap(),
	));
}

#[fixture]
pub fn runtime(execution_database: DatabaseFuture, http_client: reqwest::Client) -> RuntimeFuture {
	runtime_with_scratch_policy(execution_database, http_client, Default::default())
}

pub fn runtime_with_scratch_policy(
	execution_database: DatabaseFuture,
	http_client: reqwest::Client,
	scratch_policy: aidash_server::config::ScratchOperatorPolicy,
) -> RuntimeFuture {
	async move {
		let database = execution_database.await;
		// Establish the fixture default once. The page-reading target opts in
		// after its first fixture starts, including when fixtures run concurrently.
		static RESEARCH_DEFAULT: std::sync::Once = std::sync::Once::new();
		RESEARCH_DEFAULT.call_once(|| {
			aidash_server::research::configure(
				&serde_json::from_value(json!({"page_reading": false})).unwrap(),
				&reinhardt::conf::settings::profile::Profile::Development,
			)
			.unwrap();
		});

		let mut store = database
			.environment
			.bounded_setup(
				format!("open the Store on {}", database.schema),
				Store::from_pool(
					database.pool.clone(),
					aidash_domain::nodes::DeploymentId::parse("aidash://execution-test").unwrap(),
				),
			)
			.await
			.unwrap()
			.with_cache_salt(Some(fixture_cache_salt()));
		// A digest lock protects one database. Independent databases using the
		// same Tenant and digest must not publish or reclaim each other's bytes.
		let mut profile = (*store.capabilities.0).clone();
		profile.storage = database.storage.path().to_owned();
		store.capabilities = aidash_server::capabilities::Runtime::new(profile).unwrap();
		// Fixtures permit their origins on the Store after startup.
		let registry = Registry::new(database.pool.clone(), &store.deployment)
			.unwrap()
			.with_keyless_origins(store.keyless.clone());
		let mut federation = Federation {
			sandbox: Default::default(),
			store,
			registry,
			config: Config {
				smtp: None,
				scratch_policy,
				egress_prices: Default::default(),
				credential_max_seconds: 90 * 24 * 60 * 60,
				deployment: aidash_domain::nodes::DeploymentId::parse("aidash://execution-test")
					.unwrap(),
				endpoint: "http://localhost:8080".into(),
				database_url: database.url.clone(),
				database_auth_mode: aidash_domain::workload::DatabaseAuthMode::Local,
				expected_database_role: None,
				nats_url: database.environment.nats_url.clone(),

				web_dir: "web/dist".into(),
				lease_seconds: 30,
				tenancy: aidash_domain::identity::tenancy::TenancyRules::of(
					aidash_domain::offering::Offering::SelfHosted,
				),
				demo_data: false,
				oidc: None,
				sign_in: None,
				marketplace: aidash_server::config::marketplace::MarketplaceSettings {
					endpoint: None,
					connections: Vec::new(),
					poll_seconds: 60,
				},
				common_auth: None,
				common_issuers: None,
				federation: true,
				deployment_key: None,
				tier_limits: std::sync::Arc::new(aidash_application::ports::nodes::NoTierLimits),
				preview: None,
				dashboard_origin: "http://localhost:3000".into(),
				transaction_seed_key: [7; 32],
				upload_expiry_seconds: 86_400,
			},
			client: http_client,
			notify: Arc::new(tokio::sync::Notify::new()),
		};
		// Every fixture Deployment holds its own Deployment Key (#241).
		peering::give_key(&mut federation);
		// Like a running server, whose Store reaches the Deployment's other Nodes.
		let federation = federation.bind_in_process();
		RuntimeFixture {
			federation,
			url: database.url.clone(),
			schema: database.schema.clone(),
			process_listener: None,
			runner_fixture: None,
			_database: database,
		}
	}
	.boxed()
	.shared()
}

/// Patch a test fixture's JSON document without changing its unrelated fields.
#[allow(dead_code)]
pub fn fixture_json_set(
	source: reinhardt::query::SimpleExpr,
	path: &[&str],
	value: Value,
) -> reinhardt::query::SimpleExpr {
	use reinhardt::query::{Expr, IntoIden, SimpleExpr};
	let placeholders = vec!["?"; path.len()].join(", ");
	let path = SimpleExpr::CustomWithExpr(
		format!("ARRAY[{placeholders}]"),
		path.iter()
			.map(|key| Expr::value((*key).to_owned()).into())
			.collect(),
	);
	SimpleExpr::FunctionCall(
		"jsonb_set".into_iden(),
		vec![source, path, Expr::value(value).into()],
	)
}

/// Seed a leased Run with a live question, then let the real worker pause
/// writer overlay it. Only the continuation is fixture data.
#[allow(dead_code)] // Shared by binaries that do not exercise Run control.
pub async fn pause_leased_question(
	federation: &Federation,
	run: &mut aidash_server::domain::Run,
	token: Uuid,
) {
	use aidash_domain::run_state::WaitingState;
	let home = aidash_server::federation::Home::new(federation.clone(), run.clone());
	let question = aidash_server::database::test_root(async |outside| {
		home.human_request(
			outside,
			"QUESTION",
			"Proceed?",
			&format!("{}:resume-question", run.id),
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(question.run_id, run.id);
	run.suspend(|resume| WaitingState::Human {
		request_id: question.id,
		answer_by: None,
		resume,
	})
	.unwrap();
	pause_leased_wait(&federation.store, run, token).await;
}

/// Seed a wait under the current lease, then overlay a real authority pause.
/// Ordinary activation cannot claim a Run already waiting for failure delivery.
#[allow(dead_code)]
pub async fn pause_leased_wait(
	store: &aidash_server::store::Store,
	run: &aidash_server::domain::Run,
	token: Uuid,
) {
	use aidash_application::{
		ports::ExecutionRecoveryStore, recovery::Pause, tenancy::TEST_FIXTURE,
	};
	use aidash_server::{
		apps::execution::repositories::RecoveryRepository,
		database::lock_order::{self, LockKey, LockMode, LockResource},
	};
	use reinhardt::query::{Alias, Expr};
	let pending = run.stored_pending().unwrap();
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let changed = lock_order::execute_update_for_mode(
		tx.as_mut(),
		LockResource::TaskExecutions,
		vec![LockKey::Uuid(run.id)],
		LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("phase"), run.phase().as_str())
				.value(Alias::new("pending"), pending)
				.value(
					Alias::new("causes"),
					serde_json::to_value(&run.causes).unwrap(),
				)
				.and_where(Expr::col("id").eq(Expr::value(run.id)))
				.and_where(Expr::col("lease_owner").eq(Expr::value(token)));
		},
	)
	.await
	.unwrap();
	assert_eq!(changed, 1);
	tx.commit().await.unwrap();
	RecoveryRepository {
		store: store.clone(),
	}
	.pause(run, token, "authority withdrawn", Pause::Authority, None)
	.await
	.unwrap();
}

#[allow(dead_code)]
pub async fn update_fixture_pending(
	tx: &mut aidash_server::database::native::Transaction,
	run: Uuid,
	pending: reinhardt::query::SimpleExpr,
) {
	use reinhardt::query::{Expr, ExprTrait as _, IntoIden, SimpleExpr};
	let worker = SimpleExpr::FunctionCall(
		"set_config".into_iden(),
		vec![
			Expr::value("aidash.input_ledger_worker").into(),
			Expr::value("true").into(),
			Expr::value(true).into(),
		],
	);
	let updated = aidash_server::database::lock_order::execute_update_for_mode(
		&mut **tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value_expr("pending", pending)
				.and_where(Expr::col("id").eq(Expr::value(run)))
				.and_where(worker.eq("true"));
		},
	)
	.await
	.unwrap();
	assert_eq!(updated, 1);
}
