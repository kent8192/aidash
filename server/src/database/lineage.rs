//! The check that a database is new or this release's own (ADR 0284).
//!
//! Releases before ADR 0284 kept another schema under another migration history.
//! This release neither opens nor converts it. A database's name and address say
//! nothing about what it holds: a new installation can be pointed at an old one's
//! `aidash_a` by mistake. So whatever migrates a database, provisions its roles or
//! opens a pool on it first reads its catalog and its migration ledger in a
//! read-only transaction, and stops there if the database is someone else's.
use super::{fair_share, limits, workload};
use crate::{Error, Result};
use reinhardt::query::{
	Alias, Expr, ExprTrait, JoinType, Order, PostgresQueryBuilder, Query, QueryStatementBuilder,
	SimpleExpr, TableRef,
};
use sqlx::{Connection as _, PgConnection};
use std::fmt;

/// The migration ledger, which the migration engine creates before it applies
/// anything. Alone it doesn't make a database someone's.
const LEDGER: &str = "reinhardt_migrations";

/// The first migration of this release's history. A database whose ledger has it
/// is this release's.
const FIRST_MIGRATION: (&str, &str) = ("workspaces", "0001_workspace_scope");

/// Tables that the releases before ADR 0284 had and this one must never create.
/// They are there to recognise an old installation by, not to list its schema: a
/// database with tables and no [`FIRST_MIGRATION`] is refused whatever the tables
/// are called. `tenants` tells nothing, because both histories have it.
const LEGACY_TABLES: [&str; 15] = [
	"agent_plugin_copies",
	"app_placements",
	"authorization_bundles",
	"catalog_approval_requests",
	"catalog_approvals",
	"cell_directory_cells",
	"core_runs",
	"federation_token_ids",
	"memory_banks",
	"nodes",
	"registry",
	"stints",
	"subnode_journal_events",
	"tenant_apps",
	"threads",
];

/// Apps that only an old history had.
const LEGACY_APPS: [&str; 2] = ["federation", "tenant_apps"];

/// The names with which the apps of the old history began.
const LEGACY_FIRST_MIGRATIONS: [&str; 3] = ["0000_environment", "0001_functions", "0002_tables"];

/// What an accepted database holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseLineage {
	/// Nothing. The first migration can start here. The database itself may not
	/// exist yet.
	Empty,
	/// This release's history, complete or not.
	Workspace,
}

/// A database that this release must leave alone.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
	"the database {database:?} belongs to another installation: {evidence}. \
	 Give this release an empty database of its own; nothing was changed here"
)]
pub struct IncompatibleLegacyDatabase {
	/// The name of the database.
	pub database: String,
	pub evidence: LegacyEvidence,
}

/// How a database showed that it isn't this release's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LegacyEvidence {
	/// Tables that only releases before ADR 0284 had.
	Tables(Vec<String>),
	/// Applied migrations of another history, as `app/name`.
	Migrations(Vec<String>),
	/// Tables in a database that has applied no migration at all.
	UnknownTables(Vec<String>),
}

impl fmt::Display for LegacyEvidence {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		const SHOWN: usize = 5;
		let (what, names) = match self {
			Self::Tables(names) => ("it has tables from before Workspaces", names),
			Self::Migrations(names) => ("it has applied migrations of another history", names),
			Self::UnknownTables(names) => {
				("it has tables that no migration of Aidash created", names)
			}
		};
		write!(f, "{what} ({}", names[..names.len().min(SHOWN)].join(", "))?;
		if names.len() > SHOWN {
			write!(f, " and {} more", names.len() - SHOWN)?;
		}
		f.write_str(")")
	}
}

