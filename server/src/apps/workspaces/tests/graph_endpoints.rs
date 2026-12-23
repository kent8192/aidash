//! Task graph constraints and their HTTP transaction boundary.
use crate::endpoint::{EndpointFixture, assert_json, endpoint, thread};
use aidash_server::apps::execution::models::Event;
use aidash_server::apps::workspaces::models::{Task, TaskDependency};
use reinhardt::db::orm::Model;
use reinhardt::test::APIClient;
use rstest::rstest;
use serde_json::{Value, json};
use uuid::Uuid;

async fn create(member: &APIClient, path: &str, input: &Value) -> Value {
	assert_json(member.post(path, input, "json").await.unwrap(), 200)
}

#[rstest]
#[tokio::test]
async fn missing_and_foreign_task_edges_cannot_create_partial_records(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let member = crate::endpoint::tenant_subject(&app, "member").await;
	let home = thread(&member, "Home").await;
	let other = thread(&member, "Other").await;
	let home_path = format!("/api/threads/{}/tasks", home["id"].as_str().unwrap());
	let other_path = format!("/api/threads/{}/tasks", other["id"].as_str().unwrap());
	let foreign = create(
		&member,
		&other_path,
		&json!({"title":"Foreign","description":"Other thread","parent_id":other["task"]["id"]}),
	)
	.await;
	for (target, status) in [(json!(Uuid::new_v4()), 403), (foreign["id"].clone(), 403)] {
		for field in ["parent_id", "dependencies"] {
			let mut input = json!({"title":"Rejected","description":"Invalid edge","parent_id":home["task"]["id"]});
			input[field] = if field == "dependencies" {
				json!([target])
			} else {
				target.clone()
			};
			assert_json(
				member.post(&home_path, &input, "json").await.unwrap(),
				status,
			);
		}
	}
	let home_id = serde_json::from_value::<Uuid>(home["id"].clone()).unwrap();
	let home_tasks = Task::objects()
		.filter(Task::field_thread_id().eq(home_id))
		.all_with_db(&mut app.database.lease.handle())
		.await
		.unwrap();
	assert_eq!(home_tasks.len(), 1);
	assert_eq!(json!(home_tasks[0].id), home["task"]["id"]);
	assert!(
		TaskDependency::objects()
			.all()
			.all_with_db(&mut app.database.lease.handle())
			.await
			.unwrap()
			.is_empty()
	);
	assert_eq!(
		Event::objects()
			.filter(Event::field_thread_id().eq(Some(home_id)))
			.filter(Event::field_kind().eq("task.created".to_owned()))
			.all_with_db(&mut app.database.lease.handle())
			.await
			.unwrap()
			.len(),
		1
	);
}

#[rstest]
#[tokio::test]
async fn diamond_graph_reachability_is_bounded_and_combined_cycles_are_rejected(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let member = crate::endpoint::tenant_subject(&app, "member").await;
	let home = thread(&member, "Diamond graph").await;
	let path = format!("/api/threads/{}/tasks", home["id"].as_str().unwrap());
	let mut levels: Vec<Vec<Value>> = vec![];
	for depth in 0..20 {
		let dependencies = levels.last().cloned().unwrap_or_default();
		let mut level = vec![];
		for side in ["left", "right"] {
			let task = create(&member, &path, &json!({"title":format!("{depth}-{side}"),"description":"Shared ancestors","dependencies":dependencies,"parent_id":home["task"]["id"]})).await;
			level.push(task["id"].clone());
		}
		levels.push(level);
	}
	let cycle = json!({"title":"Cycle","description":"Reject before projection","parent_id":levels[0][0],"dependencies":[levels.last().unwrap()[0]]});
	let response = tokio::time::timeout(
		std::time::Duration::from_secs(5),
		member.post(&path, &cycle, "json"),
	)
	.await
	.expect("diamond traversal must not enumerate every path")
	.unwrap();
	// Preserve the development baseline's constraint-failure envelope.
	assert_eq!(
		assert_json(response, 500)["error"],
		"operation failed; see server logs"
	);
	assert_eq!(
		Task::objects()
			.all()
			.all_with_db(&mut app.database.lease.handle())
			.await
			.unwrap()
			.len(),
		41
	);
	assert_eq!(
		TaskDependency::objects()
			.all()
			.all_with_db(&mut app.database.lease.handle())
			.await
			.unwrap()
			.len(),
		76
	);
}

#[rstest]
#[tokio::test]
async fn concurrent_parent_and_dependency_changes_cannot_commit_a_cycle(
	#[future] endpoint: EndpointFixture,
) {
	let app = endpoint.await;
	let member = crate::endpoint::tenant_subject(&app, "member").await;
	let home = thread(&member, "Concurrent graph").await;
	let path = format!("/api/threads/{}/tasks", home["id"].as_str().unwrap());
	let left = create(
		&member,
		&path,
		&json!({"title":"Left","description":"Left branch","parent_id":home["task"]["id"]}),
	)
	.await;
	let right = create(
		&member,
		&path,
		&json!({"title":"Right","description":"Right branch","parent_id":home["task"]["id"]}),
	)
	.await;
	let first = json!({"title":"First child","description":"Left to right","parent_id":left["id"],"dependencies":[right["id"]]});
	let second = json!({"title":"Second child","description":"Right to left","parent_id":right["id"],"dependencies":[left["id"]]});
	let (first, second) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
		tokio::join!(
			member.post(&path, &first, "json"),
			member.post(&path, &second, "json")
		)
	})
	.await
	.expect("competing graph changes must terminate");
	let (first, second) = (first.unwrap(), second.unwrap());
	let mut statuses = [first.status_code(), second.status_code()];
	statuses.sort();
	// One change commits. The other meets the cycle trigger (500), or Postgres ends it
	// as a deadlock victim first, which is a temporary database error (503, #728).
	assert_eq!(statuses[0], 200, "{}; {}", first.text(), second.text());
	assert!(
		matches!(statuses[1], 500 | 503),
		"{statuses:?}: {}; {}",
		first.text(),
		second.text()
	);
	assert_eq!(
		Task::objects()
			.all()
			.all_with_db(&mut app.database.lease.handle())
			.await
			.unwrap()
			.len(),
		4
	);
	assert_eq!(
		TaskDependency::objects()
			.all()
			.all_with_db(&mut app.database.lease.handle())
			.await
			.unwrap()
			.len(),
		1
	);
	assert_eq!(
		Event::objects()
			.filter(Event::field_kind().eq("task.created".to_owned()))
			.all_with_db(&mut app.database.lease.handle())
			.await
			.unwrap()
			.len(),
		4
	);
}
