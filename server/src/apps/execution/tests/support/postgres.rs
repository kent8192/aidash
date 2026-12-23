//! PostgreSQL fixture with the same JSON Schema extension as production.
use reinhardt::query::QueryStatementBuilder as _;
#[path = "workload_pki.rs"]
pub(crate) mod pki;
use reinhardt::test::testcontainers::{
	ContainerAsync, GenericImage, ImageExt,
	core::{IntoContainerPort, WaitFor},
	runners::AsyncRunner,
};
use rstest::fixture;
use sqlx::{ConnectOptions, Connection, PgPool};
use std::path::Path;
use std::{sync::Arc, time::Duration};
#[derive(Debug)]
pub struct CertifiedPostgres {
	#[allow(dead_code)] // Holding the guard also owns cleanup in tests without a restart.
	pub container: ContainerAsync<GenericImage>,
	_certificates: tempfile::TempDir,
}
pub type PostgresInstance = (CertifiedPostgres, Arc<PgPool>, u16, String);
pub type PostgresFuture =
	std::pin::Pin<Box<dyn std::future::Future<Output = PostgresInstance> + Send>>;

fn restart_port() -> std::net::TcpListener {
	// Preserve the restart mapping outside the ephemeral outbound connection range.
	(0..128)
		.find_map(|_| {
			let port = 10_000 + (uuid::Uuid::new_v4().as_u128() % 20_000) as u16;
			std::net::TcpListener::bind(("0.0.0.0", port)).ok()
		})
		.expect("reserve an available PostgreSQL fixture listener port")
}

#[fixture]
pub fn postgres_container(#[default(false)] keep_port: bool) -> PostgresFuture {
	Box::pin(async move { start_with_certificates(pki::provision(), keep_port).await })
}

pub(crate) async fn start_with_certificates(
	certificates: tempfile::TempDir,
	keep_port: bool,
) -> PostgresInstance {
	let files = certificates.path().join("postgres");
	let hba = "local all all trust\nhostssl all all all cert clientname=DN map=workloads\nhost all all all reject\n";
	let ident = concat!(
		"workloads \"CN=fixture-admin\" aidash\n",
		"workloads \"CN=migration\" aidash_owner\n",
		"workloads \"CN=server\" aidash_server\n",
		"workloads \"CN=worker,OU=default\" aidash_worker\n",
		"workloads \"CN=egress-gateway,OU=default\" aidash_egress\n",
		"workloads \"CN=preview-gateway,OU=default\" aidash_preview\n",
		"workloads \"CN=memory-recovery,OU=default\" aidash_memory_recovery\n",
		"workloads \"CN=activity,OU=default\" aidash_observer\n",
		"workloads CN=schema_probe schema_probe\nworkloads CN=member_probe member_probe\nworkloads CN=grant_probe grant_probe\nworkloads CN=scoped_fixture scoped_fixture\n"
	);
	let mut image = GenericImage::new("aidash-orm-test-postgres", "17-pg-jsonschema-0.3.4")
            .with_exposed_port(5432.tcp())
            .with_wait_for(WaitFor::message_on_stderr("listening on IPv4 address \"0.0.0.0\", port 5432"))
            .with_entrypoint("/bin/sh")
            .with_cmd(["-ec", "chown postgres /tmp/ca.pem /tmp/tls.crt /tmp/tls.key /tmp/hba /tmp/ident && chmod 644 /tmp/ca.pem /tmp/tls.crt /tmp/hba /tmp/ident && chmod 600 /tmp/tls.key && exec aidash-postgres-entrypoint postgres -c max_connections=400 -c max_worker_processes=256 -c ssl=on -c ssl_ca_file=/tmp/ca.pem -c ssl_cert_file=/tmp/tls.crt -c ssl_key_file=/tmp/tls.key -c hba_file=/tmp/hba -c ident_file=/tmp/ident -c log_lock_waits=on -c deadlock_timeout=1s"])
            .with_env_var("POSTGRES_USER", ADMIN).with_env_var("POSTGRES_DB", "aidash")
            .with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
            .with_copy_to("/tmp/hba", hba.as_bytes().to_vec()).with_copy_to("/tmp/ident", ident.as_bytes().to_vec())
            .with_startup_timeout(Duration::from_secs(120));
	for name in ["ca.pem", "tls.key", "tls.crt"] {
		image = image.with_copy_to(format!("/tmp/{name}"), files.join(name));
	}
	if keep_port {
		image = image.with_mapped_port(restart_port().local_addr().unwrap().port(), 5432.tcp());
	}
	let container = image.start().await.unwrap();
	let port = container.get_host_port_ipv4(5432).await.unwrap();
	let url = pki::database_url(
		reqwest::Url::parse(&format!("postgres://127.0.0.1:{port}/aidash")).unwrap(),
		certificates.path(),
		ADMIN,
	);
	let pool = tokio::time::timeout(Duration::from_secs(30), async {
		loop {
			if let Ok(pool) = PgPool::connect(&url).await {
				break pool;
			}
			tokio::time::sleep(Duration::from_millis(100)).await;
		}
	})
	.await
	.expect("certificate-authenticated fixture PostgreSQL readiness");
	sqlx::raw_sql(include_str!(
		"../../../../../../deploy/postgres/workload-roles.sql"
	))
	.execute(&pool)
	.await
	.unwrap();
	(
		CertifiedPostgres {
			container,
			_certificates: certificates,
		},
		Arc::new(pool),
		port,
		url,
	)
}

