use super::*;
use crate::database::{
	fixture::PoolFixture as _,
	lock_order::{Update, Workspaces, lock_one_held},
	native::{Pool, Transaction, query, query_scalar},
	policy::SCOPE_MISSING,
	test_database::{self as seed, DatabaseFixture, database, with_login},
};
use chrono::{DateTime, Duration, Utc};
use rstest::rstest;
use std::path::{Path, PathBuf};

/// PostgreSQL's refusal of a row that a policy's `WITH CHECK` excludes.
const POLICY_REFUSED: &str = "42501";
/// PostgreSQL's refusal of a write in a read-only transaction.
const READ_ONLY: &str = "25006";
/// PostgreSQL's report of a violated check, which the guard triggers use too.
const CHECK_VIOLATED: &str = "23514";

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
/// statement can widen or switch a transaction's scope after it began. The
/// functions behind the lookups are the exception: they read across Tenants for one
/// query, and put the caller's scope back.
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
			[MODE_SETTING, TENANT_SETTING, WORKSPACE_SETTING]
				.iter()
				.any(|setting| {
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
			"migrations/execution/sql/forward/0004_tenant_month_spend.sql",
			"migrations/workspaces/sql/forward/0003_workspace_lookups.sql",
			"src/database/scope.rs",
		]
	);
}

/// A Collection of the scope's Workspace, as a row to look for.
async fn collection(
	tx: &mut Transaction,
	scope: &DatabaseScope,
	name: &str,
) -> crate::Result<Uuid> {
	let id = Uuid::new_v4();
	query(
		"INSERT INTO collections (id, workspace_id, slug, label, created_by) \
		 VALUES ($1, $2, $3, $3, 'test')",
	)
	.bind(id)
	.bind(scope.workspace().unwrap())
	.bind(name)
	.execute(&mut **tx)
	.await?;
	Ok(id)
}

/// A Connection of the scope's Tenant, as a row to look for.
async fn connection(
	tx: &mut Transaction,
	scope: &DatabaseScope,
	name: &str,
) -> crate::Result<Uuid> {
	let id = Uuid::new_v4();
	query(
		"INSERT INTO tenant_connections (id, tenant_id, name, provider, destinations, operations) \
		 VALUES ($1, $2, $3, 'custom', '[\"api.example.test\"]', '[]')",
	)
	.bind(id)
	.bind(scope.tenant().unwrap())
	.bind(name)
	.execute(&mut **tx)
	.await?;
	Ok(id)
}

const COLLECTIONS: &str = "SELECT label FROM collections ORDER BY label";
const CONNECTIONS: &str = "SELECT name FROM tenant_connections ORDER BY name";

async fn names(pool: &Pool, scope: &DatabaseScope, rows: &str) -> crate::Result<Vec<String>> {
	query_scalar(rows).scalar_all(pool.in_scope(scope)).await
}

/// A pool for one of the runtime logins, set up as its process does.
async fn pool_of(db: &DatabaseFixture, login: &str, connections: u32) -> Pool {
	Pool::from(
		crate::database::runtime::connect(&with_login(&db.url, login), connections)
			.await
			.unwrap()
			.into_postgres()
			.unwrap(),
	)
}

#[track_caller]
fn refused<T>(result: crate::Result<T>, code: &str, what: &str) {
	let error = result.err().unwrap_or_else(|| panic!("{what} was allowed"));
	assert!(error.has_database_code(code), "{what}: {error}");
}

/// The server and its Workers are separate logins, and the policies bind both.
#[rstest]
#[case::server("aidash_server")]
#[case::worker("aidash_worker")]
#[tokio::test]
async fn a_workspace_scope_reaches_only_its_own_rows(
	#[future] database: DatabaseFixture,
	#[case] login: &str,
) {
	// Arrange: one Collection in a Workspace, in its sibling and in another Tenant.
	let db = database.await;
	let acme = db.workspace("acme").await;
	let mut tx = db.begin_fixture().await;
	collection(&mut tx, &acme, "ours").await.unwrap();
	tx.commit().await.unwrap();
	let pool = pool_of(&db, login, 2).await;

	for other in [
		db.workspace_in("acme", "lab").await,
		db.workspace("globex").await,
	] {
		let mut tx = db.begin_fixture().await;
		let theirs = collection(&mut tx, &other, "theirs").await.unwrap();
		tx.commit().await.unwrap();

		// Act + Assert: reads see the scope's own rows.
		assert_eq!(names(&pool, &acme, COLLECTIONS).await.unwrap(), ["ours"]);
		assert_eq!(names(&pool, &other, COLLECTIONS).await.unwrap(), ["theirs"]);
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
		let planted = collection(&mut tx, &other, "planted").await;
		refused(planted, POLICY_REFUSED, "a row in another Workspace");
		tx.rollback().await.unwrap();
		let moved = query("UPDATE collections SET workspace_id = $1")
			.bind(other.workspace().unwrap())
			.execute(pool.in_scope(&acme))
			.await;
		refused(moved, POLICY_REFUSED, "moving a row to another Workspace");
		assert_eq!(names(&pool, &acme, COLLECTIONS).await.unwrap(), ["ours"]);
		assert_eq!(names(&pool, &other, COLLECTIONS).await.unwrap(), ["theirs"]);
	}
	pool.close().await;
}

