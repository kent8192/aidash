//! Exercise the same external environment and migrated clone used by test shards.
use aidash_domain::WorkspaceId;
use aidash_test_infra::{
	migrations::{load_cached_migrations, provision_cloned_database},
	pki,
	postgres::{self, CertifiedPostgres, PostgresDurability},
};
use reinhardt::{
	db::{
		backends::{DatabaseConnection, dialect::PostgresBackend},
		migrations::{DatabaseMigrationRecorder, executor::DatabaseMigrationExecutor},
	},
	query::{PostgresQueryBuilder, Query, QueryStatementBuilder, Value},
	test::testcontainers::core::ExecCommand,
};
use sqlx::{Connection, PgConnection, PgPool, Postgres, Transaction};
use std::{
	path::{Path, PathBuf},
	process::{Command, Stdio},
	sync::Arc,
};
use uuid::Uuid;

struct Environment(tempfile::NamedTempFile);

impl Environment {
	fn command(&self, action: &str) -> Command {
		let mut command = Command::new(env!("CARGO_BIN_EXE_aidash-test-env"));
		command.args([action, "--state-file"]).arg(self.0.path());
		command
	}
}

impl Drop for Environment {
	fn drop(&mut self) {
		let stopped = self.command("stop").status();
		if !std::thread::panicking() {
			assert!(stopped.unwrap().success());
			assert!(!self.0.path().exists());
		}
	}
}

fn roots() -> [PathBuf; 1] {
	[Path::new(env!("CARGO_MANIFEST_DIR")).join("../../server/migrations")]
}

/// The scope settings of a transaction: the mode, the Tenant and the Workspace. In the
/// server only its transaction opener writes them.
type Scope = [String; 3];

struct Tenant {
	id: Uuid,
	workspaces: Vec<WorkspaceId>,
}

impl Tenant {
	fn scope(&self) -> Scope {
		["tenant".into(), self.id.to_string(), String::new()]
	}

	fn workspace_scope(&self, workspace: WorkspaceId) -> Scope {
		[
			"workspace".into(),
			self.id.to_string(),
			workspace.get().to_string(),
		]
	}
}

async fn begin_in<'c>(
	login: &'c mut PgConnection,
	[mode, tenant, workspace]: &Scope,
) -> Transaction<'c, Postgres> {
	let mut tx = login.begin().await.unwrap();
	sqlx::query(
		"SELECT set_config('aidash.scope_mode', $1, true), \
		 set_config('aidash.tenant_id', $2, true), set_config('aidash.workspace_id', $3, true)",
	)
	.bind(mode)
	.bind(tenant)
	.bind(workspace)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx
}

