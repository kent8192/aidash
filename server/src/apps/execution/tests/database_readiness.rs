//! Exercise database authentication modes and container startup against PostgreSQL 17.
use super::native_database::postgres_container;
use aidash_domain::workload::DatabaseAuthMode;
use aidash_server::database::workload::{CheckedSessionAuth, check_with_auth};
use rstest::rstest;

#[rstest]
#[tokio::test]
async fn cloud_sql_iam_and_local_session_checks_verify_principal_and_aidash_role(
	#[future] postgres_container: super::native_database::PostgresInstance,
) {
	let (_container, pool, _, admin_url) = postgres_container.await;
	let mut conn = pool.acquire().await.unwrap().detach();

	// Local mode verifies the authenticated session user without requiring Cloud SQL IAM markers.
	check_with_auth(
		&mut conn,
		&CheckedSessionAuth {
			mode: DatabaseAuthMode::Local,
			expected_user: "aidash".into(),
			expected_role: None,
		},
	)
	.await
	.unwrap();
	assert!(
		check_with_auth(
			&mut conn,
			&CheckedSessionAuth {
				mode: DatabaseAuthMode::Local,
				expected_user: "wrong_user".into(),
				expected_role: None,
			},
		)
		.await
		.is_err()
	);

	// Cloud SQL IAM mode refuses sessions lacking `cloudsqliamserviceaccount` membership
	// or lacking the expected Aidash workload role.
	let server_url = super::native_database::with_login(&admin_url, "aidash_server");
	let server_pool = sqlx::postgres::PgPoolOptions::new()
		.max_connections(1)
		.connect(&server_url)
		.await
		.unwrap();
	let mut server_conn = server_pool.acquire().await.unwrap().detach();
	assert!(
		check_with_auth(
			&mut server_conn,
			&CheckedSessionAuth {
				mode: DatabaseAuthMode::CloudSqlIam,
				expected_user: "aidash_server".into(),
				expected_role: Some("aidash_server".into()),
			},
		)
		.await
		.is_err(),
		"non-IAM role without cloudsqliamserviceaccount must be rejected"
	);

	sqlx::raw_sql("CREATE ROLE cloudsqliamserviceaccount NOLOGIN; GRANT cloudsqliamserviceaccount TO aidash_server;")
		.execute(pool.as_ref())
		.await
		.unwrap();
	check_with_auth(
		&mut server_conn,
		&CheckedSessionAuth {
			mode: DatabaseAuthMode::CloudSqlIam,
			expected_user: "aidash_server".into(),
			expected_role: Some("aidash_server".into()),
		},
	)
	.await
	.unwrap();
	assert!(
		check_with_auth(
			&mut server_conn,
			&CheckedSessionAuth {
				mode: DatabaseAuthMode::CloudSqlIam,
				expected_user: "aidash_server".into(),
				expected_role: Some("aidash_runner".into()),
			},
		)
		.await
		.is_err(),
		"IAM session missing the expected Aidash role must be rejected"
	);
}


/// Restrictive host umask (077) copies `0600` root-owned certificates into the
/// container; `aidash-postgres-entrypoint` drops privileges to `postgres`, so
/// startup must grant `postgres` read access to every copied TLS/config file
/// (#1705).
#[tokio::test]
async fn postgres_container_starts_with_0600_host_certificates() {
	let certificates = super::native_database::postgres::pki::provision();
	let postgres_dir = certificates.path().join("postgres");
	#[cfg(unix)]
	{
		use std::os::unix::fs::PermissionsExt;
		std::fs::set_permissions(&postgres_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
		for name in ["ca.pem", "tls.key", "tls.crt"] {
			std::fs::set_permissions(
				postgres_dir.join(name),
				std::fs::Permissions::from_mode(0o600),
			)
			.unwrap();
		}
	}
	let (_container, pool, _, _) =
		super::native_database::postgres::start_with_certificates(certificates, false).await;
	let ssl_enabled: bool =
		sqlx::query_scalar("SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()")
			.fetch_one(pool.as_ref())
			.await
			.unwrap();
	assert!(ssl_enabled);
}
