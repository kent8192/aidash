//! Consumer regressions for the framework fixes required by this migration.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use reinhardt::query::{Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder};
use reinhardt::test::fixtures::postgres_container;
use reinhardt::test::testcontainers::{ContainerAsync, GenericImage};
use rstest::rstest;
use sqlx::PgPool;
use std::sync::Arc;
use uuid::Uuid;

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
