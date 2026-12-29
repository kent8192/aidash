// SPDX-FileCopyrightText: 2026 kent8192
// SPDX-License-Identifier: BUSL-1.1
// See enterprise/LICENSE.

#[path = "../../../server/src/database/classification/comparison.rs"]
mod comparison;
#[path = "../../../server/src/database/policy/checks.rs"]
mod policy_checks;
#[path = "support/database.rs"]
mod support;

use aidash_enterprise_server::classification::TABLES;
use aidash_server::database::classification::Table;
use std::path::Path;

fn every_table() -> Vec<Table> {
	aidash_enterprise_server::BUILD.tables().copied().collect()
}

#[tokio::test]
async fn every_table_is_classified_and_matches_its_policies() {
	let fixture = support::database().await;
	// Inspect the migrated catalog on a dedicated connection with the server login.
	let catalog = sqlx::postgres::PgPoolOptions::new()
		.max_connections(1)
		.connect_with(fixture.store.pool.connect_options().as_ref().clone())
		.await
		.unwrap();
	comparison::check(
		&catalog,
		&every_table(),
		"enterprise/server/src/classification.rs",
	)
	.await;
	catalog.close().await;
}

#[tokio::test]
async fn enterprise_policy_migrations_run_the_template_and_write_no_workspace_owned_rows() {
	let migrations =
		policy_checks::migrations(&Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations")).await;
	policy_checks::assert_policy_migrations_run_the_rendered_template(
		&migrations,
		&policy_checks::workspace_owned(TABLES),
	);
	policy_checks::assert_no_migration_writes_workspace_owned_rows(
		&migrations,
		&policy_checks::workspace_owned(&every_table()),
		&[],
	);
}
