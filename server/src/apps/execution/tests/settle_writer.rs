//! #1847, ADR 0222: the Card Writer settles a Settle Request that a previous
//! process left behind, and gives up on one that keeps failing.
use super::Store;
#[path = "run_fixtures.rs"]
mod run_fixtures;
use crate::apps::execution::models::{Run as Record, SettleRequest};
use crate::apps::execution::repositories::settle;
use crate::apps::execution::tests::native_database::{DatabaseFixture, database};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::nodes::DeploymentId;
use aidash_domain::{NewTask, Task, TaskStatus, Thread, deliverable::Completion};
use reinhardt::db::orm::{Json, Model as _};
use reinhardt::query::{Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder};
use run_fixtures::run;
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

/// What a worker leaves when its process stops in Settle Wait: the Run, with
/// `causes`, and its Settle Request for `completion`.
async fn leave_request(
	database: &DatabaseFixture,
	thread: Uuid,
	task: &Task,
	completion: &Completion,
	causes: serde_json::Value,
) -> Uuid {
	let record = Record {
		task_id: task.id,
		thread_id: thread,
		home_node: "aidash://settle-writer".into(),
		causes: causes.into(),
		..run()
	};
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
				card_id: thread,
				task_id: task.id,
				owner: "alice".into(),
				completion_key: completion.message_id.to_string(),
				completion: Json(serde_json::to_value(completion).unwrap()),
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
	record.id
}

/// #1847, #1848: four Readers of one Card finish while their process stops.
/// One declared `could_not` first, and another transaction holds its Run
/// when the restarted process settles the Card. The writer waits its turn
/// instead of failing the Card, every Reader settles, and the declaration
/// stays the cause of the Reader that made it.
#[rstest::rstest]
#[tokio::test]
async fn four_readers_settle_after_a_could_not_a_conflict_and_a_restart(
	#[future(awt)] database: DatabaseFixture,
) {
	use aidash_domain::goal::TaskOutcome;
	database.tenant("acme").await;
	let first = store(&database).await;
	let scope = crate::tenant_roots::tenant_scope(&first, "acme").await;
	let thread = first
		.create_thread(&scope, "alice", "Four Readers")
		.await
		.unwrap();
	let settling = json!({"current_wait": {"kind": "settle", "detail": "Settling"}});
	let mut readers = Vec::new();
	for page in 0..4 {
		let task = running(&first, &scope, thread.id, None).await;
		let mut completion = Completion::new(task.id, "final", format!("page {page}"), None);
		let mut causes = settling.clone();
		if page == 2 {
			completion.outcome = Some(TaskOutcome::CouldNot);
			completion.outcome_reason = Some("page 2 is unreadable".into());
			// The worker saved the declaration before its completion.
			causes["terminal_cause"] =
				json!({"kind": "could_not", "detail": "page 2 is unreadable"});
		}
		let run = leave_request(&database, thread.id, &task, &completion, causes).await;
		readers.push((task.id, run));
	}
	let (could_not_task, could_not_run) = readers[2];

	// Another transaction holds the could_not Reader's Run, as a slow
	// observer would.
	let pool = first.pool.fixture_driver().clone();
	let mut holder = pool.begin().await.unwrap();
	sqlx::query("SELECT id FROM task_executions WHERE id = $1 FOR NO KEY UPDATE")
		.bind(could_not_run)
		.fetch_one(&mut *holder)
		.await
		.unwrap();

	// The restarted process never saw the workers.
	let restarted = store(&database).await;
	let drain = tokio::spawn({
		let scope = scope.clone();
		async move { settle::drain(&restarted, &scope, thread.id).await }
	});
	tokio::time::sleep(std::time::Duration::from_millis(800)).await;
	assert!(!drain.is_finished(), "the writer waits for the held Run");
	holder.rollback().await.unwrap();
	let threads = tokio::time::timeout(std::time::Duration::from_secs(30), drain)
		.await
		.expect("the writer settles the Card once the Run is free")
		.unwrap();
	assert_eq!(threads, [thread.id; 4], "one settled request per Reader");

	for (task, run) in &readers {
		let status = first.task(&scope, *task).await.unwrap().status;
		let (phase, kind, detail): (String, Option<String>, Option<String>) = sqlx::query_as(
			"SELECT phase::text, causes->'terminal_cause'->>'kind', causes->'terminal_cause'->>'detail' \
			 FROM task_executions WHERE id = $1",
		)
		.bind(run)
		.fetch_one(&pool)
		.await
		.unwrap();
		if *task == could_not_task {
			assert_eq!(status, TaskStatus::Failed);
			assert_eq!(phase, "FAILED");
			assert_eq!(kind.as_deref(), Some("could_not"));
			assert_eq!(detail.as_deref(), Some("page 2 is unreadable"));
		} else {
			assert_eq!(status, TaskStatus::Completed, "task {task}");
			assert_eq!(phase, "COMPLETED", "run {run}");
			assert_eq!(kind, None, "run {run}");
		}
	}
	let left: i64 = sqlx::query_scalar("SELECT count(*) FROM settle_requests WHERE card_id = $1")
		.bind(thread.id)
		.fetch_one(&pool)
		.await
		.unwrap();
	assert_eq!(left, 0);
}

