//! PostgreSQL fixtures with the same extensions and mTLS roles as production (ADR 0263).
pub use crate::workload_pki as pki;
use reinhardt::query::QueryStatementBuilder as _;
use reinhardt::test::testcontainers::{
	ContainerAsync, GenericImage, ImageExt,
	core::{IntoContainerPort, Mount, WaitFor},
	runners::AsyncRunner,
};
use rstest::fixture;
use sqlx::{ConnectOptions, Connection, PgPool};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, mpsc};
use std::time::Duration;
use tokio::sync::OnceCell;

/// Durability profile for a fixture PostgreSQL container.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PostgresDurability {
	/// Non-durable in-memory container (`fsync=off`, `synchronous_commit=off`,
	/// `full_page_writes=off`, `tmpfs` PGDATA) used for fast template-cloned tests.
	Fast,
	/// Production-like durable container for migration, crash-recovery, and restart tests.
	Durable,
}

#[derive(Debug)]
pub struct CertifiedPostgres {
	#[allow(dead_code)] // Holding the guard also owns cleanup in tests without a restart.
	pub container: ContainerAsync<GenericImage>,
	pki_dir: PathBuf,
	_owned_certificates: Option<tempfile::TempDir>,
}

impl CertifiedPostgres {
	pub fn container_id(&self) -> String {
		self.container.id().to_owned()
	}

	pub fn pki_dir(&self) -> &Path {
		&self.pki_dir
	}
}

pub type PostgresInstance = (CertifiedPostgres, Arc<PgPool>, u16, String);
pub type PostgresFuture =
	std::pin::Pin<Box<dyn std::future::Future<Output = PostgresInstance> + Send>>;

const WORKLOAD_ROLES_SQL: &str = include_str!("../../../deploy/postgres/workload-roles.sql");
const GATEWAY_GRANTS_SQL: &str = include_str!("../../../deploy/postgres/gateway-grants.sql");

fn restart_port() -> std::net::TcpListener {
	// Preserve the restart mapping outside the ephemeral outbound connection range.
	(0..128)
		.find_map(|_| {
			let port = 10_000 + (uuid::Uuid::new_v4().as_u128() % 20_000) as u16;
			std::net::TcpListener::bind(("0.0.0.0", port)).ok()
		})
		.expect("reserve an available PostgreSQL fixture listener port")
}

/// Durable isolated PostgreSQL container (for migration, restart, and readiness tests).
#[fixture]
pub fn postgres_container(#[default(false)] keep_port: bool) -> PostgresFuture {
	Box::pin(async move {
		start_with_durability(pki::provision(), keep_port, PostgresDurability::Durable).await
	})
}

/// Alias emphasizing durable isolation when paired alongside fast template fixtures.
#[fixture]
pub fn durable_postgres_container(#[default(false)] keep_port: bool) -> PostgresFuture {
	postgres_container(keep_port)
}

pub async fn start_with_certificates(
	certificates: tempfile::TempDir,
	keep_port: bool,
) -> PostgresInstance {
	start_with_durability(certificates, keep_port, PostgresDurability::Durable).await
}

pub async fn start_with_durability(
	certificates: tempfile::TempDir,
	keep_port: bool,
	durability: PostgresDurability,
) -> PostgresInstance {
	let pki_dir = certificates.path().to_path_buf();
	start_inner(pki_dir, Some(certificates), keep_port, durability).await
}

/// Start a container using an externally managed PKI directory (used by `aidash-test-env`).
pub async fn start_in(
	pki_dir: PathBuf,
	keep_port: bool,
	durability: PostgresDurability,
) -> PostgresInstance {
	start_inner(pki_dir, None, keep_port, durability).await
}

