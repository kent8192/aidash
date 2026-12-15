#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
#[path = "../../execution/tests/support/fixtures.rs"]
mod common;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::apps::execution::services::lifecycle::ProcessLifecycle;

use futures_util::FutureExt;
use reinhardt::db::backends::{DatabaseConnection, dialect::PostgresBackend};
use reinhardt::db::migrations::{DatabaseMigrationRecorder, FilesystemSource, MigrationSource};
use reinhardt::server::ShutdownCoordinator;
use reinhardt::test::fixtures::api_client_from_url;
use rstest::{fixture, rstest};
use serde_json::{Value, json};
use std::{collections::BTreeSet, path::PathBuf, sync::Arc, time::Duration};

#[rstest]
#[tokio::test]
async fn simultaneous_replica_startup_reuses_the_preapplied_native_schema(
	#[from(common::runtime)] runtime_fixture: common::RuntimeFuture,
	#[future(awt)]
	#[from(migration_recorder)]
	#[with(runtime_fixture.clone())]
	recorder: DatabaseMigrationRecorder,
	#[future(awt)] migrations: Vec<reinhardt::db::migrations::Migration>,
) {
	// Arrange: deployment runs `manage migrate` before starting application replicas.
	// Retain the disposable environment through all simultaneous startup Acts.
	let runtime_owner = runtime_fixture.await;
	let (f, url, schema) = runtime_owner.parts();
	// Act: simultaneous startup is the lifecycle operation under test.
	let (a, b, c) = tokio::join!(
		common::application(f.clone()),
		common::application(f.clone()),
		common::application(f.clone())
	);
	let token = common::tenant_token(&f.store, "acme").await;
	for app in [&a, &b, &c] {
		let (status, thread) = common::request(
			app,
			&token,
			"POST",
			"/api/threads",
			json!({"title":"Replica startup","request":"Replica startup","target_kind":"node","target":{"id":aidash_domain::nodes::NodeName::derived("acme"),"version":"1"}}),
		)
		.await;
		assert_eq!(status, 200, "{thread}");
	}
	// Assert: startup neither creates another history nor reapplies schema operations.
	let applied = recorder.get_applied_migrations().await.unwrap();
	let expected: BTreeSet<_> = migrations
		.iter()
		.map(|m| (m.app_label.as_str(), m.name.as_str()))
		.collect();
	let actual: BTreeSet<_> = applied
		.iter()
		.map(|m| (m.app.as_str(), m.name.as_str()))
		.collect();
	assert_eq!(actual, expected);
	assert_eq!(applied.len(), migrations.len());
	assert_eq!(f.store.threads(&TEST_FIXTURE).await.unwrap().len(), 3);
	common::cleanup(f, &url, &schema).await;
}

#[rstest]
#[tokio::test]
async fn probes_report_draining_without_restarting_for_dependency_failure(
	#[future(awt)] probe_fixture: ProbeFixture,
) {
	// Arrange
	let (f, url, schema) = probe_fixture.application.runtime.parts();
	let app = probe_fixture.application.application.clone();
	let ProbeFixture {
		stop,
		probe,
		client,
		..
	} = probe_fixture;
	let (_, subject, _) = common::bootstrap(&f, &app, "http://127.0.0.1:9").await;
	assert_eq!(
		common::request(&app, &subject, "GET", "/api/deployment", Value::Null)
			.await
			.0,
		403
	);
	assert_eq!(
		common::request(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"GET",
			"/api/deployment",
			Value::Null
		)
		.await
		.1["enabled"],
		false
	);
	assert_eq!(client.get("/ready").await.unwrap().status_code(), 200);
	// Act
	f.store.control_pool.close().await;
	let unavailable = client.get("/ready").await.unwrap();
	stop.shutdown();
	let draining = client.get("/ready").await.unwrap();
	let live = client.get("/live").await.unwrap();
	// Assert
	assert_eq!(unavailable.status_code(), 503);
	assert_eq!(draining.status_code(), 503);
	assert_eq!(live.status_code(), 200);
	assert_eq!(client.get("/api/state").await.unwrap().status_code(), 404);
	drop(probe);
	common::cleanup(f, &url, &schema).await;
}

