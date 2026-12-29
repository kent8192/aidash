// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

//! Exercise the actual migration entry point twice, including its combined ledger.
use aidash_test_infra::postgres;
use std::process::Command;
use uuid::Uuid;

#[tokio::test]
async fn migrate_and_restart_with_both_sets_of_migrations() {
	let server = postgres::shared_fast_postgres_url().await;
	let name = format!("enterprise_{}", Uuid::new_v4().simple());
	let db = postgres::prepare_database(&server, &name).await;
	let directory = tempfile::tempdir().unwrap();
	let settings = directory.path().join("deployment.json");
	std::fs::write(&settings, r#"{"deployment":{"offering":"cloud"}}"#).unwrap();
	for _ in 0..2 {
		let output = Command::new(env!("CARGO_BIN_EXE_manage"))
			.arg("migrate")
			.env_clear()
			.envs(aidash_test_infra::process_authority::environment(
				&db.owner_url,
				directory.path(),
			))
			.env("DATABASE_URL", &db.owner_url)
			.env("AIDASH_DEPLOYMENT_SETTINGS", &settings)
			.output()
			.unwrap();
		assert!(
			output.status.success(),
			"{}\n{}",
			String::from_utf8_lossy(&output.stdout),
			String::from_utf8_lossy(&output.stderr)
		);
	}
	let pool = sqlx::PgPool::connect(&db.server_url).await.unwrap();
	let applied = reinhardt::db::migrations::DatabaseMigrationRecorder::new(
		reinhardt::db::backends::DatabaseConnection::new(std::sync::Arc::new(
			reinhardt::db::backends::dialect::PostgresBackend::new(pool.clone()),
		)),
	)
	.get_applied_migrations_if_present()
	.await
	.unwrap();
	for app in ["workspaces", "execution", "billing"] {
		assert!(applied.iter().any(|m| m.app == app), "missing {app}");
	}
	pool.close().await;
	postgres::schedule_database_drop(server, name);
}
