use super::*;
use crate::database::test_database::{DatabaseFixture, database};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[path = "comparison.rs"]
mod comparison;
use comparison::{Observed, check, compare};

#[test]
fn tables_are_listed_once_under_an_app_that_has_migrations() {
	let migrations = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
	let mut names = BTreeSet::new();
	for table in TABLES {
		assert!(names.insert(table.name), "{} is listed twice", table.name);
		// The migration ledger belongs to Reinhardt rather than to an app.
		assert!(
			table.app == "reinhardt" || migrations.join(table.app).is_dir(),
			"{}: no migrations for app {}",
			table.name,
			table.app
		);
	}
}

/// The global tables are exactly the ones ADR 0281 names. A new table that no
/// Workspace owns is a decision, not a default.
#[test]
fn only_the_named_tables_belong_to_no_workspace() {
	let global = TABLES
		.iter()
		.filter(|table| table.classification == GlobalIdentityOrSystem)
		.map(|table| table.name)
		.collect::<BTreeSet<_>>();
	assert_eq!(
		global,
		BTreeSet::from([
			"identities",
			"oidc_exchanges",
			"credential_store_keys",
			"reinhardt_migrations",
		])
	);
}

#[rstest::rstest]
#[tokio::test]
async fn every_table_of_the_migrated_database_is_classified_and_matches_its_policies(
	#[future] database: DatabaseFixture,
) {
	// Arrange
	let database = database.await;
	let pool = sqlx::PgPool::connect(&database.owner_url).await.unwrap();
	// Act + Assert
	check(&pool, TABLES, "server/src/database/classification.rs").await;
	pool.close().await;
}

fn enforced() -> Observed {
	let template = crate::database::policy::EXPRESSION.to_owned();
	Observed {
		workspace_column: true,
		workspace_reference: true,
		row_security: true,
		forced: true,
		policies: 1,
		policy: Some((
			crate::database::policy::POLICY.to_owned(),
			"ALL".to_owned(),
			vec!["public".to_owned()],
			template.clone(),
			template,
		)),
	}
}

fn open() -> Observed {
	Observed {
		workspace_column: false,
		workspace_reference: false,
		row_security: false,
		forced: false,
		policies: 0,
		policy: None,
	}
}

fn observed<const N: usize>(tables: [(&str, Observed); N]) -> BTreeMap<String, Observed> {
	tables
		.into_iter()
		.map(|(name, table)| (name.to_owned(), table))
		.collect()
}

const LIST: &[Table] = &[
	Table {
		app: "app",
		name: "owned",
		classification: WorkspaceOwned,
	},
	Table {
		app: "app",
		name: "wide",
		classification: GlobalIdentityOrSystem,
	},
];

#[test]
fn the_comparison_accepts_a_database_that_matches_its_list() {
	compare(
		&observed([("owned", enforced()), ("wide", open())]),
		LIST,
		"the list",
	);
}

#[test]
#[should_panic(expected = "classify every table in the list.\nunlisted: [\"extra\"]")]
fn the_comparison_names_a_table_the_list_lacks_and_the_file_to_list_it_in() {
	compare(
		&observed([("owned", enforced()), ("wide", open()), ("extra", open())]),
		LIST,
		"the list",
	);
}

#[test]
#[should_panic(expected = "missing from the database: [\"wide\"]")]
fn the_comparison_names_a_listed_table_the_database_lacks() {
	compare(&observed([("owned", enforced())]), LIST, "the list");
}

#[test]
#[should_panic(expected = "owned: Observed")]
fn a_workspace_owned_table_without_its_policy_fails() {
	compare(
		&observed([
			(
				"owned",
				Observed {
					workspace_column: true,
					workspace_reference: true,
					..open()
				},
			),
			("wide", open()),
		]),
		LIST,
		"the list",
	);
}

#[test]
#[should_panic(expected = "owned does not follow its Workspace's deletion")]
fn a_workspace_owned_table_that_outlives_its_workspace_fails() {
	compare(
		&observed([
			(
				"owned",
				Observed {
					workspace_reference: false,
					..enforced()
				},
			),
			("wide", open()),
		]),
		LIST,
		"the list",
	);
}

#[test]
#[should_panic(expected = "wide is global but has row-level security")]
fn a_global_table_with_a_policy_fails() {
	compare(
		&observed([("owned", enforced()), ("wide", enforced())]),
		LIST,
		"the list",
	);
}
