//! #1746: the third edge (the Tool awaiting placement) is not visible to
//! PostgreSQL. Keep that future alive until both database waits are visible.
use super::*;
use aidash_domain::scratch::execution_pod::ExecutionFence;
use tokio::sync::oneshot;

type CapacityRefresh = oneshot::Receiver<oneshot::Sender<u64>>;

#[derive(Debug, Clone, Copy)]
enum Placement {
	Fresh,
	Existing,
	AfterReclaim,
}

impl Queue {
	async fn space_wait(&self, writer: i32) -> i32 {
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
		wait_for_pid(&self.observer, sql).await
	}

	async fn fence(&self, task: Uuid) -> Option<ExecutionFence> {
		let mut tx = self.observer.begin(&self.rig.scope).await.unwrap();
		let placement = task_pods::existing(&mut *tx, self.rig.space, task).await;
		tx.rollback().await.unwrap();
		match placement {
			Ok(placed) => Some(placed.fence),
			Err(Error::NotFound(_)) => None,
			Err(error) => panic!("could not inspect placement: {error:?}"),
		}
	}

	async fn contend(&self, refresh: Option<(Uuid, CapacityRefresh)>) {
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
		let mut tool = self.tool().await;
		let parent = pid(&mut tool).await;
		let mut placement = Box::pin(pods::tool_context(store, &mut tool, &self.reader));

		let reply = if let Some((holder, refresh)) = refresh {
			let reply = tokio::select! {
				early = &mut placement => panic!("placement ended before capacity refresh: {:?}", early.err()),
				reply = refresh => reply.expect("Runner did not refresh after reclaim"),
			};
			// This must be an independently committed reclaim, not just a
			// request sent to the Runner or a speculative release.
			assert_eq!(self.fence(holder).await, None);
			assert_eq!(
				self.rig.runner.lock().unwrap().deleted_spaces,
				[self.rig.space.to_string()]
			);
			Some(reply)
		} else {
			None
		};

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
			eprintln!("dispatch={writer} holds_event={event} control_statement_timeout={limit}");
			let start = std::time::Instant::now();
			if let Some(reply) = reply {
				reply.send(64 << 30).unwrap();
			}
			let outcome = tokio::select! {
				result = &mut placement => Some(result.map_err(Error::from)),
				child = self.space_wait(writer) => {
					assert_ne!(child, parent);
					assert_ne!(child, writer);
					eprintln!("placement cycle: run={} space={} work={parent} awaits control={child}, blocked by dispatch={writer}, blocked by work={parent}", self.reader.id, self.rig.space);
					pids.push(child);
					None
				}
			};

			// Unwind from the application edge. No deadlock detector can
			// break this cycle, and the observer never cancels a backend.
			drop(placement);
			result = match outcome {
				Some(result) => Some(tool.finish(result).await),
				None => {
					tool.rollback_attempt().await.unwrap();
					None
				}
			};
			lock.await.expect("the Tool's parent still blocks dispatch");
			eprintln!(
				"dispatch={writer} acquired Subnode after parent release, elapsed={:?}",
				start.elapsed()
			);
		}
		dispatch.finish(Ok(())).await.unwrap();
		assert_released(&self.observer, &pids).await;
		assert_eq!(self.sibling_status().await, TaskStatus::Completed);
		let result =
			result.expect("#1746: Tool awaited a second transaction behind its own Subnode guard");
		let Err(error) = result else {
			panic!("placement must yield the busy Space")
		};
		self.assert_placement_contention(error);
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
	let (trigger, refresh) = oneshot::channel();
	let reclaim = matches!(path, Placement::AfterReclaim);
	let queue = Queue::new(
		&db,
		StubState {
			largest_free_bytes: reclaim.then_some(0),
			quiescent: true,
			after_delete: reclaim.then_some(trigger),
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
	let barrier = if reclaim {
		let idle = running(&rig.store, &rig.scope, rig.thread_id, None).await;
		rig.insert_run(idle.id, "waiting", "WAITING", None).await;
		rig.place_task(idle.id).await.unwrap();
		Some((idle.id, refresh))
	} else {
		None
	};
	assert_eq!(queue.fence(task).await, existing);
	timeout(WATCHDOG, async {
		queue.contend(barrier).await;
		assert_eq!(queue.capacity_wait().await, None);
		assert_eq!(queue.fence(task).await, existing);
		// Retry only after releasing the parent. Both a retry and a later
		// call must reach the same committed Pod generation.
		let mut expected = existing;
		for _ in 0..2 {
			let mut tool = queue.tool().await;
			let pod = pods::tool_context(&rig.store, &mut tool, &queue.reader)
				.await
				.unwrap()
				.unwrap();
			tool.finish(Ok(())).await.unwrap();
			let fence = pod.runtime.execution_fence().unwrap();
			assert_eq!(fence.task_id, task);
			assert_eq!(*expected.get_or_insert(fence), fence);
			assert_eq!(queue.fence(task).await, Some(fence));
		}
	})
	.await
	.expect("placement watchdog expired without proving a cycle or a clean retry");
}

mod required;

impl Queue {
	async fn request_reclaim(&self, holder: Uuid) {
		let mut tool = self.tool().await;
		let parent = pid(&mut tool).await;
		let result = pods::tool_context(&self.rig.store, &mut tool, &self.reader)
			.await
			.map_err(Error::from);
		let result = tool.finish(result).await;
		assert!(
			matches!(result, Err(Error::TaskPodCapacityPending(_))),
			"expected a confirmed shortage, got {:?}",
			result.err()
		);
		assert_released(&self.observer, &[parent]).await;
		assert_eq!(self.capacity_wait().await.as_deref(), Some("cluster"));
		assert_eq!(self.fence(self.reader.task_id).await, None);
		assert!(self.fence(holder).await.is_some());
		assert!(self.rig.runner.lock().unwrap().deleted_spaces.is_empty());
	}
}

#[rstest::rstest]
#[tokio::test]
async fn a_slow_reclaim_does_not_hold_tool_authority(#[future] database: DatabaseFixture) {
	use std::sync::Arc;
	use tokio::sync::Notify;
	let db = database.await;
	let entered = Arc::new(Notify::new());
	let resume = Arc::new(Notify::new());
	let queue = Queue::new(
		&db,
		StubState {
			largest_free_bytes: Some(0),
			quiescent: true,
			pause_manifest: true,
			manifest_entered: Some(entered.clone()),
			manifest_release: Some(resume.clone()),
			..Default::default()
		},
	)
	.await;
	let rig = &queue.rig;
	let idle = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	rig.insert_run(idle.id, "waiting", "WAITING", None).await;
	rig.place_task(idle.id).await.unwrap();

	timeout(WATCHDOG, async {
		tokio::select! {
			() = queue.request_reclaim(idle.id) => {}
			() = entered.notified() => panic!("the protected Tool attempted the reclaim inline"),
		}
		let mut maintenance = std::pin::pin!(task_pods::wait_release::maintain(&rig.store));
		tokio::select! {
			result = &mut maintenance => panic!("no independent reclaim: {result:?}"),
			() = entered.notified() => {}
		}
		let mut dispatch = queue.access().await;
		queue.dispatch_lock(&mut dispatch).await.unwrap();
		dispatch.finish(Ok(())).await.unwrap();
		// The background owner releases capacity. Only a new Tool can place.
		rig.runner.lock().unwrap().largest_free_bytes = Some(64 << 30);
		resume.notify_one();
		maintenance.await.unwrap();
		assert_eq!(queue.fence(idle.id).await, None);
		assert_eq!(queue.fence(queue.reader.task_id).await, None);
		assert_eq!(
			rig.runner.lock().unwrap().deleted_spaces,
			[rig.space.to_string()]
		);
	})
	.await
	.expect("reclaim blocked dispatch or did not complete");
}
