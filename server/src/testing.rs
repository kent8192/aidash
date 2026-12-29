//! A real migrated clone and the same role and persistence adapter the server uses.
use crate::{
	Store,
	database::{
		test_database::{self, DatabaseFixture},
		test_root,
	},
	models::Workspaces,
};
use aidash_domain::{WorkspaceId, ids::IdentityId};
use std::sync::Arc;

pub(crate) async fn workspace() -> (DatabaseFixture, Store, WorkspaceId, IdentityId) {
	let db = test_database::database().await;
	let scope = db.workspace("shared").await;
	let ws = scope.workspace().unwrap();
	let pool = db.pool().await;
	let root = tokio::task::spawn_blocking(tempfile::tempdir)
		.await
		.unwrap()
		.unwrap();
	let blobs = aidash_integrations::blob_store::LocalBlobStore::new(root.path()).unwrap();
	let mut store = Store::new(pool, Arc::new(blobs));
	store.test_root = Some(Arc::new(root));
	let person = test_root(async |outside| {
		crate::identity::configure_test(&mut store, outside)
			.await
			.unwrap();
		store
			.pool
			.atomic_with(outside, &scope, async |tx| {
				Ok(Workspaces::rows(tx, ws)
					.await?
					.pop()
					.unwrap()
					.owner_identity_id)
			})
			.await
			.unwrap()
	})
	.await;
	(db, store, ws.into(), person.into())
}
