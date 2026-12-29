use super::*;
use crate::database::{
	fixture::PoolFixture as _,
	native::{Pool, Transaction, query, query_as, query_scalar},
	policy::SCOPE_MISSING,
	test_database::{DatabaseFixture, database, identity, member, with_login},
};
use rstest::rstest;
use std::path::{Path, PathBuf};

/// PostgreSQL's refusal of a row that a policy's `WITH CHECK` excludes.
const POLICY_REFUSED: &str = "42501";
/// PostgreSQL's refusal of a write in a read-only transaction.
const READ_ONLY: &str = "25006";

fn sources(directory: &Path, found: &mut Vec<PathBuf>) {
	for entry in std::fs::read_dir(directory).unwrap() {
		let path = entry.unwrap().path();
		if path.is_dir() {
			sources(&path, found);
		} else if path
			.extension()
			.is_some_and(|extension| extension == "rs" || extension == "sql")
		{
			found.push(path);
		}
	}
}

/// Only the code that opens transactions writes the scope settings, so no
/// statement can widen or switch a transaction's scope after it began. The two
/// lookup functions are the exception: they answer before a Workspace is chosen,
/// and put the caller's scope back.
#[test]
fn only_the_transaction_opener_writes_the_scope_settings() {
	let root = Path::new(env!("CARGO_MANIFEST_DIR"));
	let mut files = Vec::new();
	for directory in ["src", "migrations", "tests"] {
		if root.join(directory).is_dir() {
			sources(&root.join(directory), &mut files);
		}
	}
	let mut writers = files
		.iter()
		.filter(|path| {
			let text = std::fs::read_to_string(path).unwrap();
			[MODE_SETTING, WORKSPACE_SETTING].iter().any(|setting| {
				text.contains(&format!("{setting:?}"))
					|| text.contains(&format!("SET LOCAL {setting}"))
					|| text.contains(&format!("SET {setting}"))
					|| text.lines().any(|line| {
						line.contains("set_config") && line.contains(&format!("'{setting}'"))
					})
			})
		})
		.map(|path| {
			path.strip_prefix(root)
				.unwrap()
				.to_string_lossy()
				.into_owned()
		})
		.collect::<Vec<_>>();
	writers.sort();
	assert_eq!(
		writers,
		[
			"migrations/workspaces/sql/forward/0003_workspace_lookups.sql",
			"src/database/scope.rs",
		]
	);
}

/// A Collection of one Workspace, as a row to look for.
async fn collection(tx: &mut Transaction, workspace: Uuid, name: &str) -> crate::Result<Uuid> {
	let id = Uuid::new_v4();
	query(
		"INSERT INTO collections (id, workspace_id, slug, label, created_by) \
		 VALUES ($1, $2, $3, $3, 'test')",
	)
	.bind(id)
	.bind(workspace)
	.bind(name)
	.execute(&mut **tx)
	.await?;
	Ok(id)
}

async fn labels(pool: &Pool, scope: &DatabaseScope) -> crate::Result<Vec<String>> {
	query_scalar("SELECT label FROM collections ORDER BY label")
		.scalar_all(pool.in_scope(scope))
		.await
}

