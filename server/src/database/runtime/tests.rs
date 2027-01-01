//! What a process gets when it opens its pools, and which logins never get one.
use super::*;
use crate::database::{
	fixture::PoolFixture as _,
	native::query_scalar,
	scope::DatabaseScope,
	test_database::{DatabaseFixture, database, pool_of, with_login},
};
use aidash_test_infra::{
	isolated::isolated_process,
	postgres::{PostgresDurability, database_admin_url, pki, start_with_durability},
};
use reinhardt::query::{
	Expr, IntoIden as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _, SimpleExpr,
};
use rstest::rstest;
use sqlx::{Connection as _, PgConnection};

/// Asks PostgreSQL for the answer of one of its functions.
fn answer(function: &'static str, arguments: Vec<SimpleExpr>) -> String {
	Query::select()
		.expr(SimpleExpr::FunctionCall(function.into_iden(), arguments))
		.to_string(PostgresQueryBuilder)
}

async fn login(pool: &Pool) -> String {
	let login = Query::select()
		.expr(Expr::cust("session_user::text"))
		.to_string(PostgresQueryBuilder);
	query_scalar(&login)
		.scalar_one(pool.in_scope(&DatabaseScope::Global))
		.await
		.unwrap()
}

/// The replicas plan more connections here than PostgreSQL has. That is worth a warning
/// and no reason to stay down.
#[tokio::test]
async fn a_process_splits_its_connection_budget_between_its_pools() {
	if !isolated_process(&[
		("AIDASH_DATABASE_CONNECTION_BUDGET", "16"),
		("AIDASH_DATABASE_CONNECTION_REPLICAS", "1000"),
	])
	.await
	{
		return;
	}
	// Arrange
	let db = database().await;

	// Act
	let pools = ProcessPools::connect(&db.url).await.unwrap();

	// Assert: with the connection of the disposal observer they are the 16.
	let pools = [pools.work, pools.control, pools.recovery];
	assert_eq!(pools.each_ref().map(|pool| pool.usage().max), [10, 2, 3]);
	for pool in &pools {
		assert_eq!(login(pool).await, "aidash_server");
		pool.close().await;
	}
}

/// The chart reserves eight connections for a replica of the gateway.
#[rstest]
#[tokio::test]
async fn an_egress_gateway_keeps_to_the_connections_reserved_for_it(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let pool = connect_egress(&with_login(&db.url, "aidash_egress"))
		.await
		.unwrap();
	assert_eq!(pool.usage().max, 8);
	assert_eq!(login(&pool).await, "aidash_egress");
	pool.close().await;
}

#[rstest]
#[tokio::test]
async fn a_url_that_names_its_connections_keeps_the_name(#[future] database: DatabaseFixture) {
	// Arrange
	let db = database.await;
	let mut url = reqwest::Url::parse(&db.url).unwrap();
	url.query_pairs_mut()
		.append_pair("application_name", "nightly-report");

	// Act
	let connection = connect(url.as_str(), 1).await.unwrap();

	// Assert: a transaction adds what it is for behind the name.
	let pool = Pool::from(connection.into_postgres().unwrap());
	let setting = answer(
		"current_setting",
		vec![Expr::value("application_name").into()],
	);
	let name: String = query_scalar(&setting)
		.scalar_one(pool.in_scope(&DatabaseScope::Global))
		.await
		.unwrap();
	assert_eq!(name.split('|').next(), Some("nightly-report"), "{name}");
	pool.close().await;
}

/// PostgreSQL's own answer reaches the operator, not only that no pool opened.
#[rstest]
#[tokio::test]
async fn a_pool_for_a_missing_database_reports_what_postgresql_answered(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let missing = database_admin_url(&db.url, "aidash_missing");
	let refused = connect(&missing, 1).await.err().expect("no such database");
	assert!(refused.has_database_code("3D000"), "{refused}");
}

#[rstest]
#[tokio::test]
async fn a_connection_that_died_while_idle_is_not_handed_out(#[future] database: DatabaseFixture) {
	// Arrange
	let db = database.await;
	let mut admin = PgConnection::connect(&db.admin_url).await.unwrap();
	let mut terminate = async |backend: i32| {
		let terminate = answer(
			"pg_terminate_backend",
			vec![Expr::value(backend).into(), Expr::value(5000_i64).into()],
		);
		let ended: bool = sqlx::query_scalar(&terminate)
			.fetch_one(&mut admin)
			.await
			.unwrap();
		assert!(ended);
	};
	let own_backend = answer("pg_backend_pid", vec![]);

	// Act + Assert: the check before a borrow keeps a live connection and drops a dead one.
	let mut idle = PgConnection::connect(&db.url).await.unwrap();
	assert!(run_before_acquire(&mut idle, Duration::ZERO).await.unwrap());
	let backend: i32 = sqlx::query_scalar(&own_backend)
		.fetch_one(&mut idle)
		.await
		.unwrap();
	terminate(backend).await;
	assert!(!run_before_acquire(&mut idle, Duration::ZERO).await.unwrap());

	// So the next borrower of a pool with a single connection never sees the failure.
	let pool = pool_of(&db, "aidash_server", 1).await;
	let ask = async || {
		query_scalar::<i32>(&own_backend)
			.scalar_one(pool.in_scope(&DatabaseScope::Global))
			.await
			.unwrap()
	};
	let first = ask().await;
	terminate(first).await;
	assert_ne!(ask().await, first);
	pool.close().await;
}

