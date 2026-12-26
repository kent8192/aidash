//! PostgreSQL's lock manager and privilege checks with the two gateway logins.
use super::{MigrationFixture, deployment_command, fresh_database, postgres};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
};
use rstest::rstest;
use sqlx::{Executor, PgPool};
use std::time::Duration;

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
	let db =
		postgres::prepare_database(&f.url, "gateway_locks", postgres::PgroongaRecovery::Off).await;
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
	let own_worker = PgPool::connect(&postgres::with_login(&db.server_url, "aidash_worker"))
		.await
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
			.into_table("node_names")
			.columns(["name", "tenant", "created_at"])
			.values_panic(["cachenode", "cachetenant", "2026-12-16T00:00:00Z"])
			.to_string(PostgresQueryBuilder),
	] {
		seed.execute(statement.as_str()).await.unwrap();
	}
	seed.commit().await.unwrap();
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
	let mut previous = None;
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
			let advance = Query::update()
				.table("node_names")
				.value("cell_generation", 1_i64)
				.and_where(Expr::col("name").eq("cachenode"))
				.to_string(PostgresQueryBuilder);
			owner.execute(advance.as_str()).await.unwrap();
		}
		let mut worker = own_worker.begin().await.unwrap();
		worker
			.execute("SET LOCAL aidash.scope='tenant'; SET LOCAL aidash.tenant='cachetenant'")
			.await
			.unwrap();
		worker.execute(reserve.as_str()).await.unwrap();
		// Session binding filters by Tenant in addition to the preview projection.
		let binding = Query::select()
			.column("area_id")
			.from("core_run_scopes")
			.and_where(Expr::col("run_id").eq(Expr::value(uuid::Uuid::nil())))
			.and_where(Expr::col("tenant").eq("cachetenant"))
			.to_string(PostgresQueryBuilder);
		worker.execute(binding.as_str()).await.unwrap();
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
		refused(&preview, "deployment", &binding, "42501").await;
		refused(&preview, "deployment", &placement, "42501").await;
		refused(&egress, "deployment", &placement, "42501").await;
		// Run the real worker startup projection on both role histories.
		// SELECT * would fail before the activation consumer starts.
		aidash_server::registry::Registry::new(
			own_worker.clone(),
			&aidash_domain::nodes::DeploymentId::parse("aidash://worker-test").unwrap(),
		)
		.unwrap()
		.seed_system()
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
			"journal_range" | "run_reads" | "invocation_statuses"
		);
		let select = if set {
			format!("SELECT count(*) = 1 FROM lock_fixture.aidash_lock_{call}")
		} else {
			format!("SELECT lock_fixture.aidash_lock_{call}")
		};
		refused(&preview, "", &select, "TS001").await;
		refused(&preview, "none", &select, "TS001").await;
		let both = function.starts_with("policy(") || function.starts_with("definition(");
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
