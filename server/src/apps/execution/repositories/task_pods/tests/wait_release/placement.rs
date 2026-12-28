//! Retry state is owned by the Run, so these tests use a real worker lease,
//! trigger-maintained activations and the ordinary invocation journal.
use super::*;
use crate::apps::execution::repositories::placement::monitor::Observer;
use crate::database::test_root;
use crate::{
	apps::execution::{
		models::Run as RunRecord,
		repositories::{placement as waits, work_queue_signals},
	},
	database::native,
};
use aidash_domain::capabilities::operations::OperationState;
use aidash_domain::{
	Run, RunControl, RunControlAction,
	run_state::{PersistedCapability, PlacementWait},
	topology::work_queue::{QueueItemStatus, WorkQueueSummary},
};
use chrono::Duration;
use reinhardt::query::{ExprTrait, QueryStatementBuilder};

async fn admitted(rig: &Rig) -> (Uuid, Uuid) {
	let task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let token = Uuid::new_v4();
	let id = rig
		.insert_run(task.id, "reader", "TOOL_CALL", Some(token))
		.await;
	(id, token)
}

async fn current(rig: &Rig, id: Uuid) -> Run {
	crate::database::test_root(async |outside| rig.store.run(outside, &rig.scope, id).await)
		.await
		.unwrap()
}

async fn claim(rig: &Rig, id: Uuid, capabilities: &'static [PersistedCapability]) -> Option<Run> {
	let mut tx = rig.store.pool.begin(&rig.scope).await.unwrap();
	let mut scope = crate::bootstrap::activation_scheduling_scope(tx.as_mut(), false);
	scope.capabilities = capabilities;
	let run = aidash_application::activation::lease(
		&mut scope,
		Uuid::new_v4(),
		60,
		Some(id),
		rig.store.deployment.as_str(),
		&mut None,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	run
}

// Move the fixture's clock without changing the ticket, scope or Run phase.
async fn parked(rig: &Rig, id: Uuid, age: i64, due_in: i64) -> PlacementWait {
	let mut run = current(rig, id).await;
	let now = Utc::now();
	let wait = run.recovery.placement.as_mut().unwrap();
	wait.collisions = 3;
	wait.since = now - Duration::seconds(age);
	wait.retry_at = now + Duration::seconds(due_in);
	let mut tx = rig.store.pool.begin(&rig.scope).await.unwrap();
	RunRecord::worker_context(tx.as_mut()).await.unwrap();
	let pending = run.stored_pending().unwrap();
	let changed = crate::database::lock_order::execute_update_for_mode(
		&mut *tx,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(id)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value(Alias::new("pending"), pending)
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.and_where(Expr::col("lease_owner").is_null());
		},
	)
	.await
	.unwrap();
	assert_eq!(changed, 1);
	tx.commit().await.unwrap();
	run.recovery.placement.unwrap()
}

