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

	/// The scope of the Shared Workspace with this slug, which the first call
	/// creates with an Owner of its own.
	pub(crate) async fn workspace(&self, slug: &str) -> DatabaseScope {
		let mut tx = self.begin_fixture().await;
		let existing: Option<Uuid> =
			native::query_scalar("SELECT id FROM workspaces WHERE slug = $1")
				.bind(slug)
				.scalar_optional(&mut *tx)
				.await
				.unwrap();
		let workspace = match existing {
			Some(workspace) => workspace,
			None => {
				let owner = identity(&mut tx, slug).await;
				let workspace = Uuid::new_v4();
				native::query(
					"INSERT INTO workspaces (id, slug, label, kind, owner_identity_id, dreaming_enabled) \
					 VALUES ($1, $2, $3, 'shared', $4, false)",
				)
				.bind(workspace)
				.bind(slug)
				.bind(LABEL)
				.bind(owner)
				.execute(&mut *tx)
				.await
				.unwrap();
				member(&mut tx, workspace, owner, "owner").await;
				workspace
			}
		};
		tx.commit().await.unwrap();
		DatabaseScope::Workspace(workspace)
	}

	/// A transaction that reaches the rows of every Workspace.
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

/// Make `identity` an `owner` or a `member` of a Shared Workspace.
pub(crate) async fn member(tx: &mut Transaction, workspace: Uuid, identity: Uuid, role: &str) {
	native::query(
		"INSERT INTO workspace_members (workspace_id, identity_id, role) VALUES ($1, $2, $3)",
	)
	.bind(workspace)
	.bind(identity)
	.bind(role)
	.execute(&mut **tx)
	.await
	.unwrap();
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
