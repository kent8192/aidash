//! Contention at the Task, trigger and Runner boundaries, on separate connections.
use super::*;
use aidash_domain::{RunControlAction, TaskStatus};
use reinhardt::query::LockType;
use tokio::time::{Duration, timeout};

const LIMIT: Duration = Duration::from_secs(5);

async fn hold(
	rig: &Rig,
	table: &'static str,
	id: Uuid,
	mode: LockType,
) -> crate::database::native::Transaction {
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	crate::database::native::query(
		&Query::select()
			.column("id")
			.from(table)
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.lock(mode)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	tx
}

#[rstest::rstest]
#[tokio::test]
async fn terminal_transition_yields_before_trigger_or_layer_contention(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, StubState::default()).await;
	let task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let run = rig.insert_run(task.id, "reader", "READY", None).await;
	let binding = rig.place_task(task.id).await.unwrap();
	let cancel = || {
		rig.store.transition(
			&rig.scope,
			task.id,
			task.revision,
			"alice",
			TaskStatus::Cancelled,
		)
	};
	for (table, id, mode) in [
		("threads", rig.thread_id, LockType::Update),
		("tasks", task.id, LockType::Update),
		// KEY SHARE coexists with NO KEY UPDATE. The terminal trigger needs UPDATE.
		("task_executions", run, LockType::KeyShare),
		(
			"execution_task_pods",
			binding.fence.pod_id,
			LockType::Update,
		),
		("execution_task_layers", binding.layer_id, LockType::Update),
	] {
		let other = hold(&rig, table, id, mode).await;
		let error = timeout(LIMIT, cancel())
			.await
			.unwrap_or_else(|_| panic!("waited for {table}"))
			.unwrap_err();
		assert!(error.has_database_code("55P03"), "{table}: {error:?}");
		other.rollback().await.unwrap();
		assert_eq!(
			rig.store.task(&rig.scope, task.id).await.unwrap().status,
			TaskStatus::Running
		);
		assert_eq!(rig.place_task(task.id).await.unwrap().fence, binding.fence);
	}
	let mut other = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	lock_space(&mut *other, "acme", rig.space).await.unwrap();
	assert!(matches!(
		timeout(LIMIT, cancel()).await.unwrap(),
		Err(Error::TransactionPending)
	));
	other.rollback().await.unwrap();
	assert_eq!(cancel().await.unwrap().status, TaskStatus::Cancelled);
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	assert!(
		!renew(
			&mut tx,
			&Renewal {
				pod_id: binding.fence.pod_id,
				generation: 1,
				ready: true,
				..Default::default()
			},
			Utc::now()
		)
		.await
		.unwrap()
	);
	tx.commit().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn worker_cancellation_retires_provisioning_and_keeps_the_layer(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, StubState::default()).await;
	let task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let worker = Uuid::new_v4();
	let id = rig
		.insert_run(task.id, "reader", "THINKING", Some(worker))
		.await;
	let run = rig.store.run(&rig.scope, id).await.unwrap();
	let binding = rig.place_task(task.id).await.unwrap();
	rig.store
		.control(&rig.scope, id, RunControlAction::Cancel)
		.await
		.unwrap();
	let other = hold(&rig, "tasks", task.id, LockType::Update).await;
	let cancel = || rig.store.cancel_execution(&rig.scope, &run, worker);
	let error = timeout(LIMIT, cancel()).await.unwrap().unwrap_err();
	assert!(error.has_database_code("55P03"), "{error:?}");
	other.rollback().await.unwrap();
	cancel().await.unwrap();
	assert_eq!(
		rig.store.task(&rig.scope, task.id).await.unwrap().status,
		TaskStatus::Cancelled
	);
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	assert!(
		!renew(
			&mut tx,
			&Renewal {
				pod_id: binding.fence.pod_id,
				generation: 1,
				ready: true,
				..Default::default()
			},
			Utc::now()
		)
		.await
		.unwrap()
	);
	let layer = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(binding.layer_id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert_eq!(layer.task_generation, 2);
	assert!(layer.discarded_at.is_none());
	tx.commit().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn reclaim_does_not_quiesce_while_a_task_transition_is_pending(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(
		&db,
		StubState {
			quiescent: true,
			..Default::default()
		},
	)
	.await;
	let task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	rig.insert_run(task.id, "reader", "WAITING", None).await;
	rig.place_task(task.id).await.unwrap();
	let waiter = Uuid::new_v4();
	let release = || {
		super::super::super::wait_release::reclaim_storage(&rig.store, "acme", rig.space, waiter)
	};
	let other = hold(&rig, "tasks", task.id, LockType::Update).await;
	assert!(!timeout(LIMIT, release()).await.unwrap().unwrap());
	assert!(
		!rig.runner
			.lock()
			.unwrap()
			.calls
			.iter()
			.any(|route| route == "layer/quiesce")
	);
	other.rollback().await.unwrap();
	assert!(release().await.unwrap());
	assert_eq!(rig.runner.lock().unwrap().deleted_spaces.len(), 1);
}

#[rstest::rstest]
#[tokio::test]
async fn delayed_checkpoint_cannot_acknowledge_a_retired_generation(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let entered = Arc::new(Notify::new());
	let release = Arc::new(Notify::new());
	let rig = Rig::new(
		&db,
		StubState {
			checkpoint_gate: Some((entered.clone(), release.clone())),
			..Default::default()
		},
	)
	.await;
	let task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let run = rig.insert_run(task.id, "reader", "WAITING", None).await;
	let binding = rig.place_task(task.id).await.unwrap();
	let event = pending_checkpoint(&rig, run, &binding).await;
	let retire = async {
		entered.notified().await;
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		assert!(
			!renew(
				&mut tx,
				&Renewal {
					pod_id: binding.fence.pod_id,
					generation: 1,
					ended: Some(PodEnd::Stopped),
					..Default::default()
				},
				Utc::now()
			)
			.await
			.unwrap()
		);
		tx.commit().await.unwrap();
		release.notify_one();
	};
	let (result, ()) = timeout(LIMIT, async {
		tokio::join!(checkpoints::deliver(&rig.store), retire)
	})
	.await
	.unwrap();
	result.unwrap();
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let observed = LayerCheckpoint::objects()
		.filter(LayerCheckpoint::field_id().eq(event.id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert_eq!(observed.state, "pending");
	assert_eq!(observed.digest, None);
	tx.commit().await.unwrap();
}