#[rstest::rstest]
#[tokio::test]
async fn oldest_eligible_placement_survives_skips_and_old_workers_cannot_claim(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let (older, first) = admitted(&rig).await;
	let (younger, second) = admitted(&rig).await;
	test_root(async |outside| waits::defer(outside, &rig.store, older, first, rig.space).await)
		.await
		.unwrap();
	test_root(async |outside| waits::defer(outside, &rig.store, younger, second, rig.space).await)
		.await
		.unwrap();
	let original = parked(&rig, older, 55, -3).await;
	parked(&rig, younger, 10, -1).await;
	let supported = PersistedCapability::supported();
	assert!(claim(&rig, older, &[]).await.is_none());
	assert!(claim(&rig, younger, supported).await.is_none());
	let (independent, independent_token) = admitted(&rig).await;
	test_root(async |outside| {
		waits::defer(
			outside,
			&rig.store,
			independent,
			independent_token,
			Uuid::new_v4(),
		)
		.await
	})
	.await
	.unwrap();
	parked(&rig, independent, 3, -1).await;
	assert!(claim(&rig, independent, supported).await.is_some());
	rig.store
		.control(&rig.scope, older, RunControlAction::Pause)
		.await
		.unwrap();
	let active = claim(&rig, younger, supported).await.unwrap();
	let token = active.lease_owner.unwrap();
	test_root(async |outside| waits::defer(outside, &rig.store, younger, token, rig.space).await)
		.await
		.unwrap();
	let fresh = current(&rig, younger).await.recovery.placement.unwrap();
	assert_eq!(fresh.ticket, token);
	assert_eq!(fresh.collisions, 4);
	// Replaying either the original or the last completion must be a no-op.
	for stale in [second, token] {
		test_root(async |outside| {
			waits::defer(outside, &rig.store, younger, stale, rig.space).await
		})
		.await
		.unwrap();
		assert_eq!(
			current(&rig, younger).await.recovery.placement.as_ref(),
			Some(&fresh)
		);
	}
	rig.store
		.control(&rig.scope, older, RunControlAction::Resume)
		.await
		.unwrap();
	let resumed = claim(&rig, older, supported).await.unwrap();
	assert_eq!(resumed.recovery.placement, Some(original));
	assert_eq!(resumed.recovery.lease_recoveries, 0);
}

#[rstest::rstest]
#[tokio::test]
async fn two_observers_coalesce_warnings_and_releases_and_never_wake_cancellation(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let (live, token) = admitted(&rig).await;
	let (cancel, other) = admitted(&rig).await;
	test_root(async |outside| waits::defer(outside, &rig.store, live, token, rig.space).await)
		.await
		.unwrap();
	test_root(async |outside| waits::defer(outside, &rig.store, cancel, other, rig.space).await)
		.await
		.unwrap();
	parked(&rig, live, 65, 30).await;
	parked(&rig, cancel, 10, 30).await;
	let mut holder = rig
		.store
		.control_pool
		.begin_elsewhere(&rig.scope)
		.await
		.unwrap();
	Locked::slot_in(holder.as_mut(), "acme", rig.space)
		.await
		.unwrap();
	let commits = std::sync::Arc::new(tokio::sync::Notify::new());
	let mut first = Observer::new(commits.clone());
	let mut duplicate = Observer::default();
	crate::database::test_root(async |outside| first.scan(outside, &rig.store).await)
		.await
		.unwrap();
	let warned = current(&rig, live).await;
	assert!(
		warned
			.recovery
			.placement
			.as_ref()
			.unwrap()
			.warned_at
			.is_some()
	);
	assert!(
		warned
			.recovery
			.placement
			.as_ref()
			.unwrap()
			.released_at
			.is_none()
	);
	crate::database::test_root(async |outside| duplicate.scan(outside, &rig.store).await)
		.await
		.unwrap();
	assert_eq!(current(&rig, live).await.revision, warned.revision);
	assert!(
		claim(&rig, live, PersistedCapability::supported())
			.await
			.is_none()
	);
	rig.store
		.control(&rig.scope, cancel, RunControlAction::Cancel)
		.await
		.unwrap();
	holder.rollback().await.unwrap();
	// No broker runs here: the release alone must wake this process.
	let mut woken = std::pin::pin!(commits.notified());
	assert!(!woken.as_mut().enable(), "nothing was released yet");
	crate::database::test_root(async |outside| first.scan(outside, &rig.store).await)
		.await
		.unwrap();
	assert!(
		futures_util::FutureExt::now_or_never(woken).is_some(),
		"a committed release wakes the local worker"
	);
	let released = current(&rig, live).await;
	assert!(
		released
			.recovery
			.placement
			.as_ref()
			.unwrap()
			.released_at
			.is_some()
	);
	assert_eq!(released.revision, warned.revision + 1);
	crate::database::test_root(async |outside| duplicate.scan(outside, &rig.store).await)
		.await
		.unwrap();
	assert_eq!(current(&rig, live).await.revision, released.revision);
	let cancelled = current(&rig, cancel).await;
	assert_eq!(cancelled.control, RunControl::Cancelled);
	assert!(
		cancelled
			.recovery
			.placement
			.is_none_or(|w| w.released_at.is_none())
	);
	let active = claim(&rig, live, PersistedCapability::supported())
		.await
		.unwrap();
	assert!(
		claim(&rig, live, PersistedCapability::supported())
			.await
			.is_none()
	);
	test_root(async |outside| {
		waits::defer(
			outside,
			&rig.store,
			live,
			active.lease_owner.unwrap(),
			rig.space,
		)
		.await
	})
	.await
	.unwrap();
	let latest = current(&rig, live).await.recovery.placement.unwrap();
	assert_eq!(latest.collisions, 4);
	assert!(latest.released_at.is_none());
	assert_eq!(
		latest.warned_at,
		warned.recovery.placement.unwrap().warned_at
	);
}