#[fixture]
async fn migration_recorder(
	#[future(awt)]
	#[from(common::runtime)]
	runtime_fixture: common::RuntimeFixture,
) -> DatabaseMigrationRecorder {
	DatabaseMigrationRecorder::new(DatabaseConnection::new(Arc::new(PostgresBackend::new(
		runtime_fixture.federation.store.pool.driver().clone(),
	))))
}
#[fixture]
async fn migrations() -> Vec<reinhardt::db::migrations::Migration> {
	FilesystemSource::new(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"))
		.all_migrations()
		.await
		.unwrap()
}
#[fixture]
fn shutdown() -> ShutdownCoordinator {
	ShutdownCoordinator::new(Duration::from_secs(3))
}

type ProbeContextFuture = futures_util::future::Shared<
	futures_util::future::BoxFuture<'static, (common::ApplicationFixture, ShutdownCoordinator)>,
>;
type ProbeServerFuture = futures_util::future::Shared<
	futures_util::future::BoxFuture<
		'static,
		Arc<reinhardt::test::fixtures::server::TestServerGuard>,
	>,
>;
type ProbeClientFuture = futures_util::future::Shared<
	futures_util::future::BoxFuture<'static, Arc<reinhardt::test::APIClient>>,
>;
#[fixture]
fn probe_context(
	#[from(common::native_application)] application: common::ApplicationFuture,
	shutdown: ShutdownCoordinator,
) -> ProbeContextFuture {
	async move {
		let application = application.await;
		let directory = common::process_authority::certificate_directory(&application.runtime.url)
			.expect("the probe uses its server Workload certificate");
		ProcessLifecycle::register_with_workload(
			&application.application.context,
			shutdown.clone(),
			directory,
		);
		(application, shutdown)
	}
	.boxed()
	.shared()
}
#[fixture]
fn probe_server(probe_context: ProbeContextFuture) -> ProbeServerFuture {
	async move {
		let (application, _) = probe_context.await;
		// Share the native guard across dependent asynchronous fixtures.
		// Serve production probe routes directly to preserve their method dispatch.
		Arc::new(
			reinhardt::test::fixtures::server::test_server_guard(
				aidash_server::apps::execution::urls::probe_url_patterns()
					.with_di_context(application.application.context.clone()),
			)
			.await,
		)
	}
	.boxed()
	.shared()
}
#[fixture]
fn probe_client(probe_server: ProbeServerFuture) -> ProbeClientFuture {
	async move {
		let server = probe_server.await;
		// Resolve the owned guard before constructing its URL client.
		Arc::new(api_client_from_url(&server.url))
	}
	.boxed()
	.shared()
}
struct ProbeFixture {
	application: common::ApplicationFixture,
	stop: ShutdownCoordinator,
	probe: Arc<reinhardt::test::fixtures::server::TestServerGuard>,
	client: Arc<reinhardt::test::APIClient>,
}
#[fixture]
async fn probe_fixture(
	probe_context: ProbeContextFuture,
	#[from(probe_server)]
	#[with(probe_context.clone())]
	server: ProbeServerFuture,
	#[from(probe_client)]
	#[with(server.clone())]
	client: ProbeClientFuture,
) -> ProbeFixture {
	let (application, stop) = probe_context.await;
	ProbeFixture {
		application,
		stop,
		probe: server.await,
		client: client.await,
	}
}

async fn manage(root: &std::path::Path, args: &[&str]) -> std::process::Output {
	// These commands must remain usable while the Deployment cannot load settings.
	let mut command = tokio::process::Command::new(env!("CARGO_BIN_EXE_manage"));
	command
		.args(args)
		.env_clear()
		.env("TOKIO_WORKER_THREADS", "2")
		.env("REINHARDT_SETTINGS_DIR", root)
		.current_dir(root)
		.kill_on_drop(true);
	if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
		command.env("LLVM_PROFILE_FILE", profile);
	}
	tokio::time::timeout(Duration::from_secs(90), command.output())
		.await
		.expect("the offline command must finish")
		.unwrap()
}

