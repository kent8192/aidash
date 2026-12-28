//! #1746: a Tool that awaited placement behind its own Subnode guard closed a
//! cycle PostgreSQL cannot see. Placement now runs with the Tool's transaction
//! committed (ADR 0255 §4) and yields a busy Space instead of waiting for it.
//! Watch for the wait all the same: the Tool future stays alive until it
//! returns or the wait becomes visible.
use super::*;
use crate::database::test_root;
use aidash_domain::scratch::execution_pod::ExecutionFence;
use tokio::{sync::oneshot, task::JoinSet};

#[derive(Debug, Clone, Copy)]
enum Placement {
	Fresh,
	Existing,
	AfterReclaim,
}

impl Queue {
	/// Watch for a backend that waits for the Space behind `writer`. The watch
	/// reads on a task of its own, which ends when the set is dropped.
	fn space_wait(&self, writer: i32) -> JoinSet<i32> {
		let key = SimpleExpr::FunctionCall(
			"hashtextextended".into_iden(),
			vec![
				Expr::value(format!("task-pods:acme:{}", self.rig.space)).into(),
				Expr::value(0_i64).into(),
			],
		);
		let sql = advisory(key, false)
			.and_where(blocked_by(writer))
			.to_string(PostgresQueryBuilder);
		let observer = self.observer.clone();
		let mut watch = JoinSet::new();
		watch.spawn(async move { wait_for_pid(&observer, sql).await });
		watch
	}

	pub(super) async fn fence(&self, task: Uuid) -> Option<ExecutionFence> {
		let mut tx = self.observer.begin(&self.rig.scope).await.unwrap();
		let placement = task_pods::existing(&mut *tx, self.rig.space, task).await;
		tx.rollback().await.unwrap();
		match placement {
			Ok(placed) => Some(placed.fence),
			Err(Error::NotFound(_)) => None,
			Err(error) => panic!("could not inspect placement: {error:?}"),
		}
	}