#[rstest::rstest]
#[tokio::test]
async fn placement_keeps_the_queue_slot_without_capacity_or_worker_delay(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let (id, token) = admitted(&rig).await;
	test_root(async |outside| waits::defer(outside, &rig.store, id, token, rig.space).await)
		.await
		.unwrap();
	parked(&rig, id, 70, -1).await;
	let task = current(&rig, id).await.task_id;
	let mut tx = rig.store.pool.begin(&rig.scope).await.unwrap();
	work_queue_signals::mark_work_queue_item(&mut tx, "acme", task)
		.await
		.unwrap();
	let now = Utc::now();
	let signals = work_queue_signals::queue_signals(
		&mut tx,
		"acme",
		&[task],
		now,
		now + Duration::minutes(2),
	)
	.await
	.unwrap();
	assert!(!signals.capacity_waiting);
	assert!(!signals.scheduling_delayed);
	// A subsequently confirmed shortage must still reach the scaler.
	Locked::slot_in(tx.as_mut(), "acme", rig.space)
		.await
		.unwrap();
	crate::apps::execution::repositories::task_pods::waits::record(
		&mut tx,
		"acme",
		rig.space,
		task,
		&rig.settings,
		None,
		crate::apps::execution::repositories::task_pods::waits::WaitKind::Budget,
	)
	.await
	.unwrap();
	let shortage = work_queue_signals::queue_signals(
		&mut tx,
		"acme",
		&[task],
		now,
		now + Duration::minutes(2),
	)
	.await
	.unwrap();
	assert!(shortage.capacity_waiting);
	assert!(!shortage.scheduling_delayed);
	let mut queue: WorkQueueSummary = serde_json::from_value(json!({
		"queue":"books","total":2,"pending":1,"running":1,"waiting_outage":0,"completed":0,"failed":0,
		"fold_conflicts":0,"cancelled":0,"current_concurrency":1,"circuit_broken":false,
		"items":[{"item_id":"one","wave":"read","status":"running","output_dir":"one",
			"child_task_id":task,"participants":[{"id":"reader","task_id":task,"status":"running"}]},
			{"item_id":"two","wave":"read","status":"pending","output_dir":"two"}]
	}))
	.unwrap();
	waits::annotate(tx.as_mut(), "other", std::slice::from_mut(&mut queue))
		.await
		.unwrap();
	assert!(queue.items[0].wait_reason.is_none());
	waits::annotate(tx.as_mut(), "acme", std::slice::from_mut(&mut queue))
		.await
		.unwrap();
	assert_eq!(queue.items[0].wait_reason.as_deref(), Some(waits::REASON));
	assert_eq!(
		queue.items[0].participants[0].wait_reason.as_deref(),
		Some(waits::REASON)
	);
	assert_eq!(queue.items[0].status, QueueItemStatus::Running);
	assert_eq!(
		(queue.running, queue.pending, queue.current_concurrency),
		(1, 1, 1)
	);
	assert!(queue.items[1].wait_reason.is_none());
	assert_eq!(
		work_queue_signals::queue_item_root(&mut tx, task)
			.await
			.unwrap(),
		Some(task)
	);
	tx.rollback().await.unwrap();
}

