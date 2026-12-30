//! A Tool must yield the entire attempt if even one mandatory row is busy.
//! Hold the row independently of the Space and Queue to isolate that edge.
use super::super::super::super::settle_trees;
use super::super::super::pending_checkpoint;
use super::*;
use crate::database::test_root;

#[derive(Clone, Copy, Debug)]
enum Required {
	OtherPod,
	Layer,
	Checkpoint,
	CapacityWait,
	Eviction,
	ExpiredLayer,
	ChildResult,
	ChildNotice,
	SourceLayer,
}

impl Queue {
	// A detached child with an empty diff still contributes a result that the
	// first Stint consumes. Use normal completion to assign its sequence.
	async fn complete_child(&self) -> (Uuid, Uuid) {
		let rig = &self.rig;
		let child = running(
			&rig.store,
			&rig.scope,
			self.reader.thread_id,
			Some(self.reader.task_id),
		)
		.await;
		let lower = test_root(async |outside| {
			task_pods::bases::ensure(outside, &rig.store, "acme", rig.space).await
		})
		.await
		.unwrap();
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		task_pods::Locked::slot_in(&mut *tx, "acme", rig.space)
			.await
			.unwrap();
		let mut layer = task_pods::new_layer(
			Uuid::new_v4(),
			"acme",
			rig.space,
			child.id,
			task_pods::SpaceAncestor {
				id: lower.id,
				seq: None,
			},
			&lower,
			None,
			0,
		);
		layer.result_version_id = Some(lower.id);
		task_pods::lifecycle::insert_without_volume(&mut tx, layer.clone())
			.await
			.unwrap();
		tx.commit().await.unwrap();
		let key = format!("complete-{}", child.id);
		let (_, completion) = rig
			.store
			.complete_from_run(
				&rig.scope,
				child.id,
				"alice",
				&key,
				&Completion::new(child.id, &key, "done".into(), None),
				Default::default(),
				None,
				&[],
			)
			.await
			.unwrap();
		(layer.id, completion.message_id)
	}

	async fn has_child_result(&self, id: Uuid) -> bool {
		let sql = Query::select()
			.column("id")
			.from("execution_task_layers")
			.and_where(Expr::col("id").eq(Expr::value(id)))
			.and_where(Expr::col("result_version_id").is_not_null())
			.to_string(PostgresQueryBuilder);
		native::query_scalar::<Uuid>(&sql)
			.scalar_optional(self.observer.in_scope(&self.rig.scope))
			.await
			.unwrap()
			.is_some()
	}
}

