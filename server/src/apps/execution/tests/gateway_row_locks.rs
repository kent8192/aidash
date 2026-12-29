//! PostgreSQL's lock manager and privilege checks with the two gateway logins.
use super::{
	MigrationFixture, deployment_command, fresh_database, moved_channel, postgres, settings,
};
use aidash_server::database::fixture::PoolFixture as _;
use futures_util::FutureExt as _;
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use rstest::rstest;
use serde_json::{Value, json};
use sqlx::{Executor, PgPool};
use std::{
	sync::{Arc, Mutex},
	time::Duration,
};
use uuid::Uuid;

// Each case describes one existing row, the production function that finds it,
// and the roles whose request paths use it. All UUID columns below use the same
// value to keep the foreign-key lookups readable.
const ID: &str = "'00000000-0000-0000-0000-000000000001'";
const CASES: &[(&str, &str, &str)] = &[
	(
		"authorization_credentials",
		"credential(ID, 'alice', false)",
		"id, subject, expires_at",
	),
	(
		"authorization_credentials",
		"credential(ID, 'alice', true)",
		"id, subject, expires_at",
	),
	("authorization_bundles", "policy()", ""),
	("dashboard_mappings", "mapping(ID)", "id, credential_id"),
	(
		"dashboard_mappings",
		"credential_mapping(ID)",
		"id, credential_id",
	),
	(
		"node_registrations",
		"registration('local', 'remote')",
		"node, source_node",
	),
	(
		"authorization_peer_mappings",
		"peer_mapping('local', 'remote', 'alice')",
		"node, source_node, source_subject, enabled",
	),
	(
		"authorization_remote_admissions",
		"remote_admission(ID, 'remote', ID)",
		"id, source_node, task_id",
	),
	(
		"authorization_catalog",
		"catalog_approval('local', 'item', '1')",
		"node, entry_id, entry_version, enabled",
	),
	("registry", "definition('item', '1')", "id, version, kind"),
	(
		"registry",
		r#"definitions('[["item","1"],["item","1"],["item","2"]]'::jsonb)"#,
		"id, version, kind",
	),
	("memory_banks", "bank(ID)", "id"),
	("memory_participants", "participant(ID)", "id"),
	("memory_run_bindings", "run_binding(ID)", "run_id"),
	("memory_journal_proofs", "journal_proof(ID)", "id"),
	("authorization_remote_grants", "remote_grant(ID)", "id"),
	("messages", "message(ID, ID)", "id, thread_id"),
	("human_requests", "human_response(ID, ID)", "id, thread_id"),
	("oauth_connections", "oauth_connection(ID)", "id, state"),
	(
		"invocations",
		"external_invocation('call')",
		"idempotency_key, status, connection_id, run_id",
	),
	("threads", "source_thread(ID)", "id, node, created_by"),
	(
		"drive_versions",
		"drive_version(ID, 1)",
		"drive_id, version",
	),
	(
		"drive_entries",
		"drive_entry(ID, 1, ID, 'digest')",
		"id, drive_id, added_in_version, digest",
	),
	(
		"authorization_threads",
		"thread_owner(ID, 'alice')",
		"thread_id",
	),
	("authorization_threads", "requester(ID)", "thread_id"),
	(
		"run_context_events",
		"journal_range(ID, 1, 1)",
		"run_id, seq, event, digest",
	),
	(
		"invocations",
		"invocation_statuses(ID, 2)",
		"idempotency_key, status, connection_id, run_id",
	),
];

/// Materialize the projected relations without unrelated required columns and
/// triggers. Each column still takes its type from the actual migrated table.
async fn fixture_table(owner: &PgPool, table: &str, keys: &str) {
	let columns = keys.split(", ").filter(|k| !k.is_empty());
	let mut names = vec![if table == "tenants" { "name" } else { "tenant" }];
	let mut values = vec!["'local'"];
	for column in columns {
		names.push(column);
		values.push(match (table, column) {
			("registry", "id") => "'item'",
			("registry", "version") | ("authorization_catalog", "entry_version") => "'1'",
			("authorization_catalog", "entry_id") => "'item'",
			("registry", "kind") => "'tool'",
			("nodes", "name") | (_, "node") => "'local'",
			(_, "subject" | "source_subject" | "created_by") => "'alice'",
			(_, "source_node") => "'remote'",
			(_, "expires_at") => "now() + interval '1 day'",
			(_, "enabled") => "true",
			(_, "state") => "'active'",
			(_, "status") => "'COMPLETED'",
			(_, "idempotency_key") => "'call'",
			(_, "version" | "added_in_version" | "seq" | "revision") => "1",
			(_, "event" | "source_references") => "'{}'",
			(_, "digest") => "'digest'",
			(
				_,
				"id" | "run_id" | "bank_id" | "credential_id" | "thread_id" | "drive_id"
				| "task_id" | "connection_id" | "unit_id",
			) => ID,
			_ => panic!("missing fixture value for {table}.{column}"),
		});
	}
	let sql = format!(
		"CREATE TABLE lock_fixture.{table} AS TABLE public.{table} WITH NO DATA;
         ALTER TABLE lock_fixture.{table} ADD COLUMN lock_test_key integer DEFAULT 1 PRIMARY KEY;
         INSERT INTO lock_fixture.{table} ({}) VALUES ({})",
		names.join(", "),
		values.join(", ")
	);
	owner.execute(sql.as_str()).await.unwrap();
}