#[rstest::rstest]
#[case::before_record(false)]
#[case::after_record(true)]
#[tokio::test]
async fn crash_on_either_side_of_the_wait_write_preserves_exact_unsent_proof(
	#[case] after: bool,
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let (id, token) = admitted(&rig).await;
	let run = current(&rig, id).await;
	let input = json!({"path":"probe.txt"});
	let key = format!("{id}:blocked");
	let shipped = format!("{id}:shipped");
	let recorded = format!("{id}:recorded");
	for k in [&key, &shipped, &recorded] {
		rig.store
			.invocation_start(&rig.scope, &run, token, k, "unsafe", &input, false)
			.await
			.unwrap();
	}
	let receipt = json!({"saved":true});
	rig.store
		.invocation_finish(&rig.scope, &run, token, &recorded, &receipt)
		.await
		.unwrap();
	test_root(async |outside| {
		waits::unsent(outside, &rig.store, &rig.scope, id, token, &key).await
	})
	.await
	.unwrap();
	if after {
		test_root(async |outside| waits::defer(outside, &rig.store, id, token, rig.space).await)
			.await
			.unwrap();
		parked(&rig, id, 12, -1).await;
	} else {
		// The process died after journaling the refusal but before deferral.
		let mut tx = rig.store.pool.begin(&rig.scope).await.unwrap();
		RunRecord::worker_context(tx.as_mut()).await.unwrap();
		native::query(
			&Query::update()
				.table("run_leases")
				.value(Alias::new("until"), Utc::now() - Duration::seconds(1))
				.and_where(Expr::col("run_id").eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	let resumed = claim(&rig, id, PersistedCapability::supported())
		.await
		.unwrap();
	let owner = resumed.lease_owner.unwrap();
	assert_ne!(owner, token);
	assert!(
		test_root(async |outside| waits::unsent(
			outside, &rig.store, &rig.scope, id, token, &shipped
		)
		.await)
		.await
		.is_err()
	);
	for (k, status) in [
		(&shipped, "UNCERTAIN"),
		(&recorded, "COMPLETED"),
		(&key, "STARTED"),
	] {
		let entry = rig
			.store
			.invocation_start(&rig.scope, &resumed, owner, k, "unsafe", &input, false)
			.await
			.unwrap();
		assert_eq!(entry.status, status);
		assert_eq!(entry.delivery_failures, 0);
		if k == &recorded {
			assert_eq!(entry.result.as_ref(), Some(&receipt));
		}
	}
}

/// A prepared shell command of `run` in the rig's Scratch Space, as admission writes it.
async fn prepared_command(rig: &Rig, run: Uuid) -> Uuid {
	let id = Uuid::new_v4();
	let mut tx = rig.store.pool.begin(&rig.scope).await.unwrap();
	native::query(
		&Query::insert()
			.into_table("core_operations")
			.columns([
				"id",
				"area_id",
				"run_id",
				"credential_id",
				"tenant",
				"principal",
				"request_key",
				"digest",
				"kind",
				"state",
				"epoch",
				"generation",
				"revision",
				"policy_revision",
				"subjects",
				"input",
				"result",
			])
			.values_panic([
				Expr::value(id),
				Expr::value(Uuid::new_v4()),
				Expr::value(run),
				Expr::value(Uuid::new_v4()),
				Expr::value("acme"),
				Expr::value("agent"),
				Expr::value(id.to_string()),
				Expr::value("fixture"),
				Expr::value("shell"),
				Expr::value("prepared"),
				Expr::value(1_i64),
				Expr::value(1_i64),
				Expr::value(1_i64),
				Expr::value(1_i64),
				Expr::value(json!([])),
				Expr::value(json!({"runtime":"pod","scratch_space_id":rig.space})),
				Expr::value(json!({})),
			])
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	id
}

/// Each call commits on its own, as a separate worker pass does.
async fn save_attempt(
	repository: &dyn aidash_application::ports::capabilities::pod_operations::PodOperationRepository,
	op: &aidash_application::ports::capabilities::pod_operations::PodOperation,
	state: OperationState,
	result: &serde_json::Value,
) -> aidash_application::Result<bool> {
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| repository.save_attempt(outside, op, state, result).await,
	))
	.await
}

async fn save(
	repository: &dyn aidash_application::ports::capabilities::pod_operations::PodOperationRepository,
	id: Uuid,
	expected: OperationState,
	state: OperationState,
	result: &serde_json::Value,
) -> aidash_application::Result<bool> {
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| repository.save(outside, id, expected, state, result).await,
	))
	.await
}

