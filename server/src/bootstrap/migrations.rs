//! Serialize the native migration engine and validate its persisted history.
use crate::{Error, Result};
use reinhardt::commands::{BaseCommand, CommandContext, MigrateCommand};
use reinhardt::db::{
	backends::DatabaseConnection,
	migrations::{DatabaseMigrationRecorder, FilesystemSource, MigrationSource},
	orm::execution::convert_values,
};
use reinhardt::query::{
	Expr, IntoIden, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
};
use std::{collections::HashSet, path::PathBuf};

/// Leave the migration ledger read-only to every role but its owner.
///
/// The owner's default privileges grant the server role DML on every table it
/// creates (#262), including the ledger, which `require_current` trusts before
/// a server starts. A server login that could write the ledger could record a
/// migration that never ran. Reinhardt Query cannot express REVOKE or iterate a
/// table's grantees, so this is raw SQL; `SELECT` stays for the startup check.
const SEAL_LEDGER: &str = "DO $$ DECLARE grantee text; BEGIN \
	IF to_regclass('reinhardt_migrations') IS NULL THEN RETURN; END IF; \
	FOR grantee IN SELECT DISTINCT CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE quote_ident(g.rolname) END \
	FROM pg_class c CROSS JOIN LATERAL aclexplode(c.relacl) a LEFT JOIN pg_roles g ON g.oid = a.grantee \
	WHERE c.oid = 'reinhardt_migrations'::regclass AND a.grantee <> c.relowner \
	AND a.privilege_type <> 'SELECT' LOOP \
	EXECUTE format('REVOKE INSERT, UPDATE, DELETE, TRUNCATE, REFERENCES, TRIGGER \
	ON reinhardt_migrations FROM %s', grantee); END LOOP; END $$";

async fn connect_with_credentials(url: &str) -> Result<DatabaseConnection> {
	let options = crate::database::workload::options_with_credentials(url).await?;
	let pool = sqlx::postgres::PgPoolOptions::new()
		.max_connections(2)
		.connect_with(options)
		.await
		.map_err(|_| Error::Unavailable("Failed to connect to PostgreSQL".into()))?;
	Ok(DatabaseConnection::new(std::sync::Arc::new(
		reinhardt::db::backends::dialect::PostgresBackend::new(pool),
	)))
}