#[rstest::rstest]
#[tokio::test]
async fn a_delayed_failure_cannot_charge_the_next_reader(#[future(awt)] database: DatabaseFixture) {
	let waiting = Waiting::new(database).await;
	let card = waiting.thread.id;
	let first = &waiting.store;
	let scope = &waiting.scope;
	let pool = first.pool.fixture_driver();
	let mut holder = pool.begin().await.unwrap();
	sqlx::query("SELECT id FROM task_executions WHERE id = $1 FOR NO KEY UPDATE")
		.bind(waiting.run)
		.fetch_one(&mut *holder)
		.await
		.unwrap();

	let mut selected = None;
	let result = crate::database::sweep::bounded(
		crate::apps::execution::models::subnode_journal::batch::transaction!(
			&first.pool,
			scope,
			async |tx| settle::step(first, tx, card, &mut selected).await,
		),
	)
	.await;
	let error = result
		.err()
		.expect("the recovery pass yields the locked Run");
	assert!(settle::retryable(&error));
	let attempt = selected.unwrap();
	assert_eq!(attempt.run, waiting.run);
	holder.rollback().await.unwrap();

	let peer = store(&waiting._database).await;
	assert_eq!(settle::drain(&peer, scope, card).await, [card]);
	let task = running(first, scope, card, None).await;
	let completion = Completion::new(task.id, "next", "next reader".into(), None);
	let next = leave_request(
		&waiting._database,
		card,
		&task,
		&completion,
		json!({"current_wait":{"kind":"settle","detail":"Settling"}}),
	)
	.await;
	for transient in [true, false] {
		assert!(
			!settle::failed(first, scope, card, attempt, &error, transient)
				.await
				.unwrap()
		);
	}
	let untouched: bool = sqlx::query_scalar("SELECT attempts = 0 AND failures = 0 AND failed_at IS NULL AND last_error IS NULL FROM settle_requests WHERE run_id = $1")
		.bind(next).fetch_one(pool).await.unwrap();
	assert!(untouched);
	assert_eq!(settle::drain(first, scope, card).await, [card]);
	assert!(settle::drain(&peer, scope, card).await.is_empty());
	let count: i64 = sqlx::query_scalar(
		"SELECT count(*) FROM events WHERE data->>'run_id' = $1::text AND kind = 'execution.completed'",
	)
	.bind(next)
	.fetch_one(pool)
	.await
	.unwrap();
	assert_eq!(count, 1);
}

#[rstest::rstest]
#[tokio::test]
async fn a_pause_before_give_up_withdraws_authority(#[future(awt)] database: DatabaseFixture) {
	let waiting = Waiting::new(database).await;
	let card = waiting.thread.id;
	let pool = waiting.store.pool.fixture_driver();
	let created_at = sqlx::query_scalar(
		"UPDATE settle_requests SET failures = 3 WHERE run_id = $1 RETURNING created_at",
	)
	.bind(waiting.run)
	.fetch_one(pool)
	.await
	.unwrap();
	sqlx::query("UPDATE task_executions SET control = 'PAUSED', control_revision = control_revision + 1 WHERE id = $1")
		.bind(waiting.run).execute(pool).await.unwrap();
	settle::give_up(
		&waiting.store,
		&waiting.scope,
		card,
		settle::Attempt {
			run: waiting.run,
			created_at,
		},
	)
	.await
	.unwrap();
	assert_eq!(
		waiting
			.store
			.task(&waiting.scope, waiting.task.id)
			.await
			.unwrap()
			.status,
		TaskStatus::Running
	);
	assert!(waiting.scalar::<bool>("SELECT control = 'PAUSED' AND causes->'current_wait' IS NULL AND phase NOT IN ('FAILED','CANCELLED','COMPLETED') FROM task_executions WHERE id = $1").await);
	assert_eq!(
		waiting
			.scalar::<i64>("SELECT count(*) FROM settle_requests WHERE run_id = $1")
			.await,
		0
	);
}

#[rstest::rstest]
#[tokio::test]
async fn a_busy_card_yields_to_an_independent_card(#[future(awt)] database: DatabaseFixture) {
	let waiting = Waiting::new(database).await;
	let store = &waiting.store;
	let scope = &waiting.scope;
	let busy = waiting.thread.id;
	let other = store
		.create_thread(scope, "alice", "Independent Card")
		.await
		.unwrap();
	let task = running(store, scope, other.id, None).await;
	leave_request(
		&waiting._database,
		other.id,
		&task,
		&Completion::new(task.id, "other", "done".into(), None),
		json!({"current_wait":{"kind":"settle","detail":"Settling"}}),
	)
	.await;
	let mut holder = store.pool.begin(scope).await.unwrap();
	assert!(settle::CardHead::lock(&mut *holder, busy).await.unwrap());
	for _ in 0..2 {
		let pass = crate::database::sweep::bounded(settle::drain(store, scope, busy));
		assert!(
			tokio::time::timeout(std::time::Duration::from_secs(5), pass)
				.await
				.unwrap()
				.is_empty()
		);
	}
	assert!(waiting.scalar::<bool>("SELECT attempts = 0 AND failures = 0 AND last_error IS NULL FROM settle_requests WHERE run_id = $1").await);
	assert_eq!(
		crate::database::sweep::bounded(settle::drain(store, scope, other.id)).await,
		[other.id]
	);
	holder.rollback().await.unwrap();
	assert_eq!(
		crate::database::sweep::bounded(settle::drain(store, scope, busy)).await,
		[busy]
	);
}