#[rstest::rstest]
#[tokio::test]
async fn command_generation_and_observed_result_fence_duplicate_and_late_completions(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::execution::repositories::operations::reconciliation::Repository;
	use aidash_application::ports::capabilities::pod_operations::PodOperationRepository;
	let db = database.await;
	let rig = Rig::new(&db).await;
	let (run, _) = admitted(&rig).await;
	let repository = Repository { store: &rig.store };
	let id = prepared_command(&rig, run).await;
	let op = crate::database::test_root(async |outside| repository.load(outside, id).await)
		.await
		.unwrap();
	let mut stale = op.clone();
	stale.generation += 1;
	test_root(async |outside| repository.defer_placement(outside, &stale, rig.space).await)
		.await
		.unwrap();
	assert_eq!(
		crate::database::test_root(async |outside| repository.load(outside, id).await)
			.await
			.unwrap(),
		op
	);
	let (left, right) = tokio::join!(
		async {
			tokio::spawn({
				let (store, op, space) = (rig.store.clone(), op.clone(), rig.space);
				async move {
					test_root(async |outside| {
						Repository { store: &store }
							.defer_placement(outside, &op, space)
							.await
					})
					.await
				}
			})
			.await
			.unwrap()
		},
		test_root(async |outside| repository.defer_placement(outside, &op, rig.space).await)
	);
	left.unwrap();
	right.unwrap();
	let current = crate::database::test_root(async |outside| repository.load(outside, id).await)
		.await
		.unwrap();
	assert_eq!(current.result["placement_wait"]["collisions"], 1);
	assert!(current.result.get("waiting_reason").is_none());
	assert!(
		!save_attempt(&repository, &op, OperationState::Failed, &json!({}))
			.await
			.unwrap()
	);
	assert!(
		save_attempt(
			&repository,
			&current,
			OperationState::Cancelled,
			&json!({"termination_confirmed":true})
		)
		.await
		.unwrap()
	);
	test_root(async |outside| {
		repository
			.defer_placement(outside, &current, rig.space)
			.await
	})
	.await
	.unwrap();
	let cancelled = crate::database::test_root(async |outside| repository.load(outside, id).await)
		.await
		.unwrap();
	assert_eq!(cancelled.state, OperationState::Cancelled);
	assert!(cancelled.result.get("placement_wait").is_none());

	// An erasure redacts the ended result while the Runner still stops what the
	// command left running. Only the confirmation is added to it.
	let ended = async |result: serde_json::Value| {
		let mut tx = rig.store.pool.begin(&rig.scope).await.unwrap();
		native::query(
			&Query::update()
				.table("core_operations")
				.value("result", result)
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	};
	ended(json!({"left_running":"job","stdout":"private"})).await;
	let loaded = crate::database::test_root(async |outside| repository.load(outside, id).await)
		.await
		.unwrap();
	ended(json!({"left_running":"[erased]","stdout":"[erased]","erased":true})).await;
	let mut confirmed = loaded.result.clone();
	confirmed["run_stop_confirmed"] = json!(true);
	assert!(
		save_attempt(&repository, &loaded, OperationState::Cancelled, &confirmed)
			.await
			.unwrap()
	);
	assert_eq!(
		crate::database::test_root(async |outside| repository.load(outside, id).await)
			.await
			.unwrap()
			.result,
		json!({
			"left_running": "[erased]",
			"stdout": "[erased]",
			"erased": true,
			"run_stop_confirmed": true,
		})
	);
}

/// #1821: a receipt saved without an attested observation rendered invalid SQL,
/// so a completed command stayed `submitted` with `dispatch_pending` set.
#[rstest::rstest]
#[tokio::test]
async fn receipts_persist_once_with_or_without_an_observation_and_not_after_cancellation(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::execution::repositories::operations::reconciliation::Repository;
	use aidash_application::{
		capabilities::pod::observe,
		ports::capabilities::{
			execution_pod::CommandResult, pod_operations::PodOperationRepository,
		},
	};
	let db = database.await;
	let rig = Rig::new(&db).await;
	let (run, _) = admitted(&rig).await;
	let repository = Repository { store: &rig.store };
	let intent = json!({"dispatch_pending": true, "runner_acknowledged": true});
	let receipt = |id: Uuid| -> CommandResult {
		serde_json::from_value(
			json!({"operation_id": id.to_string(), "status": "completed", "exit_code": 0}),
		)
		.unwrap()
	};

	// With an observation: the prepared row's exact image is attested.
	let id = prepared_command(&rig, run).await;
	let prepared = crate::database::test_root(async |outside| repository.load(outside, id).await)
		.await
		.unwrap();
	assert!(
		save_attempt(&repository, &prepared, OperationState::Submitted, &intent)
			.await
			.unwrap()
	);
	let submitted = crate::database::test_root(async |outside| repository.load(outside, id).await)
		.await
		.unwrap();
	assert_eq!(submitted.state, OperationState::Submitted);
	assert_eq!(submitted.result["dispatch_pending"], true);

	// Without an observation: the Runner's receipt.
	let (state, result) = observe(&submitted, &receipt(id), 1.0);
	assert!(
		save(&repository, id, OperationState::Submitted, state, &result)
			.await
			.unwrap()
	);
	let completed = crate::database::test_root(async |outside| repository.load(outside, id).await)
		.await
		.unwrap();
	assert_eq!(completed.state, OperationState::Completed);
	assert_eq!(completed.result["pod_status"], "completed");
	assert!(completed.result.get("dispatch_pending").is_none());
	assert!(
		!save(&repository, id, OperationState::Submitted, state, &result)
			.await
			.unwrap()
	);
	assert_eq!(
		crate::database::test_root(async |outside| repository.load(outside, id).await)
			.await
			.unwrap(),
		completed
	);

	// A receipt that arrives after cancellation is refused.
	let id = prepared_command(&rig, run).await;
	assert!(
		save(
			&repository,
			id,
			OperationState::Prepared,
			OperationState::Submitted,
			&intent
		)
		.await
		.unwrap()
	);
	let submitted = crate::database::test_root(async |outside| repository.load(outside, id).await)
		.await
		.unwrap();
	assert!(
		save(
			&repository,
			id,
			OperationState::Submitted,
			OperationState::Cancelled,
			&json!({"termination_confirmed": true})
		)
		.await
		.unwrap()
	);
	let (state, result) = observe(&submitted, &receipt(id), 1.0);
	assert!(
		!save(&repository, id, OperationState::Submitted, state, &result)
			.await
			.unwrap()
	);
	let cancelled = crate::database::test_root(async |outside| repository.load(outside, id).await)
		.await
		.unwrap();
	assert_eq!(cancelled.state, OperationState::Cancelled);
	assert!(cancelled.result.get("pod_status").is_none());
}

#[rstest::rstest]
#[tokio::test]
async fn skip_a_locked_older_owner_without_losing_its_age(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let (older, first) = admitted(&rig).await;
	let (younger, second) = admitted(&rig).await;
	test_root(async |outside| waits::defer(outside, &rig.store, older, first, rig.space).await)
		.await
		.unwrap();
	test_root(async |outside| waits::defer(outside, &rig.store, younger, second, rig.space).await)
		.await
		.unwrap();
	let original = parked(&rig, older, 50, -2).await;
	parked(&rig, younger, 10, -1).await;
	let mut holder = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	crate::database::lock_order::query_one(
		&mut *holder,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(older)],
		crate::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column("id")
			.from("task_executions")
			.and_where(Expr::col("id").eq(Expr::value(older)))
			.to_owned(),
	)
	.await
	.unwrap();
	let next = tokio::time::timeout(
		std::time::Duration::from_secs(5),
		claim(&rig, younger, PersistedCapability::supported()),
	)
	.await
	.expect("claim waited for a locked owner");
	assert!(next.is_some());
	holder.rollback().await.unwrap();
	let first = claim(&rig, older, PersistedCapability::supported())
		.await
		.unwrap();
	assert_eq!(first.recovery.placement, Some(original));
}