async fn refused(pool: &PgPool, scope: &str, sql: &str, expected: &str) {
	let mut tx = pool.begin().await.unwrap();
	if !scope.is_empty() {
		// The callers pass fixed scope names; SET LOCAL keeps the opener-only scan satisfied.
		sqlx::query(&format!("SET LOCAL aidash.scope = '{scope}'"))
			.execute(&mut *tx)
			.await
			.unwrap();
	}
	let err = sqlx::query(sql).execute(&mut *tx).await.unwrap_err();
	assert_eq!(
		err.as_database_error().and_then(|e| e.code()).as_deref(),
		Some(expected),
		"{sql}: {err}"
	);
	tx.rollback().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn gateway_row_locks_enforce_tenant_and_serialize_with_a_writer(
	#[future] fresh_database: MigrationFixture,
) {
	let f = fresh_database.await;
	let db = postgres::prepare_database(&f.url, "gateway_locks").await;
	let output = deployment_command(&db.owner_url, f.directory.path())
		.arg("migrate")
		.output()
		.await
		.unwrap();
	assert!(
		output.status.success(),
		"{}",
		String::from_utf8_lossy(&output.stderr)
	);
	// Hold the requested login constant while presenting another Cell's chain,
	// then hold the legitimate chain constant while requesting a different role.
	for (identity, login) in [
		("worker-cell-b", "aidash_worker"),
		("aidash_worker", "aidash_server"),
	] {
		let mut url = reqwest::Url::parse(&postgres::with_login(&db.server_url, identity)).unwrap();
		url.set_username(login).unwrap();
		let err = PgPool::connect(url.as_str()).await.unwrap_err();
		assert_eq!(
			err.as_database_error().and_then(|e| e.code()).as_deref(),
			Some("28000"),
			"{identity} as {login}: {err}"
		);
	}
	// The Store clones these pool options for control and recovery. Its
	// disposal fences need the runtime release hook on every connection.
	let own_worker = aidash_server::database::runtime::connect(
		&postgres::with_login(&db.server_url, "aidash_worker"),
		10,
	)
	.await
	.unwrap()
	.into_postgres()
	.unwrap();
	assert!(
		sqlx::query_scalar::<_, bool>(
			"SELECT current_user = 'aidash_worker' AND SYSTEM_USER LIKE 'cert:%'"
		)
		.fetch_one(&own_worker)
		.await
		.unwrap()
	);

	let owner = PgPool::connect(&db.owner_url).await.unwrap();
	let preview = PgPool::connect(&postgres::with_login(&db.server_url, "aidash_preview"))
		.await
		.unwrap();
	let egress = PgPool::connect(&postgres::with_login(&db.server_url, "aidash_egress"))
		.await
		.unwrap();
	refused(
		&egress,
		"tenant",
		"SELECT description FROM public.tasks WHERE false",
		"42501",
	)
	.await;
	// A Preview gateway apart from the server opens apps and tells their pages
	// what changed (#1658 d9, d21), and reads no content for that.
	for (statement, granted) in [
		("SELECT * FROM app_placements WHERE false", true),
		("SELECT * FROM app_serving_versions WHERE false", true),
		// It lets a new version answer once its Pod runs, and chooses none.
		(
			"UPDATE app_serving_versions SET pod_status = 'running' WHERE false",
			true,
		),
		(
			"UPDATE app_serving_versions SET version = '2.0.0' WHERE false",
			false,
		),
		(
			"SELECT tenant, node, sequence, created_at FROM events WHERE false",
			true,
		),
		(
			"SELECT tenant, revision FROM authorization_revisions WHERE false",
			true,
		),
		(
			"SELECT id, tenant, node, name FROM collections WHERE false",
			true,
		),
		(
			"SELECT id, tenant, node, collection_id, record_id, version, change_kind, changed_at FROM collection_record_versions WHERE false",
			true,
		),
		("SELECT * FROM events WHERE false", false),
		(
			"SELECT * FROM collection_record_versions WHERE false",
			false,
		),
		("DELETE FROM app_placements WHERE false", false),
	] {
		if granted {
			let mut tx = aidash_server::database::scope::begin_fixture_deployment(&preview)
				.await
				.unwrap();
			tx.execute(statement).await.unwrap();
			tx.rollback().await.unwrap();
		} else {
			refused(&preview, "deployment", statement, "42501").await;
		}
	}
	let server = PgPool::connect(&db.server_url).await.unwrap();
	let read_column = |table: &str, field: &str| {
		Query::select()
			.column(Alias::new(field))
			.from(Alias::new(table))
			.and_where(Expr::value(false))
			.to_string(PostgresQueryBuilder)
	};
	let write_column = |table: &str, field: &str| {
		Query::update()
			.table(Alias::new(table))
			.value(Alias::new(field), "default")
			.and_where(Expr::value(false))
			.to_string(PostgresQueryBuilder)
	};
	let allowed = Query::select()
		.column(("tenants", "name"))
		.column(("node_names", "tenant"))
		.from(Alias::new("tenants"))
		.inner_join(
			Alias::new("node_names"),
			Expr::col(("node_names", "tenant")).eq(Expr::col(("tenants", "name"))),
		)
		.and_where(Expr::value(false))
		.to_string(PostgresQueryBuilder);
	// Same admitted Node, two placement generations. Both processes
	// must derive the same cache key without exposing Directory columns.
	// Also seed a real Tenant (`acme`) with a default Node, Scratch Space, and
	// system subjects so a real Configurator Thread started through the public
	// HTTP API exercises session activation (`core_run_scopes`), the actual
	// conducted join (`aidash_cache_placement` + `aidash_lock_event_keys`), and
	// controlled inference on the mTLS `aidash_worker` in both fresh and
	// regranted role histories (#1694, #1830).
	let cfg_node = aidash_domain::nodes::NodeName::derived("acme").to_string();
	let cfg_node_addr = aidash_domain::nodes::NodeAddress::derived("aidash://worker-test", "acme");
	let mut cfg_bundle: aidash_domain::policy::PolicyBundle = serde_json::from_value(json!({
		"tenant": "acme",
		"subjects": {"alice": {"kind": "user"}},
		"policies": [{
			"id": "allow-all",
			"effect": "allow",
			"subjects": {"any": true},
			"actions": ["*"],
			"resources": {"kinds": ["*"]}
		}]
	}))
	.unwrap();
	aidash_application::registry::system::install_subjects(&mut cfg_bundle, &cfg_node_addr);
	let cfg_space = Uuid::new_v4();
	let mut seed = aidash_server::database::scope::begin_fixture_deployment(&owner)
		.await
		.unwrap();
	for statement in [
		Query::insert()
			.into_table("tenants")
			.columns(["name", "created_at", "created_by_kind"])
			.values_panic([
				"cachetenant",
				"2026-12-16T00:00:00Z",
				"deployment_administrator",
			])
			.to_string(PostgresQueryBuilder),
		Query::insert()
			.into_table("tenants")
			.columns(["name", "label", "created_at", "created_by_kind"])
			.values_panic([
				"acme",
				"Acme",
				"2026-12-16T00:00:00Z",
				"deployment_administrator",
			])
			.to_string(PostgresQueryBuilder),
		Query::insert()
			.into_table("node_names")
			.columns(["name", "tenant", "created_at"])
			.values_panic(["cachenode", "cachetenant", "2026-12-16T00:00:00Z"])
			.to_string(PostgresQueryBuilder),
		Query::insert()
			.into_table("node_names")
			.columns(["name", "tenant", "created_at"])
			.values_panic([cfg_node.as_str(), "acme", "2026-12-16T00:00:00Z"])
			.to_string(PostgresQueryBuilder),
		Query::insert()
			.into_table("nodes")
			.columns([
				"name",
				"tenant",
				"label",
				"is_default",
				"created_at",
				"created_by_kind",
			])
			.values_panic([
				Expr::value(cfg_node.as_str()),
				Expr::value("acme"),
				Expr::value("Primary"),
				Expr::value(true),
				Expr::value("2026-12-16T00:00:00Z"),
				Expr::value("deployment_administrator"),
			])
			.to_string(PostgresQueryBuilder),
		Query::insert()
			.into_table("scratch_spaces")
			.columns([
				"id",
				"tenant",
				"node",
				"name",
				"creator",
				"state",
				"is_default",
				"created_at",
				"last_used_at",
			])
			.values_panic([
				Expr::value(cfg_space),
				Expr::value("acme"),
				Expr::value(cfg_node.as_str()),
				Expr::value("Node Scratch Space"),
				Expr::value(""),
				Expr::value("active"),
				Expr::value(true),
				Expr::value("2026-12-16T00:00:00Z"),
				Expr::value("2026-12-16T00:00:00Z"),
			])
			.to_string(PostgresQueryBuilder),
		Query::insert()
			.into_table("scratch_space_settings")
			.columns(["space_id", "tenant", "settings"])
			.values_panic([
				Expr::value(cfg_space),
				Expr::value("acme"),
				Expr::value(
					serde_json::to_value(aidash_domain::scratch::ScratchSettings::for_node())
						.unwrap(),
				),
			])
			.to_string(PostgresQueryBuilder),
		Query::insert()
			.into_table("authorization_bundles")
			.columns(["tenant", "revision", "document"])
			.values_panic([
				Expr::value("acme"),
				Expr::value(1_i64),
				Expr::value(json!(cfg_bundle)),
			])
			.to_string(PostgresQueryBuilder),
		Query::insert()
			.into_table("authorization_revisions")
			.columns(["tenant", "revision", "document", "actor"])
			.values_panic([
				Expr::value("acme"),
				Expr::value(1_i64),
				Expr::value(json!(cfg_bundle)),
				Expr::value("fixture"),
			])
			.to_string(PostgresQueryBuilder),
	] {
		seed.execute(statement.as_str()).await.unwrap();
	}
	seed.commit().await.unwrap();

	// Controlled local inference boundary for verifying that the mTLS worker
	// passes Configurator session activation all the way to model inference.
	let inference_requests = Arc::new(Mutex::new(Vec::<Value>::new()));
	let captured_inference = Arc::clone(&inference_requests);
	let stub: Arc<dyn reinhardt::Handler> = Arc::new(
		reinhardt::test::stub::StubRouter::new()
			.route(
				"/v1/chat/completions",
				http::Method::POST,
				move |request: reinhardt::Request| {
					let body: Value = request.json().unwrap();
					captured_inference.lock().unwrap().push(body);
					async move {
						reinhardt::Response::ok()
							.with_json(&json!({
								"choices": [{
									"index": 0,
									"finish_reason": "stop",
									"message": {"role": "assistant", "content": "Settings inspected."}
								}],
								"usage": {"prompt_tokens": 10, "completion_tokens": 3}
							}))
							.unwrap()
					}
					.map(
						Ok as fn(
							reinhardt::Response,
						) -> reinhardt::http::ViewResult<reinhardt::Response>,
					)
				},
			)
			.into_server_router(),
	);
	let provider = reinhardt::test::fixtures::server::test_server_guard(
		reinhardt::ServerRouter::new()
			.handler_arc("/", stub.clone())
			.handler_arc("/{*rest}", stub),
	)
	.await;

	// Boot separate `aidash_server` HTTP API and mTLS `aidash_worker` runtimes
	// against the freshly migrated database (#1694).
	let mut server_settings = settings::settings_for(&db.server_url);
	server_settings.deployment.id = "aidash://worker-test".into();
	let api_ctx = Arc::new(reinhardt::test::fixtures::injection_context::default());
	let mut server_f = aidash_server::bootstrap::initialize(
		&api_ctx,
		&server_settings,
		aidash_server::database::runtime::connect(&db.server_url, 8)
			.await
			.unwrap(),
	)
	.await
	.unwrap();
	let mut profile = (*server_f.store.capabilities.0).clone();
	profile.admission = true;
	profile.storage = f.directory.path().join("blobs");
	profile.blob_storage = Default::default();
	server_f.store.capabilities = aidash_server::capabilities::Runtime::new(profile).unwrap();
	server_f
		.store
		.keyless
		.permit_origin_of(&provider.url)
		.unwrap();
	api_ctx.set_singleton(server_f.clone());
	aidash_server::database::test_root(async |outside| {
		server_f.registry.seed_system(outside).await
	})
	.await
	.unwrap();
	let api = reinhardt::test::fixtures::server::test_server_guard(
		aidash_server::routes()
			.with_di_context(api_ctx.clone())
			.into_server(),
	)
	.await;
	let admin = moved_channel::administrator(&server_f, &api_ctx, &api.url).await;
	let model_ref = json!({"id": "cfg-model", "version": "1.0.0"});
	let model_entry: aidash_server::registry::Entry = serde_json::from_value(json!({
		"id": "cfg-model",
		"version": "1.0.0",
		"kind": "model",
		"name": {"en": "Configurator test model"},
		"description": {"en": "Controlled inference boundary for #1694"},
		"config": {
			"provider": "openai_compatible",
			"model_id": "fixture",
			"endpoint": format!("{}/v1", provider.url),
			"context_window": 262144,
			"provider_max_output_tokens": 4096,
			"modalities": ["text"],
			"cost": {}
		}
	}))
	.unwrap();
	let acme_tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	aidash_server::database::test_root(async |outside| {
		server_f
			.registry
			.register(outside, &acme_tenant, model_entry)
			.await
	})
	.await
	.unwrap();
	let (status, approved) = admin
		.send(
			"POST",
			"/api/authorization/acme/catalog",
			json!({
				"node": cfg_node,
				"entry": model_ref,
				"scope": "deployment",
				"enabled": true,
				"expected_revision": 0
			}),
		)
		.await;
	assert_eq!(status, 200, "{approved}");

	let worker_url = postgres::with_login(&db.server_url, "aidash_worker");
	let mut worker_store = aidash_server::store::Store::from_pool(
		own_worker.clone(),
		server_f.config.deployment.clone(),
	)
	.await
	.unwrap()
	.with_dashboard_policy(server_f.config.dashboard_policy())
	.with_cache_salt(server_f.store.cache_salt.clone())
	.with_data_protection_floor(server_f.store.data_protection_floor)
	.with_offering(server_f.store.offering);
	worker_store.capabilities = server_f.store.capabilities.clone();
	worker_store.keyless = server_f.store.keyless.clone();
	let worker_registry =
		aidash_server::registry::Registry::new(worker_store.pool.clone(), &worker_store.deployment)
			.unwrap()
			.with_keyless_origins(worker_store.keyless.clone());
	let mut worker_f = server_f.clone();
	worker_f.config.database_url = worker_url;
	worker_f.store = worker_store;
	worker_f.registry = worker_registry;
	let worker_f = worker_f.bind_in_process();

	let placement = Query::select()
		.expr(Expr::cust(
			"public.aidash_cache_placement('cachetenant', 'cachenode')",
		))
		.to_string(PostgresQueryBuilder);
	let reserve = Query::select()
		.expr(Expr::cust(concat!(
			"public.aidash",
			"_lock_event_keys('cachetenant', 'cachenode', NULL)"
		)))
		.to_string(PostgresQueryBuilder);
	let hold_node_name = Query::select()
		.expr(Expr::cust(concat!(
			"public.aidash",
			"_lock_node_name('cachetenant', 'cachenode')"
		)))
		.to_string(PostgresQueryBuilder);
	let hold_missing_node_name = Query::select()
		.expr(Expr::cust(concat!(
			"public.aidash",
			"_lock_node_name('cachetenant', 'missingnode')"
		)))
		.to_string(PostgresQueryBuilder);
	let mut previous = None;
	let mut previous_conducted_placement = None;
	for upgrade in [false, true] {
		if upgrade {
			// Reverse and reinstall the owner-only DDL before replaying grants.
			owner
				.execute(include_str!(
					"../../../../migrations/identity/sql/backward/0185_cache_placement.sql"
				))
				.await
				.unwrap();
			refused(&own_worker, "deployment", &placement, "42883").await;
			owner
				.execute(include_str!(
					"../../../../migrations/identity/sql/forward/0185_cache_placement.sql"
				))
				.await
				.unwrap();
			owner
				.execute(include_str!(
					"../../../../migrations/identity/sql/backward/0206_node_name_row_lock.sql"
				))
				.await
				.unwrap();
			refused(&own_worker, "deployment", &hold_node_name, "42883").await;
			owner
				.execute(include_str!(
					"../../../../migrations/identity/sql/forward/0206_node_name_row_lock.sql"
				))
				.await
				.unwrap();
			owner.execute("GRANT SELECT, INSERT, UPDATE, DELETE ON tenants, node_names, cell_directory_cells, cell_node_copies, cell_home_revisions, deployment_administrator_tokens TO aidash_dml; GRANT SELECT ON tenants TO aidash_preview").await.unwrap();
			let admin = postgres::admin_pool(&owner).await;
			admin
				.execute(include_str!(
					"../../../../../deploy/postgres/workload-roles.sql"
				))
				.await
				.unwrap();
			admin.close().await;
			owner
				.execute(include_str!(
					"../../../../../deploy/postgres/gateway-grants.sql"
				))
				.await
				.unwrap();
		}
		if upgrade {
			for node_name in ["cachenode", cfg_node.as_str()] {
				let advance = Query::update()
					.table("node_names")
					.value("cell_generation", 1_i64)
					.and_where(Expr::col("name").eq(node_name))
					.to_string(PostgresQueryBuilder);
				owner.execute(advance.as_str()).await.unwrap();
			}
		}

		// #1694 + #1830 E2E acceptance on both fresh and regranted role histories:
		// open a real Configurator Thread via the public HTTP entry point, verify
		// its real execution-scope binding resolves on the mTLS worker and is
		// denied to another Tenant, execute the actual conducted join under the
		// mTLS worker, and advance the worker through session activation to the
		// controlled inference boundary.
		let request_marker = format!("Inspect tenant settings ({upgrade}).");
		let (status, opened) = admin
			.send(
				"POST",
				"/api/tenants/acme/configurator/threads",
				json!({
					"request": request_marker,
					"task_model": {"model": model_ref}
				}),
			)
			.await;
		assert_eq!(status, 200, "{opened}");
		let cfg_thread_id: Uuid = serde_json::from_value(opened["id"].clone()).unwrap();
		let acme_scope = aidash_application::tenancy::TenancyScope::tenant("acme").unwrap();
		let cfg_run = aidash_server::database::test_root(async |outside| {
			server_f.store.runs(outside, &acme_scope).await
		})
		.await
		.unwrap()
		.into_iter()
		.find(|run| {
			run.thread_id == cfg_thread_id && run.agent_id == aidash_domain::tool::conductor::ID
		})
		.expect("configurator conductor run");
		let expected_area_id = {
			let mut seed_scope = aidash_server::database::scope::begin_fixture_deployment(&owner)
				.await
				.unwrap();
			let existing: Option<Option<Uuid>> = sqlx::query_scalar(
				&Query::select()
					.column("area_id")
					.from("core_run_scopes")
					.and_where(Expr::col("run_id").eq(Expr::value(cfg_run.id)))
					.and_where(Expr::col("tenant").eq("acme"))
					.to_string(PostgresQueryBuilder),
			)
			.fetch_optional(&mut *seed_scope)
			.await
			.unwrap();
			seed_scope.commit().await.unwrap();
			existing.flatten().expect(
				"POST /api/tenants/acme/configurator/threads must bind the Conductor Run in core_run_scopes",
			)
		};

		let real_binding = Query::select()
			.column("area_id")
			.from("core_run_scopes")
			.and_where(Expr::col("run_id").eq(Expr::value(cfg_run.id)))
			.and_where(Expr::col("tenant").eq("acme"))
			.to_string(PostgresQueryBuilder);
		let mut cfg_worker_tx = own_worker.begin().await.unwrap();
		cfg_worker_tx
			.execute("SET LOCAL aidash.scope='tenant'; SET LOCAL aidash.tenant='acme'")
			.await
			.unwrap();
		let resolved_area: Option<Option<Uuid>> = sqlx::query_scalar(&real_binding)
			.fetch_optional(&mut *cfg_worker_tx)
			.await
			.unwrap();
		assert_eq!(
			resolved_area.flatten(),
			Some(expected_area_id),
			"mTLS worker must resolve the real Configurator Run scope binding (upgrade={upgrade})"
		);
		cfg_worker_tx.rollback().await.unwrap();

		// #1830: execute the actual production conducted join
		// (`conductor::journal::fetch_targets`, including `native::committed_row`
		// on the head probes and the uncommitted-suffix probe) plus production
		// `lock_order::queries::lock_event_keys` on the mTLS `aidash_worker` pool.
		use aidash_server::authorization::services::execution::testing::{
			ConductedEventKeys, ConductedSuffix, probe_conducted_targets,
		};
		let mut server_target_tx = server_f.store.pool.begin(&acme_scope).await.unwrap();
		let (server_target, _) = probe_conducted_targets(
			&mut server_target_tx,
			server_f.store.deployment.as_str(),
			cfg_thread_id,
			None,
			None,
		)
		.await
		.unwrap();
		server_target_tx.rollback().await.unwrap();
		let server_target = server_target
			.expect("aidash_server must observe the committed Configurator Subnode Journal target");
		assert!(
			server_target.committed_sequence >= 1,
			"install_configurator must commit at least one Subnode Journal event (upgrade={upgrade})"
		);
		assert!(
			server_target.head_dedup_key.is_some(),
			"committed Subnode Journal head must carry a dedup_key (upgrade={upgrade})"
		);
		assert!(!server_target.has_direct_appends);
		assert_eq!(server_target.identity.deployment, "aidash://worker-test");
		assert_eq!(server_target.identity.tenant, "acme");
		assert_eq!(server_target.identity.node, cfg_node);
		assert_eq!(server_target.identity.card_trace, cfg_thread_id);
		assert_eq!(server_target.identity.subnode, cfg_thread_id);
		assert!(!server_target.identity.placement.is_empty());

		let suffix_seq = i64::try_from(server_target.committed_sequence)
			.unwrap()
			.checked_add(1)
			.unwrap();
		let suffix_dedup_key = format!("uncommitted-suffix-{upgrade}");
		let mut worker_target_tx = worker_f.store.pool.begin(&acme_scope).await.unwrap();
		let (worker_before, worker_after) = probe_conducted_targets(
			&mut worker_target_tx,
			worker_f.store.deployment.as_str(),
			cfg_thread_id,
			Some(ConductedSuffix {
				tenant: "acme".into(),
				node: cfg_node.clone(),
				card: cfg_thread_id,
				sequence: suffix_seq,
				dedup_key: suffix_dedup_key.clone(),
			}),
			Some(ConductedEventKeys {
				tenant: "acme".into(),
				node: cfg_node.clone(),
				thread: cfg_thread_id,
			}),
		)
		.await
		.unwrap();
		worker_target_tx.rollback().await.unwrap();
		let worker_before =
			worker_before.expect("mTLS worker must observe the committed conducted target");
		assert_eq!(
			worker_before, server_target,
			"mTLS worker fetch_targets must match aidash_server placement and committed head (upgrade={upgrade})"
		);
		assert_ne!(
			previous_conducted_placement.as_ref(),
			Some(&worker_before.identity.placement),
			"conducted join cache placement must reflect cell_generation across upgrades"
		);
		let worker_after = worker_after.expect(
			"mTLS worker must observe the conducted target after a transaction-local suffix",
		);
		assert_eq!(worker_after.identity, server_target.identity);
		assert_eq!(
			worker_after.committed_sequence, server_target.committed_sequence,
			"fetch_targets committed_row predicate must exclude the transaction-local uncommitted suffix (upgrade={upgrade})"
		);
		assert_eq!(
			worker_after.head_dedup_key, server_target.head_dedup_key,
			"fetch_targets must retain the committed head dedup_key when a suffix is uncommitted (upgrade={upgrade})"
		);
		assert_ne!(
			worker_after.head_dedup_key.as_deref(),
			Some(suffix_dedup_key.as_str())
		);
		assert!(
			worker_after.has_direct_appends,
			"fetch_targets direct probe must flag the transaction-local uncommitted suffix (upgrade={upgrade})"
		);
		previous_conducted_placement = Some(worker_before.identity.placement);

		// Cross-Tenant denial on the exact same Configurator binding, production
		// `conductor::journal::fetch_targets`, and `lock_order::queries::lock_event_keys`.
		let mut other_cfg_tx = own_worker.begin().await.unwrap();
		other_cfg_tx
			.execute("SET LOCAL aidash.scope='tenant'; SET LOCAL aidash.tenant='other'")
			.await
			.unwrap();
		let other_binding_same_filter: Option<Option<Uuid>> = sqlx::query_scalar(&real_binding)
			.fetch_optional(&mut *other_cfg_tx)
			.await
			.unwrap();
		assert_eq!(
			other_binding_same_filter.flatten(),
			None,
			"other Tenant must not resolve acme Configurator binding"
		);
		let other_binding_own_filter: Option<Option<Uuid>> = sqlx::query_scalar(
			&Query::select()
				.column("area_id")
				.from("core_run_scopes")
				.and_where(Expr::col("run_id").eq(Expr::value(cfg_run.id)))
				.and_where(Expr::col("tenant").eq("other"))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut *other_cfg_tx)
		.await
		.unwrap();
		assert_eq!(other_binding_own_filter.flatten(), None);
		other_cfg_tx.rollback().await.unwrap();

		let other_scope = aidash_application::tenancy::TenancyScope::tenant("other").unwrap();
		let mut other_target_tx = worker_f.store.pool.begin(&other_scope).await.unwrap();
		let (other_target, _) = probe_conducted_targets(
			&mut other_target_tx,
			worker_f.store.deployment.as_str(),
			cfg_thread_id,
			None,
			None,
		)
		.await
		.unwrap();
		other_target_tx.rollback().await.unwrap();
		assert!(
			other_target.is_none(),
			"other Tenant must not observe acme conducted target via fetch_targets (upgrade={upgrade})"
		);
		let mut other_reserve_tx = worker_f.store.pool.begin(&other_scope).await.unwrap();
		let other_reserve_err = probe_conducted_targets(
			&mut other_reserve_tx,
			worker_f.store.deployment.as_str(),
			cfg_thread_id,
			None,
			Some(ConductedEventKeys {
				tenant: "acme".into(),
				node: cfg_node.clone(),
				thread: cfg_thread_id,
			}),
		)
		.await
		.unwrap_err();
		other_reserve_tx.rollback().await.unwrap();
		assert!(
			other_reserve_err.has_database_code("42501"),
			"other Tenant lock_event_keys must fail with 42501, got: {other_reserve_err:?}"
		);

		// Drive the actual mTLS worker Harness through session activation to
		// the controlled local inference boundary (no 42501 failure).
		let before_inference = inference_requests.lock().unwrap().len();
		let worker_harness = aidash_server::harness::Harness {
			federation: worker_f.clone(),
		};
		let reached_this_run = || {
			inference_requests.lock().unwrap()[before_inference..]
				.iter()
				.any(|body| body.to_string().contains(&request_marker))
		};
		for _ in 0..40 {
			if reached_this_run() {
				break;
			}
			let progressed =
				tokio::time::timeout(Duration::from_secs(90), worker_harness.worker_once())
					.await
					.unwrap_or_else(|_| {
						panic!(
							"Configurator worker step timed out before controlled inference for {} (upgrade={upgrade})",
							cfg_run.id
						)
					})
					.unwrap();
			let current = aidash_server::database::test_root(async |outside| {
				server_f.store.run(outside, &acme_scope, cfg_run.id).await
			})
			.await
			.unwrap();
			assert_ne!(
				current.phase(),
				aidash_domain::RunPhase::Failed,
				"mTLS worker failed Configurator Run before inference (upgrade={upgrade}): {:?}",
				current.causes
			);
			if !progressed {
				tokio::time::sleep(Duration::from_millis(50)).await;
			}
		}
		assert!(
			reached_this_run(),
			"mTLS worker must pass session activation and reach controlled inference for this Run (upgrade={upgrade})"
		);

		let mut worker = own_worker.begin().await.unwrap();
		worker
			.execute("SET LOCAL aidash.scope='tenant'; SET LOCAL aidash.tenant='cachetenant'")
			.await
			.unwrap();
		worker.execute(reserve.as_str()).await.unwrap();
		assert!(
			sqlx::query_scalar::<_, bool>(&hold_node_name)
				.fetch_one(&mut *worker)
				.await
				.unwrap()
		);
		assert!(
			!sqlx::query_scalar::<_, bool>(&hold_missing_node_name)
				.fetch_one(&mut *worker)
				.await
				.unwrap()
		);
		let key: String = sqlx::query_scalar(&placement)
			.fetch_one(&mut *worker)
			.await
			.unwrap();
		assert_ne!(previous.as_ref(), Some(&key));
		let mut api = aidash_server::database::scope::begin_fixture_deployment(&server)
			.await
			.unwrap();
		assert_eq!(
			sqlx::query_scalar::<_, String>(&placement)
				.fetch_one(&mut *api)
				.await
				.unwrap(),
			key
		);
		api.rollback().await.unwrap();
		worker.rollback().await.unwrap();
		previous = Some(key);
		let mut other = own_worker.begin().await.unwrap();
		other
			.execute("SET LOCAL aidash.scope='tenant'; SET LOCAL aidash.tenant='other'")
			.await
			.unwrap();
		assert_eq!(
			sqlx::query_scalar::<_, Option<String>>(&placement)
				.fetch_one(&mut *other)
				.await
				.unwrap(),
			None
		);
		let denied = other.execute(reserve.as_str()).await.unwrap_err();
		assert_eq!(
			denied.as_database_error().and_then(|e| e.code()).as_deref(),
			Some("42501")
		);
		other.rollback().await.unwrap();
		let mut other_name = own_worker.begin().await.unwrap();
		other_name
			.execute("SET LOCAL aidash.scope='tenant'; SET LOCAL aidash.tenant='other'")
			.await
			.unwrap();
		let denied_name = other_name
			.execute(hold_node_name.as_str())
			.await
			.unwrap_err();
		assert_eq!(
			denied_name
				.as_database_error()
				.and_then(|e| e.code())
				.as_deref(),
			Some("42501")
		);
		other_name.rollback().await.unwrap();
		refused(&preview, "deployment", &real_binding, "42501").await;
		refused(&preview, "deployment", &placement, "42501").await;
		refused(&egress, "deployment", &placement, "42501").await;
		refused(&preview, "deployment", &hold_node_name, "42501").await;
		refused(&egress, "deployment", &hold_node_name, "42501").await;
		// Run the real worker startup projection on both role histories.
		// SELECT * would fail before the activation consumer starts.
		aidash_server::database::test_root(async |outside| {
			aidash_server::registry::Registry::new(
				own_worker.clone(),
				&aidash_domain::nodes::DeploymentId::parse("aidash://worker-test").unwrap(),
			)
			.unwrap()
			.seed_system(outside)
			.await
		})
		.await
		.unwrap();
		// Check the migrated schema, including columns missing from the ORM.
		let privileges = sqlx::query_as::<_, (String, bool, bool, bool, bool)>(
			"SELECT attname::text,
			        has_column_privilege('aidash_worker', attrelid, attnum, 'SELECT'),
			        has_column_privilege('aidash_worker', attrelid, attnum, 'UPDATE'),
			        has_column_privilege('aidash_preview', attrelid, attnum, 'SELECT'),
			        has_column_privilege('aidash_preview', attrelid, attnum, 'UPDATE')
			 FROM pg_attribute
			 WHERE attrelid = 'public.tenants'::regclass AND attnum > 0 AND NOT attisdropped",
		)
		.fetch_all(&owner)
		.await
		.unwrap();
		for (column, read, write, preview_read, preview_write) in privileges {
			let expected = match column.as_str() {
				"home_cell" => (false, false),
				"name" | "personal" | "created_at" | "created_by_kind" | "created_by_identity" => {
					(true, false)
				}
				"label"
				| "credential_max_seconds"
				| "conductor_model"
				| "goal_judge_model"
				| "judgment_settings"
				| "default_time_zone" => (true, true),
				_ => panic!("classify tenants.{column} in gateway-grants.sql and this test"),
			};
			assert_eq!((read, write), expected, "worker tenants.{column}");
			assert_eq!(
				(preview_read, preview_write),
				(expected.0, false),
				"preview tenants.{column}"
			);
		}
		for role in [&own_worker, &preview] {
			let mut tx = aidash_server::database::scope::begin_fixture_deployment(role)
				.await
				.unwrap();
			tx.execute(allowed.as_str()).await.unwrap();
			// The worker resolves a Run's scope through this view (#1777).
			tx.execute("SELECT run_id, area_id FROM core_run_scopes WHERE false")
				.await
				.unwrap();
			tx.rollback().await.unwrap();
			for denied in [
				read_column("tenants", "home_cell"),
				read_column("core_run_scopes", "initialized"),
				read_column("node_names", "cell"),
				read_column("node_names", "cell_generation"),
				write_column("tenants", "home_cell"),
				write_column("node_names", "cell"),
				read_column("cell_directory_cells", "name"),
				read_column("cell_node_copies", "phase"),
				write_column("cell_node_copies", "phase"),
				read_column("cell_home_revisions", "revision"),
				Query::insert()
					.into_table(Alias::new("cell_directory_cells"))
					.columns(["name"])
					.values_panic(["unauthorized"])
					.to_string(PostgresQueryBuilder),
				read_column("deployment_administrator_tokens", "token_hash"),
				Query::delete()
					.from_table(Alias::new("deployment_administrator_tokens"))
					.and_where(Expr::value(false))
					.to_string(PostgresQueryBuilder),
			] {
				refused(role, "deployment", &denied, "42501").await;
			}
		}
		let mut tx = aidash_server::database::scope::begin_fixture_deployment(&server)
			.await
			.unwrap();
		for allowed in [
			read_column("tenants", "home_cell"),
			read_column("node_names", "cell"),
		] {
			tx.execute(allowed.as_str()).await.unwrap();
		}
		tx.rollback().await.unwrap();
	}
	drop((worker_f, admin, api, server_f, provider));
	own_worker.close().await;
	owner.execute("CREATE SCHEMA lock_fixture; GRANT USAGE ON SCHEMA lock_fixture TO aidash_preview, aidash_egress, aidash_dml").await.unwrap();
	let mut tables = std::collections::BTreeMap::new();
	for &(table, _, keys) in CASES {
		tables.insert(table, keys);
	}
	tables.insert("nodes", "name");
	for (table, keys) in tables {
		fixture_table(&owner, table, keys).await;
	}
	owner
		.execute(
			"CREATE TABLE lock_fixture.node_deletions AS TABLE public.node_deletions WITH NO DATA",
		)
		.await
		.unwrap();
	for functions in [
		include_str!("../../../../migrations/execution/sql/forward/0285_gateway_row_locks.sql"),
		include_str!(
			"../../../../migrations/execution/sql/forward/0290_remote_preview_read_locks.sql"
		),
		// Exercise upgrade and rollback on the existing function before reapplying.
		include_str!(
			"../../../../migrations/registry/sql/forward/0125_playbook_definition_lock.sql"
		),
		include_str!(
			"../../../../migrations/registry/sql/backward/0125_playbook_definition_lock.sql"
		),
		include_str!(
			"../../../../migrations/registry/sql/forward/0125_playbook_definition_lock.sql"
		),
		include_str!(
			"../../../../migrations/execution/sql/forward/0339_pinned_definition_locks.sql"
		),
		include_str!(
			"../../../../migrations/execution/sql/backward/0339_pinned_definition_locks.sql"
		),
		include_str!(
			"../../../../migrations/execution/sql/forward/0339_pinned_definition_locks.sql"
		),
	] {
		let functions = functions.replace("public.", "lock_fixture.").replace(
			"lock_fixture.aidash_scope_tenant()",
			"public.aidash_scope_tenant()",
		);
		owner.execute(functions.as_str()).await.unwrap();
	}
	let grants = include_str!("../../../../../deploy/postgres/gateway-grants.sql")
		.replace("public.", "lock_fixture.");
	owner.execute(grants.as_str()).await.unwrap();
	// The Egress refresh can persist a receipt for an existing connection in its Tenant.
	let mut refresh = egress.begin().await.unwrap();
	refresh
		.execute("SET LOCAL aidash.scope='tenant'; SET LOCAL aidash.tenant='local'")
		.await
		.unwrap();
	let updated = sqlx::query("UPDATE lock_fixture.oauth_connections SET pinned_version='v2', scopes=ARRAY['read'], access_expires_at=now(), state='active', updated_at=now(), revision=2 WHERE tenant='local' AND id='00000000-0000-0000-0000-000000000001'").execute(&mut *refresh).await.unwrap();
	assert_eq!(updated.rows_affected(), 1);
	refresh.rollback().await.unwrap();
	for target in ["public.oauth_connections", "lock_fixture.oauth_connections"] {
		refused(
			&egress,
			"tenant",
			&format!("INSERT INTO {target} DEFAULT VALUES"),
			"42501",
		)
		.await;
		refused(
			&egress,
			"tenant",
			&format!("UPDATE {target} SET subject='another owner' WHERE false"),
			"42501",
		)
		.await;
		refused(
			&egress,
			"tenant",
			&format!("DELETE FROM {target} WHERE false"),
			"42501",
		)
		.await;
	}
	for &(table, function, _) in CASES {
		let call = function.replace("ID", ID);
		let set = matches!(
			function.split('(').next().unwrap(),
			"journal_range" | "run_reads" | "invocation_statuses" | "definitions"
		);
		let select = if set {
			format!("SELECT count(*) = 1 FROM lock_fixture.aidash_lock_{call}")
		} else {
			format!("SELECT lock_fixture.aidash_lock_{call}")
		};
		refused(&preview, "", &select, "TS001").await;
		refused(&preview, "none", &select, "TS001").await;
		let both = matches!(
			function.split('(').next().unwrap(),
			"policy" | "definition" | "definitions"
		);
		if !both {
			refused(&egress, "tenant", &select, "42501").await;
		}
		for gateway in std::iter::once(&preview).chain(both.then_some(&egress)) {
			// Check the actual ACL as well as the fixture that carries the rows.
			for relation in [format!("public.{table}"), format!("lock_fixture.{table}")] {
				let any_column: bool = sqlx::query_scalar(
					"SELECT has_any_column_privilege(current_user, $1, 'UPDATE')",
				)
				.bind(&relation)
				.fetch_one(gateway)
				.await
				.unwrap();
				assert!(!any_column, "{relation} column UPDATE");
				let key = if table == "tenants" { "name" } else { "tenant" };
				refused(
					gateway,
					"deployment",
					&format!("UPDATE {relation} SET {key}={key} WHERE false"),
					"42501",
				)
				.await;
				refused(
					gateway,
					"deployment",
					&format!("DELETE FROM {relation} WHERE false"),
					"42501",
				)
				.await;
				for privilege in ["UPDATE", "DELETE"] {
					let allowed: bool =
						sqlx::query_scalar("SELECT has_table_privilege(current_user,$1,$2)")
							.bind(&relation)
							.bind(privilege)
							.fetch_one(gateway)
							.await
							.unwrap();
					assert!(!allowed, "{relation} {privilege}");
				}
			}
			refused(
				gateway,
				"deployment",
				&format!(
					"SELECT 1 FROM lock_fixture.{table} {}",
					concat!("FOR ", "SHARE")
				),
				"42501",
			)
			.await;
			let mut lease = gateway.begin().await.unwrap();
			lease
				.execute("SET LOCAL aidash.scope = 'tenant'; SET LOCAL aidash.tenant = 'other'")
				.await
				.unwrap();
			assert!(
				!sqlx::query_scalar::<_, bool>(&select)
					.fetch_one(&mut *lease)
					.await
					.unwrap(),
				"{function}"
			);
			lease
				.execute("SET LOCAL aidash.tenant = 'local'")
				.await
				.unwrap();
			assert!(
				sqlx::query_scalar::<_, bool>(&select)
					.fetch_one(&mut *lease)
					.await
					.unwrap(),
				"{function}"
			);

			let mut writer = server.begin().await.unwrap();
			writer
				.execute("SET LOCAL aidash.scope = 'deployment'; SET LOCAL lock_timeout = '5s'")
				.await
				.unwrap();
			let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
				.fetch_one(&mut *writer)
				.await
				.unwrap();
			let mutation = format!("UPDATE lock_fixture.{table} SET lock_test_key=2");
			let update = tokio::spawn(async move {
				writer.execute(mutation.as_str()).await.unwrap();
				writer.rollback().await.unwrap();
			});
			tokio::time::timeout(Duration::from_secs(3), async {
				loop {
					let waiting: bool =
						sqlx::query_scalar("SELECT cardinality(pg_blocking_pids($1)) > 0")
							.bind(pid)
							.fetch_one(&owner)
							.await
							.unwrap();
					if waiting {
						break;
					}
					tokio::time::sleep(Duration::from_millis(10)).await;
				}
			})
			.await
			.unwrap_or_else(|_| panic!("writer did not wait for {function}"));
			lease.commit().await.unwrap();
			update.await.unwrap();
			let mut maintenance = server.begin().await.unwrap();
			maintenance
				.execute("SET LOCAL aidash.scope = 'deployment'")
				.await
				.unwrap();
			sqlx::query(&format!(
				"SELECT 1 FROM lock_fixture.{table} {}",
				concat!("FOR ", "SHARE")
			))
			.fetch_one(&mut *maintenance)
			.await
			.unwrap();
			maintenance.rollback().await.unwrap();
		}
	}
}