/// Only the server decides who may read a Workspace and what it may spend (ADR 0285). A
/// Worker still locks the row, for which PostgreSQL asks the right to update it.
#[rstest]
#[case::server("aidash_server", true)]
#[case::worker("aidash_worker", false)]
#[tokio::test]
async fn a_worker_locks_a_workspace_without_changing_it(
	#[future] database: DatabaseFixture,
	#[case] login: &str,
	#[case] allowed: bool,
) {
	// Arrange
	let db = database.await;
	let acme = db.workspace("acme").await;
	let pool = pool_of(&db, login, 1).await;

	for change in [
		"access_mode = 'restricted'",
		"monthly_budget_nanocredits = 1",
		"label = 'Mine'",
	] {
		let mut tx = pool.begin(&acme).await.unwrap();
		// Act
		let locked = lock_one_held::<Workspaces, Update>(&mut tx, acme.workspace().unwrap())
			.await
			.unwrap();
		let changed = query(&format!("UPDATE workspaces SET {change}"))
			.execute(&mut *tx)
			.await;
		// Assert
		assert!(locked.is_some());
		if allowed {
			assert_eq!(changed.unwrap().rows_affected(), 1, "{change}");
		} else {
			refused(changed, POLICY_REFUSED, change);
		}
		tx.rollback().await.unwrap();
	}
	pool.close().await;
}

/// The Workspaces of a Tenant share its rows. Its own scope reaches those alone: what
/// a Workspace holds takes that Workspace's scope, whoever asks.
#[rstest]
#[case::server("aidash_server")]
#[case::worker("aidash_worker")]
#[tokio::test]
async fn a_tenant_scope_reaches_its_own_rows_and_no_workspace(
	#[future] database: DatabaseFixture,
	#[case] login: &str,
) {
	// Arrange
	let db = database.await;
	let (acme, globex) = (db.workspace("acme").await, db.workspace("globex").await);
	let mut tx = db.begin_fixture().await;
	collection(&mut tx, &acme, "ours").await.unwrap();
	connection(&mut tx, &acme, "ours").await.unwrap();
	let theirs = connection(&mut tx, &globex, "theirs").await.unwrap();
	tx.commit().await.unwrap();
	let pool = pool_of(&db, login, 2).await;
	let tenant = DatabaseScope::Tenant(acme.tenant().unwrap());

	// Act + Assert: one Tenant's rows and never another's, from either scope.
	for scope in [tenant, acme] {
		assert_eq!(names(&pool, &scope, CONNECTIONS).await.unwrap(), ["ours"]);
		for statement in [
			"UPDATE tenant_connections SET name = 'taken' WHERE id = $1",
			"DELETE FROM tenant_connections WHERE id = $1",
		] {
			let changed = query(statement)
				.bind(theirs)
				.execute(pool.in_scope(&scope))
				.await
				.unwrap();
			assert_eq!(changed.rows_affected(), 0, "{statement}");
		}
		let mut tx = pool.begin(&scope).await.unwrap();
		let planted = connection(&mut tx, &globex, "planted").await;
		refused(planted, POLICY_REFUSED, "a row in another Tenant");
		tx.rollback().await.unwrap();
		let moved = query("UPDATE tenant_connections SET tenant_id = $1")
			.bind(globex.tenant().unwrap())
			.execute(pool.in_scope(&scope))
			.await;
		refused(moved, POLICY_REFUSED, "moving a row to another Tenant");
	}
	// Workspace-owned rows are not empty to a Tenant scope. They are out of reach.
	for statement in [
		COLLECTIONS,
		"SELECT slug FROM workspaces",
		"UPDATE collections SET label = 'taken'",
		"DELETE FROM collections",
	] {
		let reached = query(statement).execute(pool.in_scope(&tenant)).await;
		refused(reached, SCOPE_MISSING, statement);
	}
	let mut tx = pool.begin(&tenant).await.unwrap();
	let planted = collection(&mut tx, &acme, "planted").await;
	refused(planted, SCOPE_MISSING, "a Collection from a Tenant scope");
	tx.rollback().await.unwrap();
	pool.close().await;
}

