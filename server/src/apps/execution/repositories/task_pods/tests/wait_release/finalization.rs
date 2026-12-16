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
	let busy = timeout(LIMIT, release()).await.unwrap().unwrap_err();
	assert!(crate::database::sweep::busy(&busy), "{busy}");
	assert!(busy.has_database_code("55P03"));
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
async fn busy_run_after_snapshot_preserves_the_archive_and_reports_contention(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let entered = Arc::new(Notify::new());
	let resume = Arc::new(Notify::new());
	let rig = Rig::new(
		&db,
		StubState {
			quiescent: true,
			pause_manifest: true,
			manifest_entered: Some(entered.clone()),
			manifest_release: Some(resume.clone()),
			files: BTreeMap::from([("work/result.txt".into(), b"keep me".to_vec())]),
			..Default::default()
		},
	)
	.await;
	let task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let run = rig.insert_run(task.id, "reader", "WAITING", None).await;
	let placement = rig.place_task(task.id).await.unwrap();
	let requester = Uuid::new_v4();
	let attempt = || {
		super::super::super::wait_release::release_for_capacity(
			&rig.store, "acme", rig.space, requester, false, None,
		)
	};
	let block = async {
		entered.notified().await;
		let tx = hold(&rig, "task_executions", run, LockType::Update).await;
		resume.notify_one();
		tx
	};
	let (outcome, blocker) = timeout(LIMIT, async { tokio::join!(attempt(), block) })
		.await
		.expect("revalidation must yield the Run to its owner");
	let outcome = outcome.unwrap();
	assert!(outcome.contended);
	assert!(!outcome.released_any);
	assert!(outcome.live_blocked.is_empty());
	{
		let runner = rig.runner.lock().unwrap();
		assert_eq!(runner.archive_ids.len(), 1);
		assert!(
			!runner
				.calls
				.iter()
				.any(|route| matches!(route.as_str(), "layer/release" | "pods/delete"))
		);
	}
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	assert!(try_lock_space(&mut *tx, "acme", rig.space).await.unwrap());
	let pod = TaskPod::objects()
		.filter(TaskPod::field_id().eq(placement.fence.pod_id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert_eq!(pod.state, "stopped");
	assert_eq!(pod.generation, 2);
	tx.commit().await.unwrap();
	blocker.rollback().await.unwrap();
	let retry = attempt().await.unwrap();
	assert!(!retry.contended);
	assert!(retry.released_any);
	let runner = rig.runner.lock().unwrap();
	assert_eq!(runner.archive_ids.len(), 2);
	assert_eq!(runner.archive_ids[0], runner.archive_ids[1]);
	assert_eq!(runner.deleted_spaces, [rig.space.to_string()]);
	assert_eq!(
		runner
			.calls
			.iter()
			.filter(|route| *route == "layer/release")
			.count(),
		1
	);
}

#[rstest::rstest]
#[tokio::test]
async fn late_layer_update_does_not_release_the_only_copy_after_an_unconfirmed_purge(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let entered = Arc::new(Notify::new());
	let resume = Arc::new(Notify::new());
	let rig = Rig::new(
		&db,
		StubState {
			quiescent: true,
			defer_first_delete: true,
			manifest_entered: Some(entered.clone()),
			manifest_release: Some(resume.clone()),
			files: BTreeMap::from([("work/result.txt".into(), b"last copy".to_vec())]),
			..Default::default()
		},
	)
	.await;
	let task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	rig.insert_run(task.id, "reader", "WAITING", None).await;
	let placement = rig.place_task(task.id).await.unwrap();
	let requester = Uuid::new_v4();
	let attempt = || {
		super::super::super::wait_release::release_for_capacity(
			&rig.store, "acme", rig.space, requester, false, None,
		)
	};
	assert!(matches!(attempt().await, Err(Error::Runner(_))));
	rig.runner.lock().unwrap().pause_manifest = true;
	// The placement is unchanged, but a late metadata update invalidates
	// the snapshot comparison. A second attempt still needs its archive.
	let update = async {
		entered.notified().await;
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		assert!(try_lock_space(&mut *tx, "acme", rig.space).await.unwrap());
		let mut layer = TaskLayer::objects()
			.filter(TaskLayer::field_id().eq(placement.layer_id))
			.select_for_update()
			.nowait()
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		layer.last_active_at += chrono::Duration::seconds(1);
		TaskLayer::objects()
			.save_with_executor(&mut *tx, &layer)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		resume.notify_one();
	};
	let (outcome, ()) = timeout(LIMIT, async { tokio::join!(attempt(), update) })
		.await
		.unwrap();
	assert!(!outcome.unwrap().released_any);
	{
		let runner = rig.runner.lock().unwrap();
		assert_eq!(
			runner
				.calls
				.iter()
				.filter(|route| *route == "pods/delete")
				.count(),
			1
		);
		assert!(!runner.calls.iter().any(|route| route == "layer/release"));
	}
	assert!(attempt().await.unwrap().released_any);
	let runner = rig.runner.lock().unwrap();
	assert_eq!(runner.archive_ids.len(), 3);
	assert!(
		runner
			.archive_ids
			.iter()
			.all(|id| id == &runner.archive_ids[0])
	);
	assert_eq!(runner.deleted_spaces, [rig.space.to_string()]);
	assert_eq!(
		runner
			.calls
			.iter()
			.filter(|route| *route == "layer/release")
			.count(),
		1
	);
}

#[rstest::rstest]
#[tokio::test]
async fn delayed_checkpoint_yields_without_rewriting_its_committed_lease(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let entered = Arc::new(Notify::new());
	let resume = Arc::new(Notify::new());
	let rig = Rig::new(
		&db,
		StubState {
			checkpoint_gate: Some((entered.clone(), resume.clone())),
			..Default::default()
		},
	)
	.await;
	let task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let run = rig.insert_run(task.id, "reader", "WAITING", None).await;
	let placement = rig.place_task(task.id).await.unwrap();
	let event = pending_checkpoint(&rig, run, &placement).await;
	let delay = async {
		entered.notified().await;
		let mut tx = hold(
			&rig,
			"execution_task_layers",
			placement.layer_id,
			LockType::Update,
		)
		.await;
		let claimed = LayerCheckpoint::objects()
			.filter(LayerCheckpoint::field_id().eq(event.id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		assert!(claimed.retry_at > event.retry_at);
		resume.notify_one();
		(tx, claimed)
	};
	let (result, (mut blocker, mut claimed)) = timeout(LIMIT, async {
		tokio::join!(checkpoints::deliver(&rig.store), delay)
	})
	.await
	.expect("the delayed receipt must not wait for the Layer");
	result.unwrap();
	let observed = LayerCheckpoint::objects()
		.filter(LayerCheckpoint::field_id().eq(event.id))
		.all_with_executor(&mut *blocker)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert_eq!(observed, claimed);
	assert_eq!(observed.state, "pending");
	// Expire only this delivery lease. The same checkpoint remains due.
	claimed.retry_at = Utc::now() - chrono::Duration::seconds(1);
	LayerCheckpoint::objects()
		.save_with_executor(&mut *blocker, &claimed)
		.await
		.unwrap();
	blocker.commit().await.unwrap();
	let released = Arc::new(Notify::new());
	released.notify_one();
	rig.runner.lock().unwrap().checkpoint_gate = Some((Arc::new(Notify::new()), released));
	checkpoints::deliver(&rig.store).await.unwrap();
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let applied = LayerCheckpoint::objects()
		.filter(LayerCheckpoint::field_id().eq(event.id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert_eq!(applied.state, "network");
	assert_eq!(applied.task_generation, event.task_generation);
	tx.commit().await.unwrap();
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

#[rstest::rstest]
#[tokio::test]
async fn prepared_cancellation_blocks_a_new_stint_and_retains_the_old_layer(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, StubState::default()).await;
	let task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let binding = rig.place_task(task.id).await.unwrap();
	let first = Uuid::new_v4();
	stint::start_task(&rig.store, task.id, "acme", first)
		.await
		.unwrap();
	let mut ending = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	rig.store
		.transition_in(
			&mut ending,
			task.id,
			task.revision,
			"alice",
			TaskStatus::Cancelled,
		)
		.await
		.unwrap();
	let next = Uuid::new_v4();
	let start = || stint::start_task(&rig.store, task.id, "acme", next);
	let busy = timeout(LIMIT, start()).await.unwrap().unwrap_err();
	assert!(busy.has_database_code("55P03"), "{busy:?}");
	ending.commit().await.unwrap();
	assert!(start().await.unwrap().is_empty());
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let retained = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(binding.layer_id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert_eq!(retained.last_stint_id, Some(first));
	assert_eq!(retained.task_generation, 2);
	assert!(retained.discarded_at.is_none());
	tx.commit().await.unwrap();
	assert!(rig.runner.lock().unwrap().deleted_spaces.is_empty());
}

#[rstest::rstest]
#[tokio::test]
async fn purge_reserves_checkpoint_cascade_before_removing_the_volume(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, StubState::default()).await;
	let task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let run = rig.insert_run(task.id, "reader", "WAITING", None).await;
	let binding = rig.place_task(task.id).await.unwrap();
	let event = pending_checkpoint(&rig, run, &binding).await;
	let other = hold(
		&rig,
		"execution_layer_checkpoints",
		event.id,
		LockType::Update,
	)
	.await;
	let purge = || async {
		let mut tx = rig.store.control_pool.begin(&rig.scope).await?;
		lock_space(&mut *tx, "acme", rig.space).await?;
		inspection::purge(&rig.store, &mut *tx, "acme", rig.space, task.id, false).await?;
		tx.commit().await
	};
	let busy = timeout(LIMIT, purge()).await.unwrap().unwrap_err();
	assert!(busy.has_database_code("55P03"), "{busy:?}");
	assert!(rig.runner.lock().unwrap().deleted_spaces.is_empty());
	other.rollback().await.unwrap();
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	lock_generation(&mut *tx, "acme", binding.fence)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	purge().await.unwrap();
	assert_eq!(rig.runner.lock().unwrap().deleted_spaces.len(), 1);
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	assert!(
		LayerCheckpoint::objects()
			.filter(LayerCheckpoint::field_id().eq(event.id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.is_empty()
	);
	tx.commit().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn delegated_task_yields_to_the_activation_trigger_and_wakes_once(
	#[future] database: DatabaseFixture,
) {
	use crate::database::native;
	use reinhardt::query::SimpleExpr;

	let db = database.await;
	let rig = Rig::new(&db, StubState::default()).await;
	let source = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let run = rig.insert_run(source.id, "reader", "WAITING", None).await;
	let task = running(&rig.store, &rig.scope, rig.thread_id, Some(source.id)).await;
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	Store::insert_output_in(&mut tx, run, rig.thread_id, "delegated_task", task.id)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	let mut other = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	native::query(
		&Query::select()
			.expr(SimpleExpr::CustomWithExpr(
				"pg_advisory_xact_lock(hashtextextended(?, 71500644))".into(),
				vec![Expr::value(format!("aidash:thread-wait:{run}")).into()],
			))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *other)
	.await
	.unwrap();
	let cancel = || {
		rig.store.transition(
			&rig.scope,
			task.id,
			task.revision,
			"alice",
			TaskStatus::Cancelled,
		)
	};
	assert!(matches!(
		timeout(LIMIT, cancel()).await.unwrap(),
		Err(Error::TransactionPending)
	));
	other.rollback().await.unwrap();
	assert_eq!(rig.store.task(&rig.scope, task.id).await.unwrap(), task);
	let ended = cancel().await.unwrap();
	assert_eq!(ended.status, TaskStatus::Cancelled);
	assert_eq!(cancel().await.unwrap(), ended);
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let wakes = native::query_scalar::<Uuid>(
		&Query::select()
			.column("run_id")
			.from("run_activations")
			.and_where(Expr::col("reason").eq(format!("thread_task:{}:CANCELLED", task.id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
	.await
	.unwrap();
	assert_eq!(wakes, vec![run]);
	tx.commit().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn thread_deletion_cannot_partially_cancel_a_busy_task_set(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::execution::repositories::thread_lifecycle::Scope;
	use crate::authorization::access::Access;
	use aidash_application::ports::capabilities::thread_lifecycle::ThreadScope as _;

	let db = database.await;
	let rig = Rig::new(&db, StubState::default()).await;
	let task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let run = rig.insert_run(task.id, "reader", "READY", None).await;
	let sibling = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let erase = || async {
		let mut access = Access::begin_subject(&rig.store, "acme", "alice", false)
			.await
			.unwrap();
		let mut scope = Scope {
			store: &rig.store,
			access: &mut access,
		};
		scope.serialize().await.unwrap();
		scope.lock_for_deletion(rig.thread_id).await.unwrap();
		let result =
			aidash_application::capabilities::thread_lifecycle::erase(&mut scope, rig.thread_id)
				.await;
		access.finish(result.map_err(Error::from)).await
	};
	for (table, id) in [("tasks", sibling.id), ("task_executions", run)] {
		let other = hold(&rig, table, id, LockType::NoKeyUpdate).await;
		let busy = timeout(LIMIT, erase()).await.unwrap().unwrap_err();
		assert!(
			busy.has_database_code("55P03")
				|| busy.is_transient_database()
				|| matches!(busy, Error::TransactionPending),
			"{busy:?}"
		);
		other.rollback().await.unwrap();
		assert_eq!(
			rig.store.task(&rig.scope, task.id).await.unwrap().status,
			TaskStatus::Running
		);
		assert_eq!(
			rig.store.run(&rig.scope, run).await.unwrap().control,
			aidash_domain::RunControl::Active
		);
	}
	erase().await.unwrap();
	for id in [task.id, sibling.id] {
		assert_eq!(
			rig.store.task(&rig.scope, id).await.unwrap().status,
			TaskStatus::Cancelled
		);
	}
	assert_eq!(
		rig.store.run(&rig.scope, run).await.unwrap().control,
		aidash_domain::RunControl::Cancelled
	);
}

#[rstest::rstest]
#[tokio::test]
async fn delayed_mount_yields_to_retirement_and_rejects_the_old_fence(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, StubState::default()).await;
	let task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let binding = rig.place_task(task.id).await.unwrap();
	let mount = || stint::mounted(&rig.store, "acme", binding.fence);
	let mut ending = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	rig.store
		.transition_in(
			&mut ending,
			task.id,
			task.revision,
			"alice",
			TaskStatus::Cancelled,
		)
		.await
		.unwrap();
	let busy = timeout(LIMIT, mount()).await.unwrap().unwrap_err();
	assert!(busy.has_database_code("55P03"), "{busy:?}");
	ending.commit().await.unwrap();
	assert!(matches!(mount().await, Err(Error::Conflict(_))));
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let layer = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(binding.layer_id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert_eq!(layer.task_generation, 2);
	assert_eq!(layer.task_id, task.id);
	assert!(layer.released_at.is_none());
	tx.commit().await.unwrap();
}
