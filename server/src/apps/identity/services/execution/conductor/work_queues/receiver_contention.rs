//! A busy recipient must roll back the entire queue notification, including earlier recipients.
use super::{Message, RunInput, Store, notify_run_caused};
use crate::apps::execution::tests::native_database::{DatabaseFixture, database};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::{
	NewTask, Thread,
	nodes::DeploymentId,
	run_input::TEAM_NOTICE_PREFIX,
	run_state::{ReadyState, RunState, encode},
};
use reinhardt::db::orm::Model;
use reinhardt::query::{Expr, PostgresQueryBuilder, Query, QueryStatementBuilder};
use serde_json::json;
use tokio::time::{Duration, timeout};
use uuid::Uuid;

async fn receiver(store: &Store, scope: &TenancyScope, thread: &Thread, agent: &str) -> Uuid {
	let input = NewTask {
		title: agent.to_owned(),
		description: "Receive a queue notice".into(),
		goal: None,
		task_model: None,
		requirements: json!({}),
		dependencies: Vec::new(),
		parent_id: None,
	};
	let task = store
		.create_task(scope, thread.id, &input, "alice", None)
		.await
		.unwrap();
	let run = Uuid::new_v4();
	let pending = encode(&RunState::Ready(ReadyState::default()), &Default::default()).unwrap();
	let mut tx = store.pool.begin(scope).await.unwrap();
	crate::database::native::query(
		&Query::insert()
			.into_table("task_executions")
			.columns([
				"id",
				"tenant",
				"task_id",
				"thread_id",
				"node",
				"home_node",
				"agent_id",
				"agent_version",
				"phase",
				"control",
				"pending",
			])
			.values_panic([
				Expr::value(run),
				Expr::value("acme"),
				Expr::value(task.id),
				Expr::value(thread.id),
				Expr::value(thread.node.as_str()),
				Expr::value(format!("{}/{}", store.deployment, thread.node)),
				Expr::value(agent),
				Expr::value("1"),
				Expr::value("READY"),
				Expr::value("ACTIVE"),
				Expr::value(pending),
			])
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	run
}

#[rstest::rstest]
#[tokio::test]
async fn queue_notice_yields_to_a_busy_receiver_and_retries_once_per_key(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	db.tenant("acme").await;
	let store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://queue-lock").unwrap(),
	)
	.await
	.unwrap();
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let thread = store
		.create_thread(&scope, "alice", "Work Queue")
		.await
		.unwrap();
	let first = receiver(&store, &scope, &thread, "first").await;
	let busy = receiver(&store, &scope, &thread, "second").await;
	let key = |run| format!("{TEAM_NOTICE_PREFIX}{run}:wq:pages:1");
	let mut holder = store.pool.begin(&scope).await.unwrap();
	RunInput::locked_run(&mut *holder, busy).await.unwrap();

	// Exercise the receiver both before the first message and after its event.
	for earlier in [false, true] {
		let mut tx = store.pool.begin(&scope).await.unwrap();
		if earlier {
			notify_run_caused(&store, &mut tx, first, "ready", key(first), None)
				.await
				.unwrap();
		}
		tx.savepoint("delivery").await.unwrap();
		let error = timeout(
			Duration::from_secs(5),
			notify_run_caused(&store, &mut tx, busy, "ready", key(busy), None),
		)
		.await
		.expect("queue waited for a busy Run")
		.unwrap_err();
		assert!(
			error.has_database_code("55P03") && error.is_transient_database(),
			"{error:?}"
		);
		tx.rollback_to_savepoint("delivery").await.unwrap();
		tx.rollback().await.unwrap();
	}

	let mut check = store.pool.begin(&scope).await.unwrap();
	for id in [first, busy] {
		assert!(RunInput::for_run(&mut *check, id).await.unwrap().is_empty());
		assert!(
			Message::objects()
				.filter(Message::field_idempotency_key().eq(Some(key(id))))
				.all_with_executor(&mut *check)
				.await
				.unwrap()
				.is_empty()
		);
	}
	check.commit().await.unwrap();
	holder.rollback().await.unwrap();

	// Retrying and then redelivering the same keys leaves one visible input per Run.
	for _ in 0..2 {
		let mut tx = store.pool.begin(&scope).await.unwrap();
		for id in [first, busy] {
			notify_run_caused(&store, &mut tx, id, "ready", key(id), None)
				.await
				.unwrap();
		}
		tx.commit().await.unwrap();
	}
	let mut check = store.pool.begin(&scope).await.unwrap();
	for id in [first, busy] {
		let inputs = RunInput::for_run(&mut *check, id).await.unwrap();
		assert_eq!(inputs.len(), 1);
		assert_eq!(inputs[0].idempotency_key, key(id));
		assert_eq!(inputs[0].content, "ready");
		assert!(inputs[0].message_id.is_some() && inputs[0].wakes_team());
	}
	check.commit().await.unwrap();
}
