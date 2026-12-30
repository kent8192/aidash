use super::{disable, enable};
use crate::database::classification::{Classification::GlobalIdentityOrSystem, TABLES, table};
use reinhardt::db::migrations::Migration;
use std::path::Path;

#[path = "checks.rs"]
mod checks;
use checks::{
	assert_no_migration_writes_owned_rows, assert_policy_migrations_run_the_rendered_template,
	statements, without_function_bodies,
};

/// Every Community migration as the Reinhardt filesystem source loads it.
async fn migrations() -> Vec<Migration> {
	checks::migrations(&Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations")).await
}

#[rstest::rstest]
#[tokio::test]
async fn every_policy_migration_runs_the_rendered_template() {
	// Arrange
	let migrations = migrations().await;
	// Act + Assert: every owned table, and nothing else, has the policy of its
	// tier from the migration that creates it.
	let policies = assert_policy_migrations_run_the_rendered_template(&migrations, TABLES);
	assert!(policies > 0);
}

#[test]
fn a_global_table_renders_no_policy() {
	let global = [table("app", "wide", GlobalIdentityOrSystem)];
	assert_eq!((enable(&global), disable(&global)), Default::default());
}

#[rstest::rstest]
#[tokio::test]
async fn no_migration_writes_owned_rows_under_their_policy() {
	// Arrange
	let migrations = migrations().await;
	// Act + Assert
	assert_no_migration_writes_owned_rows(&migrations, TABLES, &[]);
}

#[rstest::rstest]
#[tokio::test]
async fn function_bodies_are_removed_but_do_blocks_are_kept() {
	// Arrange: the scope functions' migration, whose bodies raise. Its `DO`
	// block, which refuses a database that already holds tables, raises too.
	let migrations = migrations().await;
	let functions = migrations
		.iter()
		.find(|migration| {
			(migration.app_label.as_str(), migration.name.as_str())
				== ("workspaces", "0001_workspace_scope")
		})
		.unwrap();
	let sql = statements(functions)
		.map(|(sql, _)| sql)
		.collect::<Vec<_>>()
		.join("\n");
	let missing_scope = "this transaction has no Workspace scope";
	// Act
	let kept = without_function_bodies(&sql);
	// Assert
	assert!(sql.contains(missing_scope), "{sql}");
	assert!(
		kept.contains("CREATE FUNCTION public.aidash_scope_workspace()"),
		"{kept}"
	);
	assert!(!kept.contains(missing_scope), "{kept}");
	assert!(kept.contains("already holds tables"), "{kept}");
}
