//! A Tool must yield the entire attempt if even one mandatory row is busy.
//! Hold the row independently of the Space and Queue to isolate that edge.
use super::super::super::pending_checkpoint;
use super::*;
use reinhardt::query::LockType;

#[derive(Clone, Copy, Debug)]
enum Required {
	OtherPod,
	Layer,
	Checkpoint,
	CapacityWait,
}

#[rstest::rstest]
#[case::other_pod(Required::OtherPod)]
#[case::layer(Required::Layer)]
#[case::checkpoint(Required::Checkpoint)]
#[case::capacity_wait(Required::CapacityWait)]
#[tokio::test]
async fn busy_placement_row_releases_the_whole_attempt(
	#[case] row: Required,
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let queue = Queue::new(&db, StubState::default()).await;
	let rig = &queue.rig;
	let task = queue.reader.task_id;
	let (table, key, id) = match row {
		Required::OtherPod => {
			let other = rig.place_task(queue.sibling).await.unwrap();
			("execution_task_pods", "id", other.fence.pod_id)
		}
		Required::Layer => {
			let placed = rig.place_task(task).await.unwrap();
			("execution_task_layers", "id", placed.layer_id)
		}
		Required::Checkpoint => {
			let placed = rig.place_task(task).await.unwrap();
			let pending = pending_checkpoint(rig, queue.reader.id, &placed).await;
			("execution_layer_checkpoints", "id", pending.id)
		}
		Required::CapacityWait => {
			let mut tx = queue.observer.begin(&rig.scope).await.unwrap();
			task_pods::waits::record_reported(
				&mut tx,
				"acme",
				task,
				task_pods::waits::WaitKind::Budget,
				"prior shortage",
			)
			.await
			.unwrap();
			tx.commit().await.unwrap();
			("execution_task_capacity_waits", "task_id", task)
		}
	};
	let prior = queue.fence(task).await;
	let wait = queue.capacity_wait().await;
	let mut blocker = queue.observer.begin(&rig.scope).await.unwrap();
	let lock = Query::select()
		.column(key)
		.from(table)
		.and_where(Expr::col(key).eq(Expr::value(id)))
		.lock(LockType::Update)
		.to_string(PostgresQueryBuilder);
	assert_eq!(
		native::query_scalar::<Uuid>(&lock)
			.scalar_one(&mut *blocker)
			.await
			.unwrap(),
		id
	);

	timeout(WATCHDOG, async {
		let mut tool = queue.tool().await;
		let parent = pid(&mut tool).await;
		let result = pods::tool_context(&rig.store, &mut tool, &queue.reader)
			.await
			.map_err(Error::from);
		let Err(error) = tool.finish(result).await else {
			panic!("placement skipped a mandatory {row:?} row")
		};
		queue.assert_placement_contention(error);
		assert_released(&queue.observer, &[parent]).await;
		// The first lock must be free even before the conflicting row is released.
		assert!(
			task_pods::try_lock_space(&mut *blocker, "acme", rig.space)
				.await
				.unwrap()
		);
		blocker.rollback().await.unwrap();
		assert_eq!(queue.fence(task).await, prior);
		assert_eq!(queue.capacity_wait().await, wait);
		if matches!(row, Required::CapacityWait) {
			// The final clear can conflict after both new rows were written.
			let layers = Query::select()
				.column("id")
				.from("execution_task_layers")
				.and_where(Expr::col("task_id").eq(Expr::value(task)))
				.to_string(PostgresQueryBuilder);
			assert_eq!(
				native::query_scalar::<Uuid>(&layers)
					.scalar_optional(queue.observer.in_scope(&rig.scope))
					.await
					.unwrap(),
				None
			);
		}
		let mut retry = queue.tool().await;
		let result = pods::tool_context(&rig.store, &mut retry, &queue.reader)
			.await
			.map_err(Error::from);
		let result = retry.finish(result).await;
		if matches!(row, Required::Checkpoint) {
			assert!(matches!(result, Err(Error::TaskPodCapacityPending(_))));
			assert_eq!(queue.capacity_wait().await.as_deref(), Some("checkpoint"));
			assert_eq!(queue.fence(task).await, prior);
		} else {
			let fence = result.unwrap().unwrap().runtime.execution_fence().unwrap();
			assert_eq!(fence.task_id, task);
			assert_eq!(queue.fence(task).await, Some(fence));
			if let Some(prior) = prior {
				assert_eq!(fence, prior);
			}
			assert_eq!(queue.capacity_wait().await, None);
		}
	})
	.await
	.expect("placement waited behind a required row");
}

impl Queue {
	/// File operations use a child Access under a lease. Return the failure
	/// only after both owners have finished and released their connections.
	async fn file_placement_failure(&self) -> Error {
		use aidash_application::ports::capabilities::files::FileScopePort as _;

		let run = self
			.rig
			.store
			.run(&self.rig.scope, self.reader.id)
			.await
			.unwrap();
		let mut owner = self.access().await;
		let mut child = Access::under_lease(&owner).await.unwrap();
		let pids = [pid(&mut owner).await, pid(&mut child).await];
		require_writable(child.tx.native_mut(), self.reader.thread_id)
			.await
			.unwrap();
		let result = crate::bootstrap::file_scope(Some(&self.rig.store), &mut child, Some(&run))
			.pod(&self.reader)
			.await
			.map_err(Error::from);
		let result = child.finish(result).await;
		let Err(error) = owner.finish(result).await else {
			panic!("a blocked or revoked file call obtained a Pod");
		};
		assert_released(&self.observer, &pids).await;
		error
	}
}

#[rstest::rstest]
#[tokio::test]
async fn file_scope_rechecks_revocation_after_a_busy_space(#[future] database: DatabaseFixture) {
	let db = database.await;
	let queue = Queue::new(&db, StubState::default()).await;
	let rig = &queue.rig;
	timeout(WATCHDOG, async {
		// This holder does not depend on Queue dispatch locking the Subnode.
		let mut blocker = queue.observer.begin(&rig.scope).await.unwrap();
		task_pods::lock_space(&mut *blocker, "acme", rig.space)
			.await
			.unwrap();
		queue.assert_placement_contention(queue.file_placement_failure().await);
		assert_eq!(queue.fence(queue.reader.task_id).await, None);
		assert_eq!(queue.capacity_wait().await, None);

		// Commit the Read Recheck refusal before releasing the Space. A
		// newly authorized attempt must not reuse the old authority.
		let revoke = Query::insert()
			.into_table("egress_run_revocations")
			.columns(["tenant", "run_id", "revoked_at", "reason"])
			.values_panic([
				Expr::value("acme"),
				Expr::value(queue.reader.id),
				Expr::value(chrono::Utc::now()),
				Expr::value("read_refused"),
			])
			.to_string(PostgresQueryBuilder);
		native::query(&revoke).execute(&mut *blocker).await.unwrap();
		blocker.commit().await.unwrap();
		rig.runner.lock().unwrap().calls.clear();
		let refusal = aidash_application::Error::from(queue.file_placement_failure().await);
		assert!(!refusal.is_placement_contention());
		assert!(matches!(
			refusal,
			aidash_application::Error::ScratchAccessDenied("the Run was revoked")
		));
		assert!(rig.runner.lock().unwrap().calls.is_empty());
		assert_eq!(queue.fence(queue.reader.task_id).await, None);
		assert_eq!(queue.capacity_wait().await, None);
	})
	.await
	.expect("file placement waited for the competing Space or retained a parent");
}