/// All entry points hold the same transaction-scoped lock for the complete run,
/// including creation of the native ledger. Dropping the transaction on errors
/// or cancellation releases it; no session lock can leak into the pool.
#[allow(clippy::disallowed_methods)] // The owner applies migrations; no Workspace data is read.
pub async fn run(context: &CommandContext) -> Result<()> {
	let url = context
		.option("database")
		.ok_or_else(|| Error::Invalid("migration database is required".into()))?;
	let verified = crate::database::workload::verified_url(url)?;
	let url = verified.as_str();
	while !crate::database::workload::reachable(url).await? {
		tokio::time::sleep(std::time::Duration::from_secs(5)).await;
	}
	crate::database::verify_clean_or_compatible_database(url).await?;
	let policy = crate::database::workload::current_auth_policy()?;
	let connection = if policy.mode == aidash_domain::workload::DatabaseAuthMode::CloudSqlIam {
		connect_with_credentials(url).await.map_err(|_| {
			Error::Unavailable("Failed to connect to PostgreSQL migration database".into())
		})?
	} else {
		DatabaseConnection::connect_postgres_or_create(url)
			.await
			.map_err(|_| {
				Error::Unavailable("Failed to connect to PostgreSQL migration database".into())
			})?
	};
	let mut schema_lock = connection.begin().await?;
	let (sql, values) = Query::select()
		.expr(SimpleExpr::FunctionCall(
			"pg_advisory_xact_lock".into_iden(),
			vec![Expr::value(71003203_i64).into()],
		))
		.build(PostgresQueryBuilder);
	schema_lock.execute(&sql, convert_values(values)).await?;

	let directory = context
		.option("migrations-dir")
		.map(PathBuf::from)
		.unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("migrations"));
	let migrations = FilesystemSource::new(&directory)
		.all_migrations()
		.await
		.map_err(|error| Error::Unavailable(error.to_string()))?;
	if migrations.is_empty() {
		return Err(Error::Invalid(
			"Aidash migration sources are missing".into(),
		));
	}
	let recorder = DatabaseMigrationRecorder::new(connection.clone());
	let applied = recorder
		.get_applied_migrations_if_present()
		.await
		.map_err(|error| Error::Unavailable(error.to_string()))?;
	let known: HashSet<_> = migrations
		.iter()
		.map(|migration| (migration.app_label.as_str(), migration.name.as_str()))
		.collect();
	let recorded: HashSet<_> = applied
		.iter()
		.map(|migration| (migration.app.as_str(), migration.name.as_str()))
		.collect();
	if !recorded.is_subset(&known) {
		return Err(Error::Invalid(
			"unknown migration history; restore a supported database before continuing".into(),
		));
	}
	for migration in &migrations {
		if recorded.contains(&(migration.app_label.as_str(), migration.name.as_str()))
			&& migration
				.dependencies
				.iter()
				.any(|(app, name)| !recorded.contains(&(app.as_str(), name.as_str())))
		{
			return Err(Error::Invalid(
				"inconsistent migration history: an applied dependency is missing".into(),
			));
		}
	}
	if !recorded.contains(&("workspaces", "0001_workspace_scope"))
		&& (context.has_option("fake") || context.has_option("fake-initial"))
	{
		return Err(Error::Invalid(
			"the Aidash empty-database baseline cannot be faked".into(),
		));
	}
	if !context.has_option("plan") && context.has_option("fake") {
		refuse_fake_baseline_rollback(context, &applied, &migrations)?;
	}
	let mut native = context.clone();
	let migrate_url = crate::database::workload::authenticated_url(&verified).await?;
	native.set_option("database".into(), migrate_url);
	native.set_option(
		"migrations-dir".into(),
		directory.to_string_lossy().into_owned(),
	);
	let migrated = MigrateCommand
		.execute(&native)
		.await
		.map_err(|error| Error::Unavailable(error.to_string()));
	// Each migration commits on its own, so a failed run still leaves the
	// ledger, and the records of the migrations it applied, behind: seal it
	// either way. A run killed outright is sealed by the next `migrate`. The
	// migration's own error takes precedence over the seal's and the commit's.
	let grants = if migrated.is_ok() && !context.has_option("plan") {
		schema_lock
			.execute(
				include_str!("../../../deploy/postgres/gateway-grants.sql"),
				Vec::new(),
			)
			.await
			.map(|_| ())
	} else {
		Ok(())
	};
	let sealed = if context.has_option("plan") {
		Ok(())
	} else {
		schema_lock
			.execute(SEAL_LEDGER, Vec::new())
			.await
			.map(|_| ())
	};
	let committed = schema_lock.commit().await;
	migrated?;
	grants?;
	sealed?;
	committed?;
	Ok(())
}

#[derive(Debug)]
pub(super) enum LedgerStatus {
	Current,
	DatabaseUnavailable,
	UnknownHistory,
	Pending(usize),
}

impl LedgerStatus {
	pub fn require_current(self) -> Result<()> {
		match self {
			Self::Current => Ok(()),
			Self::DatabaseUnavailable => {
				Err(Error::Unavailable("Failed to connect to PostgreSQL".into()))
			}
			Self::UnknownHistory => Err(Error::Invalid(
				"unknown migration history; restore a supported database before continuing".into(),
			)),
			Self::Pending(count) => Err(Error::Invalid(format!(
				"{count} migrations are not applied; run `aidash migrate` as the database owner first"
			))),
		}
	}
}

/// Confirm that every native migration is applied, without changing the schema.
///
/// Servers, workers and maintenance commands log in as a role that cannot
/// change the schema (#262), so only `aidash migrate`, run as the owner of
/// every table, applies migrations.
#[allow(clippy::disallowed_methods)] // Reads only the migration ledger.
pub(super) async fn ledger_status(url: &str, roots: &[PathBuf]) -> Result<LedgerStatus> {
	let verified = crate::database::workload::verified_url(url)?;
	let url = verified.as_str();
	if !crate::database::workload::reachable(url).await? {
		return Ok(LedgerStatus::DatabaseUnavailable);
	}
	let connection = match connect_with_credentials(url).await {
		Ok(connection) => connection,
		Err(_) => return Ok(LedgerStatus::DatabaseUnavailable),
	};
	let mut migrations = Vec::new();
	for root in roots {
		migrations.extend(
			FilesystemSource::new(root)
				.all_migrations()
				.await
				.map_err(|error| Error::Unavailable(error.to_string()))?,
		);
	}
	let applied = DatabaseMigrationRecorder::new(connection.clone())
		.get_applied_migrations_if_present()
		.await;
	connection
		.into_postgres()
		.expect("a PostgreSQL connection")
		.close()
		.await;
	let applied = match applied {
		Ok(records) => records,
		Err(error) => {
			let error = ledger_read_error(error);
			if error.is_transient_database() {
				return Ok(LedgerStatus::DatabaseUnavailable);
			}
			return Err(error);
		}
	};
	let known: HashSet<_> = migrations
		.iter()
		.map(|migration| (migration.app_label.as_str(), migration.name.as_str()))
		.collect();
	let recorded: HashSet<_> = applied
		.iter()
		.map(|migration| (migration.app.as_str(), migration.name.as_str()))
		.collect();
	if migrations.is_empty() {
		return Err(Error::Invalid(
			"Aidash migration sources are missing".into(),
		));
	}
	if !recorded.is_subset(&known) {
		return Ok(LedgerStatus::UnknownHistory);
	}
	let pending = known.difference(&recorded).count();
	Ok(if pending == 0 {
		LedgerStatus::Current
	} else {
		LedgerStatus::Pending(pending)
	})
}

