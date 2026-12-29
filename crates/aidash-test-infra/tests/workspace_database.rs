//! Exercise the same external environment and migrated clone used by test shards.
use aidash_domain::WorkspaceId;
use aidash_test_infra::{migrations::provision_cloned_database, postgres};
use reinhardt::query::{
	Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder, Value,
};
use sqlx::{Connection, PgConnection};
use std::{
	path::Path,
	process::{Command, Stdio},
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

async fn seed_workspace(db: &postgres::FixtureDatabase) -> WorkspaceId {
	let workspace = WorkspaceId::new(Uuid::new_v4());
	let person = Uuid::new_v4();
	// A row must exist for PostgreSQL to evaluate the policy on a read.
	// Only the server's transaction opener sets the Workspace scope.
	let mut admin = PgConnection::connect(&postgres::with_login(&db.server_url, postgres::ADMIN))
		.await
		.unwrap();
	let mut tx = admin.begin().await.unwrap();
	// orm-query-exception: The fixture crate has no dependency on server models.
	let identity = Query::insert()
		.into_table("identities")
		.columns(["id", "issuer", "subject"])
		.values_panic::<_, Value>([
			person.into(),
			"https://identity.test".into(),
			"owner".into(),
		])
		.to_string(PostgresQueryBuilder);
	sqlx::query(&identity).execute(&mut *tx).await.unwrap();
	// orm-query-exception: Seed the clone through its administrator without server models.
	let row = Query::insert()
		.into_table("workspaces")
		.columns([
			"id",
			"slug",
			"label",
			"kind",
			"owner_identity_id",
			"dreaming_enabled",
		])
		.values_panic::<_, Value>([
			workspace.get().into(),
			"example".into(),
			"Example".into(),
			"shared".into(),
			person.into(),
			false.into(),
		])
		.to_string(PostgresQueryBuilder);
	sqlx::query(&row).execute(&mut *tx).await.unwrap();
	// orm-query-exception: The owner's membership must commit with the Workspace.
	let member = Query::insert()
		.into_table("workspace_members")
		.columns(["workspace_id", "identity_id", "role"])
		.values_panic::<_, Value>([workspace.get().into(), person.into(), "owner".into()])
		.to_string(PostgresQueryBuilder);
	sqlx::query(&member).execute(&mut *tx).await.unwrap();
	tx.commit().await.unwrap();
	workspace
}

#[tokio::test]
async fn external_environment_clones_the_workspace_schema_with_runtime_permissions() {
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

	let roots = [Path::new(env!("CARGO_MANIFEST_DIR")).join("../../server/migrations")];
	let db = provision_cloned_database(url, &roots, "workspace_test").await;
	let workspace = seed_workspace(&db).await;

	// orm-query-exception: Probe the row policy through each physical login.
	let read = Query::select()
		.column("id")
		.from("workspaces")
		.and_where(Expr::col("id").eq(Value::from(workspace.get())))
		.to_string(PostgresQueryBuilder);
	let role = Query::select()
		.expr(Expr::cust("rolsuper OR rolbypassrls"))
		.expr(Expr::cust(
			"has_table_privilege('reinhardt_migrations', 'SELECT')",
		))
		.expr(Expr::cust(
			"has_table_privilege('reinhardt_migrations', 'INSERT, UPDATE, DELETE')",
		))
		.from("pg_roles")
		.and_where(Expr::cust("rolname = current_user"))
		.to_string(PostgresQueryBuilder);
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
		let (bypass, ledger_read, ledger_write): (bool, bool, bool) = sqlx::query_as(&role)
			.fetch_one(&mut connection)
			.await
			.unwrap();
		assert!(!bypass, "{login} can bypass row security");
		assert_eq!(ledger_read, login != "aidash_runner", "{login}");
		assert_eq!(ledger_write, login == postgres::OWNER, "{login}");
		let denied = sqlx::query(&read)
			.fetch_all(&mut connection)
			.await
			.unwrap_err();
		let code = match login {
			"aidash_runner" | "aidash_memory_recovery" => "42501",
			_ => "WS001",
		};
		assert_eq!(
			denied.as_database_error().unwrap().code().as_deref(),
			Some(code),
			"{login}"
		);
	}
}
