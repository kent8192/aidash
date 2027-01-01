use super::*;
use aidash_test_infra::{
	container_owner::owned_image, isolated::isolated_process, postgres::database_admin_url,
};
use reinhardt::{
	query::prelude::{
		Expr, PostgresQueryBuilder, Query, QueryBuilder as _, QueryStatementBuilder as _,
		RoleAttribute,
	},
	test::testcontainers::{
		GenericImage, ImageExt as _,
		core::{IntoContainerPort as _, WaitFor},
		runners::AsyncRunner as _,
	},
};
use sqlx::PgPool;

async fn create_login(admin: &PgPool, name: &str) {
	let role = Query::create_role()
		.role(name)
		.attribute(RoleAttribute::Login);
	let (sql, _) = PostgresQueryBuilder.build_create_role(&role);
	sqlx::query(&sql).execute(admin).await.unwrap();
}

/// The answer to a yes-or-no question about the catalog.
async fn holds(database: &PgPool, question: String) -> bool {
	let sql = Query::select()
		.expr(Expr::cust(question))
		.to_string(PostgresQueryBuilder);
	sqlx::query_scalar(&sql).fetch_one(database).await.unwrap()
}

async fn is_member(database: &PgPool, user: &str, role: &str) -> bool {
	holds(
		database,
		format!("pg_has_role('{user}', '{role}', 'MEMBER')"),
	)
	.await
}

async fn may_connect(database: &PgPool, user: &str) -> bool {
	holds(
		database,
		format!("has_database_privilege('{user}', current_database(), 'CONNECT')"),
	)
	.await
}

/// Whether `grantee` gets `privilege` on every object of this kind that `creator` makes.
async fn inherits(
	database: &PgPool,
	creator: &str,
	kind: char,
	grantee: &str,
	privilege: &str,
) -> bool {
	holds(
		database,
		format!(
			"EXISTS (SELECT 1 FROM pg_default_acl d CROSS JOIN LATERAL aclexplode(d.defaclacl) a \
			 WHERE d.defaclrole = '{creator}'::regrole AND d.defaclobjtype = '{kind}' \
			 AND a.grantee = '{grantee}'::regrole AND a.privilege_type = '{privilege}')"
		),
	)
	.await
}

