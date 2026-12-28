use crate::native_database::{DatabaseFixture, database};
use aidash_server::apps::workspaces::models::{Task, TaskDependency};
use aidash_server::database::test_root;
use aidash_server::{Error, domain::NewTask, store::Store};
use reinhardt::db::orm::Model;
use reinhardt::query::ExprTrait as _;
use rstest::{fixture, rstest};
use serde_json::json;

#[fixture]
fn task() -> NewTask {
	NewTask {
		task_model: None,
		title: "Task".into(),
		description: "Graph test".into(),
		goal: None,
		requirements: json!({}),
		dependencies: vec![],
		parent_id: None,
	}
}

#[rstest]
#[tokio::test]
async fn dependency_projection_is_atomic_and_idempotent(
	#[future] database: DatabaseFixture,
	mut task: NewTask,
) {
	let database = database.await;
	let store = Store::from_pool(
		database.connection.into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://graph").unwrap(),
	)
	.await
	.unwrap();
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let thread = store.create_thread(&scope, "alice", "Graph").await.unwrap();
	let dependency = store
		.create_task(&scope, thread.id, &task, "deployment_administrator", None)
		.await
		.unwrap();
	task.dependencies = vec![dependency.id, dependency.id];
	let saved = store
		.create_task(
			&scope,
			thread.id,
			&task,
			"deployment_administrator",
			Some("projection"),
		)
		.await
		.unwrap();
	let repeated = store
		.create_task(
			&scope,
			thread.id,
			&task,
			"deployment_administrator",
			Some("projection"),
		)
		.await
		.unwrap();
	assert_eq!(saved.id, repeated.id);
	let links = TaskDependency::objects()
		.filter(TaskDependency::field_task_key().eq(saved.id))
		.all_with_db(&mut database.lease.handle())
		.await
		.unwrap();
	assert_eq!(links.len(), 1);
	assert_eq!(links[0].dependency_key, dependency.id);
	assert_eq!(links[0].thread_key, thread.id);

	let other = store.create_thread(&scope, "alice", "Other").await.unwrap();
	let rejected = store
		.create_task(&scope, other.id, &task, "deployment_administrator", None)
		.await;
	assert!(matches!(rejected, Err(Error::Invalid(_))), "{rejected:?}");
	assert!(
		test_root(async |outside| store.tasks(outside, &scope, Some(other.id)).await)
			.await
			.unwrap()
			.is_empty()
	);
}

#[rstest]
#[tokio::test]
async fn concurrent_dependency_creation_and_target_deletion_never_leave_dangling_edges(
	#[future] database: DatabaseFixture,
	mut task: NewTask,
) {
	let database = database.await;
	let store = Store::from_pool(
		database.connection.into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://graph").unwrap(),
	)
	.await
	.unwrap();
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let thread = store.create_thread(&scope, "alice", "Graph").await.unwrap();
	let target = store
		.create_task(&scope, thread.id, &task, "deployment_administrator", None)
		.await
		.unwrap();
	task.dependencies = vec![target.id];
	let mut db = database.lease.handle();
	let tasks = Task::objects();
	let (created, deleted) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
		tokio::join!(
			store.create_task(&scope, thread.id, &task, "deployment_administrator", None),
			tasks.delete_with_conn(&mut db, target.id)
		)
	})
	.await
	.expect("competing reference writes must finish");
	assert_ne!(
		created.is_ok(),
		deleted.is_ok(),
		"both competing writes must not commit"
	);
	let tasks = Task::objects()
		.filter(Task::field_thread_id().eq(thread.id))
		.all_with_db(&mut db)
		.await
		.unwrap();
	let edges = TaskDependency::objects()
		.filter(TaskDependency::field_thread_key().eq(thread.id))
		.all_with_db(&mut db)
		.await
		.unwrap();
	if let Ok(source) = created {
		assert_eq!(tasks.len(), 2);
		assert_eq!(edges.len(), 1);
		assert_eq!(edges[0].task_key, source.id);
		assert_eq!(edges[0].dependency_key, target.id);
	} else {
		assert!(
			tasks.is_empty(),
			"failed creation must not leave a partial source"
		);
		assert!(edges.is_empty());
	}
}