/// The server and its Workers are separate logins, and the policy binds both.
#[rstest]
#[case::server("aidash_server")]
#[case::worker("aidash_worker")]
#[tokio::test]
async fn a_workspace_scope_reaches_only_its_own_rows(
	#[future] database: DatabaseFixture,
	#[case] login: &str,
) {
	// Arrange: one Collection in each of two Workspaces.
	let db = database.await;
	let (acme, globex) = (db.workspace("acme").await, db.workspace("globex").await);
	let mut seed = db.begin_fixture().await;
	collection(&mut seed, acme.workspace().unwrap(), "ours")
		.await
		.unwrap();
	let theirs = collection(&mut seed, globex.workspace().unwrap(), "theirs")
		.await
		.unwrap();
	seed.commit().await.unwrap();
	let pool = Pool::from(
		crate::database::runtime::connect(&with_login(&db.url, login), 2)
			.await
			.unwrap()
			.into_postgres()
			.unwrap(),
	);

	// Act + Assert: reads see the scope's own rows.
	assert_eq!(labels(&pool, &acme).await.unwrap(), ["ours"]);
	assert_eq!(labels(&pool, &globex).await.unwrap(), ["theirs"]);
	// Naming the other Workspace's row changes nothing about who may reach it.
	for statement in [
		"UPDATE collections SET label = 'taken' WHERE id = $1",
		"DELETE FROM collections WHERE id = $1",
	] {
		let changed = query(statement)
			.bind(theirs)
			.execute(pool.in_scope(&acme))
			.await
			.unwrap();
		assert_eq!(changed.rows_affected(), 0, "{statement}");
	}
	// A row can neither be written into the other Workspace nor moved there.
	let mut tx = pool.begin(&acme).await.unwrap();
	let planted = collection(&mut tx, globex.workspace().unwrap(), "planted").await;
	assert!(planted.unwrap_err().has_database_code(POLICY_REFUSED));
	tx.rollback().await.unwrap();
	let moved = query("UPDATE collections SET workspace_id = $1")
		.bind(globex.workspace().unwrap())
		.execute(pool.in_scope(&acme))
		.await;
	assert!(moved.unwrap_err().has_database_code(POLICY_REFUSED));
	assert_eq!(labels(&pool, &acme).await.unwrap(), ["ours"]);
	assert_eq!(labels(&pool, &globex).await.unwrap(), ["theirs"]);
	pool.close().await;
}

/// A missing scope is an error, never an empty Workspace. PostgreSQL evaluates a
/// policy for the rows a statement scans, so there has to be one.
#[rstest]
#[tokio::test]
#[allow(clippy::disallowed_methods)] // The statement without a transaction is the case.
async fn work_without_a_usable_scope_cannot_reach_workspace_owned_rows(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let acme = db.workspace("acme").await;
	let mut seed = db.begin_fixture().await;
	collection(&mut seed, acme.workspace().unwrap(), "ours")
		.await
		.unwrap();
	seed.commit().await.unwrap();
	let pool = db.pool().await;
	let missing = |error: crate::Error| {
		assert!(error.has_database_code(SCOPE_MISSING), "{error}");
	};

	// A global transaction reaches the global tables alone.
	let mut tx = pool.begin(&DatabaseScope::Global).await.unwrap();
	let people: i64 = query_scalar("SELECT count(*) FROM identities")
		.scalar_one(&mut *tx)
		.await
		.unwrap();
	assert_eq!(people, 1);
	missing(
		collection(&mut tx, acme.workspace().unwrap(), "unscoped")
			.await
			.unwrap_err(),
	);
	tx.rollback().await.unwrap();
	missing(labels(&pool, &DatabaseScope::Global).await.unwrap_err());

	// So does a statement outside any transaction this module opened.
	let bare = sqlx::query("SELECT label FROM collections")
		.fetch_all(pool.driver())
		.await
		.unwrap_err();
	assert_eq!(
		bare.as_database_error().unwrap().code().unwrap(),
		SCOPE_MISSING
	);

	// A mode without a usable Workspace id is no scope either.
	for (mode, workspace) in [
		("workspace", ""),
		("workspace", "acme"),
		("workspace", "00000000-0000-0000-0000-00000000000G"),
		("tenant", "00000000-0000-0000-0000-000000000000"),
		("", "00000000-0000-0000-0000-000000000000"),
	] {
		let mut tx = pool.driver().begin().await.unwrap();
		sqlx::query("SELECT set_config($1, $2, true), set_config($3, $4, true)")
			.bind(MODE_SETTING)
			.bind(mode)
			.bind(WORKSPACE_SETTING)
			.bind(workspace)
			.execute(&mut *tx)
			.await
			.unwrap();
		let refused = sqlx::query("SELECT label FROM collections")
			.fetch_all(&mut *tx)
			.await
			.unwrap_err();
		assert_eq!(
			refused.as_database_error().unwrap().code().unwrap(),
			SCOPE_MISSING,
			"{mode:?} {workspace:?}"
		);
		tx.rollback().await.unwrap();
	}
	pool.close().await;
}