#[rstest::rstest]
#[tokio::test]
async fn a_busy_space_at_stint_start_is_a_database_wait(#[future] database: DatabaseFixture) {
	use crate::apps::execution::repositories::worker::classify_failure;
	use aidash_application::recovery::ExecutionFailure;
	let db = database.await;
	let rig = Rig::new(&db).await;
	let task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	rig.place_task(task.id).await.unwrap();
	let mut token = Uuid::new_v4();
	let run = rig
		.insert_run(task.id, "reader", "TOOL_CALL", Some(token))
		.await;
	let recovery = crate::apps::execution::repositories::RecoveryRepository {
		store: rig.store.clone(),
	};
	let mut holder = rig
		.store
		.control_pool
		.begin_elsewhere(&rig.scope)
		.await
		.unwrap();
	Locked::slot_in(holder.as_mut(), "acme", rig.space)
		.await
		.unwrap();
	let stint_id = Uuid::new_v4();
	let start = || {
		test_root(async |outside| {
			stint::start_task(outside, &rig.store, task.id, "acme", stint_id).await
		})
	};
	for waits in 1..=3 {
		let busy = tokio::time::timeout(std::time::Duration::from_secs(5), start())
			.await
			.unwrap()
			.unwrap_err();
		let application = aidash_application::Error::from(busy);
		assert!(!application.is_placement_contention());
		let failure = classify_failure(&Error::from(application));
		assert!(matches!(failure, ExecutionFailure::DatabaseUnavailable));
		// Schedule in the past so each real claim can run without sleeping.
		let now = Utc::now() - Duration::minutes(1);
		assert!(
			test_root(async |outside| aidash_harness::recovery::recover(
				outside, &recovery, token, failure, now
			)
			.await)
			.await
			.unwrap()
		);
		let saved = current(&rig, run).await;
		let retry = saved.recovery.retry.unwrap();
		assert_eq!((retry.waits, retry.count), (waits, 0));
		let maximum = Duration::seconds(1_i64 << (waits - 1));
		assert!((maximum / 2..=maximum).contains(&(retry.at - now)));
		token = claim(&rig, run, PersistedCapability::supported())
			.await
			.unwrap()
			.lease_owner
			.unwrap();
	}
	holder.rollback().await.unwrap();
	start().await.unwrap();
	assert_eq!(rig.layer(task.id).await.last_stint_id, Some(stint_id));
	assert!(matches!(
		classify_failure(&Error::StaleInference),
		ExecutionFailure::Deferred
	));
}