#[rstest::rstest]
#[case::other_pod(Required::OtherPod)]
#[case::layer(Required::Layer)]
#[case::checkpoint(Required::Checkpoint)]
#[case::capacity_wait(Required::CapacityWait)]
#[case::eviction(Required::Eviction)]
#[case::expired_layer(Required::ExpiredLayer)]
#[case::child_result(Required::ChildResult)]
#[case::child_notice(Required::ChildNotice)]
#[case::source_layer(Required::SourceLayer)]
#[tokio::test]
async fn busy_placement_row_releases_the_whole_attempt(
	#[case] row: Required,
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let queue = Queue::new(&db, StubState::default()).await;
	let rig = &queue.rig;
	let task = queue.reader.task_id;
	let mut children = Vec::new();
	let (table, key, id) = match row {
		Required::ChildResult | Required::ChildNotice => {
			children.push(queue.complete_child().await.0);
			let (layer, message) = queue.complete_child().await;
			children.push(layer);
			if matches!(row, Required::ChildNotice) {
				("messages", "id", message)
			} else {
				("execution_task_layers", "id", layer)
			}
		}
		Required::SourceLayer => {
			// A Queue Item can start from another participant's live tree.
			let source = rig.place_task(queue.sibling).await.unwrap();
			rig.start_pod(&source).await;
			let mut tx = queue.observer.begin(&rig.scope).await.unwrap();
			task_pods::record_layer_source(&mut tx, "acme", task, queue.sibling)
				.await
				.unwrap();
			tx.commit().await.unwrap();
			("execution_task_layers", "id", source.layer_id)
		}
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
			let pending = pending_checkpoint(rig, &placed).await;
			("execution_layer_checkpoints", "id", pending.id)
		}
		Required::ExpiredLayer => {
			let other = rig.place_task(queue.sibling).await.unwrap();
			rig.start_pod(&other).await;
			let expire = Query::update()
				.table("execution_task_pods")
				.value(
					"lease_expires_at",
					Expr::value(chrono::Utc::now() - chrono::Duration::minutes(1)),
				)
				.and_where(Expr::col("id").eq(Expr::value(other.fence.pod_id)))
				.to_string(PostgresQueryBuilder);
			native::query(&expire)
				.execute(queue.observer.in_scope(&rig.scope))
				.await
				.unwrap();
			("execution_task_layers", "id", other.layer_id)
		}
		Required::CapacityWait | Required::Eviction => {
			let mut tx = queue.observer.begin(&rig.scope).await.unwrap();
			task_pods::waits::record_reported(
				&mut tx,
				"acme",
				task,
				if matches!(row, Required::Eviction) {
					task_pods::waits::WaitKind::Evicted
				} else {
					task_pods::waits::WaitKind::Budget
				},
				"prior shortage",
			)
			.await
			.unwrap();
			tx.commit().await.unwrap();
			("execution_task_capacity_waits", "task_id", task)
		}
	};
	let prior = queue.fence(task).await;
	let sibling = queue.fence(queue.sibling).await;
	let wait = queue.capacity_wait().await;
	let mut blocker = queue.other_session().await;
	let resource = match table {
		"tasks" => crate::database::lock_order::LockResource::Tasks,
		"task_executions" => crate::database::lock_order::LockResource::TaskExecutions,
		"execution_task_capacity_waits" => {
			crate::database::lock_order::LockResource::ExecutionTaskCapacityWaits
		}
		"execution_task_layers" => crate::database::lock_order::LockResource::ExecutionTaskLayers,
		"execution_layer_checkpoints" => {
			crate::database::lock_order::LockResource::ExecutionLayerCheckpoints
		}
		"messages" => crate::database::lock_order::LockResource::Messages,
		"execution_task_pods" => crate::database::lock_order::LockResource::ExecutionTaskPods,
		other => panic!("unexpected table in test fixture: {other}"),
	};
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

	timeout(WATCHDOG, async {
		let (parent, result) = queue.use_pod_observed().await;
		let Err(error) = result else {
			panic!("placement skipped a mandatory {row:?} row")
		};
		queue.assert_placement_contention(error);
		assert_released(&queue.observer, &[parent]).await;
		if matches!(row, Required::SourceLayer) {
			let runner = rig.runner.lock().unwrap();
			assert!(
				!runner.calls.iter().any(|route| route.contains("/layer/")),
				"the Tool contacted the Runner before owning its source Layer"
			);
		}
		// The first lock must be free even before the conflicting row is released.
		assert!(
			task_pods::try_lock_space(&mut *blocker, "acme", rig.space)
				.await
				.unwrap()
		);
		blocker.rollback().await.unwrap();
		assert_eq!(queue.fence(task).await, prior);
		assert_eq!(queue.capacity_wait().await, wait);
		// A refused expiry must preserve both fences.
		assert_eq!(queue.fence(queue.sibling).await, sibling);
		for &child in &children {
			assert!(queue.has_child_result(child).await);
		}
		if matches!(row, Required::CapacityWait | Required::Eviction) {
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
		let result = queue.use_pod(async || {}).await;
		let expected_wait = match row {
			Required::Checkpoint | Required::SourceLayer => Some("checkpoint"),
			Required::Eviction => Some("evicted"),
			_ => None,
		};
		if expected_wait.is_some() {
			assert!(matches!(result, Err(Error::TaskPodCapacityPending(_))));
			assert_eq!(queue.capacity_wait().await.as_deref(), expected_wait);
			assert_eq!(queue.fence(task).await, prior);
			if matches!(row, Required::SourceLayer) {
				let layer = rig.layer(queue.sibling).await;
				assert!(
					rig.runner
						.lock()
						.unwrap()
						.calls
						.iter()
						.all(|path| !path.contains("/layer/"))
				);
				test_root(async |outside| {
					task_pods::outbox::run_layer_now(outside, &rig.store, layer.id).await
				})
				.await
				.unwrap();
				// The Item starts from the copy's Checkpoint Tree.
				settle_trees(&rig.store).await;
				let context = queue.use_pod(async || {}).await.unwrap().unwrap();
				assert_eq!(context.runtime.execution_fence().unwrap().task_id, task);
				assert_eq!(queue.capacity_wait().await, None);
				let runner = rig.runner.lock().unwrap();
				assert_eq!(
					runner
						.calls
						.iter()
						.filter(|path| path.ends_with("/layer/checkpoint"))
						.count(),
					1
				);
				assert!(
					!runner
						.calls
						.iter()
						.any(|path| path.ends_with("/layer/release"))
				);
			}
		} else {
			let fence = result.unwrap().unwrap().runtime.execution_fence().unwrap();
			assert_eq!(fence.task_id, task);
			assert_eq!(queue.fence(task).await, Some(fence));
			if let Some(prior) = prior {
				assert_eq!(fence, prior);
			}
			assert_eq!(queue.capacity_wait().await, None);
			for child in children {
				assert!(!queue.has_child_result(child).await);
			}
			if matches!(row, Required::ExpiredLayer) {
				let retired = queue.fence(queue.sibling).await.unwrap();
				let before = sibling.unwrap();
				assert_eq!(retired.pod_id, before.pod_id);
				assert_eq!(
					retired.pod_generation.get(),
					before.pod_generation.get() + 1
				);
				assert_eq!(
					retired.task_generation.get(),
					before.task_generation.get() + 1
				);
			}
		}
	})
	.await
	.expect("placement waited behind a required row");
}

