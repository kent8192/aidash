//! Cached migration loading and on-demand `STRATEGY FILE_COPY` template databases (ADR 0269).
use crate::postgres::{
	FixtureDatabase, OWNER, PgroongaRecovery, SERVER, apply_migrations, database_admin_url,
	flush_pgroonga, prepare_database, validate_database_name, with_login,
};
use reinhardt::db::backends::{DatabaseConnection, dialect::PostgresBackend};
use reinhardt::db::migrations::{FilesystemSource, Migration, MigrationSource};
use sha2::{Digest, Sha256};
use sqlx::postgres::PgPoolOptions;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

/// Prefix of every on-demand template database created by this crate.
pub const TEMPLATE_PREFIX: &str = "aidash_tpl_";

const GATEWAY_GRANTS_SQL: &str = include_str!("../../../deploy/postgres/gateway-grants.sql");

/// Cached migration graph and deterministic template database name for a root set.
#[derive(Clone)]
pub struct CachedMigrations {
	pub migrations: Arc<Vec<Migration>>,
	pub template_name: String,
}

static MIGRATION_CACHE: LazyLock<tokio::sync::Mutex<HashMap<Vec<PathBuf>, CachedMigrations>>> =
	LazyLock::new(Default::default);
static TEMPLATE_NAME_CACHE: LazyLock<Mutex<HashMap<Vec<PathBuf>, String>>> =
	LazyLock::new(Default::default);
static READY_TEMPLATES: LazyLock<Mutex<HashSet<(String, String)>>> =
	LazyLock::new(Default::default);

/// Return the cached deterministic template database name for `roots`, hashing
/// the migration files at most once per process (~15 ms, without `syn` parsing).
pub fn cached_template_name_for_roots(roots: &[PathBuf]) -> String {
	let key = roots.to_vec();
	{
		let cache = TEMPLATE_NAME_CACHE.lock().unwrap();
		if let Some(name) = cache.get(&key) {
			return name.clone();
		}
	}
	let name = template_name_for_roots(roots);
	let mut cache = TEMPLATE_NAME_CACHE.lock().unwrap();
	cache.entry(key).or_insert(name).clone()
}

/// Load all migrations from `roots` once per process and compute a content-addressed
/// template database name that distinguishes Community vs Enterprise migration sets.
pub async fn load_cached_migrations(roots: &[PathBuf]) -> CachedMigrations {
	let key = roots.to_vec();
	{
		let cache = MIGRATION_CACHE.lock().await;
		if let Some(entry) = cache.get(&key) {
			return entry.clone();
		}
	}
	let mut migrations = Vec::new();
	for root in roots {
		migrations.extend(
			FilesystemSource::new(root)
				.all_migrations()
				.await
				.expect("load the native migration graph"),
		);
	}
	let template_name = cached_template_name_for_roots(roots);
	let entry = CachedMigrations {
		migrations: Arc::new(migrations),
		template_name,
	};
	let mut cache = MIGRATION_CACHE.lock().await;
	cache.entry(key).or_insert(entry).clone()
}

/// Compute `aidash_tpl_<12-hex>` from every `.rs` and `.sql` file under `roots`
/// plus `gateway-grants.sql`.
pub fn template_name_for_roots(roots: &[PathBuf]) -> String {
	let mut files = Vec::new();
	for (root_index, root) in roots.iter().enumerate() {
		collect_migration_files(root, root, root_index, &mut files);
	}
	files.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
	let mut hasher = Sha256::new();
	hasher.update(GATEWAY_GRANTS_SQL.as_bytes());
	for (root_index, rel, full) in files {
		hasher.update(root_index.to_le_bytes());
		hasher.update(rel.as_bytes());
		hasher.update([0]);
		if let Ok(bytes) = std::fs::read(&full) {
			hasher.update(bytes);
		}
		hasher.update([0xff]);
	}
	let digest = hasher.finalize();
	let mut hex = String::with_capacity(12);
	for byte in &digest[..6] {
		use std::fmt::Write as _;
		let _ = write!(&mut hex, "{byte:02x}");
	}
	format!("{TEMPLATE_PREFIX}{hex}")
}