async fn start_inner(
	pki_dir: PathBuf,
	owned_certificates: Option<tempfile::TempDir>,
	keep_port: bool,
	durability: PostgresDurability,
) -> PostgresInstance {
	let files = pki_dir.join("postgres");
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
	let extra_flags = match durability {
		PostgresDurability::Fast => {
			" -c fsync=off -c synchronous_commit=off -c full_page_writes=off -c shared_buffers=256MB -c max_locks_per_transaction=256"
		}
		PostgresDurability::Durable => "",
	};
	let cmd = format!(
		"chown postgres /tmp/ca.pem /tmp/tls.crt /tmp/tls.key /tmp/hba /tmp/ident && \
		 chmod 644 /tmp/ca.pem /tmp/tls.crt /tmp/hba /tmp/ident && \
		 chmod 600 /tmp/tls.key && \
		 exec aidash-postgres-entrypoint postgres \
		 -c max_connections=400 -c max_worker_processes=256 \
		 -c ssl=on -c ssl_ca_file=/tmp/ca.pem -c ssl_cert_file=/tmp/tls.crt -c ssl_key_file=/tmp/tls.key \
		 -c hba_file=/tmp/hba -c ident_file=/tmp/ident \
		 -c log_lock_waits=on -c deadlock_timeout=1s{extra_flags}"
	);
	let mut image = GenericImage::new("aidash-orm-test-postgres", "17-pg-jsonschema-0.3.4")
		.with_exposed_port(5432.tcp())
		.with_wait_for(WaitFor::message_on_stderr(
			"listening on IPv4 address \"0.0.0.0\", port 5432",
		))
		.with_entrypoint("/bin/sh")
		.with_cmd(["-ec", cmd.as_str()])
		.with_env_var("POSTGRES_USER", ADMIN)
		.with_env_var("POSTGRES_DB", "aidash")
		.with_env_var("POSTGRES_HOST_AUTH_METHOD", "trust")
		.with_copy_to("/tmp/hba", hba.as_bytes().to_vec())
		.with_copy_to("/tmp/ident", ident.as_bytes().to_vec())
		.with_startup_timeout(Duration::from_secs(120));
	if durability == PostgresDurability::Fast {
		image = image.with_mount(Mount::tmpfs_mount("/var/lib/postgresql/data"));
	}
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
		&pki_dir,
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
	sqlx::raw_sql(WORKLOAD_ROLES_SQL)
		.execute(&pool)
		.await
		.unwrap();
	(
		CertifiedPostgres {
			container,
			pki_dir,
			_owned_certificates: owned_certificates,
		},
		Arc::new(pool),
		port,
		url,
	)
}

static SHARED_FAST_POSTGRES: OnceCell<Arc<String>> = OnceCell::const_new();

/// Return the admin URL of the shared fast PostgreSQL instance.
///
/// Reuses `AIDASH_TEST_POSTGRES_URL` when externally injected; otherwise starts
/// one process-owned fast container kept alive until exit via `#[ctor::dtor]`.
pub async fn shared_fast_postgres_url() -> String {
	if let Ok(url) = std::env::var(crate::ENV_POSTGRES_URL)
		&& !url.trim().is_empty()
	{
		return url;
	}
	SHARED_FAST_POSTGRES
		.get_or_init(|| async {
			let pki = pki::provision();
			let pki_dir = pki.keep();
			crate::register_owned_dir(pki_dir.clone());
			let (postgres, pool, _port, url) =
				start_in(pki_dir, false, PostgresDurability::Fast).await;
			pool.close().await;
			crate::register_owned_container(postgres.container_id());
			// Ownership transfers to `#[ctor::dtor]` so serialized tests never churn the container.
			std::mem::forget(postgres);
			Arc::new(url)
		})
		.await
		.as_ref()
		.clone()
}

/// The container's bootstrap superuser, used only to provision fixtures.
pub const ADMIN: &str = "aidash";
/// The owner login that runs migrations and owns every table (#262).
pub const OWNER: &str = "aidash_owner";
/// The server login, which row-level security binds and which holds only DML.
pub const SERVER: &str = "aidash_server";

/// Logins to one fixture database, provisioned like a deployment's.
#[derive(Clone, Debug)]
pub struct FixtureDatabase {
	pub owner_url: String,
	pub server_url: String,
}

/// The same database URL with another login.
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

/// Build the admin URL pointing at `database` on the same PostgreSQL server.
pub fn database_admin_url(admin_url: &str, database: &str) -> String {
	let mut url = reqwest::Url::parse(admin_url).unwrap();
	url.set_path(database);
	url.to_string()
}

/// Whether a fixture database runs PGroonga with crash-safe recovery, as every
/// deployment does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PgroongaRecovery {
	CrashSafe,
	/// Each crash-safe database keeps one PGroonga flush worker until it is
	/// dropped. A container that keeps every database runs out of worker slots,
	/// and the next `CREATE EXTENSION pgroonga` then waits forever (#381).
	Off,
}

/// Validate that a PostgreSQL identifier contains only ASCII alphanumerics and underscores.
pub fn validate_database_name(database: &str) {
	assert!(
		!database.is_empty()
			&& database
				.bytes()
				.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'),
		"invalid fixture database identifier: {database}"
	);
}

