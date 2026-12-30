//! Contention at the Task, trigger and Runner boundaries, on separate connections.
use super::*;
use crate::database::fixture::AccessFixture as _;
use crate::database::lock_order::{self, LockKey, LockMode, LockResource};
use crate::database::test_root;
use aidash_domain::{RunControlAction, TaskStatus};
use tokio::time::{Duration, timeout};

const LIMIT: Duration = Duration::from_secs(5);

async fn hold(
	rig: &Rig,
	table: &'static str,
	id: Uuid,
	mode: LockMode,
) -> crate::database::native::Transaction {
	let resource = match table {
		"threads" => LockResource::Threads,
		"tasks" => LockResource::Tasks,
		"task_executions" => LockResource::TaskExecutions,
		"execution_task_pods" => LockResource::ExecutionTaskPods,
		"execution_task_layers" => LockResource::ExecutionTaskLayers,
		"execution_layer_checkpoints" => LockResource::ExecutionLayerCheckpoints,
		"execution_task_layer_commands" => LockResource::ExecutionTaskLayerCommands,
		other => panic!("unmapped lock table in test fixture: {other}"),
	};
	// The holder is another session, so its transaction begins on a task of its
	// own: the caller starts roots while it holds the row.
	let (pool, scope) = (rig.store.control_pool.clone(), rig.scope.clone());
	let mut tx = tokio::spawn(async move { pool.begin(&scope).await.unwrap() })
		.await
		.unwrap();
	lock_order::query_one(
		&mut *tx,
		resource,
		vec![LockKey::Uuid(id)],
		mode,
		None,
		Query::select()
			.column("id")
			.from(table)
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.to_owned(),
	)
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
	let rig = Rig::new(&db).await;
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
		("threads", rig.thread_id, LockMode::Update),
		("tasks", task.id, LockMode::Update),
		// The end of a Task takes its Runs NO KEY UPDATE, which KEY SHARE does not hold up.
		("task_executions", run, LockMode::NoKeyUpdate),
		(
			"execution_task_pods",
			binding.fence.pod_id,
			LockMode::Update,
		),
		("execution_task_layers", binding.layer_id, LockMode::Update),
	] {
		let other = hold(&rig, table, id, mode).await;
		let error = timeout(LIMIT, cancel())
			.await
			.unwrap_or_else(|_| panic!("waited for {table}"))
			.unwrap_err();
		assert!(error.has_database_code("55P03"), "{table}: {error:?}");
		other.rollback().await.unwrap();
		assert_eq!(
			crate::database::test_root(async |outside| rig
				.store
				.task(outside, &rig.scope, task.id)
				.await)
			.await
			.unwrap()
			.status,
			TaskStatus::Running
		);
		assert_eq!(rig.place_task(task.id).await.unwrap().fence, binding.fence);
	}
	let mut other = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	Locked::slot_in(&mut *other, "acme", rig.space)
		.await
		.unwrap();
	assert!(matches!(
		timeout(LIMIT, cancel()).await.unwrap(),
		Err(Error::TransactionPending)
	));
	other.rollback().await.unwrap();
	assert_eq!(cancel().await.unwrap().status, TaskStatus::Cancelled);
	assert_retired(&rig, &binding).await;
}