/// A missing scope is an error, never an empty Tenant or Workspace. PostgreSQL
/// evaluates a policy for the rows a statement scans, so there has to be one.
#[rstest]
#[tokio::test]
#[allow(clippy::disallowed_methods)] // The statement without a transaction is the case.
async fn work_without_a_usable_scope_cannot_reach_owned_rows(#[future] database: DatabaseFixture) {
	let db = database.await;
	let acme = db.workspace("acme").await;
	let mut tx = db.begin_fixture().await;
	collection(&mut tx, &acme, "ours").await.unwrap();
	connection(&mut tx, &acme, "ours").await.unwrap();
	tx.commit().await.unwrap();
	let pool = db.pool().await;
	let missing = |error: sqlx::Error, what: &str| {
		assert_eq!(
			error.as_database_error().unwrap().code().unwrap(),
			SCOPE_MISSING,
			"{what}"
		);
	};

	// A global transaction reaches the global tables alone.
	let mut tx = pool.begin(&DatabaseScope::Global).await.unwrap();
	let people: i64 = query_scalar("SELECT count(*) FROM identities")
		.scalar_one(&mut *tx)
		.await
		.unwrap();
	assert_eq!(people, 1);
	let unscoped = collection(&mut tx, &acme, "unscoped").await;
	refused(unscoped, SCOPE_MISSING, "a Collection without a scope");
	tx.rollback().await.unwrap();
	for rows in [COLLECTIONS, CONNECTIONS] {
		let read = names(&pool, &DatabaseScope::Global, rows).await;
		refused(read, SCOPE_MISSING, rows);
		// So does a statement outside any transaction this module opened.
		let bare = sqlx::query(rows).fetch_all(pool.driver()).await;
		missing(bare.unwrap_err(), rows);
	}

	// Settings that name no scope, or not the one that a table needs.
	let tenant = &acme.tenant().unwrap().to_string();
	let workspace = &acme.workspace().unwrap().to_string();
	for (rows, mode, tenant, workspace) in [
		(COLLECTIONS, "workspace", tenant.as_str(), ""),
		(COLLECTIONS, "workspace", tenant, "acme"),
		(
			COLLECTIONS,
			"workspace",
			tenant,
			"00000000-0000-0000-0000-00000000000G",
		),
		(COLLECTIONS, "tenant", tenant, workspace),
		(COLLECTIONS, "", tenant, workspace),
		(COLLECTIONS, "superuser", tenant, workspace),
		(CONNECTIONS, "tenant", "", workspace),
		(CONNECTIONS, "workspace", "", workspace),
		(CONNECTIONS, "tenant", "acme", workspace),
		(CONNECTIONS, "", tenant, workspace),
		(CONNECTIONS, "superuser", tenant, workspace),
	] {
		let mut tx = pool.driver().begin().await.unwrap();
		sqlx::query(
			"SELECT set_config($1, $2, true), set_config($3, $4, true), set_config($5, $6, true)",
		)
		.bind(MODE_SETTING)
		.bind(mode)
		.bind(TENANT_SETTING)
		.bind(tenant)
		.bind(WORKSPACE_SETTING)
		.bind(workspace)
		.execute(&mut *tx)
		.await
		.unwrap();
		let read = sqlx::query(rows).fetch_all(&mut *tx).await;
		missing(
			read.unwrap_err(),
			&format!("{rows} in {mode:?} {tenant:?} {workspace:?}"),
		);
		tx.rollback().await.unwrap();
	}
	pool.close().await;
}