#[rstest]
#[tokio::test]
async fn e2e_knowledge_migration_seed_default_check_leaves_missing_rollback_for_explicit_repair(
	#[from(reinhardt::test::fixtures::temp_dir)] directory: tempfile::TempDir,
) {
	let root = directory.path();
	std::fs::write(root.join("base.toml"), "invalid settings!").unwrap();
	for app in
		std::fs::read_dir(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations")).unwrap()
	{
		let app = app.unwrap();
		if app.file_type().unwrap().is_dir() {
			for direction in ["forward", "backward"] {
				std::fs::create_dir_all(root.join(app.file_name()).join("sql").join(direction))
					.unwrap();
			}
		}
	}
	let root_arg = root.to_str().unwrap();
	let write = ["migrationseeds", "--write", "--migration-dir", root_arg];
	let check = ["migrationseeds", "--check", "--migration-dir", root_arg];
	let generated = manage(root, &write).await;
	assert!(
		generated.status.success(),
		"{}",
		String::from_utf8_lossy(&generated.stderr)
	);
	assert!(manage(root, &check).await.status.success());

	let asset = "knowledge/sql/backward/0061_keyless_openai_compatible.sql";
	let path = root.join(asset);
	let committed = std::fs::read(
		PathBuf::from(env!("CARGO_MANIFEST_DIR"))
			.join("migrations")
			.join(asset),
	)
	.unwrap();
	std::fs::remove_file(&path).unwrap();
	let rejected = manage(root, &["migrationseeds", "--migration-dir", root_arg]).await;
	assert!(!rejected.status.success());
	assert!(
		!path.exists(),
		"the default check must leave missing assets missing"
	);
	assert!(manage(root, &write).await.status.success());
	assert_eq!(std::fs::read(path).unwrap(), committed);
	assert!(manage(root, &check).await.status.success());
}

#[rstest]
#[tokio::test]
async fn e2e_knowledge_evaluation_queries_read_run_counters_inside_tenant_scope(
	#[future(awt)]
	#[from(common::native_application)]
	application: common::ApplicationFixture,
	#[from(reinhardt::test::fixtures::temp_dir)] directory: tempfile::TempDir,
) {
	let (f, url, schema) = application.runtime.parts();
	let app = application.application;
	let (_, _, task) = common::bootstrap(&f, &app, "http://127.0.0.1:9").await;
	let task = f.store.task(&TEST_FIXTURE, task).await.unwrap();
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let agent = f.registry.get(&tenant, "research", "1.0.0").await.unwrap();
	let run = common::admitted_run(&f, "acme", &task, &agent).await;
	common::tenant_root(&f, "other").await;
	std::fs::write(directory.path().join("base.toml"), "invalid settings!").unwrap();

	let exported = manage(directory.path(), &["diagnostics", "evaluation"]).await;
	assert!(
		exported.status.success(),
		"{}",
		String::from_utf8_lossy(&exported.stderr)
	);
	let document: Value = serde_json::from_slice(&exported.stdout).unwrap();
	for tenant in ["acme", "other"] {
		let scope = aidash_application::tenancy::TenancyScope::tenant(tenant).unwrap();
		let mut tx = f.store.pool.begin(&scope).await.unwrap();
		aidash_server::database::native::query("SET TRANSACTION READ ONLY")
			.execute(&mut *tx)
			.await
			.unwrap();
		for name in [
			"inference_usage",
			"decision_attempts",
			"memory_model_attempts",
			"generation_embedding_usage",
			"context_compaction_attempts",
			"run_recovery",
		] {
			let mut rows: Vec<Value> =
				aidash_server::database::native::query_scalar(document[name].as_str().unwrap())
					.scalar_all(&mut *tx)
					.await
					.unwrap_or_else(|error| panic!("{name}: {error}"));
			if tenant == "acme" && name == "run_recovery" {
				assert_eq!(rows.len(), 1);
				let mut row = rows.remove(0);
				let updated_at: chrono::DateTime<chrono::Utc> = serde_json::from_value(
					row.as_object_mut().unwrap().remove("updated_at").unwrap(),
				)
				.unwrap();
				assert_eq!(updated_at, run.updated_at);
				assert_eq!(
					row,
					json!({
						"run_id":run.id, "task_id":task.id, "phase":run.phase().as_str(),
						"control":run.control.as_str(), "step":run.step, "semantic_retry_cycle":0,
						"compactions":0, "overflow_attempts":0, "overflow_request_tokens":null,
						"window_permille":1000, "estimator_demoted":false, "context_reason":null,
					})
				);
			} else {
				assert!(rows.is_empty(), "{tenant} {name}: {rows:?}");
			}
		}
		tx.rollback().await.unwrap();
	}
	common::cleanup(f, &url, &schema).await;
}

/// Each invalid `[deployment]` value stops startup with its reason and without
/// echoing the administrator token.
#[rstest]
#[case::nats_scheme(
	"nats_url",
	r#""https://127.0.0.1:9""#,
	"deployment.nats_url: NATS requires a verified TLS address without credentials"
)]
#[case::nats_unparsable(
	"nats_url",
	r#""not a url""#,
	"deployment.nats_url: NATS requires a verified TLS address without credentials"
)]
#[case::key_both(
	"key",
	r#"{ file = "key.pem", kms = "projects/p/locations/l/keyRings/r/cryptoKeys/k/cryptoKeyVersions/1" }"#,
	"deployment.key names both file and kms; name one"
)]
#[case::key_blank(
	"key",
	r#"{ file = " " }"#,
	"deployment.key.file and deployment.key.kms must not be blank"
)]
#[case::key_empty("key", "{}", "deployment.key must name a file or a kms key version")]
#[case::scratch_all_hosts_mixed(
	"scratch_tenant_hosts",
	r#"{ acme = ["*", "example.com"] }"#,
	"scratch all-hosts Tenant policy must contain only *"
)]
#[case::scratch_ceiling(
	"scratch_cpu_millis",
	"1000",
	"scratch ceilings must accommodate resource defaults and daily ceilings must be positive"
)]
#[tokio::test]
async fn e2e_knowledge_management_startup_rejects_invalid_deployment_settings(
	#[case] key: &str,
	#[case] value: &str,
	#[case] reason: &str,
	#[from(reinhardt::test::fixtures::temp_dir)] directory: tempfile::TempDir,
) {
	let root = directory.path();
	let mut settings: toml::Table = toml::from_str(include_str!(concat!(
		env!("CARGO_MANIFEST_DIR"),
		"/settings/base.example.toml"
	)))
	.unwrap();
	// The example leaves `core.secret_key` commented out, and startup refuses a
	// missing key before it reads `[deployment]`.
	settings
		.get_mut("core")
		.unwrap()
		.as_table_mut()
		.unwrap()
		.insert(
			"secret_key".into(),
			toml::Value::String("deployment-validation-fixture-only".into()),
		);
	let deployment = settings
		.get_mut("deployment")
		.unwrap()
		.as_table_mut()
		.unwrap();
	let token = "deployment-validation-fixture-only";
	let value: toml::Table = toml::from_str(&format!("value = {value}")).unwrap();
	deployment.insert(key.into(), value["value"].clone());
	std::fs::write(root.join("base.toml"), toml::to_string(&settings).unwrap()).unwrap();

	let output = manage(
		root,
		&[
			"memory-recovery",
			"status",
			"--directory",
			root.to_str().unwrap(),
		],
	)
	.await;
	assert!(!output.status.success());
	let diagnostic = String::from_utf8_lossy(&output.stderr);
	assert!(diagnostic.contains(reason), "{diagnostic}");
	assert!(!diagnostic.contains(token), "{diagnostic}");
	assert!(output.stdout.is_empty());
}

