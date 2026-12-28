//! Consumer regressions for the framework fixes required by this migration.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use reinhardt::db::associations::ForeignKeyField;
use reinhardt::db::migrations::{FilesystemSource, MigrationSource};
use reinhardt::model;
use reinhardt::query::{
	Alias, ColumnDef, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr,
};
use reinhardt::test::fixtures::temp_dir;
use rstest::{fixture, rstest};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tempfile::TempDir;
use uuid::Uuid;

#[allow(unused_imports)]
use aidash_server_test_support::framework_serializers as serializers;
use reinhardt::rest::openapi::ToSchema;
use serializers::Metadata;

#[model(app_label = "upgrade_probe", table_name = "upgrade_parents")]
#[derive(Serialize, Deserialize)]
struct Parent {
	#[field(primary_key = true, max_length = 255)]
	id: String,
}

#[model(app_label = "upgrade_probe", table_name = "upgrade_children")]
#[derive(Serialize, Deserialize)]
struct Child {
	#[field(primary_key = true)]
	id: Uuid,
	#[rel(foreign_key, null = true)]
	parent: ForeignKeyField<Parent>,
}

#[fixture]
fn child_id() -> Uuid {
	Uuid::from_u128(1)
}

#[fixture]
fn long_migration(temp_dir: TempDir) -> TempDir {
	let directory = temp_dir.path().join("probe");
	std::fs::create_dir(&directory).unwrap();
	let mut source = String::from(
		"// reinhardt-migration-source: 1\nuse reinhardt::db::migrations::prelude::*;\n\
		 pub fn migration() -> Migration { Migration::new(\"0001_initial\", \"probe\")",
	);
	for _ in 0..256 {
		// These statements are parsed, never applied to a database.
		source.push_str(
			".add_operation(Operation::RunSQL { sql: \"SELECT 1\".to_string(), reverse_sql: None })",
		);
	}
	source.push_str(".atomic(true).with_initial(None).state_only(false).database_only(false) }");
	std::fs::write(directory.join("0001_initial.rs"), source).unwrap();
	temp_dir
}

use reinhardt::test::fixtures::postgres_container;
use reinhardt::test::testcontainers::{ContainerAsync, GenericImage};
use sqlx::PgPool;
use std::sync::Arc;

#[rstest]
#[case::plain(false)]
#[case::line_comment(true)]
#[tokio::test]
async fn custom_lease_predicates_preserve_target_isolation(
	#[future] postgres_container: (ContainerAsync<GenericImage>, Arc<PgPool>, u16, String),
	#[case] comment: bool,
) {
	// Arrange: an older unleased neighbor must never replace the requested Run.
	let (_container, pool, _, _) = postgres_container.await;
	let target = Uuid::from_u128(2);
	let predicate = if comment {
		"lease_until IS NULL OR lease_until <= CURRENT_TIMESTAMP -- lease deadline"
	} else {
		"lease_until IS NULL OR lease_until <= CURRENT_TIMESTAMP"
	};
	let query = Query::select()
		.column("id")
		.from("task_executions")
		.and_where(Expr::col("control").ne("PAUSED"))
		.and_where(Expr::cust(predicate))
		.and_where(Expr::col("id").eq(Expr::value(target)))
		.to_string(PostgresQueryBuilder);
	let fixtures = "WITH task_executions(id, control, lease_until) AS (VALUES \
        ('00000000-0000-0000-0000-000000000001'::uuid, 'RUNNING', NULL::timestamptz), \
        ('00000000-0000-0000-0000-000000000002'::uuid, 'RUNNING', NULL::timestamptz)) ";

	// Act
	let ids = sqlx::query_scalar::<_, Uuid>(&format!("{fixtures}{query}"))
		.fetch_all(pool.as_ref())
		.await
		.unwrap();

	// Assert
	assert_eq!(ids, vec![target]);
}
