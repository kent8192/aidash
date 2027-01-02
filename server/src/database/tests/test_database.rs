//! A migrated PostgreSQL database for unit tests, cloned from the template that
//! `aidash-test-infra` keeps on a shared container (ADR 0269). It depends on no
//! app, so the database module's tests need nothing above that module.
use crate::database::{
	fixture::PoolFixture as _,
	native::{self, Pool, Transaction},
	scope::{DatabaseScope, TEST_FIXTURE},
};
use aidash_test_infra::postgres::{self, FixtureDatabase};
use futures_util::{
	FutureExt,
	future::{BoxFuture, Shared},
};
use reinhardt::db::backends::DatabaseConnection;
use std::{path::Path, sync::Arc};
use uuid::Uuid;

pub(crate) use aidash_test_infra::postgres::with_login;

/// The label a fixture Workspace starts with. Tests change it to see what was
/// committed.
pub(crate) const LABEL: &str = "Default";

pub(crate) type DatabaseFuture = Shared<BoxFuture<'static, DatabaseFixture>>;

struct DropDatabaseGuard {
	admin_url: String,
	database: String,
}

impl Drop for DropDatabaseGuard {
	fn drop(&mut self) {
		postgres::schedule_database_drop(self.admin_url.clone(), self.database.clone());
	}
}

/// One disposable database, which is dropped with the last clone of this handle.
#[derive(Clone)]
pub(crate) struct DatabaseFixture {
	/// The server's login, which row-level security binds.
	pub(crate) connection: DatabaseConnection,
	/// The login that owns the schema, for fault injection.
	pub(crate) owner_connection: DatabaseConnection,
	pub(crate) url: String,
	pub(crate) owner_url: String,
	/// The container's superuser on this database.
	pub(crate) admin_url: String,
	_dropped: Arc<DropDatabaseGuard>,
}

impl DatabaseFixture {
	/// A pool of its own for the server's login.
	pub(crate) async fn pool(&self) -> Pool {
		Pool::from(
			crate::database::runtime::connect(&self.url, 4)
				.await
				.unwrap()
				.into_postgres()
				.unwrap(),
		)
	}

	/// The scope of the Workspace with this slug, alone in a Shared Tenant of the
	/// same slug.
	pub(crate) async fn workspace(&self, slug: &str) -> DatabaseScope {
		self.workspace_in(slug, slug).await
	}

	/// The scope of the Open Workspace `slug` of the Shared Tenant `tenant`. The
	/// first call creates each of them, the Tenant with an Owner of its own.
	pub(crate) async fn workspace_in(&self, tenant: &str, slug: &str) -> DatabaseScope {
		let mut tx = self.begin_fixture().await;
		let existing: Option<(Uuid, Uuid)> =
			native::query_as("SELECT id, owner_identity_id FROM tenants WHERE slug = $1")
				.columns(&["id", "owner_identity_id"])
				.bind(tenant)
				.fetch_optional(&mut *tx)
				.await
				.unwrap();
		let (tenant_id, owner) = match existing {
			Some(found) => found,
			None => {
				let owner = identity(&mut tx, tenant).await;
				(self::tenant(&mut tx, tenant, "shared", owner).await, owner)
			}
		};
		let existing: Option<Uuid> =
			native::query_scalar("SELECT id FROM workspaces WHERE tenant_id = $1 AND slug = $2")
				.bind(tenant_id)
				.bind(slug)
				.scalar_optional(&mut *tx)
				.await
				.unwrap();
		let workspace_id = match existing {
			Some(workspace) => workspace,
			None => workspace(&mut tx, tenant_id, slug, "open", owner).await,
		};
		tx.commit().await.unwrap();
		DatabaseScope::Workspace {
			tenant_id,
			workspace_id,
		}
	}

	/// A transaction that reaches the rows of every Tenant and Workspace.
	pub(crate) async fn begin_fixture(&self) -> Transaction {
		self.begin_in(&TEST_FIXTURE).await
	}

	pub(crate) async fn begin_in(&self, scope: &DatabaseScope) -> Transaction {
		Pool::from(self.connection.clone().into_postgres().unwrap())
			.begin(scope)
			.await
			.unwrap()
	}
}

/// A person who can sign in.
pub(crate) async fn identity(tx: &mut Transaction, subject: &str) -> Uuid {
	let id = Uuid::new_v4();
	native::query(
		"INSERT INTO identities (id, issuer, subject) VALUES ($1, 'https://identity.test', $2)",
	)
	.bind(id)
	.bind(subject)
	.execute(&mut **tx)
	.await
	.unwrap();
	id
}

