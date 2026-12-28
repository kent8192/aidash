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