async fn insert<const N: usize>(
	tx: &mut PgConnection,
	table: &'static str,
	row: [(&'static str, Value); N],
) {
	let (columns, values): (Vec<_>, Vec<_>) = row.into_iter().unzip();
	// orm-query-exception: The fixture crate has no dependency on server models.
	let statement = Query::insert()
		.into_table(table)
		.columns(columns)
		.values_panic::<_, Value>(values)
		.to_string(PostgresQueryBuilder);
	sqlx::query(&statement).execute(tx).await.unwrap();
}

/// A Shared Tenant with one Connection and this many Workspaces. PostgreSQL evaluates a
/// policy only for the rows that a statement reads, so there is one on each side of every
/// boundary.
async fn seed_tenant(server: &mut PgConnection, slug: &str, workspaces: usize) -> Tenant {
	let (id, person) = (Uuid::new_v4(), Uuid::new_v4());
	let workspaces: Vec<_> = (0..workspaces)
		.map(|_| WorkspaceId::new(Uuid::new_v4()))
		.collect();
	// The mode in which a scan reads every Tenant also lets a fixture write to each.
	let mut tx = begin_in(server, &["system".into(), String::new(), String::new()]).await;
	insert(
		&mut tx,
		"identities",
		[
			("id", person.into()),
			("issuer", "https://identity.test".into()),
			("subject", slug.into()),
		],
	)
	.await;
	insert(
		&mut tx,
		"tenants",
		[
			("id", id.into()),
			("tenant_id", id.into()),
			("slug", slug.into()),
			("label", slug.into()),
			("kind", "shared".into()),
			("owner_identity_id", person.into()),
		],
	)
	.await;
	// The Owner's membership must commit with the Tenant.
	insert(
		&mut tx,
		"tenant_members",
		[
			("tenant_id", id.into()),
			("identity_id", person.into()),
			("role", "owner".into()),
		],
	)
	.await;
	insert(
		&mut tx,
		"tenant_connections",
		[
			("id", Uuid::new_v4().into()),
			("tenant_id", id.into()),
			("name", "api".into()),
			("provider", "custom".into()),
			("destinations", r#"["api.example.test"]"#.into()),
			("operations", "[]".into()),
		],
	)
	.await;
	for (n, workspace) in workspaces.iter().enumerate() {
		insert(
			&mut tx,
			"workspaces",
			[
				("id", workspace.get().into()),
				("workspace_id", workspace.get().into()),
				("tenant_id", id.into()),
				("slug", format!("workspace-{n}").into()),
				("label", "Default".into()),
				("access_mode", "open".into()),
				("created_by", person.into()),
				("dreaming_enabled", false.into()),
			],
		)
		.await;
	}
	tx.commit().await.unwrap();
	Tenant { id, workspaces }
}

/// The ids that a statement returns in `scope`, or the code of PostgreSQL's refusal.
/// Whatever it changed is taken back.
async fn ids(
	login: &mut PgConnection,
	scope: &Scope,
	statement: &str,
) -> Result<Vec<Uuid>, String> {
	let mut tx = begin_in(login, scope).await;
	let ids = sqlx::query_scalar(statement).fetch_all(&mut *tx).await;
	tx.rollback().await.unwrap();
	ids.map_err(|error| {
		let code = error.as_database_error().and_then(|error| error.code());
		code.unwrap_or_else(|| panic!("{statement}: {error}"))
			.into_owned()
	})
}

/// Each login of a deployment sees and changes the rows of its scope and no others, on both
/// sides of the boundary between two Tenants and of the one between two Workspaces.
#[tokio::test]
async fn external_environment_clones_a_schema_that_binds_every_login() {
	let environment = Environment(tempfile::NamedTempFile::new().unwrap());
	let started = environment
		.command("start")
		.arg("--no-nats")
		.env("AIDASH_TEST_ENV_OWNER_PID", std::process::id().to_string())
		.stdout(Stdio::null())
		.status()
		.unwrap();
	assert!(started.success());
	let state: serde_json::Value =
		serde_json::from_reader(std::fs::File::open(environment.0.path()).unwrap()).unwrap();
	let url = state["database_url"].as_str().unwrap();
	assert_eq!(
		reqwest::Url::parse(url).unwrap().path(),
		"/aidash_workspace"
	);

	let db = provision_cloned_database(url, &roots(), "workspace_test").await;
	let mut server = PgConnection::connect(&db.server_url).await.unwrap();
	let acme = seed_tenant(&mut server, "acme", 2).await;
	let globex = seed_tenant(&mut server, "globex", 1).await;
	let (own, sibling) = (acme.workspaces[0], acme.workspaces[1]);
	let foreign = globex.workspaces[0];
	let scopes = [
		(Scope::default(), None, None),
		(acme.scope(), Some(acme.id), None),
		(globex.scope(), Some(globex.id), None),
		(acme.workspace_scope(own), Some(acme.id), Some(own)),
		(acme.workspace_scope(sibling), Some(acme.id), Some(sibling)),
		(
			globex.workspace_scope(foreign),
			Some(globex.id),
			Some(foreign),
		),
	];
	let writes = [
		(
			"UPDATE workspaces SET updated_at = updated_at RETURNING id".to_owned(),
			Ok(vec![own.get()]),
		),
		(
			"UPDATE workspaces SET label = label RETURNING id".to_owned(),
			Ok(vec![own.get()]),
		),
		(
			"UPDATE tenant_connections SET name = 'mine' RETURNING tenant_id".to_owned(),
			Ok(vec![acme.id]),
		),
		(
			format!(
				"INSERT INTO collections (id, workspace_id, slug, label, created_by) \
				 VALUES (gen_random_uuid(), '{}', 'c', 'C', 'test') RETURNING id",
				sibling.get()
			),
			Err("42501".to_owned()),
		),
		(
			format!(
				"UPDATE tenant_connections SET tenant_id = '{}' RETURNING tenant_id",
				globex.id
			),
			Err("42501".to_owned()),
		),
	];

	let role = "SELECT rolsuper OR rolbypassrls, \
		 has_table_privilege('reinhardt_migrations', 'SELECT'), \
		 has_table_privilege('reinhardt_migrations', 'INSERT, UPDATE, DELETE') \
		 FROM pg_roles WHERE rolname = current_user";
	for login in [
		postgres::OWNER,
		postgres::SERVER,
		"aidash_worker",
		"aidash_preview",
		"aidash_egress",
		"aidash_runner",
		"aidash_memory_recovery",
	] {
		let url = match login {
			postgres::OWNER => &db.owner_url,
			postgres::SERVER => &db.server_url,
			_ => &postgres::with_login(&db.server_url, login),
		};
		let mut connection = PgConnection::connect(url).await.unwrap();
		let (bypass, ledger_read, ledger_write): (bool, bool, bool) = sqlx::query_as(role)
			.fetch_one(&mut connection)
			.await
			.unwrap();
		assert!(!bypass, "{login} can bypass row security");
		assert_eq!(ledger_read, login != "aidash_runner", "{login}");
		assert_eq!(ledger_write, login == postgres::OWNER, "{login}");

		let closed = matches!(login, "aidash_runner" | "aidash_memory_recovery");
		// The Egress gateway reads the Connections of a Tenant, not the Tenant.
		let tenants = match login {
			"aidash_egress" => "SELECT tenant_id FROM tenant_connections",
			_ => "SELECT tenant_id FROM tenants",
		};
		for (scope, tenant, workspace) in &scopes {
			for (statement, id) in [
				(tenants, *tenant),
				(
					"SELECT workspace_id FROM workspaces",
					workspace.map(WorkspaceId::get),
				),
			] {
				let expected = match id {
					_ if closed => Err("42501".to_owned()),
					Some(id) => Ok(vec![id]),
					None => Err("WS001".to_owned()),
				};
				let shown = ids(&mut connection, scope, statement).await;
				assert_eq!(shown, expected, "{login} {scope:?} {statement}");
			}
		}
		if [postgres::OWNER, postgres::SERVER, "aidash_worker"].contains(&login) {
			for (statement, expected) in &writes {
				// A Worker may lock the row of a Workspace and not change it.
				let expected = match login {
					"aidash_worker" if statement.contains("SET label") => &Err("42501".to_owned()),
					_ => expected,
				};
				let changed = ids(&mut connection, &acme.workspace_scope(own), statement).await;
				assert_eq!(changed, *expected, "{login} {statement}");
			}
		}
	}
}

/// The schema of a database with its owners and privileges, line by line.
async fn schema(postgres: &CertifiedPostgres, database: &str) -> Vec<String> {
	let mut dump = postgres
		.container
		.exec(ExecCommand::new([
			"pg_dump",
			"--schema-only",
			"--username",
			postgres::ADMIN,
			database,
		]))
		.await
		.unwrap();
	let script = String::from_utf8(dump.stdout_to_vec().await.unwrap()).unwrap();
	assert!(
		script.contains("-- PostgreSQL database dump complete"),
		"{}",
		String::from_utf8_lossy(&dump.stderr_to_vec().await.unwrap())
	);
	script
		.lines()
		// `pg_dump` fences each script with a random key.
		.filter(|line| !line.starts_with("\\restrict ") && !line.starts_with("\\unrestrict "))
		.map(str::to_owned)
		.collect()
}

#[track_caller]
fn assert_same_schema(before: &[String], after: &[String]) {
	let first_change = before.iter().zip(after).find(|(old, new)| old != new);
	assert_eq!(first_change, None);
	assert_eq!(before.len(), after.len());
}

/// Undoing the history leaves nothing of it but the empty ledger, and doing it again makes
/// the same schema. A run on a database that is up to date changes nothing.
#[tokio::test]
async fn the_history_can_be_undone_and_done_again() {
	let (postgres, pool, _, url) =
		postgres::start_with_durability(pki::provision(), false, PostgresDurability::Fast).await;
	pool.close().await;
	let database = "round_trip";
	let logins = postgres::prepare_database(&url, database).await;
	let owner = DatabaseConnection::new(Arc::new(PostgresBackend::new(
		PgPool::connect(&logins.owner_url).await.unwrap(),
	)));
	let migrations = load_cached_migrations(&roots()).await.migrations;
	postgres::apply_migrations(owner.clone(), &[]).await;
	let empty = schema(&postgres, database).await;

	postgres::apply_migrations(owner.clone(), &migrations).await;
	let migrated = schema(&postgres, database).await;
	let mut executor = DatabaseMigrationExecutor::new(owner.clone());
	let again = executor.apply_migrations(&migrations).await.unwrap();
	assert_eq!(again.applied, Vec::<String>::new());
	assert_same_schema(&migrated, &schema(&postgres, database).await);

	let done = DatabaseMigrationRecorder::new(owner.clone())
		.get_applied_migrations()
		.await
		.unwrap();
	let history: Vec<_> = done
		.iter()
		.map(|record| {
			migrations
				.iter()
				.find(|migration| {
					(&migration.app_label, &migration.name) == (&record.app, &record.name)
				})
				.unwrap()
				.clone()
		})
		.collect();
	let undone = executor.rollback_migrations(&history).await.unwrap();
	assert_eq!(undone.applied.len(), migrations.len());
	assert_same_schema(&empty, &schema(&postgres, database).await);

	postgres::apply_migrations(owner, &migrations).await;
	assert_same_schema(&migrated, &schema(&postgres, database).await);
}