/// The container's bootstrap superuser, used only to provision fixtures.
pub const ADMIN: &str = "aidash";
/// The owner login that runs migrations and owns every table (#262).
pub const OWNER: &str = "aidash_owner";
/// The server login, which row-level security binds and which holds only DML.
pub const SERVER: &str = "aidash_server";

/// Logins to one fixture database, provisioned like a deployment's.
#[allow(dead_code)] // Shared integration binaries use different fixture constructors.
#[derive(Clone, Debug)]
pub struct FixtureDatabase {
	pub owner_url: String,
	pub server_url: String,
}

/// The same database URL with another login.
#[allow(dead_code)]
pub fn with_login(url: &str, user: &str) -> String {
	let url = reqwest::Url::parse(url).unwrap();
	let certificate = url
		.query_pairs()
		.find(|(key, _)| key == "sslcert")
		.expect("fixture database URL includes a client certificate")
		.1
		.into_owned();
	// Pools reconstruct their URL with SQLx's display prefix on file inputs.
	let file = Path::new(certificate.strip_prefix("file: ").unwrap_or(&certificate));
	pki::database_url(url, file.parent().unwrap().parent().unwrap(), user)
}

/// Whether a fixture database runs PGroonga with crash-safe recovery, as every
/// deployment does.
#[allow(dead_code)] // Shared integration binaries use different fixture constructors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PgroongaRecovery {
	CrashSafe,
	/// Each crash-safe database keeps one PGroonga flush worker until it is
	/// dropped. A container that keeps every database runs out of worker slots,
	/// and the next `CREATE EXTENSION pgroonga` then waits forever (#381).
	Off,
}

/// Create a database owned by the owner role, with the administrator's
/// extensions and the server role's default privileges, before any migration.
///
/// Role and database administration have no Reinhardt Query builder; this is
/// fixture DDL issued as the container's superuser. Default privileges are
/// per database and apply only to objects created afterwards.
#[allow(dead_code)]
pub async fn prepare_database(
	admin_url: &str,
	database: &str,
	recovery: PgroongaRecovery,
) -> FixtureDatabase {
	assert!(
		database
			.bytes()
			.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
	);
	let admin = sqlx::postgres::PgPoolOptions::new()
		.max_connections(1)
		.connect(admin_url)
		.await
		.unwrap();
	sqlx::raw_sql(&format!("CREATE DATABASE {database} OWNER {}", OWNER))
		.execute(&admin)
		.await
		.unwrap();
	if recovery == PgroongaRecovery::Off {
		sqlx::raw_sql(&format!(
			"ALTER DATABASE {database} SET pgroonga.enable_crash_safe = off"
		))
		.execute(&admin)
		.await
		.unwrap();
	}
	admin.close().await;
	let mut url = reqwest::Url::parse(admin_url).unwrap();
	url.set_path(database);
	let admin_url = url.to_string();
	let admin = sqlx::postgres::PgPoolOptions::new()
		.max_connections(1)
		.connect(&admin_url)
		.await
		.unwrap();
	// Group membership is cluster-wide; default ACLs must be set in each database.
	sqlx::raw_sql("CREATE EXTENSION pg_jsonschema WITH SCHEMA public; CREATE EXTENSION vector; ALTER DEFAULT PRIVILEGES FOR ROLE aidash_owner GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO aidash_server; ALTER DEFAULT PRIVILEGES FOR ROLE aidash_owner GRANT USAGE, SELECT ON SEQUENCES TO aidash_dml")
		.execute(&admin).await.unwrap();
	prepare_pgroonga(&admin).await;
	admin.close().await;
	FixtureDatabase {
		owner_url: with_login(&admin_url, OWNER),
		server_url: with_login(&admin_url, SERVER),
	}
}

