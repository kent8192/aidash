use super::*;
use crate::database::{
	classification,
	runtime::{connect, connect_command, connect_maintenance},
	setup_roles::provision,
	test_database::{DatabaseFixture, database, with_login},
};
use aidash_test_infra::postgres;
use rstest::rstest;
use std::path::Path;
use uuid::Uuid;

/// The first migrations of an old history, in the order they were applied.
const OLD_LEDGER: [(&str, &str); 3] = [
	("operations", "0000_environment"),
	("execution", "0001_functions"),
	("federation", "0001_functions"),
];

fn rows(rows: &[(&str, &str)]) -> Vec<(String, String)> {
	rows.iter()
		.map(|(app, name)| ((*app).to_owned(), (*name).to_owned()))
		.collect()
}

fn names(names: &[&str]) -> Vec<String> {
	names.iter().map(|name| (*name).to_owned()).collect()
}

#[rstest]
#[case::nothing(&[], &[], DatabaseLineage::Empty)]
#[case::started(&[], &[FIRST_MIGRATION], DatabaseLineage::Workspace)]
#[case::migrated(&["tasks", "tenants", "workspaces"], &[FIRST_MIGRATION], DatabaseLineage::Workspace)]
// Whether a newer history fits this release is another check's question.
#[case::newer(
	&["later", "tasks"],
	&[FIRST_MIGRATION, ("workspaces", "0099_later"), ("later", "0001_later")],
	DatabaseLineage::Workspace
)]
fn a_new_or_own_database_is_accepted(
	#[case] tables: &[&str],
	#[case] applied: &[(&str, &str)],
	#[case] lineage: DatabaseLineage,
) {
	assert_eq!(judge(names(tables), &rows(applied)), Ok(lineage));
}

#[rstest]
#[case::old_tables(&["nodes", "tasks", "tenants"], &OLD_LEDGER, LegacyEvidence::Tables(names(&["nodes"])))]
#[case::old_tables_beside_this_history(
	&["nodes", "tasks", "tenants"],
	&[FIRST_MIGRATION],
	LegacyEvidence::Tables(names(&["nodes"]))
)]
// `tasks`, `messages` and `tenants` exist in both histories, so the ledger decides.
#[case::old_ledger(
	&["messages", "tasks", "tenants"],
	&OLD_LEDGER,
	LegacyEvidence::Migrations(names(&[
		"operations/0000_environment", "execution/0001_functions", "federation/0001_functions",
	]))
)]
#[case::old_ledger_without_tables(
	&[],
	&[("execution", "0001_functions")],
	LegacyEvidence::Migrations(names(&["execution/0001_functions"]))
)]
#[case::old_rows_beside_this_history(
	&["tasks"],
	&[FIRST_MIGRATION, ("tenant_apps", "0003_packages"), ("identity", "0002_tables")],
	LegacyEvidence::Migrations(names(&["tenant_apps/0003_packages", "identity/0002_tables"]))
)]
#[case::another_application(
	&["posts"],
	&[("blog", "0001_initial")],
	LegacyEvidence::Migrations(names(&["blog/0001_initial"]))
)]
#[case::tables_without_a_ledger(&["tenants"], &[], LegacyEvidence::UnknownTables(names(&["tenants"])))]
fn another_installation_is_refused_with_what_gave_it_away(
	#[case] tables: &[&str],
	#[case] applied: &[(&str, &str)],
	#[case] evidence: LegacyEvidence,
) {
	assert_eq!(judge(names(tables), &rows(applied)), Err(evidence));
}

#[test]
fn a_refusal_names_the_database_the_reason_and_the_way_out() {
	let refusal = IncompatibleLegacyDatabase {
		database: "aidash_a".into(),
		evidence: LegacyEvidence::Tables(names(&["a", "b", "c", "d", "e", "f", "g"])),
	};
	assert_eq!(
		refusal.to_string(),
		"the database \"aidash_a\" belongs to another installation: it has tables from before \
		 Workspaces (a, b, c, d, e and 2 more). Give this release an empty database of its own; \
		 nothing was changed here"
	);
}

/// What the check knows the two histories by must stay true of this one.
#[test]
fn this_history_has_its_first_migration_and_no_old_name() {
	let migrations = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
	let (app, first) = FIRST_MIGRATION;
	assert!(
		migrations.join(app).join(format!("{first}.rs")).is_file(),
		"{app}/{first}"
	);
	for table in classification::TABLES {
		assert!(!is_legacy_table(table.name), "{}", table.name);
	}
	for app in LEGACY_APPS {
		assert!(!migrations.join(app).exists(), "{app}");
	}
	for app in std::fs::read_dir(migrations).unwrap() {
		let app = app.unwrap().path();
		for name in LEGACY_FIRST_MIGRATIONS {
			let old = app.join(format!("{name}.rs"));
			assert!(!old.exists(), "{}", old.display());
		}
	}
}