fn ledger_read_error(error: reinhardt::db::migrations::MigrationError) -> Error {
	use reinhardt::db::migrations::MigrationError;
	match error {
		MigrationError::SqlError(error) => Error::from(error),
		MigrationError::DatabaseError(error) => {
			Error::from(reinhardt::core::exception::Error::from(error))
		}
		MigrationError::FrameworkError(error) => Error::from(error),
		error => Error::Unavailable(error.to_string()),
	}
}

fn refuse_fake_baseline_rollback(
	context: &CommandContext,
	applied: &[reinhardt::db::migrations::recorder::MigrationRecord],
	migrations: &[reinhardt::db::migrations::Migration],
) -> Result<()> {
	let (Some(app), Some(target)) = (context.arg(0), context.arg(1)) else {
		return Ok(());
	};
	let records: Vec<_> = applied
		.iter()
		.filter(|record| record.app.as_str() == app.as_str())
		.collect();
	let first = if target == "zero" {
		Some(0)
	} else {
		records
			.iter()
			.position(|record| record.name.as_str() == target.as_str())
			.map(|position| position + 1)
	};
	let Some(first) = first else {
		return Ok(());
	};
	let keys: HashSet<_> = migrations
		.iter()
		.filter(|migration| migration.database_only || migration.state_only)
		.map(|migration| (migration.app_label.clone(), migration.name.clone()))
		.collect();
	if records[first..]
		.iter()
		.any(|record| keys.contains(&(record.app.clone(), record.name.clone())))
	{
		return Err(Error::Invalid(
			"Aidash baseline reversal cannot be faked; apply its backward operations".into(),
		));
	}
	Ok(())
}
/// One directory holding the apps of every migration root.
///
/// Reinhardt's commands read a single root, and SQL assets must stay inside it,
/// so a build with more than one root gets a copy of all of them. A single
/// root is used where it is.
pub struct Tree {
	path: PathBuf,
	staged: bool,
}

impl Tree {
	pub fn stage(roots: &[PathBuf]) -> Result<Self> {
		if let [root] = roots {
			return Ok(Self {
				path: root.clone(),
				staged: false,
			});
		}
		let tree = Self {
			path: std::env::temp_dir().join(format!("aidash-migrations-{}", uuid::Uuid::new_v4())),
			staged: true,
		};
		let mut apps = HashSet::new();
		for root in roots {
			let entries = std::fs::read_dir(root).map_err(|error| {
				Error::Invalid(format!("migration root {}: {error}", root.display()))
			})?;
			for entry in entries {
				let entry = entry?;
				if !entry.file_type()?.is_dir() {
					continue;
				}
				let app = entry.file_name();
				if !apps.insert(app.clone()) {
					return Err(Error::Invalid(format!(
						"migration app {} is in more than one root",
						app.to_string_lossy()
					)));
				}
				copy_directory(&entry.path(), &tree.path.join(&app))?;
			}
		}
		Ok(tree)
	}

	pub fn path(&self) -> &std::path::Path {
		&self.path
	}
}

impl Drop for Tree {
	fn drop(&mut self) {
		if self.staged {
			let _ = std::fs::remove_dir_all(&self.path);
		}
	}
}

fn copy_directory(from: &std::path::Path, to: &std::path::Path) -> Result<()> {
	std::fs::create_dir_all(to)?;
	for entry in std::fs::read_dir(from)? {
		let entry = entry?;
		let target = to.join(entry.file_name());
		if entry.file_type()?.is_dir() {
			copy_directory(&entry.path(), &target)?;
		} else {
			std::fs::copy(entry.path(), target)?;
		}
	}
	Ok(())
}

#[cfg(test)]
mod tests;