#[rstest]
#[tokio::test]
async fn a_scan_reads_every_workspace_and_writes_none(#[future] database: DatabaseFixture) {
	let db = database.await;
	let (acme, globex) = (db.workspace("acme").await, db.workspace("globex").await);
	let mut seed = db.begin_fixture().await;
	for (scope, name) in [(acme, "ours"), (globex, "theirs")] {
		collection(&mut seed, scope.workspace().unwrap(), name)
			.await
			.unwrap();
	}
	seed.commit().await.unwrap();
	let pool = db.pool().await;
	let scan = DatabaseScope::System(SystemScan::WorkerDemand);

	assert_eq!(labels(&pool, &scan).await.unwrap(), ["ours", "theirs"]);
	let name: String = query_scalar("SELECT current_setting('application_name')")
		.scalar_one(pool.in_scope(&scan))
		.await
		.unwrap();
	assert!(name.ends_with("|system:worker-demand"), "{name}");
	for statement in [
		"UPDATE collections SET label = 'taken'",
		"DELETE FROM collections",
	] {
		let refused = query(statement).execute(pool.in_scope(&scan)).await;
		assert!(
			refused.unwrap_err().has_database_code(READ_ONLY),
			"{statement}"
		);
	}
	pool.close().await;
}

/// A pool of one connection, so every borrower gets the same session.
#[rstest]
#[tokio::test]
#[allow(clippy::disallowed_methods)] // A borrower that leaves settings behind is the case.
async fn a_pooled_connection_never_carries_a_previous_scope(#[future] database: DatabaseFixture) {
	let db = database.await;
	let acme = db.workspace("acme").await;
	let mut seed = db.begin_fixture().await;
	collection(&mut seed, acme.workspace().unwrap(), "ours")
		.await
		.unwrap();
	seed.commit().await.unwrap();
	// The login's own defaults name a scope, as a mistaken `ALTER ROLE` would.
	let admin = sqlx::PgPool::connect(&db.admin_url).await.unwrap();
	let database: String = sqlx::query_scalar("SELECT current_database()")
		.fetch_one(&admin)
		.await
		.unwrap();
	for setting in [
		format!("{MODE_SETTING} = 'system'"),
		format!("{WORKSPACE_SETTING} = '{}'", acme.workspace().unwrap()),
	] {
		sqlx::raw_sql(&format!(
			"ALTER ROLE aidash_server IN DATABASE {database} SET {setting}"
		))
		.execute(&admin)
		.await
		.unwrap();
	}
	admin.close().await;
	let pool = Pool::from(
		crate::database::runtime::connect(&db.url, 1)
			.await
			.unwrap()
			.into_postgres()
			.unwrap(),
	);
	let bare = async || {
		let (backend, mode, workspace): (i32, String, String) = sqlx::query_as(
			"SELECT pg_backend_pid(), current_setting('aidash.scope_mode'), \
			 current_setting('aidash.workspace_id')",
		)
		.fetch_one(pool.driver())
		.await
		.unwrap();
		assert_eq!((mode.as_str(), workspace.as_str()), ("", ""));
		let error = sqlx::query("SELECT label FROM collections")
			.fetch_all(pool.driver())
			.await
			.unwrap_err();
		assert_eq!(
			error.as_database_error().unwrap().code().unwrap(),
			SCOPE_MISSING
		);
		backend
	};

	// Before any scope, after a committed one and after a rolled back one.
	let session = bare().await;
	assert_eq!(labels(&pool, &acme).await.unwrap(), ["ours"]);
	assert_eq!(bare().await, session);
	let tx = pool.begin(&acme).await.unwrap();
	tx.rollback().await.unwrap();
	assert_eq!(bare().await, session);
	// After a borrower that set a scope for the whole session.
	let mut borrowed = pool.driver().acquire().await.unwrap();
	sqlx::query("SELECT set_config($1, 'system', false)")
		.bind(MODE_SETTING)
		.execute(&mut *borrowed)
		.await
		.unwrap();
	drop(borrowed);
	assert_eq!(bare().await, session);
	pool.close().await;
}

