use crate::endpoint::{EndpointFixture, assert_json, endpoint, thread};
use aidash_server::apps::workspaces::models::Task;
use aidash_server::database::fixture::PoolFixture as _;
use reinhardt::db::orm::Model;
use rstest::rstest;
use serde_json::json;
use uuid::Uuid;

#[rstest]
#[tokio::test]
async fn task_pages_preserve_timestamp_ties_and_public_fields(#[future] endpoint: EndpointFixture) {
	let app = endpoint.await;
	let member = crate::endpoint::tenant_subject(&app, "member").await;
	let thread = thread(&member, "Task discovery").await;
	let created = &thread["task"];
	let id: Uuid = serde_json::from_value(created["id"].clone()).unwrap();
	let db = &mut app.database.lease.handle();
	let original = Task::objects()
		.filter(Task::field_id().eq(id))
		.get_with_db(db)
		.await
		.unwrap();
	// Keep every creation timestamp identical so UUID ordering decides the
	// page boundary. Native fixtures avoid hundreds of unrelated HTTP writes.
	let copies: Vec<_> = (1..=500)
		.map(|index| Task {
			id: Uuid::from_u128(index),
			title: format!("Task {index}"),
			..original.clone()
		})
		.collect();
	let mut expected: Vec<_> = copies.iter().map(|task| task.id).collect();
	expected.push(original.id);
	expected.sort_unstable_by(|left, right| right.cmp(left));
	let mut tx = app
		.runtime
		.store
		.pool
		.begin(&aidash_application::tenancy::TEST_FIXTURE)
		.await
		.unwrap();
	let status = json!(original.status);
	for chunk in copies.chunks(100) {
		aidash_server::database::lock_order::execute_insert_for_mode(
			tx.as_mut(),
			aidash_server::database::lock_order::LockResource::Tasks,
			chunk
				.iter()
				.map(|task| aidash_server::database::lock_order::LockKey::Uuid(task.id))
				.collect(),
			aidash_server::database::lock_order::LockMode::Update,
			true,
			|insert| {
				insert.columns(
					[
						"id",
						"tenant",
						"thread_id",
						"title",
						"description",
						"status",
						"requirements",
						"revision",
						"created_by",
						"created_at",
					]
					.map(reinhardt::query::Alias::new),
				);
				for task in chunk {
					insert.values_panic([
						reinhardt::query::Expr::value(task.id),
						reinhardt::query::Expr::value(task.tenant.as_str()),
						reinhardt::query::Expr::value(task.thread_id),
						reinhardt::query::Expr::value(task.title.as_str()),
						reinhardt::query::Expr::value(task.description.as_str()),
						reinhardt::query::Expr::value(status.as_str().unwrap()),
						reinhardt::query::Expr::value(task.requirements.0.clone()),
						reinhardt::query::Expr::value(task.revision),
						reinhardt::query::Expr::value(task.created_by.as_str()),
						reinhardt::query::Expr::value(task.created_at),
					]);
				}
			},
		)
		.await
		.unwrap();
	}
	tx.commit().await.unwrap();

	let first = assert_json(member.get("/api/tasks").await.unwrap(), 200);
	let second = assert_json(member.get("/api/tasks?offset=500").await.unwrap(), 200);
	assert_eq!(first["next_offset"], 500);
	assert_eq!(second["next_offset"], json!(null));
	let first_tasks = first["tasks"].as_array().unwrap();
	let second_tasks = second["tasks"].as_array().unwrap();
	assert_eq!(first_tasks.len(), 500);
	assert_eq!(second_tasks.len(), 1);
	let actual: Vec<Uuid> = first_tasks
		.iter()
		.chain(second_tasks)
		.map(|task| {
			assert_eq!(task["thread_id"], thread["id"]);
			assert_eq!(task["status"], "OPEN");
			assert_eq!(task["requirements"], json!({}));
			assert_eq!(task["created_at"], created["created_at"]);
			assert!(task.get("creation_key").is_none());
			assert!(task.get("completion_key").is_none());
			serde_json::from_value(task["id"].clone()).unwrap()
		})
		.collect();
	assert_eq!(actual, expected);
	let exhausted = assert_json(member.get("/api/tasks?offset=501").await.unwrap(), 200);
	assert_eq!(exhausted["tasks"], json!([]));
	assert_eq!(exhausted["next_offset"], json!(null));
}
