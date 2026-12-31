//! Exercise the actual CLI dispatch and its refusal before native migration.
use aidash_server_test_support::WorkspaceDatabase;
use serde_json::Value;
use tokio::process::Command;

#[tokio::test]
async fn openapi_describes_the_workspace_and_scaling_entry_points() {
	let out = Command::new(env!("CARGO_BIN_EXE_manage"))
		.arg("openapi")
		.output()
		.await
		.unwrap();
	assert!(
		out.status.success(),
		"{}",
		String::from_utf8_lossy(&out.stderr)
	);
	let spec: Value = serde_json::from_slice(&out.stdout).unwrap();
	let paths = spec["paths"].as_object().unwrap();
	for path in [
		"/health",
		"/api/workspaces",
		"/api/scaling/worker-demand",
		"/auth/oidc/callback",
	] {
		assert!(paths.contains_key(path), "{path}");
	}
}
#[tokio::test]
async fn both_binaries_refuse_old_aidash_a_without_touching_it() {
	use aidash_test_infra::postgres;
	let (_instance, _pool, _port, admin) = postgres::postgres_container(false).await;
	let db = postgres::prepare_database(&admin, "aidash_a").await;
	let pool = sqlx::PgPool::connect(&db.owner_url).await.unwrap();
	// DDL for a legacy marker in an isolated clone.
	sqlx::query("CREATE TABLE tenants (v integer DEFAULT 7)")
		.execute(&pool)
		.await
		.unwrap();
	sqlx::query("INSERT INTO tenants DEFAULT VALUES")
		.execute(&pool)
		.await
		.unwrap();
	let snapshot = || async {
		sqlx::query_as::<_,(i64,i64,i64,i64)>("SELECT (SELECT count(*) FROM pg_roles), (SELECT count(*) FROM pg_tables WHERE schemaname='public'), (SELECT count(*) FROM pg_tables WHERE schemaname='public' AND tablename='reinhardt_migrations'), (SELECT sum(v) FROM tenants)").fetch_one(&pool).await.unwrap()
	};
	let initial = snapshot().await;
	for bin in [env!("CARGO_BIN_EXE_aidash"), env!("CARGO_BIN_EXE_manage")] {
		let output = Command::new(bin)
			.arg("migrate")
			.env("DATABASE_URL", &db.owner_url)
			.env("REINHARDT_WORKLOAD__DATABASE_AUTH_MODE", "local")
			.env_remove("AIDASH_WORKLOAD_ISSUER_FILE")
			.output()
			.await
			.unwrap();
		assert!(!output.status.success());
		let error = String::from_utf8_lossy(&output.stderr);
		assert!(
			error.contains("IncompatibleLegacyDatabase") && error.contains("aidash_a"),
			"{error}"
		);
		assert_eq!(initial, snapshot().await);
	}
}

#[tokio::test]
async fn migrate_keeps_an_already_current_workspace_ledger() {
	let db = WorkspaceDatabase::new().await;
	let pool = sqlx::PgPool::connect(&db.owner_url).await.unwrap();
	let applied = || async {
		sqlx::query_scalar::<_, i64>("SELECT count(*) FROM reinhardt_migrations")
			.fetch_one(&pool)
			.await
			.unwrap()
	};
	let before = applied().await;
	assert!(before >= 17);
	let output = Command::new(env!("CARGO_BIN_EXE_manage"))
		.arg("migrate")
		.env("DATABASE_URL", &db.owner_url)
		.env("REINHARDT_WORKLOAD__DATABASE_AUTH_MODE", "local")
		.env_remove("AIDASH_WORKLOAD_ISSUER_FILE")
		.output()
		.await
		.unwrap();
	assert!(
		output.status.success(),
		"{}",
		String::from_utf8_lossy(&output.stderr)
	);
	assert_eq!(applied().await, before);
}

#[path = "workspace/lifecycle.rs"]
mod lifecycle;

#[path = "workspace/commands.rs"]
mod commands;
