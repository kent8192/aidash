//! What `aidash migrate` and the startup check make of a database and its migration sources.
use super::*;
use crate::{
	bootstrap::migrate,
	database::test_database::{self, with_login},
};
use aidash_test_infra::postgres::{self, FixtureDatabase};
use rstest::rstest;
use std::path::Path;

fn sources() -> PathBuf {
	Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations")
}

async fn count(root: &Path) -> usize {
	FilesystemSource::new(root)
		.all_migrations()
		.await
		.unwrap()
		.len()
}

/// A root with only one app of this release.
fn only(app: &str) -> tempfile::TempDir {
	let root = tempfile::tempdir().unwrap();
	copy_directory(&sources().join(app), &root.path().join(app)).unwrap();
	root
}

/// An empty database as a deployment prepares it, dropped when the test ends.
struct Empty {
	server: String,
	name: String,
	logins: FixtureDatabase,
}

impl Empty {
	async fn new() -> Self {
		let server = postgres::shared_fast_postgres_url().await;
		let name = format!("migrate_{}", uuid::Uuid::new_v4().simple());
		let logins = postgres::prepare_database(&server, &name).await;
		Self {
			server,
			name,
			logins,
		}
	}
}

impl Drop for Empty {
	fn drop(&mut self) {
		postgres::schedule_database_drop(self.server.clone(), self.name.clone());
	}
}

fn refusal(result: Result<()>) -> String {
	match result {
		Err(Error::Invalid(reason)) => reason,
		other => panic!("not refused: {other:?}"),
	}
}

#[tokio::test]
async fn a_plan_leaves_an_empty_database_alone_and_a_migration_makes_it_current() {
	let database = Empty::new().await;
	let logins = &database.logins;
	let all = count(&sources()).await;
	let status = async || {
		ledger_status(&logins.server_url, &[sources()])
			.await
			.unwrap()
	};

	migrate(&logins.owner_url, &["--plan".into()])
		.await
		.unwrap();
	let pending = status().await;
	assert!(matches!(pending, LedgerStatus::Pending(count) if count == all));
	assert_eq!(
		refusal(pending.require_current()),
		format!(
			"{all} migrations are not applied; run `aidash migrate` as the database owner first"
		)
	);

	migrate(&logins.owner_url, &[]).await.unwrap();
	assert!(matches!(status().await, LedgerStatus::Current));
	status().await.require_current().unwrap();
}

#[tokio::test]
async fn the_startup_check_tells_an_absent_database_from_another_or_a_hidden_history() {
	// Arrange
	let db = test_database::database().await;
	let closed = std::net::TcpListener::bind("127.0.0.1:0")
		.unwrap()
		.local_addr()
		.unwrap();
	let mut absent = reqwest::Url::parse(&db.url).unwrap();
	absent.set_port(Some(closed.port())).unwrap();
	let older = only("workspaces");
	let nothing = tempfile::tempdir().unwrap();

	// Act
	let current = ledger_status(&db.url, &[sources()]).await.unwrap();
	let absent = ledger_status(absent.as_str(), &[sources()]).await.unwrap();
	let newer = ledger_status(&db.url, &[older.path().into()])
		.await
		.unwrap();
	let without_sources = ledger_status(&db.url, &[nothing.path().into()]).await;
	let runner = with_login(&db.url, "aidash_runner");
	let hidden = ledger_status(&runner, &[sources()]).await;

	// Assert
	current.require_current().unwrap();
	assert!(matches!(
		absent.require_current(),
		Err(Error::Unavailable(_))
	));
	assert!(refusal(newer.require_current()).starts_with("unknown migration history"));
	assert!(matches!(
		without_sources,
		Err(Error::Invalid(reason)) if reason == "Aidash migration sources are missing"
	));
	assert!(hidden.unwrap_err().has_database_code("42501"));
}