/// A `personal` or `shared` Tenant, with `owner` as its first member.
pub(crate) async fn tenant(tx: &mut Transaction, slug: &str, kind: &str, owner: Uuid) -> Uuid {
	let id = Uuid::new_v4();
	native::query(
		"INSERT INTO tenants (id, tenant_id, slug, label, kind, owner_identity_id) \
		 VALUES ($1, $1, $2, $3, $4, $5)",
	)
	.bind(id)
	.bind(slug)
	.bind(LABEL)
	.bind(kind)
	.bind(owner)
	.execute(&mut **tx)
	.await
	.unwrap();
	member(tx, id, owner, "owner").await;
	id
}

/// Make `identity` an `owner`, an `admin` or a `member` of a Tenant.
pub(crate) async fn member(tx: &mut Transaction, tenant: Uuid, identity: Uuid, role: &str) {
	native::query("INSERT INTO tenant_members (tenant_id, identity_id, role) VALUES ($1, $2, $3)")
		.bind(tenant)
		.bind(identity)
		.bind(role)
		.execute(&mut **tx)
		.await
		.unwrap();
}

/// An `open` or `restricted` Workspace of a Tenant, which nobody has joined.
pub(crate) async fn workspace(
	tx: &mut Transaction,
	tenant: Uuid,
	slug: &str,
	access_mode: &str,
	created_by: Uuid,
) -> Uuid {
	let id = Uuid::new_v4();
	native::query(
		"INSERT INTO workspaces \
		 (id, workspace_id, tenant_id, slug, label, access_mode, created_by, dreaming_enabled) \
		 VALUES ($1, $1, $2, $3, $4, $5, $6, false)",
	)
	.bind(id)
	.bind(tenant)
	.bind(slug)
	.bind(LABEL)
	.bind(access_mode)
	.bind(created_by)
	.execute(&mut **tx)
	.await
	.unwrap();
	id
}

/// An active Task of the scope's Workspace with its first Goal and one Run, all three
/// under the returned id. `participants` is the most Agents it may run at once.
pub(crate) async fn task(
	tx: &mut Transaction,
	scope: &DatabaseScope,
	participants: i32,
) -> crate::Result<Uuid> {
	let id = Uuid::new_v4();
	// The lock-order check takes every write to a core table it can read for a lock
	// without a proof. Rows that are new need none, so their tables are named here.
	let [tasks, runs] = ["tasks", "task_runs"];
	native::query(&format!(
		"WITH task AS (\
		 INSERT INTO {tasks} (id, workspace_id, requester_identity_id, title, initial_participants, \
		 max_concurrency, max_judgment_attempts, \
		 max_all_retired_review_rounds) \
		 SELECT $1, w.id, w.created_by, 'Task', 1, $3, 1, 1 FROM workspaces w WHERE w.id = $2\
		 ), goal AS (\
		 INSERT INTO task_goal_revisions (task_id, goal_revision, workspace_id, goal, approved_by) \
		 SELECT $1, 1, w.id, 'Goal', w.created_by FROM workspaces w WHERE w.id = $2) \
		 INSERT INTO {runs} (id, workspace_id, task_id, role_kind, agent_id, agent_version) \
		 VALUES ($1, $2, $1, 'participant', 'agent', '1')"
	))
	.bind(id)
	.bind(scope.workspace().unwrap())
	.bind(participants)
	.execute(&mut **tx)
	.await?;
	Ok(id)
}

/// A fresh database with every Community migration applied.
#[rstest::fixture]
pub(crate) fn database() -> DatabaseFuture {
	async move {
		let server = postgres::shared_fast_postgres_url().await;
		let name = format!("database_{}", Uuid::new_v4().simple());
		let roots = [Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations")];
		let FixtureDatabase {
			owner_url,
			server_url: url,
		} = aidash_test_infra::migrations::provision_cloned_database(&server, &roots, &name).await;
		let owner_connection =
			DatabaseConnection::connect_postgres_with_pool_size(&owner_url, Some(4))
				.await
				.expect("connect to the test database as its owner");
		let connection = crate::database::runtime::connect(&url, 12)
			.await
			.expect("connect to the test database as the server");
		DatabaseFixture {
			connection,
			owner_connection,
			url,
			owner_url,
			admin_url: postgres::database_admin_url(&server, &name),
			_dropped: Arc::new(DropDatabaseGuard {
				admin_url: server,
				database: name,
			}),
		}
	}
	.boxed()
	.shared()
}

/// What the login of this role can reach. A Worker reaches less than the server does.
pub(crate) async fn pool_of(
	db: &DatabaseFixture,
	login: &str,
	connections: u32,
) -> crate::database::native::Pool {
	crate::database::runtime::connect(&with_login(&db.url, login), connections)
		.await
		.unwrap()
		.into_postgres()
		.unwrap()
		.into()
}