async fn assert_retired(rig: &Rig, binding: &TaskPlacement) {
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	// Cancellation fences a start immediately, but the generation advances
	// only once the Runner confirms termination.
	let late = pod_report(binding, binding.fence.pod_generation.get(), started(true));
	ingest(&mut tx, binding, &late).await;
	let rows = lifecycle::load(&mut tx, binding.layer_id)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(rows.layer.state, "saving");
	assert_eq!(rows.pod.unwrap().state, "draining");
	assert!(rows.layer.has_volume);
	let stopped = pod_report(
		binding,
		binding.fence.pod_generation.get(),
		gone(PodEndReason::Stopped),
	);
	ingest(&mut tx, binding, &stopped).await;
	let retired = lifecycle::load(&mut tx, binding.layer_id)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(retired.layer.task_generation, 2);
	assert_eq!(retired.pod.unwrap().generation, 2);
	assert!(retired.layer.discarded_at.is_none());
	assert!(matches!(
		lock_generation(&mut *tx, "acme", binding.fence).await,
		Err(Error::Conflict(_))
	));
	tx.commit().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn worker_cancellation_retires_provisioning_and_keeps_the_layer(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let worker = Uuid::new_v4();
	let id = rig
		.insert_run(task.id, "reader", "THINKING", Some(worker))
		.await;
	let run =
		crate::database::test_root(async |outside| rig.store.run(outside, &rig.scope, id).await)
			.await
			.unwrap();
	let binding = rig.place_task(task.id).await.unwrap();
	rig.store
		.control(&rig.scope, id, RunControlAction::Cancel)
		.await
		.unwrap();
	let other = hold(&rig, "tasks", task.id, LockMode::Update).await;
	let url = crate::apps::execution::test_database::with_login(&db.url, "aidash_worker");
	let mut worker_store = Store::from_pool(
		crate::database::runtime::connect(&url, 2)
			.await
			.unwrap()
			.into_postgres()
			.unwrap(),
		rig.store.deployment.clone(),
	)
	.await
	.unwrap();
	worker_store.capabilities = rig.store.capabilities.clone();
	let cancel = || worker_store.cancel_execution(&rig.scope, &run, worker);
	let error = timeout(LIMIT, cancel()).await.unwrap().unwrap_err();
	assert!(error.has_database_code("55P03"), "{error:?}");
	other.rollback().await.unwrap();
	cancel().await.unwrap();
	assert_eq!(
		crate::database::test_root(async |outside| rig
			.store
			.task(outside, &rig.scope, task.id)
			.await)
		.await
		.unwrap()
		.status,
		TaskStatus::Cancelled
	);
	assert_retired(&rig, &binding).await;
}

#[rstest::rstest]
#[tokio::test]
async fn reclaim_does_not_quiesce_while_a_task_transition_is_pending(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	rig.insert_run(task.id, "reader", "WAITING", None).await;
	let placed = rig.place_task(task.id).await.unwrap();
	rig.start_pod(&placed).await;
	let waiter = Uuid::new_v4();
	let release = || {
		test_root(async |outside| {
			super::super::super::wait_release::reclaim_storage(
				outside, &rig.store, "acme", rig.space, waiter,
			)
			.await
		})
	};
	let other = hold(&rig, "tasks", task.id, LockMode::Update).await;
	let busy = timeout(LIMIT, release()).await.unwrap().unwrap_err();
	assert!(crate::database::sweep::busy(&busy), "{busy}");
	assert!(busy.has_database_code("55P03"));
	assert!(
		!rig.runner
			.lock()
			.unwrap()
			.calls
			.iter()
			.any(|route| route.contains("/layer/"))
	);
	other.rollback().await.unwrap();
	assert!(release().await.unwrap());
	rig.assert_stowing(task.id).await;
	assert!(rig.runner.lock().unwrap().calls.is_empty());
}

#[rstest::rstest]
#[tokio::test]
async fn prepared_cancellation_blocks_a_new_stint_and_retains_the_old_layer(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let binding = rig.place_task(task.id).await.unwrap();
	let first = Uuid::new_v4();
	test_root(async |outside| stint::start_task(outside, &rig.store, task.id, "acme", first).await)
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
			&crate::apps::execution::repositories::settlement::terminal::Ending::default(),
		)
		.await
		.unwrap();
	let next = Uuid::new_v4();
	// On a task of its own: this one holds the ending.
	let start = || {
		let store = rig.store.clone();
		tokio::spawn(test_root(async move |outside| {
			stint::start_task(outside, &store, task.id, "acme", next).await
		}))
	};
	let busy = timeout(LIMIT, start()).await.unwrap().unwrap().unwrap_err();
	assert!(busy.has_database_code("55P03"), "{busy:?}");
	ending.commit().await.unwrap();
	assert!(start().await.unwrap().unwrap().is_empty());
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let retained = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(binding.layer_id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert_eq!(retained.last_stint_id, Some(first));
	assert_eq!(retained.task_generation, 1);
	assert_eq!(retained.state, "saving");
	assert!(retained.discarded_at.is_none());
	tx.commit().await.unwrap();
	assert!(rig.runner.lock().unwrap().calls.is_empty());
}

#[rstest::rstest]
#[tokio::test]
async fn purge_reserves_checkpoint_cascade_before_removing_the_volume(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let binding = rig.place_task(task.id).await.unwrap();
	let event = pending_checkpoint(&rig, &binding).await;
	let other = hold(
		&rig,
		"execution_layer_checkpoints",
		event.id,
		LockMode::Update,
	)
	.await;
	let purge = || async {
		let mut tx = rig.store.control_pool.begin(&rig.scope).await?;
		if let Err(error) = purge_space(&mut tx, "acme", rig.space).await {
			// The next NOWAIT probe must not race a rollback on pool return.
			tx.rollback().await?;
			return Err(error);
		}
		tx.commit().await?;
		Ok::<(), Error>(())
	};
	let busy = timeout(LIMIT, purge()).await.unwrap().unwrap_err();
	assert!(busy.has_database_code("55P03"), "{busy:?}");
	assert!(rig.runner.lock().unwrap().calls.is_empty());
	other.rollback().await.unwrap();
	// Outbox acknowledgement locks the command before the slot. A
	// concurrent purge must yield the slot instead of waiting in reverse.
	let command = crate::database::native::query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("execution_task_layer_commands")
			.and_where(Expr::col("layer_id").eq(Expr::value(binding.layer_id)))
			.order_by("id", reinhardt::query::Order::Asc)
			.limit(1)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(rig.store.control_pool.in_scope(&rig.scope))
	.await
	.unwrap();
	let other = hold(
		&rig,
		"execution_task_layer_commands",
		command,
		LockMode::Update,
	)
	.await;
	let busy = timeout(LIMIT, purge()).await.unwrap().unwrap_err();
	assert!(busy.has_database_code("55P03"), "{busy:?}");
	assert!(rig.runner.lock().unwrap().calls.is_empty());
	other.rollback().await.unwrap();
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let rows = lifecycle::load(&mut tx, binding.layer_id)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(rows.checkpoints, vec![event]);
	assert!(!rows.layer.thread_deleted);
	assert!(rows.layer.has_volume);
	tx.commit().await.unwrap();
	purge().await.unwrap();
	let layer = rig.layer(task.id).await;
	assert!(layer.thread_deleted && layer.discarded && layer.task_ended);
	assert_eq!(layer.state, "releasing");
	assert!(layer.has_volume);
	assert!(rig.runner.lock().unwrap().calls.is_empty());
	for _ in 0..3 {
		test_root(async |outside| {
			outbox::run_layer_now(outside, &rig.store, binding.layer_id).await
		})
		.await
		.unwrap();
	}
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	assert!(
		lifecycle::load(&mut tx, binding.layer_id)
			.await
			.unwrap()
			.is_none()
	);
	tx.commit().await.unwrap();
	assert_eq!(
		rig.runner
			.lock()
			.unwrap()
			.calls
			.iter()
			.filter(|p| p.ends_with("/layer/release"))
			.count(),
		1
	);
}

#[rstest::rstest]
#[tokio::test]
async fn delegated_task_yields_to_the_activation_trigger_and_wakes_once(
	#[future] database: DatabaseFixture,
) {
	use crate::database::native;
	use reinhardt::query::SimpleExpr;

	let db = database.await;
	let rig = Rig::new(&db).await;
	let source = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let run = rig.insert_run(source.id, "reader", "WAITING", None).await;
	let task = running(&rig.store, &rig.scope, rig.thread_id, Some(source.id)).await;
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	Store::insert_output_in_to(
		&mut tx,
		run,
		rig.thread_id,
		"delegated_task",
		task.id,
		aidash_domain::provenance::Audience::Thread(rig.thread_id),
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let mut other = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	lock_order::advisory_xact(
		&mut *other,
		LockResource::AdvisoryThreadWait,
		LockKey::Uuid(run),
		vec![SimpleExpr::FunctionCall(
			reinhardt::query::IntoIden::into_iden("hashtextextended"),
			vec![
				Expr::value(format!("aidash:thread-wait:{run}")).into(),
				Expr::value(71_500_644_i64).into(),
			],
		)],
	)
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
	assert_eq!(
		crate::database::test_root(async |outside| rig
			.store
			.task(outside, &rig.scope, task.id)
			.await)
		.await
		.unwrap(),
		task
	);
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
	let rig = Rig::new(&db).await;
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
		let other = hold(&rig, table, id, LockMode::NoKeyUpdate).await;
		let busy = timeout(LIMIT, erase()).await.unwrap().unwrap_err();
		assert!(
			busy.has_database_code("55P03")
				|| busy.is_transient_database()
				|| matches!(busy, Error::TransactionPending),
			"{busy:?}"
		);
		other.rollback().await.unwrap();
		assert_eq!(
			crate::database::test_root(async |outside| rig
				.store
				.task(outside, &rig.scope, task.id)
				.await)
			.await
			.unwrap()
			.status,
			TaskStatus::Running
		);
		assert_eq!(
			crate::database::test_root(async |outside| rig
				.store
				.run(outside, &rig.scope, run)
				.await)
			.await
			.unwrap()
			.control,
			aidash_domain::RunControl::Active
		);
	}
	erase().await.unwrap();
	for id in [task.id, sibling.id] {
		assert_eq!(
			crate::database::test_root(async |outside| rig
				.store
				.task(outside, &rig.scope, id)
				.await)
			.await
			.unwrap()
			.status,
			TaskStatus::Cancelled
		);
	}
	assert_eq!(
		crate::database::test_root(async |outside| rig.store.run(outside, &rig.scope, run).await)
			.await
			.unwrap()
			.control,
		aidash_domain::RunControl::Cancelled
	);
}

#[rstest::rstest]
#[tokio::test]
async fn delayed_mount_yields_to_retirement_and_rejects_the_old_fence(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let binding = rig.place_task(task.id).await.unwrap();
	// The mount runs on a task of its own, beside the transaction that ends the Task.
	let mount = async || {
		let (store, binding) = (rig.store.clone(), binding.clone());
		crate::database::provider_io::try_isolated_root(move |outside| {
			Box::pin(async move { stint::mounted(outside, &store, "acme", &binding, None).await })
		})
		.await
		.unwrap()
	};
	let mut ending = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	rig.store
		.transition_in(
			&mut ending,
			task.id,
			task.revision,
			"alice",
			TaskStatus::Cancelled,
			&crate::apps::execution::repositories::settlement::terminal::Ending::default(),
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
	assert_eq!(layer.task_generation, 1);
	assert_eq!(layer.task_id, task.id);
	assert!(layer.has_volume);
	assert_eq!(layer.state, "saving");
	tx.commit().await.unwrap();
}

#[rstest::rstest]
#[case("COMPLETED", None)]
#[case("FAILED", Some(aidash_domain::run_state::TerminalKind::HarnessFailure))]
#[tokio::test]
async fn cancellation_cleanup_reconciles_an_already_terminal_task(
	#[future] database: DatabaseFixture,
	#[case] status: &'static str,
	#[case] cause: Option<aidash_domain::run_state::TerminalKind>,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let worker = Uuid::new_v4();
	let id = rig
		.insert_run(task.id, "reader", "THINKING", Some(worker))
		.await;
	let run =
		crate::database::test_root(async |outside| rig.store.run(outside, &rig.scope, id).await)
			.await
			.unwrap();
	rig.store
		.control(&rig.scope, id, RunControlAction::Cancel)
		.await
		.unwrap();
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	lock_order::execute_update_for_mode(
		tx.as_mut(),
		LockResource::Tasks,
		vec![LockKey::Uuid(task.id)],
		LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(reinhardt::query::Alias::new("status"), status)
				.and_where(
					reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
						.eq(reinhardt::query::Expr::value(task.id)),
				);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	rig.store
		.cancel_execution(&rig.scope, &run, worker)
		.await
		.unwrap();
	let saved =
		crate::database::test_root(async |outside| rig.store.run(outside, &rig.scope, id).await)
			.await
			.unwrap();
	assert_eq!(saved.phase().as_str(), status);
	assert!(saved.causes.current_wait.is_none());
	assert_eq!(saved.causes.terminal_cause.map(|c| c.kind), cause);
}