#[rstest]
#[tokio::test]
async fn a_person_finds_their_workspaces_before_choosing_one(#[future] database: DatabaseFixture) {
	// Arrange: a person with a Personal Workspace who joined one of two others.
	let db = database.await;
	let (acme, _) = (db.workspace("acme").await, db.workspace("globex").await);
	let mut seed = db.begin_fixture().await;
	let person = identity(&mut seed, "ada").await;
	let personal = Uuid::new_v4();
	query(
		"INSERT INTO workspaces (id, slug, label, kind, owner_identity_id, dreaming_enabled) \
		 VALUES ($1, 'ada', 'Ada', 'personal', $2, true)",
	)
	.bind(personal)
	.bind(person)
	.execute(&mut *seed)
	.await
	.unwrap();
	query(
		"INSERT INTO workspace_members (workspace_id, identity_id, workspace_kind, role) \
		 VALUES ($1, $2, 'personal', 'owner')",
	)
	.bind(personal)
	.bind(person)
	.execute(&mut *seed)
	.await
	.unwrap();
	member(&mut seed, acme.workspace().unwrap(), person, "member").await;
	seed.commit().await.unwrap();
	let pool = db.pool().await;

	// Act: the question comes from a transaction with no Workspace.
	let mut tx = pool.begin(&DatabaseScope::Global).await.unwrap();
	let found = identity_workspaces(&mut *tx, person).await.unwrap();
	let stranger = identity_workspaces(&mut *tx, Uuid::new_v4()).await.unwrap();

	// Assert: exactly theirs, and the transaction still has no scope.
	let found = found
		.iter()
		.map(|found| {
			(
				found.slug.as_str(),
				found.kind.as_str(),
				found.role.as_str(),
			)
		})
		.collect::<Vec<_>>();
	assert_eq!(
		found,
		[("ada", "personal", "owner"), ("acme", "shared", "member")]
	);
	assert!(stranger.is_empty());
	let error = query("SELECT slug FROM workspaces")
		.fetch_all(&mut *tx)
		.await
		.err()
		.expect("a lookup leaves no scope behind");
	assert!(error.has_database_code(SCOPE_MISSING), "{error}");
	tx.rollback().await.unwrap();
	// Inside a Workspace the answer is the same, and the scope stays as it was.
	let mut tx = pool.begin(&acme).await.unwrap();
	assert_eq!(
		identity_workspaces(&mut *tx, person).await.unwrap().len(),
		2
	);
	let own: Vec<(String,)> = query_as("SELECT slug FROM workspaces")
		.columns(&["slug"])
		.fetch_all(&mut *tx)
		.await
		.unwrap();
	assert_eq!(own, [("acme".to_owned(),)]);
	tx.rollback().await.unwrap();
	pool.close().await;
}

#[rstest]
#[tokio::test]
async fn an_invitation_token_names_its_workspace_and_nothing_else(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let acme = db.workspace("acme").await;
	let token = vec![7_u8; 32];
	let mut seed = db.begin_fixture().await;
	query(
		"INSERT INTO workspace_invitations (id, workspace_id, invited_by, invitee_email_or_subject, \
		 token_hash, owner_history_disclosure_accepted, expires_at) \
		 SELECT $1, id, owner_identity_id, 'ada@example.test', $2, true, now() + interval '1 day' \
		 FROM workspaces WHERE id = $3",
	)
	.bind(Uuid::new_v4())
	.bind(token.clone())
	.bind(acme.workspace().unwrap())
	.execute(&mut *seed)
	.await
	.unwrap();
	seed.commit().await.unwrap();
	let pool = db.pool().await;

	let mut tx = pool.begin(&DatabaseScope::Global).await.unwrap();
	assert_eq!(
		invitation_workspace(&mut *tx, &token).await.unwrap(),
		acme.workspace()
	);
	assert_eq!(
		invitation_workspace(&mut *tx, &[8_u8; 32]).await.unwrap(),
		None
	);
	let error = query("SELECT id FROM workspace_invitations")
		.fetch_all(&mut *tx)
		.await
		.err()
		.expect("a lookup leaves no scope behind");
	assert!(error.has_database_code(SCOPE_MISSING), "{error}");
	tx.rollback().await.unwrap();
	pool.close().await;
}