fn collect_migration_files(
	base: &Path,
	dir: &Path,
	root_index: usize,
	out: &mut Vec<(usize, String, PathBuf)>,
) {
	let Ok(entries) = std::fs::read_dir(dir) else {
		return;
	};
	for entry in entries.flatten() {
		let path = entry.path();
		if path.is_dir() {
			collect_migration_files(base, &path, root_index, out);
		} else if matches!(
			path.extension().and_then(|ext| ext.to_str()),
			Some("rs" | "sql")
		) {
			let rel = path
				.strip_prefix(base)
				.unwrap_or(&path)
				.to_string_lossy()
				.into_owned();
			out.push((root_index, rel, path));
		}
	}
}

fn advisory_lock_key(template_name: &str) -> i64 {
	let digest = Sha256::digest(template_name.as_bytes());
	i64::from_le_bytes(digest[..8].try_into().unwrap())
}

fn server_identity(admin_url: &str) -> String {
	let url = reqwest::Url::parse(admin_url).unwrap();
	format!(
		"{}:{}",
		url.host_str().unwrap_or("127.0.0.1"),
		url.port().unwrap_or(5432)
	)
}

/// Ensure the migrated template database exists on the PostgreSQL instance at `admin_url`.
///
/// Safe across concurrent threads and separate processes sharing one external container:
/// creation is synchronized with a PostgreSQL advisory lock, and all owner connections
/// to the template database are closed before the lock is released.
pub async fn ensure_template_database(admin_url: &str, cached: &CachedMigrations) {
	ensure_template_database_inner(admin_url, &cached.template_name, Some(cached), None).await;
}

/// Ensure the template database for `roots` exists on `admin_url`, deferring
/// `FilesystemSource::all_migrations()` (`syn` parsing) until the template is
/// actually absent on the target PostgreSQL server (ADR 0269).
pub async fn ensure_template_database_for_roots(admin_url: &str, roots: &[PathBuf]) -> String {
	let template = cached_template_name_for_roots(roots);
	ensure_template_database_inner(admin_url, &template, None, Some(roots)).await;
	template
}

async fn ensure_template_database_inner(
	admin_url: &str,
	template: &str,
	preloaded: Option<&CachedMigrations>,
	roots: Option<&[PathBuf]>,
) {
	validate_database_name(template);
	let cache_key = (server_identity(admin_url), template.to_owned());
	if READY_TEMPLATES.lock().unwrap().contains(&cache_key) {
		return;
	}

	let lock_key = advisory_lock_key(template);
	// Pin a single non-expiring connection so the session-level advisory lock stays
	// held across statements while avoiding `&mut PgConnection` HRTB `Send` errors
	// when called inside boxed rstest fixtures.
	let admin = PgPoolOptions::new()
		.max_connections(1)
		.idle_timeout(None)
		.max_lifetime(None)
		.connect(admin_url)
		.await
		.expect("connect superuser to coordinate template database");
	sqlx::query("SELECT pg_advisory_lock($1)")
		.bind(lock_key)
		.execute(&admin)
		.await
		.unwrap();

	let exists: bool =
		sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM pg_database WHERE datname = $1)")
			.bind(template)
			.fetch_one(&admin)
			.await
			.unwrap();

	if !exists {
		let loaded;
		let cached = match preloaded {
			Some(cached) => cached,
			None => {
				loaded = load_cached_migrations(
					roots.expect("migration roots required when template is absent"),
				)
				.await;
				&loaded
			}
		};
		// Create and migrate into a staging database first, then rename atomically so no
		// concurrent process ever observes a half-migrated template database.
		let staging = format!("{template}_init_{}", uuid::Uuid::new_v4().simple());
		let logins = prepare_database(admin_url, &staging, PgroongaRecovery::Off).await;
		let owner = PgPoolOptions::new()
			.max_connections(1)
			.connect(&logins.owner_url)
			.await
			.unwrap();
		apply_migrations(
			DatabaseConnection::new(Arc::new(PostgresBackend::new(owner.clone()))),
			&cached.migrations,
		)
		.await;
		flush_pgroonga(&owner).await;
		owner.close().await;

		// Terminate any lingering backend on the staging DB before renaming and releasing it
		// for `CREATE DATABASE ... WITH TEMPLATE ... STRATEGY FILE_COPY`.
		sqlx::query(
			"SELECT pg_terminate_backend(pid) FROM pg_stat_activity \
			 WHERE datname = $1 AND pid <> pg_backend_pid()",
		)
		.bind(&staging)
		.execute(&admin)
		.await
		.unwrap();

		// Retry briefly in case a terminated backend is still exiting.
		let started = std::time::Instant::now();
		loop {
			match sqlx::raw_sql(&format!("ALTER DATABASE {staging} RENAME TO {template}"))
				.execute(&admin)
				.await
			{
				Ok(_) => break,
				Err(error)
					if error.to_string().contains("being accessed by other users")
						&& started.elapsed() < Duration::from_secs(10) =>
				{
					tokio::time::sleep(Duration::from_millis(50)).await;
				}
				Err(error) => panic!("finalize migrated template database {template}: {error}"),
			}
		}
	}

	let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
		.bind(lock_key)
		.execute(&admin)
		.await;
	admin.close().await;
	READY_TEMPLATES.lock().unwrap().insert(cache_key);
}