/// Roles belong to the whole server, so the test has one of its own. The shared fixture has
/// no pgvector, which the setup installs, and has the roles already.
#[tokio::test]
async fn an_environment_gets_its_roles_and_keeps_every_other_principal_out() {
	// Arrange: the users that a Cloud SQL instance would already have, and one of another
	// Environment.
	const KEYS: [(&str, &str, &str); 10] = [
		("owner", "ops\"team@example.com", "aidash_owner"),
		("migration", "migration@example.iam", "aidash_owner"),
		("server", "server@example.iam", "aidash_server"),
		("worker", "worker@example.iam", "aidash_worker"),
		("egress", "egress@example.iam", "aidash_egress"),
		("preview", "preview@example.iam", "aidash_preview"),
		("runner", "runner@example.iam", "aidash_runner"),
		(
			"memory_recovery",
			"rec-1@example.iam",
			"aidash_memory_recovery",
		),
		(
			"memoryRecovery",
			"rec-2@example.iam",
			"aidash_memory_recovery",
		),
		(
			"memoryRecoveryPrune",
			"prune@example.iam",
			"aidash_memory_recovery",
		),
	];
	const STRANGER: &str = "neighbour@example.iam";
	if !isolated_process(&[("REINHARDT_WORKLOAD__DATABASE_AUTH_MODE", "local")]).await {
		return;
	}
	let image = GenericImage::new("aidash-orm-test-postgres", "17-pgvector-0.8.7")
		.with_exposed_port(5432.tcp())
		.with_wait_for(WaitFor::message_on_stderr(
			"listening on IPv4 address \"0.0.0.0\", port 5432",
		))
		.with_env_var("POSTGRES_USER", "aidash")
		.with_env_var("POSTGRES_DB", "environment_a")
		.with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust");
	let server = owned_image(image).start().await.unwrap();
	let port = server.get_host_port_ipv4(5432).await.unwrap();
	let superuser = format!("postgres://aidash@127.0.0.1:{port}/environment_a");
	let database = PgPool::connect(&superuser).await.unwrap();
	for (_, user, _) in KEYS {
		create_login(&database, user).await;
	}
	create_login(&database, STRANGER).await;

	// Act and assert: what cannot be done is refused by name.
	let absent = database_admin_url(&superuser, "no_such_database");
	let long = format!("server={}", "u".repeat(257));
	for (url, mappings, reason) in [
		(
			"not a url",
			vec![],
			"invalid superuser database URL".to_owned(),
		),
		(
			"https://db.example.com/aidash",
			vec![],
			"invalid PostgreSQL database URL".to_owned(),
		),
		(
			"postgres:aidash",
			vec![],
			"invalid PostgreSQL database URL".to_owned(),
		),
		(
			absent.as_str(),
			vec![],
			"could not connect using the superuser database URL".to_owned(),
		),
		(
			superuser.as_str(),
			vec!["server"],
			"invalid --iam-role-map entry; expected <role>=<iam_user>".to_owned(),
		),
		(
			superuser.as_str(),
			vec!["admin=server@example.iam"],
			"unknown role key in --iam-role-map".to_owned(),
		),
		(
			superuser.as_str(),
			vec!["server="],
			"invalid IAM database username in --iam-role-map".to_owned(),
		),
		(
			superuser.as_str(),
			vec!["server=two words"],
			"invalid IAM database username in --iam-role-map".to_owned(),
		),
		(
			superuser.as_str(),
			vec![long.as_str()],
			"invalid IAM database username in --iam-role-map".to_owned(),
		),
		// The first mapping is good, and goes with the second.
		(
			superuser.as_str(),
			vec!["server=server@example.iam", "worker=nobody@example.iam"],
			"could not grant aidash_worker to IAM principal".to_owned(),
		),
	] {
		let refusal = provision(url, mappings.iter().copied()).await.unwrap_err();
		assert_eq!(
			refusal.to_string(),
			format!("Execution error: {reason}"),
			"{mappings:?}"
		);
	}
	// None of them left a role behind.
	let ours = "EXISTS (SELECT 1 FROM pg_roles WHERE starts_with(rolname, 'aidash_'))";
	assert!(!holds(&database, ours.to_owned()).await);

	// Without principals, the database stays open to whoever the server lets in.
	provision(&superuser, []).await.unwrap();
	let extensions =
		"(SELECT count(*) FROM pg_extension WHERE extname IN ('pg_trgm', 'vector')) = 2";
	assert!(holds(&database, extensions.to_owned()).await);
	assert!(may_connect(&database, STRANGER).await);
	assert!(may_connect(&database, "aidash_server").await);

	// With them, each gets its role, and only they may connect.
	let mappings = KEYS.map(|(key, user, _)| format!("{key}={user}"));
	provision(&superuser, mappings.iter().map(String::as_str))
		.await
		.unwrap();
	for (key, user, role) in KEYS {
		assert!(is_member(&database, user, role).await, "{key}");
		assert!(may_connect(&database, user).await, "{key}");
	}
	assert!(!is_member(&database, "server@example.iam", "aidash_owner").await);
	assert!(!is_member(&database, "worker@example.iam", "aidash_server").await);
	for outsider in [
		STRANGER,
		"aidash_server",
		"aidash_worker",
		"aidash_runner",
		"aidash_dml",
	] {
		assert!(!may_connect(&database, outsider).await, "{outsider}");
	}

	// What a mapped migration principal creates is open to the server as the owner's is.
	let owner = "migration@example.iam";
	let quoted = format!("\"{owner}\"");
	for privilege in ["SELECT", "INSERT", "UPDATE", "DELETE"] {
		assert!(inherits(&database, &quoted, 'r', "aidash_server", privilege).await);
		assert!(!inherits(&database, &quoted, 'r', "aidash_dml", privilege).await);
	}
	assert!(inherits(&database, &quoted, 'S', "aidash_dml", "USAGE").await);
	assert!(!inherits(&database, &quoted, 'S', "aidash_server", "USAGE").await);

	// A second run finds everything in place.
	provision(&superuser, mappings.iter().map(String::as_str))
		.await
		.unwrap();
	assert!(!may_connect(&database, STRANGER).await);
	database.close().await;
}