#[tokio::test]
async fn migrations_refuse_sources_and_histories_that_do_not_fit() {
	// Arrange
	let db = test_database::database().await;
	let nothing = tempfile::tempdir().unwrap();
	let older = only("workspaces");
	let at = |root: &Path| {
		let root = root.to_str().unwrap().to_owned();
		vec!["--migrations-dir".to_owned(), root]
	};
	let words = |line: &str| {
		line.split_whitespace()
			.map(str::to_owned)
			.collect::<Vec<_>>()
	};

	// Act + Assert
	assert_eq!(
		refusal(run(&CommandContext::default()).await),
		"migration database is required"
	);
	for (args, reason) in [
		(
			words("--migrations-dir"),
			"missing value for --migrations-dir",
		),
		(words("--squash"), "unsupported migrate option --squash"),
		(at(nothing.path()), "Aidash migration sources are missing"),
		(
			at(older.path()),
			"unknown migration history; restore a supported database before continuing",
		),
		(
			words("execution 0007_run_activities --fake"),
			"Aidash baseline reversal cannot be faked; apply its backward operations",
		),
	] {
		let told = refusal(migrate(&db.owner_url, &args).await);
		assert_eq!(told, reason, "{args:?}");
	}

	// A ledger that lost a row on which a later one depends.
	DatabaseMigrationRecorder::new(db.owner_connection.clone())
		.unapply("workspaces", "0002_workspaces")
		.await
		.unwrap();
	assert_eq!(
		refusal(migrate(&db.owner_url, &[]).await),
		"inconsistent migration history: an applied dependency is missing"
	);
	let status = ledger_status(&db.url, &[sources()]).await.unwrap();
	assert!(matches!(status, LedgerStatus::Pending(1)));
}

/// Stands for the newest migration of an app, which every release can change.
const NEWEST: &str = "newest";

/// Only a rollback that would leave the schema behind is refused.
#[rstest]
#[case::everything(&[], true)]
#[case::one_app(&["execution"], true)]
#[case::the_last_one(&["execution", NEWEST], true)]
#[case::not_applied(&["execution", "0099_later"], true)]
#[case::an_earlier_one(&["execution", "0001_tasks"], false)]
#[case::all_of_an_app(&["execution", "zero"], false)]
#[tokio::test]
async fn a_faked_rollback_of_the_baseline_is_refused(
	#[case] args: &[&str],
	#[case] is_allowed: bool,
) {
	let migrations = FilesystemSource::new(sources())
		.all_migrations()
		.await
		.unwrap();
	let mut applied: Vec<_> = migrations
		.iter()
		.map(
			|migration| reinhardt::db::migrations::recorder::MigrationRecord {
				app: migration.app_label.clone(),
				name: migration.name.clone(),
				applied: chrono::Utc::now(),
			},
		)
		.collect();
	applied.sort_by(|a, b| a.name.cmp(&b.name));
	let of_app = applied.iter().filter(|row| row.app == "execution");
	let newest = &of_app.last().unwrap().name;
	let args = args.iter().map(|arg| match *arg {
		NEWEST => newest.clone(),
		arg => arg.to_owned(),
	});
	let context = CommandContext::new(args.collect());
	let checked = refuse_fake_baseline_rollback(&context, &applied, &migrations);
	assert_eq!(checked.is_ok(), is_allowed);
}

#[test]
fn several_roots_become_one_tree_that_goes_with_the_command() {
	// Arrange: an extension keeps its apps beside those of this release.
	let folder = tempfile::tempdir().unwrap();
	let (base, extension) = (folder.path().join("base"), folder.path().join("extension"));
	for (root, name, text) in [
		(&base, "workspaces/0001_first.rs", "first"),
		(&base, "workspaces/sql/up.sql", "SELECT 1"),
		(&base, "README.md", "not an app"),
		(&extension, "billing/0001_first.rs", "bill"),
	] {
		let file = root.join(name);
		std::fs::create_dir_all(file.parent().unwrap()).unwrap();
		std::fs::write(file, text).unwrap();
	}

	// Act
	let single = Tree::stage(std::slice::from_ref(&base)).unwrap();
	let merged = Tree::stage(&[base.clone(), extension]).unwrap();

	// Assert
	assert_eq!(single.path(), base);
	let path = merged.path().to_owned();
	let read = |name: &str| std::fs::read_to_string(path.join(name)).unwrap();
	assert_eq!(read("workspaces/0001_first.rs"), "first");
	assert_eq!(read("workspaces/sql/up.sql"), "SELECT 1");
	assert_eq!(read("billing/0001_first.rs"), "bill");
	assert!(!path.join("README.md").exists());
	drop((single, merged));
	assert!(!path.exists(), "the copy is gone");
	assert!(base.join("README.md").is_file(), "the source stays");
}

#[test]
fn an_app_in_two_roots_or_a_missing_root_is_refused() {
	let root = tempfile::tempdir().unwrap();
	std::fs::create_dir(root.path().join("workspaces")).unwrap();
	let twice = Tree::stage(&[root.path().into(), root.path().into()]);
	assert_eq!(
		refusal(twice.map(drop)),
		"migration app workspaces is in more than one root"
	);
	let missing = root.path().join("absent");
	let told = refusal(Tree::stage(&[root.path().into(), missing.clone()]).map(drop));
	assert!(
		told.starts_with(&format!("migration root {}: ", missing.display())),
		"{told}"
	);
}
