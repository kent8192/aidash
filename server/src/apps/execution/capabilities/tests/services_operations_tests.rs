//! Unit tests for services::operations.
use super::*;

fn file(scope: FileScope, path: &str) -> FileEntry {
	FileEntry {
		file_id: Uuid::new_v4(),
		path: path.into(),
		digest: "digest".into(),
		size: 1,
		media_type: "text/plain".into(),
		scope,
		provenance: Value::Null,
	}
}

#[rstest::rstest]
fn rejects_duplicate_mounted_paths_within_a_scope() {
	assert!(has_input_path_collision(&[
		file(FileScope::References, "_skills/one/SKILL.md"),
		file(FileScope::References, "_skills/one/SKILL.md"),
	]));
	assert!(!has_input_path_collision(&[
		file(FileScope::References, "shared.txt"),
		file(FileScope::Working, "shared.txt"),
	]));
}

#[rstest::rstest]
fn accepts_runner_page_rounding_for_working_limits() {
	assert_eq!(rounded_working_bytes(4097, 4096), Some(8192));
	assert_eq!(rounded_working_bytes(0, 4096), Some(4096));
	assert_eq!(rounded_working_bytes(4097, 0), None);
}

#[rstest::rstest]
#[tokio::test]
async fn operations_run_composes_nested_reclamation_group_without_duplicate_root(
	#[future]
	#[from(crate::apps::execution::test_database::database)]
	database: crate::apps::execution::test_database::DatabaseFixture,
) {
	let database = database.await;
	let store = Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://operations-test").unwrap(),
	)
	.await
	.unwrap();
	let (_tx, stopping) = tokio::sync::watch::channel(true);
	tokio::time::timeout(std::time::Duration::from_secs(5), run(store, stopping))
		.await
		.expect("operations::run must exit promptly when stopping is true")
		.expect("nested reclamation group must not panic with duplicate OutsideTx root");
}
