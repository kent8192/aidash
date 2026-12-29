use super::{Access, LockKey, LockMode, LockResource, Uuid, ensure_area_row, lock_order};
use crate::{
	apps::{
		execution::test_database::{DatabaseFixture, database},
		workspaces::repositories::topology::test_fixtures::FixtureEnv,
	},
	database::fixture::AccessFixture as _,
	egress_tests::statements::recorded as record_sql,
};
use serde_json::json;

#[rstest::rstest]
#[tokio::test]
async fn working_area_creation_skips_the_key_lookup_and_reuse_keeps_the_original(
	#[future] database: DatabaseFixture,
) {
	let database = database.await;
	let env = FixtureEnv::new(&database, "acme").await;
	let thread = Uuid::new_v4();
	let mut original = None;
	for (constraints, reads) in [(json!([]), 2), (json!(["different"]), 3)] {
		let mut access = Access::begin(&env.store, &env.alice).await.unwrap();
		let (area, sql) = record_sql(ensure_area_row(
			&mut access,
			"aidash://topology-test/acme",
			thread,
			"agent",
			"alice",
			constraints,
		))
		.await;
		let area = area.unwrap();
		assert!(lock_order::is_held(
			access.tx.native_mut(),
			LockResource::CoreExecutionScopes,
			&LockKey::Uuid(area.id),
			LockMode::Update,
		));
		access.finish(Ok(())).await.unwrap();

		assert_eq!(area.thread_id, thread);
		assert_eq!(area.constraints, json!([]));
		if let Some(first) = original {
			assert_eq!(area.id, first);
		} else {
			original = Some(area.id);
		}
		let selects = sql
			.iter()
			.filter(|s| {
				s.contains("core_execution_scopes") && s.contains("SELECT") && !s.contains("INSERT")
			})
			.count();
		assert_eq!(selects, reads, "{sql:#?}");
	}
}
