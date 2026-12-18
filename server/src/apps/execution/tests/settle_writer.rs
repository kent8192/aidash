//! #1847, ADR 0222: the Card Writer settles a Settle Request that a previous
//! process left behind, and gives up on one that keeps failing.
use super::Store;
use super::targeted_leases::run_fixtures::run;
use crate::apps::execution::models::{Run as Record, SettleRequest};
use crate::apps::execution::repositories::settle;
use crate::apps::execution::tests::native_database::{DatabaseFixture, database};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::nodes::DeploymentId;
use aidash_domain::{NewTask, Task, TaskStatus, Thread, deliverable::Completion};
use reinhardt::db::orm::{Json, Model as _};
use reinhardt::query::{Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder};
use serde_json::json;
use uuid::Uuid;

/// A Task `alice` runs, under `parent` when given.
async fn running(store: &Store, scope: &TenancyScope, thread: Uuid, parent: Option<Uuid>) -> Task {
	let input = NewTask {
		title: "Settle work".into(),
		description: "Complete work".into(),
		goal: None,
		task_model: None,
		requirements: json!({}),
		dependencies: Vec::new(),
		parent_id: parent,
	};
	let task = store
		.create_task(scope, thread, &input, "alice", None)
		.await
		.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	crate::database::native::query(
		&Query::update()
			.table("tasks")
			.value("status", "RUNNING")
			.value("owner", "alice")
			.and_where(Expr::col("id").eq(Expr::value(task.id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	store.task(scope, task.id).await.unwrap()
}

struct Waiting {
	store: Store,
	scope: TenancyScope,
	thread: Thread,
	task: Task,
	run: Uuid,
	_database: DatabaseFixture,
}

async fn store(database: &DatabaseFixture) -> Store {
	Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://settle-writer").unwrap(),
	)
	.await
	.unwrap()
}

impl Waiting {
	/// A running Task whose Run waits in Settle Wait with one request, as a
	/// worker leaves it before its process stops.
	async fn new(database: DatabaseFixture) -> Self {
		database.tenant("acme").await;
		let store = store(&database).await;
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let thread = store
			.create_thread(&scope, "alice", "Settle Writer")
			.await
			.unwrap();
		let task = running(&store, &scope, thread.id, None).await;
		let record = Record {
			task_id: task.id,
			thread_id: thread.id,
			home_node: "aidash://settle-writer".into(),
			causes: json!({"current_wait": {"kind": "settle", "detail": "Settling"}}).into(),
			..run()
		};
		let key = format!("complete-{}", task.id);
		let completion = Completion::new(task.id, &key, "done".into(), None);
		let mut db = database.lease.handle();
		Record::objects()
			.create_with_conn(&mut db, &record)
			.await
			.unwrap();
		SettleRequest::objects()
			.create_with_conn(
				&mut db,
				&SettleRequest {
					run_id: record.id,
					tenant: "acme".into(),
					card_id: thread.id,
					task_id: task.id,
					owner: "alice".into(),
					completion_key: key,
					completion: Json(serde_json::to_value(&completion).unwrap()),
					abandon: Json(json!([])),
					tracked: false,
					control_revision: 0,
					attempts: 0,
					failures: 0,
					last_error: None,
					failed_at: None,
					created_at: chrono::Utc::now(),
				},
			)
			.await
			.unwrap();
		Self {
			store,
			scope,
			thread,
			task,
			run: record.id,
			_database: database,
		}
	}

	async fn scalar<T>(&self, sql: &str) -> T
	where
		T: for<'r> sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres> + Send + Unpin,
	{
		sqlx::query_scalar(sql)
			.bind(self.run)
			.fetch_one(self.store.pool.fixture_driver())
			.await
			.unwrap()
	}
}

#[rstest::rstest]
#[tokio::test]
async fn a_fresh_process_settles_a_request_left_behind(#[future(awt)] database: DatabaseFixture) {
	let waiting = Waiting::new(database).await;
	// A new Store stands for the restarted process; it never saw the worker.
	let restarted = store(&waiting._database).await;
	let threads = settle::drain(&restarted, &waiting.scope, waiting.thread.id).await;
	assert_eq!(threads, [waiting.thread.id]);
	let task = waiting
		.store
		.task(&waiting.scope, waiting.task.id)
		.await
		.unwrap();
	assert_eq!(task.status, TaskStatus::Completed);
	assert_eq!(
		waiting
			.scalar::<String>("SELECT phase::text FROM task_executions WHERE id = $1")
			.await,
		"COMPLETED"
	);
	assert!(
		!waiting
			.scalar::<bool>(
				"SELECT COALESCE(jsonb_typeof(causes->'current_wait') = 'object', false) FROM task_executions WHERE id = $1"
			)
			.await,
		"the Run no longer waits"
	);
	assert_eq!(
		waiting
			.scalar::<i64>("SELECT count(*) FROM settle_requests WHERE run_id = $1")
			.await,
		0
	);
	assert_eq!(
		waiting
			.scalar::<i64>(
				"SELECT count(*) FROM events WHERE data->>'run_id' = $1::text \
				 AND kind = 'execution.completed' AND data->>'settled_by' = 'card_writer'"
			)
			.await,
		1
	);
}

/// An open child makes every completion fail with a conflict that retrying
/// cannot fix. After three tries the writer stops blocking the Card: the
/// request is kept, marked, and the Run goes back to a worker, whose own
/// completion meets the conflict.
#[rstest::rstest]
#[tokio::test]
async fn three_failures_retrying_cannot_fix_hand_the_run_back(
	#[future(awt)] database: DatabaseFixture,
) {
	let waiting = Waiting::new(database).await;
	running(
		&waiting.store,
		&waiting.scope,
		waiting.thread.id,
		Some(waiting.task.id),
	)
	.await;
	settle::drain(&waiting.store, &waiting.scope, waiting.thread.id).await;
	assert_eq!(
		waiting
			.scalar::<i32>("SELECT failures FROM settle_requests WHERE run_id = $1")
			.await,
		3
	);
	assert!(
		waiting
			.scalar::<bool>("SELECT failed_at IS NOT NULL FROM settle_requests WHERE run_id = $1")
			.await
	);
	assert!(
		!waiting
			.scalar::<bool>(
				"SELECT COALESCE(jsonb_typeof(causes->'current_wait') = 'object', false) FROM task_executions WHERE id = $1"
			)
			.await,
		"the Run left Settle Wait"
	);
	assert!(
		waiting
			.scalar::<bool>("SELECT lease_owner IS NULL FROM task_executions WHERE id = $1")
			.await,
		"no worker holds it until one claims it"
	);
	// The kept request no longer counts as waiting for the sweep.
	assert!(
		!settle::waiting(&waiting.store)
			.await
			.unwrap()
			.iter()
			.any(|(_, card)| *card == waiting.thread.id)
	);
}