/// A database outside the migrated template, dropped when the test ends.
struct Scratch {
	admin_url: String,
	server: String,
	name: String,
}

impl Scratch {
	/// An empty database as a deployment prepares it: extensions and default
	/// privileges, and no table.
	async fn new() -> (Self, postgres::FixtureDatabase) {
		let server = postgres::shared_fast_postgres_url().await;
		let name = format!("lineage_{}", Uuid::new_v4().simple());
		let logins = postgres::prepare_database(&server, &name).await;
		let scratch = Self {
			admin_url: postgres::database_admin_url(&server, &name),
			server,
			name,
		};
		(scratch, logins)
	}

	async fn run(&self, sql: &str) {
		let mut admin = PgConnection::connect(&self.admin_url).await.unwrap();
		sqlx::raw_sql(sql).execute(&mut admin).await.unwrap();
		admin.close().await.unwrap();
	}

	/// Everything a refusal must leave alone: the objects with their owners,
	/// privileges and options, the rows, and the server's roles.
	async fn state(&self) -> Vec<String> {
		let mut admin = PgConnection::connect(&self.admin_url).await.unwrap();
		let state = sqlx::query_scalar(
			"SELECT format('%s %s %s %s %s %s', oid, relname, relkind, relowner, relacl, reloptions) \
			 FROM pg_class WHERE relnamespace = 'public'::regnamespace \
			 UNION ALL SELECT format('%s %s %s', oid, proname, prosrc) \
			 FROM pg_proc WHERE pronamespace = 'public'::regnamespace \
			 UNION ALL SELECT format('%s %s %s', d.oid, d.datdba, d.datacl) \
			 FROM pg_database d WHERE d.datname = current_database() \
			 UNION ALL SELECT format('%s %s', a.oid, a) FROM pg_authid a \
			 UNION ALL SELECT format('%s %s', oid, defaclacl) FROM pg_default_acl \
			 UNION ALL SELECT format('%s %s', xmin, t) FROM tenants t \
			 UNION ALL SELECT format('%s %s', xmin, m) FROM reinhardt_migrations m ORDER BY 1",
		)
		.fetch_all(&mut admin)
		.await
		.unwrap();
		admin.close().await.unwrap();
		state
	}
}

impl Drop for Scratch {
	fn drop(&mut self) {
		postgres::schedule_database_drop(self.server.clone(), self.name.clone());
	}
}

/// Nothing that opens or prepares a database starts on an old installation, and
/// the attempts leave no trace in it.
#[tokio::test]
async fn an_old_installation_is_refused_everywhere_and_left_as_it_was() {
	// Arrange: an old database with its tables, ledger, rows and privileges.
	let (scratch, logins) = Scratch::new().await;
	scratch
		.run(
			"SET ROLE aidash_owner; \
			 CREATE TABLE tenants (name text PRIMARY KEY); \
			 CREATE TABLE nodes (id uuid PRIMARY KEY, tenant text REFERENCES tenants (name)); \
			 CREATE TABLE tasks (id uuid PRIMARY KEY, tenant text REFERENCES tenants (name)); \
			 CREATE TABLE reinhardt_migrations (id serial PRIMARY KEY, app text, name text); \
			 INSERT INTO tenants VALUES ('acme'); \
			 INSERT INTO reinhardt_migrations (app, name) VALUES ('operations', '0000_environment')",
		)
		.await;
	let before = scratch.state().await;
	let refused = |error: String| {
		assert!(error.contains("belongs to another installation"), "{error}");
		assert!(error.contains("(nodes)"), "{error}");
	};

	// Act + Assert: the check itself says why.
	let refusal = verify_clean_or_compatible_database(&logins.owner_url)
		.await
		.unwrap_err();
	let LineageError::Incompatible(refusal) = refusal else {
		panic!("{refusal}");
	};
	assert_eq!(
		refusal,
		IncompatibleLegacyDatabase {
			database: scratch.name.clone(),
			evidence: LegacyEvidence::Tables(names(&["nodes"])),
		}
	);
	// The servers' and commands' pools make the same check.
	refused(
		connect(&logins.server_url, 1)
			.await
			.err()
			.unwrap()
			.to_string(),
	);
	refused(
		connect_command(&logins.server_url, 1)
			.await
			.err()
			.unwrap()
			.to_string(),
	);
	refused(
		connect_maintenance(&logins.owner_url, 1)
			.await
			.err()
			.unwrap()
			.to_string(),
	);
	// A login that may not read the ledger learns as much from the tables.
	refused(
		connect(&with_login(&logins.server_url, "aidash_preview"), 1)
			.await
			.err()
			.unwrap()
			.to_string(),
	);
	// Role setup stops before it changes a role or takes the database over.
	refused(
		provision(&scratch.admin_url, [])
			.await
			.unwrap_err()
			.to_string(),
	);
	assert_eq!(scratch.state().await, before);
}

