//! Disposable PostgreSQL clones using the same physical migrations as the binaries.
use aidash_test_infra::{migrations, postgres};
use std::path::Path;
use uuid::Uuid;

pub struct WorkspaceDatabase {
	pub server_url: String,
	pub owner_url: String,
	admin: String,
	name: String,
}
impl WorkspaceDatabase {
	pub async fn new() -> Self {
		let admin = postgres::shared_fast_postgres_url().await;
		let name = format!("workspace_{}", Uuid::new_v4().simple());
		let roots = [Path::new(env!("CARGO_MANIFEST_DIR")).join("../../server/migrations")];
		let db = migrations::provision_cloned_database(&admin, &roots, &name).await;
		Self {
			admin,
			name,
			server_url: db.server_url,
			owner_url: db.owner_url,
		}
	}
}
impl Drop for WorkspaceDatabase {
	fn drop(&mut self) {
		postgres::schedule_database_drop(self.admin.clone(), self.name.clone());
	}
}