/// Create a database owned by the owner role, with the administrator's
/// extensions and the server role's default privileges, before any migration.
pub async fn prepare_database(
	admin_url: &str,
	database: &str,
	recovery: PgroongaRecovery,
) -> FixtureDatabase {
	validate_database_name(database);
	let admin = sqlx::postgres::PgPoolOptions::new()
		.max_connections(1)
		.connect(admin_url)
		.await
		.unwrap();
	sqlx::raw_sql(&format!("CREATE DATABASE {database} OWNER {OWNER}"))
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
	let db_admin_url = database_admin_url(admin_url, database);
	let admin = sqlx::postgres::PgPoolOptions::new()
		.max_connections(1)
		.connect(&db_admin_url)
		.await
		.unwrap();
	// Group membership is cluster-wide; default ACLs must be set in each database.
	sqlx::raw_sql(
		"CREATE EXTENSION pg_jsonschema WITH SCHEMA public; \
		 CREATE EXTENSION vector; \
		 ALTER DEFAULT PRIVILEGES FOR ROLE aidash_owner GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO aidash_server; \
		 ALTER DEFAULT PRIVILEGES FOR ROLE aidash_owner GRANT USAGE, SELECT ON SEQUENCES TO aidash_dml",
	)
	.execute(&admin)
	.await
	.unwrap();
	prepare_pgroonga(&admin).await;
	admin.close().await;
	FixtureDatabase {
		owner_url: with_login(&db_admin_url, OWNER),
		server_url: with_login(&db_admin_url, SERVER),
	}
}

/// A small pool on the same database as the owner, for fixture-only DDL such
/// as fault injection. The server role cannot change the schema.
pub async fn owner_pool(pool: &PgPool) -> PgPool {
	login_pool(pool, OWNER).await
}

/// A small pool on the same database as the container's superuser, for
/// fixture-only instrumentation that even the owner cannot install.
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
				sqlx::raw_sql(GATEWAY_GRANTS_SQL)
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

/// Flush PGroonga's catalog in the given database so `STRATEGY FILE_COPY` sees a clean state.
pub async fn flush_pgroonga(pool: &PgPool) {
	let probe = reinhardt::query::Query::select()
		.expr(reinhardt::query::SimpleExpr::FunctionCall(
			reinhardt::query::IntoIden::into_iden("pgroonga_command"),
			vec![reinhardt::query::Expr::value("io_flush").into()],
		))
		.to_string(reinhardt::query::PostgresQueryBuilder);
	let mut session = pool.acquire().await.unwrap().detach();
	sqlx::query(&probe).execute(&mut session).await.unwrap();
	session.close().await.unwrap();
}