#[rstest]
#[tokio::test]
async fn a_scan_reads_every_tenant_and_workspace_and_writes_none(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (acme, globex) = (db.workspace("acme").await, db.workspace("globex").await);
	let mut tx = db.begin_fixture().await;
	for (scope, name) in [(acme, "ours"), (globex, "theirs")] {
		collection(&mut tx, &scope, name).await.unwrap();
		connection(&mut tx, &scope, name).await.unwrap();
	}
	tx.commit().await.unwrap();
	let pool = db.pool().await;
	let scan = DatabaseScope::System(SystemScan::WorkerDemand);

	for rows in [COLLECTIONS, CONNECTIONS] {
		assert_eq!(names(&pool, &scan, rows).await.unwrap(), ["ours", "theirs"]);
	}
	let name: String = query_scalar("SELECT current_setting('application_name')")
		.scalar_one(pool.in_scope(&scan))
		.await
		.unwrap();
	assert!(name.ends_with("|system:worker-demand"), "{name}");
	for statement in [
		"UPDATE collections SET label = 'taken'",
		"DELETE FROM collections",
		"UPDATE tenant_connections SET name = 'taken'",
		"DELETE FROM tenant_connections",
	] {
		let written = query(statement).execute(pool.in_scope(&scan)).await;
		refused(written, READ_ONLY, statement);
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
	let mut tx = db.begin_fixture().await;
	collection(&mut tx, &acme, "ours").await.unwrap();
	connection(&mut tx, &acme, "ours").await.unwrap();
	tx.commit().await.unwrap();
	let (tenant, workspace) = (acme.tenant().unwrap(), acme.workspace().unwrap());
	// The login's own defaults name a scope, as a mistaken `ALTER ROLE` would.
	let admin = sqlx::PgPool::connect(&db.admin_url).await.unwrap();
	let database: String = sqlx::query_scalar("SELECT current_database()")
		.fetch_one(&admin)
		.await
		.unwrap();
	for setting in [
		format!("{MODE_SETTING} = 'system'"),
		format!("{TENANT_SETTING} = '{tenant}'"),
		format!("{WORKSPACE_SETTING} = '{workspace}'"),
	] {
		sqlx::raw_sql(&format!(
			"ALTER ROLE aidash_server IN DATABASE {database} SET {setting}"
		))
		.execute(&admin)
		.await
		.unwrap();
	}
	admin.close().await;
	let pool = pool_of(&db, "aidash_server", 1).await;
	let bare = async || {
		let (backend, mode, tenant, workspace): (i32, String, String, String) = sqlx::query_as(
			"SELECT pg_backend_pid(), current_setting('aidash.scope_mode'), \
			 current_setting('aidash.tenant_id'), current_setting('aidash.workspace_id')",
		)
		.fetch_one(pool.driver())
		.await
		.unwrap();
		assert_eq!([mode, tenant, workspace], ["", "", ""]);
		for rows in [COLLECTIONS, CONNECTIONS] {
			let error = sqlx::query(rows)
				.fetch_all(pool.driver())
				.await
				.unwrap_err();
			assert_eq!(
				error.as_database_error().unwrap().code().unwrap(),
				SCOPE_MISSING
			);
		}
		backend
	};

	// Before any scope, after a committed one of each kind and after a rolled back one.
	let session = bare().await;
	assert_eq!(names(&pool, &acme, COLLECTIONS).await.unwrap(), ["ours"]);
	assert_eq!(bare().await, session);
	let own = DatabaseScope::Tenant(tenant);
	assert_eq!(names(&pool, &own, CONNECTIONS).await.unwrap(), ["ours"]);
	assert_eq!(bare().await, session);
	let tx = pool.begin(&acme).await.unwrap();
	tx.rollback().await.unwrap();
	assert_eq!(bare().await, session);
	// After a borrower that set a scope for the whole session.
	let mut borrowed = pool.driver().acquire().await.unwrap();
	sqlx::query(
		"SELECT set_config($1, 'workspace', false), set_config($2, $3, false), set_config($4, $5, false)",
	)
	.bind(MODE_SETTING)
	.bind(TENANT_SETTING)
	.bind(tenant.to_string())
	.bind(WORKSPACE_SETTING)
	.bind(workspace.to_string())
	.execute(&mut *borrowed)
	.await
	.unwrap();
	drop(borrowed);
	assert_eq!(bare().await, session);
	pool.close().await;
}

/// The row policies take the two ids of a scope on trust. Reaching one Tenant's
/// Workspace with another Tenant's Registry and budget takes a pair that never opens.
#[rstest]
#[tokio::test]
async fn a_workspace_scope_names_the_tenant_around_it(#[future] database: DatabaseFixture) {
	let db = database.await;
	let (acme, globex) = (db.workspace("acme").await, db.workspace("globex").await);
	let pool = db.pool().await;
	let pair = |tenant: DatabaseScope, workspace_id| DatabaseScope::Workspace {
		tenant_id: tenant.tenant().unwrap(),
		workspace_id,
	};

	let mixed = pool
		.begin(&pair(globex, acme.workspace().unwrap()))
		.await
		.err()
		.expect("a Workspace of another Tenant");
	assert!(matches!(mixed, Error::NotFound(_)), "{mixed}");

	// An id that no Workspace has yet opens, which is how one is created, and the new
	// row belongs to the Tenant of the scope.
	let founder: Uuid = query_scalar("SELECT owner_identity_id FROM tenants")
		.scalar_one(pool.in_scope(&acme))
		.await
		.unwrap();
	let new = pair(acme, Uuid::new_v4());
	let create = async |tenant: Uuid| {
		let mut tx = pool.begin(&new).await.unwrap();
		query(
			"INSERT INTO workspaces \
			 (id, workspace_id, tenant_id, slug, label, access_mode, created_by, dreaming_enabled) \
			 VALUES ($1, $1, $2, 'new', 'New', 'open', $3, true)",
		)
		.bind(new.workspace().unwrap())
		.bind(tenant)
		.bind(founder)
		.execute(&mut *tx)
		.await?;
		tx.commit().await
	};
	let elsewhere = create(globex.tenant().unwrap()).await;
	refused(elsewhere, CHECK_VIOLATED, "a Workspace in another Tenant");
	create(acme.tenant().unwrap()).await.unwrap();
	pool.begin(&new).await.unwrap().rollback().await.unwrap();
	pool.close().await;
}

#[rstest]
#[tokio::test]
async fn a_person_finds_their_tenants_before_choosing_one(#[future] database: DatabaseFixture) {
	// Arrange: a person with a Personal Tenant who joined one of two others.
	let db = database.await;
	let (acme, _) = (db.workspace("acme").await, db.workspace("globex").await);
	let mut tx = db.begin_fixture().await;
	let person = seed::identity(&mut tx, "ada").await;
	seed::member(&mut tx, acme.tenant().unwrap(), person, "member").await;
	seed::tenant(&mut tx, "ada", "personal", person).await;
	tx.commit().await.unwrap();
	let pool = db.pool().await;

	// Act: the question comes from a transaction with no Tenant.
	let mut tx = pool.begin(&DatabaseScope::Global).await.unwrap();
	let found = identity_tenants(&mut *tx, person).await.unwrap();
	let stranger = identity_tenants(&mut *tx, Uuid::new_v4()).await.unwrap();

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
	let after = query("SELECT slug FROM tenants").execute(&mut *tx).await;
	refused(after, SCOPE_MISSING, "a Tenant after the lookup");
	tx.rollback().await.unwrap();
	// Inside a Workspace the answer is the same, and the scope stays as it was.
	let mut tx = pool.begin(&acme).await.unwrap();
	assert_eq!(identity_tenants(&mut *tx, person).await.unwrap().len(), 2);
	let own: Vec<String> = query_scalar("SELECT slug FROM tenants")
		.scalar_all(&mut *tx)
		.await
		.unwrap();
	assert_eq!(own, ["acme"]);
	tx.rollback().await.unwrap();
	pool.close().await;
}

/// Who sees a Workspace, and who may open it (ADR 0285).
#[rstest]
#[tokio::test]
async fn a_person_sees_the_workspaces_that_their_membership_opens(
	#[future] database: DatabaseFixture,
) {
	// Arrange: an Open and a Restricted Workspace, and people around them.
	let db = database.await;
	let (acme, globex) = (db.workspace("acme").await, db.workspace("globex").await);
	let tenant = acme.tenant().unwrap();
	let mut tx = db.begin_fixture().await;
	let owner: Uuid = query_scalar("SELECT owner_identity_id FROM tenants WHERE id = $1")
		.bind(tenant)
		.scalar_one(&mut *tx)
		.await
		.unwrap();
	let mut person = async |name, role| {
		let id = seed::identity(&mut tx, name).await;
		seed::member(&mut tx, tenant, id, role).await;
		id
	};
	let admin = person("ada", "admin").await;
	let joined = person("grace", "member").await;
	let member = person("alan", "member").await;
	let secret = seed::workspace(&mut tx, tenant, "secret", "restricted", owner).await;
	query(
		"INSERT INTO workspace_members \
		 (workspace_id, tenant_id, identity_id, added_by, history_disclosure_accepted) \
		 VALUES ($1, $2, $3, $4, true)",
	)
	.bind(secret)
	.bind(tenant)
	.bind(joined)
	.bind(owner)
	.execute(&mut *tx)
	.await
	.unwrap();
	let solo = seed::identity(&mut tx, "solo").await;
	let personal = seed::tenant(&mut tx, "solo", "personal", solo).await;
	seed::workspace(&mut tx, personal, "diary", "restricted", solo).await;
	tx.commit().await.unwrap();
	let pool = db.pool().await;
	let seen = async |scope: &DatabaseScope, person| {
		let mut tx = pool.begin(scope).await.unwrap();
		let seen = tenant_workspaces(&mut *tx, person).await;
		tx.rollback().await.unwrap();
		seen.map(|seen| {
			seen.into_iter()
				.map(|workspace| (workspace.slug, workspace.is_member))
				.collect::<Vec<_>>()
		})
	};

	// Act + Assert: whoever runs the Tenant sees a Restricted Workspace they may not
	// open yet. Another member doesn't learn that it exists.
	let (open, all) = (("acme".to_owned(), true), "secret".to_owned());
	for scope in [DatabaseScope::Tenant(tenant), acme] {
		for (person, expected) in [
			(owner, vec![open.clone(), (all.clone(), false)]),
			(admin, vec![open.clone(), (all.clone(), false)]),
			(joined, vec![open.clone(), (all.clone(), true)]),
			(member, vec![open.clone()]),
			(solo, vec![]),
		] {
			assert_eq!(seen(&scope, person).await.unwrap(), expected, "{scope:?}");
		}
	}
	assert_eq!(seen(&globex, owner).await.unwrap(), []);
	let own = DatabaseScope::Tenant(personal);
	assert_eq!(
		seen(&own, solo).await.unwrap(),
		[("diary".to_owned(), true)]
	);
	for scope in [
		DatabaseScope::Global,
		DatabaseScope::System(SystemScan::ReadyRuns),
	] {
		let without_a_tenant = seen(&scope, owner).await;
		refused(
			without_a_tenant,
			SCOPE_MISSING,
			"the Workspaces of no Tenant",
		);
	}
	pool.close().await;
}

/// A link names an invitation or a Workspace before anyone knows its Tenant. The
/// answer is that Tenant and nothing else.
#[rstest]
#[tokio::test]
async fn an_invitation_and_a_workspace_name_their_tenant(#[future] database: DatabaseFixture) {
	let db = database.await;
	let acme = db.workspace("acme").await;
	let token = [7_u8; 32];
	let mut tx = db.begin_fixture().await;
	query(
		"INSERT INTO tenant_invitations \
		 (id, tenant_id, invited_by, role, token_hash, history_disclosure_accepted, expires_at) \
		 SELECT $1, id, owner_identity_id, 'member', $2, true, now() + interval '1 day' \
		 FROM tenants WHERE id = $3",
	)
	.bind(Uuid::new_v4())
	.bind(token.as_slice())
	.bind(acme.tenant().unwrap())
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let pool = db.pool().await;

	let mut tx = pool.begin(&DatabaseScope::Global).await.unwrap();
	assert_eq!(
		invitation_tenant(&mut *tx, &token).await.unwrap(),
		acme.tenant()
	);
	assert_eq!(
		invitation_tenant(&mut *tx, &[8_u8; 32]).await.unwrap(),
		None
	);
	assert_eq!(
		workspace_tenant(&mut *tx, acme.workspace().unwrap())
			.await
			.unwrap(),
		acme.tenant()
	);
	assert_eq!(
		workspace_tenant(&mut *tx, Uuid::new_v4()).await.unwrap(),
		None
	);
	let after = query("SELECT id FROM tenant_invitations")
		.execute(&mut *tx)
		.await;
	refused(after, SCOPE_MISSING, "an invitation after the lookup");
	tx.rollback().await.unwrap();
	pool.close().await;
}

/// A model call that began `at`, under a Task of its own that keeps nothing for a judge.
async fn model_call(
	tx: &mut Transaction,
	scope: &DatabaseScope,
	reserved: i64,
	settled: Option<i64>,
	at: DateTime<Utc>,
) {
	let task = seed::task(tx, scope, 1).await.unwrap();
	query(
		"INSERT INTO inference_attempts \
		 (id, workspace_id, tenant_id, task_id, run_id, execution_generation, model, \
		 request_digest, reserved_nanocredits, settled_nanocredits, settled_at, outcome, created_at) \
		 VALUES ($1, $2, $3, $1, $1, 1, 'model', repeat('0', 64), $4, $5::bigint, \
		 CASE WHEN $5 IS NOT NULL THEN $6::timestamptz END, \
		 CASE WHEN $5 IS NULL THEN 'dispatched' ELSE 'completed' END, $6)",
	)
	.bind(task)
	.bind(scope.workspace().unwrap())
	.bind(scope.tenant().unwrap())
	.bind(reserved)
	.bind(settled)
	.bind(at)
	.execute(&mut **tx)
	.await
	.unwrap();
}

/// The month of a Tenant is the sum over its Workspaces. A Workspace gets that sum to
/// check a paid call against, and still no row of its siblings.
#[rstest]
#[case::server("aidash_server")]
#[case::worker("aidash_worker")]
#[tokio::test]
async fn a_month_of_spending_covers_the_tenant_and_shows_no_sibling(
	#[future] database: DatabaseFixture,
	#[case] login: &str,
) {
	// Arrange: calls of two Workspaces, some still running, one of last month and one
	// of another Tenant.
	let db = database.await;
	let acme = db.workspace("acme").await;
	let lab = db.workspace_in("acme", "lab").await;
	let globex = db.workspace("globex").await;
	let start = Utc::now() - Duration::hours(1);
	let end = start + Duration::days(1);
	let mut tx = db.begin_fixture().await;
	for (scope, reserved, settled, at) in [
		(acme, 1, None, start),
		(acme, 20, Some(10), start),
		(lab, 100, None, start),
		(lab, 2_000, Some(1_000), start),
		(lab, 10_000, None, start - Duration::microseconds(1)),
		(lab, 20_000, Some(20_000), end),
		(globex, 100_000, Some(100_000), start),
	] {
		model_call(&mut tx, &scope, reserved, settled, at).await;
	}
	tx.commit().await.unwrap();
	let pool = pool_of(&db, login, 2).await;

	// Act + Assert
	for scope in [acme, lab, DatabaseScope::Tenant(acme.tenant().unwrap())] {
		let mut tx = pool.begin(&scope).await.unwrap();
		let spent = tenant_month_spend(&mut tx, start, end).await.unwrap();
		assert_eq!(
			spent,
			TenantSpending {
				reserved_nanocredits: 101,
				settled_nanocredits: 1_010,
				judge_headroom_nanocredits: 0,
			},
			"{scope:?}"
		);
		tx.rollback().await.unwrap();
	}
	// The function takes the lock itself, whoever calls it.
	let mut tx = pool.begin(&acme).await.unwrap();
	query("SELECT * FROM aidash_tenant_month_spend($1, $2)")
		.bind(start)
		.bind(end)
		.execute(&mut *tx)
		.await
		.unwrap();
	let own: i64 = query_scalar("SELECT count(*) FROM inference_attempts")
		.scalar_one(&mut *tx)
		.await
		.unwrap();
	assert_eq!(own, 2);
	// Until this transaction ends, no other Workspace of the Tenant reserves.
	let mut rival = pool.begin_elsewhere(&lab).await.unwrap();
	query("SET LOCAL lock_timeout = '50ms'")
		.execute(&mut *rival)
		.await
		.unwrap();
	let waited = tenant_month_spend(&mut rival, start, end).await;
	refused(waited, "55P03", "a second reservation in one Tenant");
	rival.rollback().await.unwrap();
	tx.rollback().await.unwrap();
	let mut tx = pool.begin(&DatabaseScope::Global).await.unwrap();
	let unscoped = tenant_month_spend(&mut tx, start, end).await;
	refused(unscoped, SCOPE_MISSING, "the spending of no Tenant");
	tx.rollback().await.unwrap();
	let mut tx = pool
		.begin(&DatabaseScope::Tenant(Uuid::new_v4()))
		.await
		.unwrap();
	let gone = tenant_month_spend(&mut tx, start, end).await;
	assert!(matches!(gone, Err(crate::Error::NotFound(_))), "{gone:?}");
	tx.rollback().await.unwrap();
	pool.close().await;
}

/// What the open Tasks of a Tenant keep for their Goal judges is out of reach of all its
/// Workspaces. No Workspace can spend what a sibling needs to have its result judged.
#[rstest]
#[tokio::test]
async fn an_open_task_keeps_its_judgment_money_from_the_whole_tenant(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let db = database.await;
	let acme = db.workspace("acme").await;
	let lab = db.workspace_in("acme", "lab").await;
	let idle = db.workspace_in("acme", "idle").await;
	let globex = db.workspace("globex").await;
	let pool = pool_of(&db, "aidash_worker", 1).await;
	// This month is over. All the Tasks are open after it, and still count.
	let start = Utc::now() - Duration::days(60);
	let end = start + Duration::days(30);

	for (lab_budget, tasks, calls, kept) in [
		(
			None,
			vec![
				(acme, "active", 1),
				(lab, "active", 20),
				(lab, "waiting_for_human", 300),
				(lab, "stopped", 4_000),
				(lab, "failed", 50_000),
				(globex, "active", 600_000),
			],
			vec![],
			321,
		),
		// The judges of a Workspace can't spend more than it may. What its Tasks ask for
		// beyond that stays with its siblings.
		(Some(100_i64), vec![], vec![], 101),
		// What it holds and has paid this month is gone for its judges too, which leaves 15.
		(
			Some(100),
			vec![],
			vec![
				(acme, 1_000, None, start),
				(lab, 60, None, start),
				(lab, 50, Some(25), start),
				(lab, 10_000, None, start - Duration::microseconds(1)),
			],
			16,
		),
		// A call may cost more than it held, and more than the budget.
		(Some(100), vec![], vec![(lab, 10, Some(90), start)], 1),
		(None, vec![], vec![], 321),
		// Too much for one sum. It fills the budget and does not stop the Tenant's calls
		// with an error.
		(
			None,
			vec![(acme, "active", i64::MAX), (lab, "active", i64::MAX)],
			vec![],
			i64::MAX,
		),
	] {
		let mut tx = db.begin_fixture().await;
		// `idle` may spend a lot. It has no Task, so it keeps nothing.
		for (scope, budget) in [(lab, lab_budget), (idle, Some(7_000_000))] {
			query("UPDATE workspaces SET monthly_budget_nanocredits = $2 WHERE id = $1")
				.bind(scope.workspace().unwrap())
				.bind(budget)
				.execute(&mut *tx)
				.await
				.unwrap();
		}
		for (scope, status, headroom) in tasks {
			let task = seed::task(&mut tx, &scope, 1).await.unwrap();
			// Named here for the same reason as in `seed::task`.
			let table = "tasks";
			query(&format!(
				"UPDATE {table} SET status = $2, judge_headroom_nanocredits = $3, \
				 ended_at = CASE WHEN $2 IN ('stopped', 'failed') THEN now() END WHERE id = $1"
			))
			.bind(task)
			.bind(status)
			.bind(headroom)
			.execute(&mut *tx)
			.await
			.unwrap();
		}
		for (scope, reserved, settled, at) in calls {
			model_call(&mut tx, &scope, reserved, settled, at).await;
		}
		tx.commit().await.unwrap();

		// Act
		let mut tx = pool.begin(&acme).await.unwrap();
		let spent = tenant_month_spend(&mut tx, start, end).await.unwrap();
		tx.rollback().await.unwrap();

		// Assert
		assert_eq!(spent.judge_headroom_nanocredits, kept);
	}
	pool.close().await;
}

/// The turns of the Tenant Configurator belong to no Workspace. They count even if the Tenant has
/// none, and once however many it has.
#[rstest]
#[tokio::test]
async fn a_month_of_spending_covers_the_turns_of_the_configurator(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let db = database.await;
	let start = Utc::now() - Duration::hours(1);
	let end = start + Duration::days(1);
	let mut tx = db.begin_fixture().await;
	let owner = seed::identity(&mut tx, "configurator").await;
	let empty = seed::tenant(&mut tx, "empty", "shared", owner).await;
	tx.commit().await.unwrap();
	let acme = db.workspace("acme").await;
	db.workspace_in("acme", "lab").await;
	let mut tx = db.begin_fixture().await;
	for tenant in [empty, acme.tenant().unwrap()] {
		let session = Uuid::new_v4();
		query(
			"INSERT INTO configurator_sessions (id, tenant_id, title, created_by) \
			 VALUES ($1, $2, 'Setup', $3)",
		)
		.bind(session)
		.bind(tenant)
		.bind(owner)
		.execute(&mut *tx)
		.await
		.unwrap();
		for (sequence, reserved, settled, at) in [
			(0_i64, 7_i64, 0_i64, start),
			(1, 0, 30, start),
			(2, 500, 500, start - Duration::microseconds(1)),
			(3, 500, 500, end),
		] {
			query(
				"INSERT INTO configurator_messages (id, tenant_id, session_id, sequence, \
				 author_kind, body, reserved_nanocredits, settled_nanocredits, input_tokens, \
				 output_tokens, created_at) \
				 VALUES ($1, $2, $3, $4, 'configurator', '', $5, $6, 0, 0, $7)",
			)
			.bind(Uuid::new_v4())
			.bind(tenant)
			.bind(session)
			.bind(sequence)
			.bind(reserved)
			.bind(settled)
			.bind(at)
			.execute(&mut *tx)
			.await
			.unwrap();
		}
	}
	model_call(&mut tx, &acme, 1, Some(200), start).await;
	tx.commit().await.unwrap();
	let pool = pool_of(&db, "aidash_server", 1).await;

	// Act + Assert
	for (scope, settled) in [(DatabaseScope::Tenant(empty), 30), (acme, 230)] {
		let mut tx = pool.begin(&scope).await.unwrap();
		let spent = tenant_month_spend(&mut tx, start, end).await.unwrap();
		tx.rollback().await.unwrap();
		assert_eq!(
			(spent.reserved_nanocredits, spent.settled_nanocredits),
			(7, settled),
			"{scope:?}"
		);
	}
	pool.close().await;
}