/// The acceptance, remote-memory and calibration documents are the queries the
/// deployment acceptance harness runs through `psql`. Each stays valid against
/// the migrated schema and selects the rows its fixture names.
#[rstest]
#[tokio::test]
async fn e2e_knowledge_acceptance_diagnostics_select_their_fixture_rows_from_the_migrated_schema(
	#[future(awt)]
	#[from(common::native_application)]
	application: common::ApplicationFixture,
	#[from(reinhardt::test::fixtures::temp_dir)] directory: tempfile::TempDir,
) {
	let (f, url, schema) = application.runtime.parts();
	let app = application.application;
	let (_, _, task) = common::bootstrap(&f, &app, "http://127.0.0.1:9").await;
	let task = f.store.task(&TEST_FIXTURE, task).await.unwrap();
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let agent = f.registry.get(&tenant, "research", "1.0.0").await.unwrap();
	let run = common::admitted_run(&f, "acme", &task, &agent).await;
	std::fs::write(directory.path().join("base.toml"), "invalid settings!").unwrap();

	let mut documents = serde_json::Map::new();
	for profile in ["acceptance", "remote-memory", "calibration"] {
		let exported = manage(directory.path(), &["diagnostics", profile]).await;
		assert!(
			exported.status.success(),
			"{profile}: {}",
			String::from_utf8_lossy(&exported.stderr)
		);
		documents.insert(
			profile.into(),
			serde_json::from_slice(&exported.stdout).unwrap(),
		);
	}
	// The harness binds these psql variables; a fixture binds the same names.
	let bind = |query: &str| {
		query
			.replace(":'transaction'", &format!("'{}'", uuid::Uuid::nil()))
			.replace(":'thread'", &format!("'{}'", task.thread_id))
			.replace(":'task'", &format!("'{}'", task.id))
			.replace(":'run'", &format!("'{}'", run.id))
	};
	let pool = f.store.pool.fixture_driver();
	let rows = async |profile: &str, name: &str| -> Vec<Value> {
		let query = bind(documents[profile][name].as_str().unwrap());
		sqlx::query_scalar::<_, Value>(&query)
			.fetch_all(pool)
			.await
			.unwrap_or_else(|error| panic!("{profile} {name}: {error}"))
	};
	let count = async |profile: &str, name: &str| -> i64 {
		sqlx::query_scalar(documents[profile][name].as_str().unwrap())
			.fetch_one(pool)
			.await
			.unwrap_or_else(|error| panic!("{profile} {name}: {error}"))
	};

	let threads = rows("acceptance", "tx_thread").await;
	assert_eq!(threads.len(), 1, "{threads:?}");
	assert_eq!(threads[0]["id"], json!(task.thread_id));
	for name in ["tx_peer", "tx_coordinator", "tx_participant"] {
		let found = rows("acceptance", name).await;
		assert!(found.is_empty(), "{name}: {found:?}");
	}
	for name in ["remote_admissions", "remote_bindings"] {
		assert_eq!(count("acceptance", name).await, 0, "{name}");
	}

	let runs = rows("remote-memory", "runs").await;
	assert_eq!(runs.len(), 1, "{runs:?}");
	assert_eq!(runs[0]["id"], json!(run.id));
	assert_eq!(runs[0]["task_id"], json!(task.id));
	assert_eq!(runs[0]["thread_id"], json!(task.thread_id));
	for name in [
		"origins",
		"receipts",
		"operations",
		"attempts",
		"usage",
		"dispatches",
		"requests",
	] {
		let found = rows("remote-memory", name).await;
		assert!(found.is_empty(), "a local Run has no {name}: {found:?}");
	}
	sqlx::query("INSERT INTO estimate_calibration_samples (id, upstream_model, projection_version, byte_basis, prompt_tokens, completed_at) VALUES ($1, 'knowledge-fixture', 1, 100, 20, now()), ($2, 'knowledge-fixture', 1, 100, 40, now())")
		.bind(uuid::Uuid::new_v4()).bind(uuid::Uuid::new_v4())
		.execute(pool).await.unwrap();
	let pools = rows("calibration", "calibration_pools").await;
	assert_eq!(pools.len(), 1, "{pools:?}");
	let mut aggregate = pools.into_iter().next().unwrap();
	assert!(
		aggregate
			.as_object_mut()
			.unwrap()
			.remove("latest")
			.unwrap()
			.is_string()
	);
	assert_eq!(
		aggregate,
		json!({"upstream_model":"knowledge-fixture", "projection_version":1,
		"samples":2, "ratio_ppm":400000, "calibrated":false})
	);
	common::cleanup(f, &url, &schema).await;
}