/// Clone a fresh isolated database from an already migrated template using `STRATEGY FILE_COPY`.
///
/// PostgreSQL 15+ defaults to `STRATEGY WAL_LOG`, which does not replicate PGroonga files.
/// Database-level GUC settings (`pgroonga.enable_crash_safe = off`) are not inherited by
/// `CREATE DATABASE WITH TEMPLATE` and are applied explicitly after cloning.
pub async fn clone_from_template(
	admin_url: &str,
	template: &str,
	database: &str,
	recovery: PgroongaRecovery,
) -> FixtureDatabase {
	validate_database_name(template);
	validate_database_name(database);

	let admin = PgPoolOptions::new()
		.max_connections(1)
		.connect(admin_url)
		.await
		.expect("connect superuser to clone template database");

	let started = std::time::Instant::now();
	let create_sql = format!(
		"CREATE DATABASE {database} WITH TEMPLATE {template} STRATEGY FILE_COPY OWNER {OWNER}"
	);
	loop {
		match sqlx::raw_sql(&create_sql).execute(&admin).await {
			Ok(_) => break,
			Err(error)
				if error.to_string().contains("being accessed by other users")
					&& started.elapsed() < Duration::from_secs(30) =>
			{
				tokio::time::sleep(Duration::from_millis(50)).await;
			}
			Err(error) => {
				panic!("clone fixture database {database} from template {template}: {error}")
			}
		}
	}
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
	FixtureDatabase {
		owner_url: with_login(&db_admin_url, OWNER),
		server_url: with_login(&db_admin_url, SERVER),
	}
}

/// Ensure the template for `roots` exists and clone a new isolated database from it.
pub async fn provision_cloned_database(
	admin_url: &str,
	roots: &[PathBuf],
	database: &str,
	recovery: PgroongaRecovery,
) -> FixtureDatabase {
	let template = ensure_template_database_for_roots(admin_url, roots).await;
	clone_from_template(admin_url, &template, database, recovery).await
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn template_name_changes_when_migration_contents_change() {
		let dir_a = tempfile::tempdir().unwrap();
		let dir_b = tempfile::tempdir().unwrap();
		std::fs::write(dir_a.path().join("0001_init.rs"), "pub fn up() {}").unwrap();
		std::fs::write(
			dir_b.path().join("0001_init.rs"),
			"pub fn up() { /* v2 */ }",
		)
		.unwrap();

		let name_a = template_name_for_roots(&[dir_a.path().to_path_buf()]);
		let name_a_repeat = template_name_for_roots(&[dir_a.path().to_path_buf()]);
		let name_b = template_name_for_roots(&[dir_b.path().to_path_buf()]);
		let name_combined =
			template_name_for_roots(&[dir_a.path().to_path_buf(), dir_b.path().to_path_buf()]);

		assert!(name_a.starts_with(TEMPLATE_PREFIX));
		assert_eq!(name_a, name_a_repeat);
		assert_ne!(name_a, name_b);
		assert_ne!(name_a, name_combined);
	}
}
