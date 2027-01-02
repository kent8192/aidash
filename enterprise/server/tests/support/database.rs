// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

use aidash_integrations::blob_store::LocalBlobStore;
use aidash_server::{Store, database::runtime};
use aidash_test_infra::{migrations, postgres};
use std::{path::Path, sync::Arc};
use uuid::Uuid;

pub struct Fixture {
	pub store: Store,
	_blobs: tempfile::TempDir,
	server: String,
	name: String,
}

impl Drop for Fixture {
	fn drop(&mut self) {
		postgres::schedule_database_drop(self.server.clone(), self.name.clone());
	}
}

pub async fn database() -> Fixture {
	database_with_url().await.0
}

pub async fn database_with_url() -> (Fixture, String) {
	let server = postgres::shared_fast_postgres_url().await;
	let name = format!("enterprise_{}", Uuid::new_v4().simple());
	let root = Path::new(env!("CARGO_MANIFEST_DIR"));
	let roots = [
		root.join("../../server/migrations"),
		root.join("migrations"),
	];
	let db = migrations::provision_cloned_database(&server, &roots, &name).await;
	let pool = runtime::connect(&db.server_url, 4)
		.await
		.unwrap()
		.into_postgres()
		.unwrap();
	let blobs = tempfile::tempdir().unwrap();
	let store = Store::new(
		pool.into(),
		Arc::new(LocalBlobStore::new(blobs.path()).unwrap()),
	);
	(
		Fixture {
			store,
			_blobs: blobs,
			server,
			name,
		},
		db.server_url,
	)
}