/// The first migration stops an engine that runs without the check, on the same
/// databases.
#[rstest]
#[case::old_tables("CREATE TABLE tenants (name text)", "already holds tables: tenants")]
#[case::a_table_outside_the_public_schema(
	"CREATE SCHEMA legacy CREATE TABLE notes (id int)",
	"already holds tables: legacy.notes"
)]
#[case::old_ledger_without_tables(
	"CREATE TABLE reinhardt_migrations (id serial PRIMARY KEY, app text, name text); \
	 INSERT INTO reinhardt_migrations (app, name) VALUES ('operations', '0000_environment')",
	"has applied another migration history: operations/0000_environment"
)]
#[tokio::test]
async fn the_first_migration_refuses_what_the_check_refuses(
	#[case] old: &str,
	#[case] reason: &str,
) {
	// Arrange
	let (scratch, _) = Scratch::new().await;
	scratch.run(old).await;
	let refusal = verify_clean_or_compatible_database(&scratch.admin_url)
		.await
		.unwrap_err();
	assert!(
		matches!(refusal, LineageError::Incompatible(_)),
		"{refusal}"
	);
	let mut engine = PgConnection::connect(&scratch.admin_url).await.unwrap();
	// Act
	let refusal = sqlx::raw_sql(include_str!(concat!(
		env!("CARGO_MANIFEST_DIR"),
		"/migrations/workspaces/sql/forward/0001_workspace_scope.sql"
	)))
	.execute(&mut engine)
	.await
	.unwrap_err();
	// Assert
	let refusal = refusal.as_database_error().unwrap();
	assert_eq!(refusal.code().as_deref(), Some("55000"), "{refusal}");
	assert_eq!(refusal.message(), format!("this database {reason}"));
	let started: bool =
		sqlx::query_scalar("SELECT to_regproc('public.aidash_system_scope') IS NOT NULL")
			.fetch_one(&mut engine)
			.await
			.unwrap();
	assert!(!started);
	engine.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn an_empty_database_and_a_migrated_one_are_told_apart(#[future] database: DatabaseFixture) {
	// The extensions' own objects don't make a database someone's, and neither
	// does the ledger that a first run creates before it applies anything.
	let (scratch, logins) = Scratch::new().await;
	assert_eq!(
		verify_clean_or_compatible_database(&logins.owner_url)
			.await
			.unwrap(),
		DatabaseLineage::Empty
	);
	scratch
		.run("CREATE TABLE reinhardt_migrations (id serial PRIMARY KEY, app text, name text)")
		.await;
	assert_eq!(
		verify_clean_or_compatible_database(&scratch.admin_url)
			.await
			.unwrap(),
		DatabaseLineage::Empty
	);
	// A view in a schema of its own does.
	scratch
		.run("CREATE SCHEMA reporting; CREATE VIEW reporting.totals AS SELECT 1")
		.await;
	let refusal = verify_clean_or_compatible_database(&scratch.admin_url)
		.await
		.unwrap_err();
	assert!(
		matches!(&refusal, LineageError::Incompatible(refusal)
			if refusal.evidence == LegacyEvidence::UnknownTables(names(&["reporting.totals"]))),
		"{refusal}"
	);

	let database = database.await;
	for url in [&database.owner_url, &database.url] {
		assert_eq!(
			verify_clean_or_compatible_database(url).await.unwrap(),
			DatabaseLineage::Workspace
		);
	}
}

#[tokio::test]
async fn a_database_that_does_not_exist_yet_is_empty() {
	let server = postgres::shared_fast_postgres_url().await;
	let missing = postgres::database_admin_url(&server, "aidash_missing");
	assert_eq!(
		verify_clean_or_compatible_database(&missing).await.unwrap(),
		DatabaseLineage::Empty
	);
}