	async fn contend(&self) {
		let store = &self.rig.store;
		let limit = native::query_scalar::<String>(
			&Query::select()
				.expr(SimpleExpr::FunctionCall(
					"current_setting".into_iden(),
					vec![Expr::value("statement_timeout").into()],
				))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(store.control_pool.in_scope(&self.rig.scope))
		.await
		.unwrap();
		let calls = self.rig.runner.lock().unwrap().calls.clone();
		let (result, pids) =
			crate::database::test_root(async |outside| self.race_dispatch(outside).await).await;
		assert_released(&self.observer, &pids).await;
		assert_eq!(self.sibling_status().await, TaskStatus::Completed);
		eprintln!("control_statement_timeout={limit}");
		let result = result.expect("#1746: Tool awaited the busy Space instead of yielding it");
		let Err(error) = result else {
			panic!("placement must yield the busy Space")
		};
		self.assert_placement_contention(error);
		assert_eq!(
			self.rig.runner.lock().unwrap().calls,
			calls,
			"a protected Tool contacted the Runner"
		);
	}

	/// Let dispatch wait for the Subnode the Tool guards while the Tool places
	/// its Pod in the Space dispatch holds. Returns what the Tool got, or
	/// nothing when it waited for the Space, and every backend that took part.
	async fn race_dispatch(&self, outside: &mut OutsideTx) -> (Option<PodUse>, Vec<i32>) {
		let mut tool = self.tool().await;
		let parent = pid(&mut tool).await;
		let mut placement = Box::pin(self.use_pod_from(outside, tool, async || {}));

		let mut dispatch = self.complete().await;
		let writer = pid(&mut dispatch).await;
		let mut pids = vec![parent, writer];
		let result;
		{
			let mut lock = std::pin::pin!(self.dispatch_lock(&mut dispatch));
			tokio::select! {
				result = &mut lock => panic!("expected dispatch to reach the guarded Subnode: {result:?}"),
				() = row_wait(&self.observer, writer, parent, "subnodes") => {}
			}
			let event = holds_event_lock(&self.observer, writer).await;
			eprintln!("dispatch={writer} holds_event={event}");
			let start = std::time::Instant::now();
			let mut watch = self.space_wait(writer);
			let outcome = tokio::select! {
				result = &mut placement => Some(result),
				child = watch.join_next() => {
					let child = child.expect("one watch runs").unwrap();
					assert_ne!(child, parent);
					assert_ne!(child, writer);
					eprintln!("placement wait: run={} space={} work={parent} awaits control={child}, blocked by dispatch={writer}", self.reader.id, self.rig.space);
					pids.push(child);
					None
				}
			};

			// Unwind from the application edge. No deadlock detector can
			// break this cycle, and the observer never cancels a backend.
			// Dropping the call rolls back the authority it still holds.
			drop(placement);
			result = outcome;
			lock.await.expect("the Tool's parent still blocks dispatch");
			eprintln!(
				"dispatch={writer} acquired Subnode after parent release, elapsed={:?}",
				start.elapsed()
			);
		}
		dispatch.finish(Ok(())).await.unwrap();
		(result, pids)
	}

	fn assert_placement_contention(&self, error: Error) {
		assert!(
			error.has_database_code("55P03") && error.is_transient_database(),
			"expected retryable placement contention without a statement timeout: {error:?}"
		);
		assert!(!error.is_database_unreachable());
		let application = aidash_application::Error::from(error);
		let busy = application
			.placement_contention()
			.expect("Tool placement lost its marker");
		assert_eq!(busy.space, self.rig.space);
		let original = std::error::Error::source(busy)
			.unwrap()
			.downcast_ref::<Error>()
			.unwrap();
		assert!(original.has_database_code("55P03"));
		assert!(!application.answer_may_be_lost());
	}
}

#[rstest::rstest]
#[case::fresh(Placement::Fresh)]
#[case::existing(Placement::Existing)]
#[case::after_reclaim(Placement::AfterReclaim)]
#[tokio::test]
async fn tool_yields_the_space_to_dispatch_before_retry(
	#[case] path: Placement,
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let reclaim = matches!(path, Placement::AfterReclaim);
	let queue = Queue::new(
		&db,
		StubState {
			largest_free_bytes: reclaim.then_some(0),

			..Default::default()
		},
	)
	.await;
	let rig = &queue.rig;
	let task = queue.reader.task_id;
	let existing = if matches!(path, Placement::Existing) {
		Some(rig.place_task(task).await.unwrap().fence)
	} else {
		None
	};
	let holder = if reclaim {
		let idle = running(&rig.store, &rig.scope, rig.thread_id, Some(queue.root_task)).await;
		rig.insert_run(idle.id, "waiting", "WAITING", None).await;
		let placed = rig.place_task(idle.id).await.unwrap();
		rig.start_pod(&placed).await;
		Some(placed)
	} else {
		None
	};
	assert_eq!(queue.fence(task).await, existing);
	timeout(WATCHDOG, async {
		if let Some(placed) = &holder {
			// Only the committed release receipt invalidates the old CSI
			// reading. Do not clear the cache from the test.
			let holder = placed.fence.task_id;
			queue.request_reclaim(holder, "cluster").await;
			test_root(async |outside| task_pods::wait_release::maintain(outside, &rig.store).await)
				.await
				.unwrap();
			rig.assert_stowing(holder).await;
			// A GET started before the physical release may answer after
			// the receipt. It must not repopulate the invalidated reading.
			let (trigger, refresh) = oneshot::channel();
			rig.runner.lock().unwrap().refresh = Some(trigger);
			let mut stale = std::pin::pin!(refresh_capacity(&rig.store));
			let reply = tokio::select! {
				early = &mut stale => panic!("expected an in-flight CSI read: {early:?}"),
				reply = refresh => reply.unwrap(),
			};
			super::super::stopped(rig, placed).await;
			for _ in 0..3 {
				test_root(async |outside| {
					task_pods::outbox::run_layer_now(outside, &rig.store, placed.layer_id).await
				})
				.await
				.unwrap();
			}
			let saved = rig.layer(holder).await;
			assert_eq!(saved.state, "stowed");
			assert!(saved.restore.is_some());
			assert!(!saved.has_volume);
			assert_eq!(queue.fence(holder).await, None);
			reply.send(0).unwrap();
			assert_eq!(stale.await, None);
			assert_eq!(task_pods::cluster::observed_free_bytes(&rig.store), None);
			let runner = rig.runner.lock().unwrap();
			for route in ["/layer/checkpoint", "/layer/release"] {
				assert_eq!(
					runner
						.calls
						.iter()
						.filter(|path| path.ends_with(route))
						.count(),
					1
				);
			}
		}
		let prior_wait = queue.capacity_wait().await;
		assert_eq!(prior_wait.as_deref(), reclaim.then_some("cluster"));
		if reclaim {
			// Invalidation must force an actual GET. Stall that independent
			// request across the entire protected attempt and dispatch.
			let (trigger, refresh) = oneshot::channel();
			rig.runner.lock().unwrap().refresh = Some(trigger);
			let mut poll = std::pin::pin!(read_capacity(&rig.store));
			let reply = tokio::select! {
				early = &mut poll => panic!("reused pre-release capacity: {early:?}"),
				reply = refresh => reply.expect("missing detached capacity request"),
			};
			queue.contend().await;
			reply.send(64 << 30).unwrap();
			assert_eq!(poll.await, Some(64 << 30));
		} else {
			queue.contend().await;
		}
		assert_eq!(queue.capacity_wait().await, prior_wait);
		assert_eq!(queue.fence(task).await, existing);
		// Retry only after releasing the parent. Both a retry and a later
		// call must reach the same committed Pod generation.
		let calls = rig.runner.lock().unwrap().calls.clone();
		let mut expected = existing;
		for _ in 0..2 {
			let pod = queue.use_pod(async || {}).await.unwrap().unwrap();
			let fence = pod.runtime.execution_fence().unwrap();
			assert_eq!(fence.task_id, task);
			assert_eq!(*expected.get_or_insert(fence), fence);
			assert_eq!(queue.fence(task).await, Some(fence));
			assert_eq!(rig.runner.lock().unwrap().calls, calls);
			assert_eq!(queue.capacity_wait().await, None);
		}
	})
	.await
	.expect("placement watchdog expired without proving a cycle or a clean retry");
}

mod required;

#[derive(Clone, Copy, Debug)]
enum BusyReclaim {
	Wait,
	Requester,
	Holder,
}

/// A failed sweep must leave the original pressure episode intact. A locked
/// holder does not mean that the requester is out of reclaimable capacity.
#[rstest::rstest]
#[case::request(BusyReclaim::Wait)]
#[case::requester_transition(BusyReclaim::Requester)]
#[case::holder(BusyReclaim::Holder)]
#[tokio::test]
async fn a_busy_reclaim_keeps_the_same_wait_until_a_later_pass(
	#[case] busy: BusyReclaim,
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let queue = Queue::new(
		&db,
		StubState {
			largest_free_bytes: Some(0),

			..Default::default()
		},
	)
	.await;
	let rig = &queue.rig;
	let idle = running(&rig.store, &rig.scope, rig.thread_id, Some(queue.root_task)).await;
	let run = rig.insert_run(idle.id, "waiting", "WAITING", None).await;
	let placed = rig.place_task(idle.id).await.unwrap();
	rig.start_pod(&placed).await;
	let fence = placed.fence;
	let task = queue.reader.task_id;
	queue.request_reclaim(idle.id, "cluster").await;
	let since = Query::select()
		.column("since")
		.from("execution_task_capacity_waits")
		.and_where(Expr::col("task_id").eq(Expr::value(task)))
		.to_string(PostgresQueryBuilder);
	let episode = || async {
		native::query_scalar::<chrono::DateTime<chrono::Utc>>(&since)
			.scalar_one(queue.observer.in_scope(&rig.scope))
			.await
			.unwrap()
	};
	let expected = episode().await;
	let (table, resource, key, id) = match busy {
		BusyReclaim::Wait => (
			"execution_task_capacity_waits",
			crate::database::lock_order::LockResource::ExecutionTaskCapacityWaits,
			"task_id",
			task,
		),
		BusyReclaim::Requester => (
			"tasks",
			crate::database::lock_order::LockResource::Tasks,
			"id",
			task,
		),
		BusyReclaim::Holder => (
			"task_executions",
			crate::database::lock_order::LockResource::TaskExecutions,
			"id",
			run,
		),
	};
	let mut blocker = queue.other_session().await;
	let locked: Uuid = crate::database::lock_order::scalar_one(
		&mut *blocker,
		resource,
		vec![crate::database::lock_order::LockKey::Uuid(id)],
		crate::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column(key)
			.from(table)
			.and_where(Expr::col(key).eq(Expr::value(id)))
			.to_owned(),
	)
	.await
	.unwrap();
	assert_eq!(locked, id);
	timeout(
		WATCHDOG,
		test_root(async |outside| task_pods::wait_release::maintain(outside, &rig.store).await),
	)
	.await
	.expect("the sweep waited on the blocked request or holder")
	.unwrap();
	assert_eq!(queue.capacity_wait().await.as_deref(), Some("cluster"));
	assert_eq!(episode().await, expected);
	assert_eq!(queue.fence(idle.id).await, Some(fence));
	assert!(
		rig.runner
			.lock()
			.unwrap()
			.calls
			.iter()
			.all(|path| !path.contains("/layer/"))
	);
	assert!(
		task_pods::try_lock_space(&mut *blocker, "acme", rig.space)
			.await
			.unwrap()
	);
	blocker.rollback().await.unwrap();
	test_root(async |outside| task_pods::wait_release::maintain(outside, &rig.store).await)
		.await
		.unwrap();
	assert_eq!(queue.fence(idle.id).await, None);
	assert_eq!(queue.fence(task).await, None, "only a Tool can place");
	rig.assert_stowing(idle.id).await;
	rig.finish_stow(idle.id).await;
	assert_eq!(rig.layer(idle.id).await.state, "stowed");
}

impl Queue {
	async fn request_reclaim(&self, holder: Uuid, kind: &str) {
		if kind == "cluster" {
			assert_eq!(refresh_capacity(&self.rig.store).await, Some(0));
		}
		let before = self.rig.runner.lock().unwrap().calls.clone();
		let (parent, result) = self.use_pod_observed().await;
		assert!(
			matches!(result, Err(Error::TaskPodCapacityPending(_))),
			"expected a confirmed shortage, got {:?}",
			result.err()
		);
		assert_released(&self.observer, &[parent]).await;
		assert_eq!(self.capacity_wait().await.as_deref(), Some(kind));
		assert_eq!(self.rig.runner.lock().unwrap().calls, before);
		assert_eq!(self.fence(self.reader.task_id).await, None);
		assert!(self.fence(holder).await.is_some());
		assert!(
			self.rig
				.runner
				.lock()
				.unwrap()
				.calls
				.iter()
				.all(|path| !path.contains("/layer/"))
		);
	}
}

#[rstest::rstest]
#[case::cluster("cluster", Some(0))]
#[case::budget("budget", None)]
#[tokio::test]
async fn a_slow_reclaim_does_not_hold_tool_authority(
	#[case] kind: &str,
	#[case] free: Option<u64>,
	#[future] database: DatabaseFixture,
) {
	use std::sync::Arc;
	let db = database.await;
	let gate = Arc::new(super::super::super::machines::Gate::default());
	let queue = Queue::new(
		&db,
		StubState {
			largest_free_bytes: free,
			checkpoint_gate: Some(gate.clone()),
			..Default::default()
		},
	)
	.await;
	let rig = &queue.rig;
	let idle = running(&rig.store, &rig.scope, rig.thread_id, Some(queue.root_task)).await;
	rig.insert_run(idle.id, "waiting", "WAITING", None).await;
	if kind == "budget" {
		use crate::apps::workspaces::models::ScratchSpaceSettings;
		use reinhardt::db::orm::Model as _;
		// The Tool reads the persisted Space budget at placement. Give
		// it exactly one normal volume, occupied by the idle holder.
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let mut space = ScratchSpaceSettings::objects()
			.filter(ScratchSpaceSettings::field_space_id().eq(rig.space))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		space.settings.0["capacity_bytes"] = serde_json::json!(rig.settings.capacity_bytes);
		ScratchSpaceSettings::objects()
			.save_with_executor(&mut *tx, &space)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}
	let placed = rig.place_task(idle.id).await.unwrap();
	rig.start_pod(&placed).await;
	timeout(WATCHDOG, async {
		tokio::select! {
			()=queue.request_reclaim(idle.id,kind)=>{}
			()=gate.entered.notified()=>panic!("protected Tool attempted reclaim inline")
		}
		test_root(async |outside| task_pods::wait_release::maintain(outside, &rig.store).await)
			.await
			.unwrap();
		rig.assert_stowing(idle.id).await;
		super::super::stopped(rig, &placed).await;
		let mut maintenance = std::pin::pin!(test_root(async |outside| {
			task_pods::outbox::run_layer_now(outside, &rig.store, placed.layer_id).await
		}));
		tokio::select! {
			result=&mut maintenance=>panic!("no outbox checkpoint: {result:?}"),
			()=gate.entered.notified()=>{}
		}
		let mut dispatch = queue.access().await;
		queue.dispatch_lock(&mut dispatch).await.unwrap();
		assert!(
			task_pods::try_lock_space(&mut **dispatch.tx, "acme", rig.space)
				.await
				.unwrap()
		);
		dispatch.finish(Ok(())).await.unwrap();
		assert!(rig.layer(idle.id).await.has_volume);
		gate.release.notify_one();
		maintenance.await.unwrap();
		for _ in 0..3 {
			test_root(async |outside| {
				task_pods::outbox::run_layer_now(outside, &rig.store, placed.layer_id).await
			})
			.await
			.unwrap();
		}
		let saved = rig.layer(idle.id).await;
		assert_eq!(saved.state, "stowed");
		assert!(!saved.has_volume);
		assert!(saved.restore.is_some());
		assert_eq!(queue.fence(queue.reader.task_id).await, None);
		let runner = rig.runner.lock().unwrap();
		let calls = &runner.calls;
		assert_eq!(
			calls
				.iter()
				.filter(|path| path.ends_with("/layer/release"))
				.count(),
			1
		);
	})
	.await
	.expect("reclaim blocked dispatch or did not complete");
}

#[rstest::rstest]
#[case::before_maintenance(false)]
#[case::during_maintenance(true)]
#[tokio::test]
async fn recovered_cluster_capacity_spares_the_idle_holder(
	#[case] late_shortage: bool,
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let queue = Queue::new(
		&db,
		StubState {
			largest_free_bytes: Some(0),

			..Default::default()
		},
	)
	.await;
	let rig = &queue.rig;
	let idle = running(&rig.store, &rig.scope, rig.thread_id, Some(queue.root_task)).await;
	rig.insert_run(idle.id, "waiting", "WAITING", None).await;
	let holder = rig.place_task(idle.id).await.unwrap().fence;
	timeout(WATCHDOG, async {
		queue.request_reclaim(idle.id, "cluster").await;
		// A node became available after discovery, before any eviction.
		let mut maintenance = std::pin::pin!(test_root(async |outside| {
			task_pods::wait_release::maintain(outside, &rig.store).await
		}));
		if late_shortage {
			let (trigger, refresh) = oneshot::channel();
			rig.runner.lock().unwrap().refresh = Some(trigger);
			let reply = tokio::select! {
				early = &mut maintenance => panic!("maintenance skipped the fresh CSI read: {early:?}"),
				reply = refresh => reply.unwrap(),
			};
			rig.runner.lock().unwrap().largest_free_bytes = Some(64 << 30);
			assert_eq!(refresh_capacity(&rig.store).await, Some(64 << 30));
			reply.send(0).unwrap();
		} else {
			rig.runner.lock().unwrap().largest_free_bytes = Some(64 << 30);
		}
		maintenance.await.unwrap();
		assert_eq!(
			task_pods::cluster::observed_free_bytes(&rig.store),
			Some(64 << 30)
		);
		assert_eq!(queue.fence(idle.id).await, Some(holder));
		assert_eq!(queue.fence(queue.reader.task_id).await, None);
		assert!(
			!rig.runner
				.lock()
				.unwrap()
				.calls
				.iter()
				.any(|route| route.contains("/layer/"))
		);
		let pod = queue.use_pod(async || {}).await.unwrap().unwrap();
		assert_eq!(
			queue.fence(queue.reader.task_id).await,
			pod.runtime.execution_fence()
		);
		assert_eq!(queue.capacity_wait().await, None);
		assert_eq!(queue.fence(idle.id).await, Some(holder));
	})
	.await
	.expect("a recovered cluster should allow a new placement without reclaim");
}