impl Queue {
	/// File operations use a child Access under a lease, which hands the
	/// placement back to its owner (ADR 0255 §4). Return the failure only
	/// after both owners have finished and released their connections.
	async fn file_placement_failure(&self) -> Error {
		use aidash_application::ports::capabilities::files::FileScopePort as _;

		let store = &self.rig.store;
		let run = crate::database::test_root(async |outside| {
			store.run(outside, &self.rig.scope, self.reader.id).await
		})
		.await
		.unwrap();
		let mut placed = None;
		loop {
			let mut owner = self.caller().await;
			let mut child = Access::under_lease(&owner).await.unwrap();
			let pids = [pid(&mut owner).await, pid(&mut child).await];
			require_writable(child.tx.native_mut(), self.reader.thread_id)
				.await
				.unwrap();
			let result = {
				let mut scope = crate::bootstrap::file_scope(Some(store), &mut child, Some(&run));
				scope.outside = placed.take();
				scope.pod(&self.reader).await.map_err(Error::from)
			};
			let result = child.finish(result).await;
			let Err(error) = owner.finish(result).await else {
				panic!("a blocked or revoked file call obtained a Pod");
			};
			assert_released(&self.observer, &pids).await;
			// The owner places with nothing open and makes the call again.
			let Error::OutsideTransaction(work) = error else {
				return error;
			};
			let work = work.into_work();
			let done =
				crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
					async move |outside| work.run(outside, store).await,
				))
				.await;
			match done {
				Ok(done) => placed = Some(done),
				Err(error) => return error,
			}
		}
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
		let mut blocker = queue.other_session().await;
		task_pods::Locked::slot_in(&mut *blocker, "acme", rig.space)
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
