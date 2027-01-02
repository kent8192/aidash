use super::*;
use crate::database::{
	policy::Policy,
	test_database::{DatabaseFixture, database},
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

#[path = "comparison.rs"]
mod comparison;
use comparison::{Observed, Reference, check, compare};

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

/// The global tables are exactly the ones ADR 0284 and ADR 0295 name. A new table that no
/// Tenant owns is a decision, not a default.
#[test]
fn only_the_named_tables_belong_to_no_tenant() {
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
			"mcp_client_sessions",
			"mcp_protocol_sessions",
			"reinhardt_migrations",
			// ADR 0295 Deployment-wide policy, withdrawals, and shared public-image evidence:
			"deployment_dependency_policy",
			"image_withdrawals",
			"public_image_inspections",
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

const UNRELATED: Reference = Reference {
	required: false,
	cascades: false,
};

/// A table as the migrations leave it.
fn migrated(table: &Table) -> Observed {
	let owner = |classification| Reference {
		required: table.classification == classification,
		cascades: table.classification == classification,
	};
	let policy = Policy::of(table.classification);
	Observed {
		tenant: owner(TenantOwned),
		workspace: owner(WorkspaceOwned),
		same_tenant: true,
		row_security: policy.is_some(),
		forced: policy.is_some(),
		policies: policy.into_iter().count() as i64,
		policy: policy.map(|policy| {
			(
				policy.name.to_owned(),
				"ALL".to_owned(),
				vec!["public".to_owned()],
				policy.expression.to_owned(),
				policy.expression.to_owned(),
			)
		}),
	}
}

/// A table that no migration creates. `scripts/static_checks.py` collects the calls
/// of [`table`], so this can't be one.
const fn made_up(name: &'static str, classification: Classification) -> Table {
	Table {
		app: "app",
		name,
		classification,
	}
}

const REGISTRY: Table = made_up("registry", TenantOwned);
const WORK: Table = made_up("work", WorkspaceOwned);
const PEOPLE: Table = made_up("people", GlobalIdentityOrSystem);
const LIST: &[Table] = &[REGISTRY, WORK, PEOPLE];

type Database = BTreeMap<String, Observed>;

fn database_of(tables: &[Table]) -> Database {
	tables
		.iter()
		.map(|table| (table.name.to_owned(), migrated(table)))
		.collect()
}

fn on(database: &mut Database, table: Table) -> &mut Observed {
	database.get_mut(table.name).unwrap()
}

#[test]
fn the_comparison_accepts_a_database_that_matches_its_list() {
	compare(&database_of(LIST), LIST, "the list");
}

#[rstest::rstest]
#[case::an_unlisted_table(
	|tables: &mut Database| tables.extend(database_of(&[made_up("extra", TenantOwned)])),
	"classify every table in the list.\nunlisted: [\"extra\"]"
)]
#[case::a_missing_table(
	|tables: &mut Database| drop(tables.remove("people")),
	"missing from the database: [\"people\"]"
)]
#[case::a_policy_that_does_not_bind_the_owner(
	|tables: &mut Database| on(tables, WORK).forced = false,
	"work does not force exactly one policy"
)]
#[case::no_policy(
	|tables: &mut Database| {
		let work = on(tables, WORK);
		(work.row_security, work.policies, work.policy) = (false, 0, None);
	},
	"work does not force exactly one policy"
)]
#[case::the_policy_of_the_other_tier(
	|tables: &mut Database| {
		let workspace = migrated(&WORK).policy;
		on(tables, REGISTRY).policy = workspace;
	},
	"registry has the policy of another tier"
)]
#[case::rows_that_outlive_their_tenant(
	|tables: &mut Database| on(tables, REGISTRY).tenant.cascades = false,
	"registry does not follow its Tenant's deletion"
)]
#[case::rows_that_outlive_their_workspace(
	|tables: &mut Database| on(tables, WORK).workspace.cascades = false,
	"work does not follow its Workspace's deletion"
)]
#[case::rows_without_an_owner(
	|tables: &mut Database| on(tables, REGISTRY).tenant = UNRELATED,
	"registry does not name its Tenant"
)]
#[case::rows_of_a_workspace_that_the_whole_tenant_reaches(
	|tables: &mut Database| on(tables, REGISTRY).workspace.required = true,
	"registry is Tenant-owned but its rows name a Workspace"
)]
#[case::rows_charged_to_another_tenant(
	|tables: &mut Database| on(tables, WORK).same_tenant = false,
	"work can name another Tenant than its Workspace's"
)]
#[case::a_global_table_with_a_policy(
	|tables: &mut Database| {
		let policy = migrated(&REGISTRY);
		*on(tables, PEOPLE) = Observed { tenant: UNRELATED, ..policy };
	},
	"people is global but has row-level security"
)]
#[case::a_global_table_that_names_a_tenant(
	|tables: &mut Database| on(tables, PEOPLE).tenant.required = true,
	"people is global but its rows name an owner"
)]
fn the_comparison_refuses(#[case] change: fn(&mut Database), #[case] complaint: &str) {
	// Arrange
	let mut tables = database_of(LIST);
	change(&mut tables);
	// Act
	let panic = std::panic::catch_unwind(|| compare(&tables, LIST, "the list")).unwrap_err();
	// Assert
	let said = panic.downcast_ref::<String>().unwrap();
	assert!(said.contains(complaint), "{said}");
}