/// Why [`verify_clean_or_compatible_database`] didn't accept a database.
#[derive(Debug, thiserror::Error)]
pub enum LineageError {
	#[error(transparent)]
	Incompatible(#[from] IncompatibleLegacyDatabase),
	/// PostgreSQL didn't answer, so nothing is known about the database.
	#[error(transparent)]
	Unanswered(#[from] Error),
}

impl From<sqlx::Error> for LineageError {
	fn from(error: sqlx::Error) -> Self {
		Self::Unanswered(error.into())
	}
}

impl From<LineageError> for Error {
	fn from(error: LineageError) -> Self {
		match error {
			LineageError::Incompatible(refusal) => Self::IncompatibleLegacyDatabase(refusal),
			LineageError::Unanswered(error) => error,
		}
	}
}

/// Check the database at `url` before anything else touches it, on a connection of
/// its own that can't write.
///
/// `aidash migrate` calls this before it connects to apply migrations. The pools of
/// [`runtime`](super::runtime) and `aidash setup-roles` make the same check on
/// their own connections, so no server, Worker or command starts on an old
/// database either.
pub async fn verify_clean_or_compatible_database(
	url: &str,
) -> std::result::Result<DatabaseLineage, LineageError> {
	let options = limits::with_server_keepalive(workload::options_with_credentials(url).await?)
		.options([("default_transaction_read_only", "on")]);
	let check = async {
		let mut connection = match PgConnection::connect_with(&options).await {
			Ok(connection) => connection,
			Err(error) if is_missing_database(&error) => return Ok(DatabaseLineage::Empty),
			Err(error) => return Err(error.into()),
		};
		workload::check_for_options(&mut connection, &options).await?;
		let lineage = verify(&mut connection).await?;
		connection.close().await?;
		Ok(lineage)
	};
	tokio::time::timeout(fair_share::ACQUIRE_TIMEOUT, check)
		.await
		.map_err(|_| Error::Unavailable("PostgreSQL did not answer in time".into()))?
}

fn is_missing_database(error: &sqlx::Error) -> bool {
	const INVALID_CATALOG_NAME: &str = "3D000";
	error
		.as_database_error()
		.and_then(|error| error.code())
		.is_some_and(|code| code == INVALID_CATALOG_NAME)
}

/// The check on an open connection that is outside a transaction.
pub(super) async fn verify(
	connection: &mut PgConnection,
) -> std::result::Result<DatabaseLineage, LineageError> {
	let mut snapshot = connection
		.begin_with("BEGIN ISOLATION LEVEL REPEATABLE READ, READ ONLY")
		.await?;
	let mut tables = relations(&mut snapshot).await?;
	let ledger = tables.iter().position(|table| table == LEDGER);
	let ledger = ledger.map(|ledger| tables.remove(ledger));
	// Old tables settle it, even for a login that may not read the ledger.
	let applied = if ledger.is_some() && !tables.iter().any(|table| is_legacy_table(table)) {
		applied_migrations(&mut snapshot).await?
	} else {
		Vec::new()
	};
	let database = Query::select()
		.expr(Expr::cust("current_database()::text"))
		.to_string(PostgresQueryBuilder);
	let database: String = sqlx::query_scalar(&database)
		.fetch_one(&mut *snapshot)
		.await?;
	snapshot.rollback().await?;
	judge(tables, &applied)
		.map_err(|evidence| IncompatibleLegacyDatabase { database, evidence }.into())
}

fn is_legacy_table(table: &str) -> bool {
	LEGACY_TABLES.contains(&table)
}

/// Decide from the tables, without the ledger, and the applied migrations.
fn judge(
	tables: Vec<String>,
	applied: &[(String, String)],
) -> std::result::Result<DatabaseLineage, LegacyEvidence> {
	let legacy = tables
		.iter()
		.filter(|table| is_legacy_table(table))
		.cloned()
		.collect::<Vec<_>>();
	if !legacy.is_empty() {
		return Err(LegacyEvidence::Tables(legacy));
	}
	let ours = applied
		.iter()
		.any(|(app, name)| (app.as_str(), name.as_str()) == FIRST_MIGRATION);
	// A migration this release doesn't know may come from a newer one, so it is
	// left to the check of the history itself.
	let foreign = applied
		.iter()
		.filter(|(app, name)| {
			!ours
				|| LEGACY_APPS.contains(&app.as_str())
				|| LEGACY_FIRST_MIGRATIONS.contains(&name.as_str())
		})
		.map(|(app, name)| format!("{app}/{name}"))
		.collect::<Vec<_>>();
	if !foreign.is_empty() {
		return Err(LegacyEvidence::Migrations(foreign));
	}
	match (ours, tables.is_empty()) {
		(true, _) => Ok(DatabaseLineage::Workspace),
		(false, true) => Ok(DatabaseLineage::Empty),
		(false, false) => Err(LegacyEvidence::UnknownTables(tables)),
	}
}

/// Every table and view that neither PostgreSQL nor an extension owns. A name
/// outside the `public` schema carries its schema.
async fn relations(connection: &mut PgConnection) -> Result<Vec<String>> {
	let class = Alias::new("c");
	let namespace = Alias::new("n");
	let sql = Query::select()
		.expr(Expr::cust(
			"CASE n.nspname WHEN 'public' THEN '' ELSE n.nspname::text || '.' END || c.relname::text",
		))
		.from_as(Alias::new("pg_class"), class.clone())
		.join(
			JoinType::InnerJoin,
			TableRef::table_alias(Alias::new("pg_namespace"), namespace.clone()),
			SimpleExpr::from(Expr::col((namespace.clone(), Alias::new("oid"))))
				.eq(Expr::col((class.clone(), Alias::new("relnamespace")))),
		)
		.and_where(SimpleExpr::from(Expr::cust(
			"c.relkind IN ('r', 'p', 'v', 'm', 'f')",
		)))
		.and_where(SimpleExpr::from(Expr::cust(
			"n.nspname <> 'information_schema' AND n.nspname NOT LIKE 'pg\\_%'",
		)))
		.and_where(SimpleExpr::from(Expr::cust(
			"NOT EXISTS (SELECT FROM pg_depend d WHERE d.classid = 'pg_class'::regclass \
			 AND d.objid = c.oid AND d.deptype = 'e')",
		)))
		.order_by((namespace, Alias::new("nspname")), Order::Asc)
		.order_by((class, Alias::new("relname")), Order::Asc)
		.to_string(PostgresQueryBuilder);
	Ok(sqlx::query_scalar(&sql).fetch_all(connection).await?)
}

async fn applied_migrations(connection: &mut PgConnection) -> Result<Vec<(String, String)>> {
	let sql = Query::select()
		.column(Alias::new("app"))
		.column(Alias::new("name"))
		.from((Alias::new("public"), Alias::new(LEDGER)))
		.order_by(Alias::new("id"), Order::Asc)
		.to_string(PostgresQueryBuilder);
	Ok(sqlx::query_as(&sql).fetch_all(connection).await?)
}

#[cfg(test)]
mod tests;