/// Row-level security binds only a login without any of these. Roles belong to the whole
/// server, so the test has one of its own.
#[tokio::test]
async fn a_login_that_could_bypass_row_level_security_opens_no_pool() {
	// Arrange: a login with nothing but the right to connect, on a database of this release.
	let (_server, admin, _, admin_url) =
		start_with_durability(pki::provision(), false, PostgresDurability::Fast).await;
	// Roles, grants, functions and the schema probes are DDL that Reinhardt Query cannot express.
	let run = async |sql: &str| {
		sqlx::raw_sql(sql).execute(&*admin).await.unwrap();
	};
	run("CREATE ROLE schema_probe LOGIN; \
		 CREATE ROLE member_probe; \
		 CREATE TABLE reinhardt_migrations (id serial PRIMARY KEY, app text, name text); \
		 GRANT SELECT ON reinhardt_migrations TO PUBLIC")
	.await;
	let newest = Query::insert()
		.into_table("reinhardt_migrations")
		.columns(["app", "name"])
		.values_panic(["workspaces", "0001_workspace_scope"])
		.to_string(PostgresQueryBuilder);
	sqlx::query(&newest).execute(&*admin).await.unwrap();
	let url = with_login(&admin_url, "schema_probe");
	let accepted = async || {
		let connection = connect(&url, 1).await.unwrap();
		connection.into_postgres().unwrap().close().await;
	};
	accepted().await;

	for (grant, revoke, reason) in [
		(
			"GRANT member_probe TO schema_probe; ALTER ROLE schema_probe SET role = 'member_probe'",
			"ALTER ROLE schema_probe RESET role; REVOKE member_probe FROM schema_probe",
			"starts as another role",
		),
		(
			"ALTER ROLE schema_probe SUPERUSER",
			"ALTER ROLE schema_probe NOSUPERUSER",
			"is a superuser",
		),
		(
			"ALTER ROLE schema_probe BYPASSRLS",
			"ALTER ROLE schema_probe NOBYPASSRLS",
			"has BYPASSRLS",
		),
		(
			"ALTER ROLE schema_probe REPLICATION",
			"ALTER ROLE schema_probe NOREPLICATION",
			"has REPLICATION",
		),
		(
			"ALTER ROLE member_probe BYPASSRLS; GRANT member_probe TO schema_probe",
			"REVOKE member_probe FROM schema_probe; ALTER ROLE member_probe NOBYPASSRLS",
			"can SET ROLE to a superuser, BYPASSRLS or REPLICATION role",
		),
		(
			"GRANT pg_read_server_files TO schema_probe",
			"REVOKE pg_read_server_files FROM schema_probe",
			"is a member of a role that reaches the server's files or programs",
		),
		(
			"DO $$ BEGIN EXECUTE format('ALTER DATABASE %I OWNER TO schema_probe', \
			 current_database()); END $$",
			"DO $$ BEGIN EXECUTE format('ALTER DATABASE %I OWNER TO aidash_owner', \
			 current_database()); END $$",
			"owns the database",
		),
		(
			"CREATE SCHEMA probe AUTHORIZATION schema_probe",
			"DROP SCHEMA probe",
			"owns a schema",
		),
		(
			"CREATE SEQUENCE numbers; ALTER SEQUENCE numbers OWNER TO schema_probe",
			"DROP SEQUENCE numbers",
			"owns database objects",
		),
		(
			"CREATE FUNCTION probe() RETURNS int LANGUAGE sql AS 'SELECT 1'; \
			 ALTER FUNCTION probe() OWNER TO schema_probe",
			"DROP FUNCTION probe()",
			"owns database functions",
		),
		// Through a role it may switch to, as well as directly.
		(
			"GRANT CREATE ON SCHEMA public TO member_probe; GRANT member_probe TO schema_probe",
			"REVOKE member_probe FROM schema_probe; REVOKE CREATE ON SCHEMA public FROM member_probe",
			"can create schemas or objects",
		),
		(
			"GRANT TRUNCATE ON reinhardt_migrations TO schema_probe",
			"REVOKE TRUNCATE ON reinhardt_migrations FROM schema_probe",
			"can truncate tables or create triggers on them",
		),
	] {
		// Act
		run(grant).await;
		let refused = connect(&url, 1).await.err();
		run(revoke).await;

		// Assert
		let expected = format!("the server's database login {reason}, so");
		assert!(
			matches!(&refused, Some(Error::Invalid(message)) if message.starts_with(&expected)),
			"{reason}: {refused:?}"
		);
	}
	// Each privilege alone was the reason.
	accepted().await;
	admin.close().await;
}
