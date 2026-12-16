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
		assert!(
			error.has_database_code("55P03") && error.is_transient_database(),
			"expected contention on {row:?}, got {error:?}"
		);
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