/// Create PGroonga if it is missing, then flush its initial catalog.
pub async fn prepare_pgroonga(pool: &PgPool) {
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

/// Trigger per-database crash recovery before a restarted Store uses PGroonga.
pub async fn wait_for_pgroonga(pool: &PgPool, timeout: Duration) -> Result<(), String> {
	let probe = reinhardt::query::Query::select()
		.expr(reinhardt::query::SimpleExpr::FunctionCall(
			reinhardt::query::IntoIden::into_iden("pgroonga_command"),
			vec![reinhardt::query::Expr::value("status").into()],
		))
		.to_string(reinhardt::query::PostgresQueryBuilder);
	let mut last_error = None;
	let result = tokio::time::timeout(timeout, async {
		loop {
			let mut session = pool.acquire().await?.detach();
			let result = sqlx::query(&probe).execute(&mut session).await;
			drop(session);
			match result {
				Ok(_) => break Ok(()),
				Err(sqlx::Error::Database(error))
					if error.code().as_deref() == Some("57P03")
						&& error
							.message()
							.contains("pgroonga_crash_safer is preparing") =>
				{
					last_error = Some(format!("SQLSTATE 57P03: {}", error.message()));
					tokio::time::sleep(Duration::from_millis(100)).await;
				}
				Err(error) => break Err(error),
			}
		}
	})
	.await;
	match result {
		Ok(Ok(())) => Ok(()),
		Ok(Err(error)) => Err(format!(
			"fixture PGroonga readiness probe failed: {error:?}"
		)),
		Err(_) => Err(format!(
			"fixture PGroonga did not become ready within {timeout:?}; last transient error: {}",
			last_error
				.as_deref()
				.unwrap_or("none (probe did not complete)")
		)),
	}
}

static DB_REAPER: LazyLock<mpsc::Sender<(String, String)>> = LazyLock::new(|| {
	let (tx, rx) = mpsc::channel::<(String, String)>();
	let _ = std::thread::Builder::new()
		.name("aidash-test-db-reaper".into())
		.spawn(move || {
			let runtime = tokio::runtime::Builder::new_current_thread()
				.enable_all()
				.build()
				.expect("build background DB reaper runtime");
			runtime.block_on(async move {
				let mut cached_url: Option<String> = None;
				let mut cached_conn: Option<sqlx::PgConnection> = None;
				let mut pending: Vec<(String, String, std::time::Instant)> = Vec::new();

				loop {
					if pending.is_empty() {
						let Ok((admin_url, database)) = rx.recv() else {
							break;
						};
						if !database.starts_with(crate::migrations::TEMPLATE_PREFIX) {
							pending.push((admin_url, database, std::time::Instant::now()));
						}
					} else {
						match rx.recv_timeout(Duration::from_secs(1)) {
							Ok((admin_url, database)) => {
								if !database.starts_with(crate::migrations::TEMPLATE_PREFIX) {
									pending.push((admin_url, database, std::time::Instant::now()));
								}
							}
							Err(mpsc::RecvTimeoutError::Timeout) => {}
							Err(mpsc::RecvTimeoutError::Disconnected) => break,
						}
					}
					// Drain any additional queued drops before sweeping.
					while let Ok((admin_url, database)) = rx.try_recv() {
						if !database.starts_with(crate::migrations::TEMPLATE_PREFIX) {
							pending.push((admin_url, database, std::time::Instant::now()));
						}
					}

					let mut remaining = Vec::with_capacity(pending.len());
					for (admin_url, database, queued_at) in pending.drain(..) {
						if cached_url.as_deref() != Some(admin_url.as_str()) {
							if let Some(old) = cached_conn.take() {
								let _ = old.close().await;
							}
							cached_conn = sqlx::PgConnection::connect(&admin_url).await.ok();
							cached_url = Some(admin_url.clone());
						}
						let Some(conn) = cached_conn.as_mut() else {
							continue;
						};
						// Try non-force DROP first so fixtures that unpacked `.parts()`
						// and dropped the outer wrapper early are never killed mid-test.
						let drop_sql = format!("DROP DATABASE IF EXISTS {database}");
						match sqlx::raw_sql(&drop_sql).execute(&mut *conn).await {
							Ok(_) => continue,
							Err(error)
								if error.to_string().contains("being accessed by other users") =>
							{
								// Only force-drop after 60s when every session on the DB has been
								// strictly idle for 60s (i.e., leaked idle pool after test end).
								if queued_at.elapsed() >= Duration::from_secs(60) {
									let active_or_recent: Result<bool, _> = sqlx::query_scalar(
										"SELECT EXISTS ( \
										   SELECT 1 FROM pg_stat_activity \
										   WHERE datname = $1 \
										     AND (state IS DISTINCT FROM 'idle' \
										          OR state_change > now() - interval '60 seconds') \
										 )",
									)
									.bind(&database)
									.fetch_one(&mut *conn)
									.await;
									if matches!(active_or_recent, Ok(false)) {
										let force_sql = format!(
											"DROP DATABASE IF EXISTS {database} WITH (FORCE)"
										);
										let _ = sqlx::raw_sql(&force_sql).execute(&mut *conn).await;
										continue;
									}
								}
								remaining.push((admin_url, database, queued_at));
							}
							Err(_) => {
								// Reconnect once if the admin connection dropped; if the container
								// was already torn down, drop the entry.
								cached_conn = sqlx::PgConnection::connect(&admin_url).await.ok();
								if let Some(conn) = cached_conn.as_mut()
									&& sqlx::raw_sql(&drop_sql).execute(&mut *conn).await.is_err()
								{
									remaining.push((admin_url, database, queued_at));
								}
							}
						}
					}
					pending = remaining;
				}
			});
		});
	tx
});

/// Queue a completed test database for asynchronous `DROP DATABASE` on a
/// dedicated background thread so `tmpfs` PGDATA stays bounded across hundreds
/// of tests on a shared container (ADR 0263).
///
/// Uses non-force `DROP DATABASE` first and only escalates to `WITH (FORCE)`
/// if every session on the database has been strictly idle for 60 seconds,
/// ensuring live tests are never interrupted if a wrapper drops early.
pub fn schedule_database_drop(admin_url: impl Into<String>, database: impl Into<String>) {
	let database = database.into();
	if database.starts_with(crate::migrations::TEMPLATE_PREFIX) {
		return;
	}
	if !database.is_empty()
		&& database
			.bytes()
			.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
	{
		let _ = DB_REAPER.send((admin_url.into(), database));
	}
}
