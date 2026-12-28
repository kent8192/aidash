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

#[test]
fn mounted_files_preserve_scope_and_path() {
	use aidash_domain::capabilities::operations::{FileScope as Scope, MountedFile};
	for (source, expected) in [
		(FileScope::Working, Scope::Working),
		(FileScope::References, Scope::References),
		(FileScope::Received, Scope::Received),
		(FileScope::ReferenceDocuments, Scope::ReferenceDocuments),
	] {
		let mounted = MountedFile::from(file(source, "_skills/one/SKILL.md"));
		assert_eq!(mounted.scope, expected);
		assert_eq!(mounted.path, "_skills/one/SKILL.md");
	}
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