/// A small pool on the same database as the owner, for fixture-only DDL such
/// as fault injection. The server role cannot change the schema.
#[allow(dead_code)]
pub async fn owner_pool(pool: &PgPool) -> PgPool {
	login_pool(pool, OWNER).await
}

/// A small pool on the same database as the container's superuser, for
/// fixture-only instrumentation that even the owner cannot install.
#[allow(dead_code)]
pub async fn admin_pool(pool: &PgPool) -> PgPool {
	login_pool(pool, ADMIN).await
}

async fn login_pool(pool: &PgPool, login: &str) -> PgPool {
	let url = with_login(pool.connect_options().to_url_lossy().as_str(), login);
	sqlx::postgres::PgPoolOptions::new()
		.max_connections(2)
		.connect(&url)
		.await
		.unwrap()
}

/// PGroonga's per-database crash-safe worker starts asynchronously on first use.
/// Only its documented preparing state is retryable; permanent errors surface.
#[allow(dead_code)] // Shared integration binaries use different migration constructors.
pub async fn apply_migrations(
	connection: reinhardt::db::backends::DatabaseConnection,
	migrations: &[reinhardt::db::migrations::Migration],
) {
	let pool = connection.clone().into_postgres().unwrap();
	prepare_pgroonga(&pool).await;
	let started = std::time::Instant::now();
	loop {
		match reinhardt::db::migrations::executor::DatabaseMigrationExecutor::new(
			connection.clone(),
		)
		.apply_migrations(migrations)
		.await
		{
			Ok(_) => {
				sqlx::raw_sql(include_str!(
					"../../../../../../deploy/postgres/gateway-grants.sql"
				))
				.execute(&pool)
				.await
				.unwrap();
				return;
			}
			Err(error)
				if error
					.to_string()
					.contains("pgroonga_crash_safer is preparing")
					&& started.elapsed() < Duration::from_secs(30) =>
			{
				// PGroonga remembers a failed initialization in that backend.
				// Retry on fresh sessions rather than reusing a poisoned pool slot.
				let pool = connection.clone().into_postgres().unwrap();
				for _ in 0..pool.size() {
					pool.acquire()
						.await
						.unwrap()
						.detach()
						.close()
						.await
						.unwrap();
				}
				tokio::time::sleep(Duration::from_millis(100)).await;
			}
			Err(error) => panic!("apply native migrations to the isolated database: {error}"),
		}
	}
}

/// Create PGroonga if it is missing, then flush its initial catalog.
async fn prepare_pgroonga(pool: &PgPool) {
	// Extension creation commits before the first PGroonga feature starts its
	// per-database recovery worker. Flush its initial catalog before another
	// backend opens the database for index DDL, following
	// https://pgroonga.github.io/reference/modules/pgroonga-crash-safer.html.
	// CREATE EXTENSION is administrative fixture DDL unsupported by SeaQuery.
	let probe = reinhardt::query::Query::select()
		.expr(reinhardt::query::SimpleExpr::FunctionCall(
			reinhardt::query::IntoIden::into_iden("pgroonga_command"),
			vec![reinhardt::query::Expr::value("io_flush").into()],
		))
		.to_string(reinhardt::query::PostgresQueryBuilder);
	let started = std::time::Instant::now();
	loop {
		let mut session = pool.acquire().await.unwrap().detach();
		let result = async {
			sqlx::query("CREATE EXTENSION IF NOT EXISTS pgroonga")
				.execute(&mut session)
				.await?;
			sqlx::query(&probe).execute(&mut session).await?;
			Ok::<(), sqlx::Error>(())
		}
		.await;
		session.close().await.unwrap();
		match result {
			Ok(()) => break,
			Err(error)
				if error
					.to_string()
					.contains("pgroonga_crash_safer is preparing")
					&& started.elapsed() < Duration::from_secs(30) =>
			{
				tokio::time::sleep(Duration::from_millis(100)).await;
			}
			Err(error) => panic!("initialize fixture PGroonga recovery worker: {error}"),
		}
	}
}
