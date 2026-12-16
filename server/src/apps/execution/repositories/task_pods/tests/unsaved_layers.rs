//! Release by the newest checkpoint, retakes of a lost one and the Layers that
//! could not be saved (#1402).
use super::*;
use crate::apps::execution::models::task_pods::LayerCheckpoint;
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use aidash_domain::{NewTask, Thread};
use serde_json::json;

struct Fixture {
	store: Store,
	scope: TenancyScope,
	thread: Thread,
	_blobs: tempfile::TempDir,
}

impl Fixture {
	async fn new(db: &DatabaseFixture) -> Self {
		db.tenant("acme").await;
		let mut store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			DeploymentId::parse("aidash://unsaved-layer").unwrap(),
		)
		.await
		.unwrap();
		let blobs = tempfile::tempdir().unwrap();
		store.capabilities = store
			.capabilities
			.clone()
			.with_blob_store(std::sync::Arc::new(
				aidash_integrations::blob_store::LocalBlobStore::new(blobs.path()).unwrap(),
			));
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let thread = store
			.create_thread(&scope, "alice", "Unsaved Layer")
			.await
			.unwrap();
		Self {
			store,
			scope,
			thread,
			_blobs: blobs,
		}
	}

	/// An ended Task whose pruned Layer sits on a stopped Pod.
	async fn ended_layer(&self) -> (TaskLayer, TaskPod) {
		let input = NewTask {
			title: "Build".into(),
			description: "Build the app".into(),
			goal: Some("ship".into()),
			task_model: None,
			requirements: json!({}),
			dependencies: Vec::new(),
			parent_id: None,
		};
		let task = self
			.store
			.create_task(&self.scope, self.thread.id, &input, "alice", None)
			.await
			.unwrap();
		let space = self.thread.scratch_space_id;
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		crate::database::native::query(
			&Query::update()
				.table("tasks")
				.value("status", "FAILED".to_owned())
				.and_where(Expr::col("id").eq(Expr::value(task.id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		let lower = base(&self.store, &mut tx, "acme", space).await.unwrap();
		let mut layer = new_layer(
			Uuid::new_v4(),
			"acme",
			space,
			task.id,
			lower.id,
			&lower,
			None,
			0,
		);
		layer.pruned_generation = Some(layer.task_generation);
		TaskLayer::objects()
			.insert_with_executor(&mut *tx, &layer)
			.await
			.unwrap();
		let pod = TaskPod::build()
			.id(Uuid::new_v4())
			.tenant("acme".to_owned())
			.scratch_space_id(space)
			.layer_id(Some(layer.id))
			.task_id(Some(task.id))
			.generation(3)
			.state("stopped".to_string())
			.image(format!("host/image@sha256:{}", "a".repeat(64)))
			.cpu_millis(1000)
			.memory_bytes(2 << 30)
			.storage_bytes(20 << 30)
			.start_cpu_millis(Some(250))
			.floor_cpu_millis(None)
			.start_memory_bytes(Some(512 << 20))
			.floor_memory_bytes(None)
			.reservation_cpu_millis(Some(250))
			.reservation_memory_bytes(Some(512 << 20))
			.ready_since(None)
			.placement_backoff_ms(0)
			.next_placement_at(None)
			.gone_at(None)
			.lease_expires_at(None)
			.last_active_at(Utc::now())
			.finish();
		TaskPod::objects()
			.insert_with_executor(&mut *tx, &pod)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		(layer, pod)
	}

	/// A finished Stint of `task`; a checkpoint is the record of one, so its id
	/// is the Stint's.
	async fn stint(&self, task: Uuid, minutes: i64) -> Uuid {
		let pool = self.store.pool.fixture_driver();
		let node: String = sqlx::query_scalar("SELECT node FROM threads WHERE id = $1")
			.bind(self.thread.id)
			.fetch_one(pool)
			.await
			.unwrap();
		// One Run per Task and home Node; each checkpoint adds a Stint to it.
		let home = format!("aidash://unsaved/{node}");
		sqlx::query(
			"INSERT INTO task_executions (id, tenant, task_id, thread_id, node, home_node, agent_id, agent_version, phase, control, pending)
			 VALUES ($1, 'acme', $2, $3, $4, $5, 'agent', '1', 'FAILED', 'ACTIVE', $6)
			 ON CONFLICT (home_node, task_id) DO NOTHING",
		)
		.bind(Uuid::new_v4())
		.bind(task)
		.bind(self.thread.id)
		.bind(&node)
		.bind(&home)
		.bind(json!({"data": {}, "state_version": 1}))
		.execute(pool)
		.await
		.unwrap();
		let run: Uuid = sqlx::query_scalar(
			"SELECT id FROM task_executions WHERE home_node = $1 AND task_id = $2",
		)
		.bind(&home)
		.bind(task)
		.fetch_one(pool)
		.await
		.unwrap();
		let stint = Uuid::new_v4();
		let ended = Utc::now() - chrono::Duration::minutes(minutes);
		sqlx::query(
			"INSERT INTO stints (id, tenant, run_id, agent_id, agent_version, node, started_at, ended_at, end_reason)
			 VALUES ($1, 'acme', $2, 'agent', '1', $3, $4, $4, 'stopped')",
		)
		.bind(stint)
		.bind(run)
		.bind(&node)
		.bind(ended)
		.execute(pool)
		.await
		.unwrap();
		stint
	}

	async fn checkpoint(
		&self,
		layer: &TaskLayer,
		pod: &TaskPod,
		state: &str,
		minutes: i64,
	) -> Uuid {
		let id = self.stint(layer.task_id, minutes).await;
		let ended = Utc::now() - chrono::Duration::minutes(minutes);
		// Saved and uploaded archives carry their digest, and no other state does.
		let digest =
			matches!(state, "saved" | "uploaded").then(|| Digest::from_bytes([7; 32]).to_string());
		let event = LayerCheckpoint::build()
			.id(id)
			.tenant("acme".to_owned())
			.scratch_space_id(layer.scratch_space_id)
			.layer(layer.id)
			.pod_id(pod.id)
			.pod_generation(pod.generation)
			.task_generation(layer.task_generation)
			.ended_at(ended)
			.retry_at(ended)
			.state(state.to_owned())
			.digest(digest)
			.finish();
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		LayerCheckpoint::objects()
			.insert_with_executor(&mut *tx, &event)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		event.id
	}

	async fn layer(&self, id: Uuid) -> TaskLayer {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		TaskLayer::objects()
			.filter(TaskLayer::field_id().eq(id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap()
	}

	async fn states(&self, layer: Uuid) -> Vec<String> {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		let mut events = LayerCheckpoint::objects()
			.filter(LayerCheckpoint::field_layer_id().eq(layer))
			.all_with_executor(&mut *tx)
			.await
			.unwrap();
		events.sort_by_key(|e| (e.ended_at, e.id));
		events.into_iter().map(|e| e.state).collect()
	}

	/// Make the next retake due now.
	async fn due(&self, id: Uuid) {
		let mut layer = self.layer(id).await;
		layer.retake_at = Some(Utc::now() - chrono::Duration::seconds(1));
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		TaskLayer::objects()
			.save_with_executor(&mut *tx, &layer)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}

	async fn fail(&self, layer_id: Uuid, checkpoint: Uuid, error: &Error) -> bool {
		let scope = TenancyScope::Deployment(DeploymentScopeReason::CapabilityMaintenance);
		let mut tx = self.store.control_pool.begin(&scope).await.unwrap();
		let layer = TaskLayer::objects()
			.filter(TaskLayer::field_id().eq(layer_id))
			.select_for_update()
			.nowait()
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		let event = LayerCheckpoint::objects()
			.filter(LayerCheckpoint::field_id().eq(checkpoint))
			.filter(LayerCheckpoint::field_layer_id().eq(layer_id))
			.select_for_update()
			.nowait()
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		let handled = unsaved::record_failure(&mut tx, layer, event, error)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		handled
	}

	/// Whether `release` would pick the Layer: the newest checkpoint is saved.
	async fn newest_saved(&self, id: Uuid) -> bool {
		let saved = unsaved::newest()
			.and_where(Expr::col(("newest", "state")).eq("saved"))
			.to_owned();
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		crate::database::native::query(
			&Query::select()
				.column("id")
				.from("execution_task_layers")
				.and_where(Expr::col("id").eq(Expr::value(id)))
				.and_where(Expr::exists(saved))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_optional(&mut *tx)
		.await
		.unwrap()
		.is_some()
	}
}

#[rstest::rstest]
#[tokio::test]
async fn released_layers_do_not_take_checkpoint_delivery_turns(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let f = Fixture::new(&db).await;
	for state in ["pending", "uploaded"] {
		let (mut layer, pod) = f.ended_layer().await;
		f.checkpoint(&layer, &pod, state, 30).await;
		let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
		TaskPod::objects()
			.delete_with_executor(&mut *tx, pod.id)
			.await
			.unwrap();
		layer.released_at = Some(Utc::now());
		TaskLayer::objects()
			.save_with_executor(&mut *tx, &layer)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}
	checkpoints::deliver(&f.store).await.unwrap();

	let (live, pod) = f.ended_layer().await;
	let first = f.checkpoint(&live, &pod, "pending", 10).await;
	f.checkpoint(&live, &pod, "uploaded", 5).await;
	let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
	let next = crate::database::native::query_scalar::<Uuid>(
		&checkpoints::next_event().to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await
	.unwrap();
	assert_eq!(next, Some(first));
}

#[rstest::rstest]
#[tokio::test]
async fn the_newest_checkpoint_decides_whether_a_layer_is_released(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let f = Fixture::new(&db).await;
	let (saved_last, pod) = f.ended_layer().await;
	f.checkpoint(&saved_last, &pod, "lost", 30).await;
	f.checkpoint(&saved_last, &pod, "network", 20).await;
	f.checkpoint(&saved_last, &pod, "saved", 10).await;
	let (lost_last, pod) = f.ended_layer().await;
	f.checkpoint(&lost_last, &pod, "saved", 30).await;
	f.checkpoint(&lost_last, &pod, "lost", 10).await;
	let (network_last, pod) = f.ended_layer().await;
	f.checkpoint(&network_last, &pod, "saved", 30).await;
	f.checkpoint(&network_last, &pod, "network", 10).await;
	let (pending_last, pod) = f.ended_layer().await;
	f.checkpoint(&pending_last, &pod, "saved", 30).await;
	f.checkpoint(&pending_last, &pod, "pending", 10).await;
	let (none, _) = f.ended_layer().await;

	assert!(
		f.newest_saved(saved_last.id).await,
		"older lost and network rows do not block"
	);
	assert!(!f.newest_saved(lost_last.id).await);
	assert!(
		!f.newest_saved(network_last.id).await,
		"a network disk keeps its volume"
	);
	assert!(!f.newest_saved(pending_last.id).await);
	assert!(!f.newest_saved(none.id).await);
}

#[rstest::rstest]
#[tokio::test]
async fn a_lost_checkpoint_is_taken_again_and_five_failures_leave_the_layer_unsaved(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let f = Fixture::new(&db).await;
	let (layer, pod) = f.ended_layer().await;
	let lost = f.checkpoint(&layer, &pod, "lost", 10).await;

	// The first pass only notes the Layer and waits a minute.
	unsaved::retake(&f.store).await.unwrap();
	let noted = f.layer(layer.id).await;
	assert_eq!(noted.retake_attempts, Some(0));
	let wait = noted.retake_at.unwrap() - Utc::now();
	assert!(wait > chrono::Duration::seconds(50) && wait <= chrono::Duration::minutes(1));
	assert_eq!(f.states(layer.id).await, ["lost"]);
	unsaved::retake(&f.store).await.unwrap();
	assert_eq!(f.states(layer.id).await, ["lost"], "not due yet");

	for failure in 1..=unsaved::ATTEMPTS {
		f.due(layer.id).await;
		unsaved::retake(&f.store).await.unwrap();
		assert_eq!(
			f.states(layer.id).await,
			["pending"],
			"attempt {failure} begins"
		);
		let started = f.layer(layer.id).await;
		assert!(started.retake_at.is_none());

		// Not reaching the Runner is not the Layer's failure.
		let unreachable = Error::Runner(Box::new(
			aidash_application::ports::capabilities::execution_pod::RunnerRefusal {
				code: aidash_application::ports::capabilities::execution_pod::ExecutionPodErrorCode::RunnerUnavailable,
				message: "retake".into(),
				call: None,
			},
		));
		assert!(f.fail(layer.id, lost, &unreachable).await);
		assert_eq!(f.states(layer.id).await, ["pending"]);
		assert_eq!(f.layer(layer.id).await.retake_attempts, Some(failure - 1));

		let broken = Error::Runner(Box::new(
			aidash_application::ports::capabilities::execution_pod::RunnerRefusal {
				code: aidash_application::ports::capabilities::execution_pod::ExecutionPodErrorCode::LayerGone,
				message: "retake".into(),
				call: None,
			},
		));
		assert!(f.fail(layer.id, lost, &broken).await);
		assert_eq!(f.states(layer.id).await, ["lost"]);
		let failed = f.layer(layer.id).await;
		assert_eq!(failed.retake_attempts, Some(failure));
		// After the first failures the wait doubles: 2, 4, 8 and 16 minutes; the
		// fifth failure stops the attempts.
		if failure < unsaved::ATTEMPTS {
			let wait = failed.retake_at.unwrap() - Utc::now();
			let expected = unsaved::backoff(failure);
			assert_eq!(expected, chrono::Duration::minutes(1 << failure));
			assert!(wait > expected - chrono::Duration::seconds(30) && wait <= expected);
		}
	}
	let last = f.layer(layer.id).await;
	assert!(last.unsaved_at.is_some() && last.retake_at.is_none());
	assert!(last.released_at.is_none() && last.discarded_at.is_none());

	// It stays as it is: no more attempts, and no release.
	f.due(layer.id).await;
	unsaved::retake(&f.store).await.unwrap();
	assert_eq!(f.states(layer.id).await, ["lost"]);
	assert!(!f.newest_saved(layer.id).await);
}

#[rstest::rstest]
#[tokio::test]
async fn a_layer_without_any_checkpoint_gets_one_and_saved_ones_are_left_alone(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let f = Fixture::new(&db).await;
	let (mut bare, _) = f.ended_layer().await;
	let (untouched, _) = f.ended_layer().await;
	// A Stint ran on `bare`, so its checkpoint is that Stint's record.
	let stint = f.stint(bare.task_id, 5).await;
	bare.last_stint_id = Some(stint);
	let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
	TaskLayer::objects()
		.save_with_executor(&mut *tx, &bare)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let (saved, pod) = f.ended_layer().await;
	f.checkpoint(&saved, &pod, "saved", 5).await;
	let (network, pod) = f.ended_layer().await;
	f.checkpoint(&network, &pod, "network", 5).await;

	for _ in 0..2 {
		unsaved::retake(&f.store).await.unwrap();
		f.due(bare.id).await;
	}
	assert_eq!(f.states(bare.id).await, ["pending"]);
	// No Stint ran on this one: nothing private was written and `release` takes it.
	assert!(f.states(untouched.id).await.is_empty());
	assert_eq!(f.states(saved.id).await, ["saved"]);
	assert_eq!(f.states(network.id).await, ["network"]);
	assert!(f.layer(saved.id).await.retake_attempts.is_none());
}

mod missing_volumes;

#[rstest::rstest]
#[tokio::test]
async fn sweep_retake_keeps_a_locked_newest_checkpoint_and_visits_the_next_layer(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let f = Fixture::new(&db).await;
	let (first, pod) = f.ended_layer().await;
	f.checkpoint(&first, &pod, "lost", 10).await;
	let newest = f.checkpoint(&first, &pod, "lost", 5).await;
	f.due(first.id).await;
	let (other, pod) = f.ended_layer().await;
	f.checkpoint(&other, &pod, "lost", 3).await;
	f.due(other.id).await;
	let mut holder = f.store.control_pool.begin(&f.scope).await.unwrap();
	let locked = LayerCheckpoint::objects()
		.filter(LayerCheckpoint::field_id().eq(newest))
		.select_for_update()
		.all_with_executor(&mut *holder)
		.await
		.unwrap();
	assert_eq!(locked.len(), 1);
	tokio::time::timeout(std::time::Duration::from_secs(3), unsaved::retake(&f.store))
		.await
		.expect("a busy checkpoint must not stop independent retakes")
		.unwrap();
	assert_eq!(f.states(first.id).await, ["lost", "lost"]);
	assert_eq!(f.states(other.id).await, ["pending"]);
	assert!(f.layer(first.id).await.retake_at.is_some());
	holder.rollback().await.unwrap();
	unsaved::retake(&f.store).await.unwrap();
	assert_eq!(f.states(first.id).await, ["lost", "pending"]);
	assert!(f.layer(first.id).await.retake_at.is_none());
}

#[rstest::rstest]
#[tokio::test]
async fn sweep_checkpoint_never_overtakes_a_locked_head_on_the_same_layer(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let f = Fixture::new(&db).await;
	let (first, pod) = f.ended_layer().await;
	let head = f.checkpoint(&first, &pod, "pending", 20).await;
	f.checkpoint(&first, &pod, "uploaded", 15).await;
	let (other, pod) = f.ended_layer().await;
	let next = f.checkpoint(&other, &pod, "pending", 5).await;
	let mut holder = f.store.control_pool.begin(&f.scope).await.unwrap();
	let locked = LayerCheckpoint::objects()
		.filter(LayerCheckpoint::field_id().eq(head))
		.select_for_update()
		.all_with_executor(&mut *holder)
		.await
		.unwrap();
	assert_eq!(locked.len(), 1);
	let selection = checkpoints::next_event().to_string(PostgresQueryBuilder);
	let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
	let picked: Uuid = crate::database::native::query_scalar(&selection)
		.scalar_one(&mut *tx)
		.await
		.unwrap();
	assert_eq!(picked, next);
	tx.rollback().await.unwrap();
	let error = tokio::time::timeout(
		std::time::Duration::from_secs(3),
		checkpoints::deliver_layer(&f.store, first.id),
	)
	.await
	.expect("a targeted delivery must not block")
	.unwrap_err();
	assert!(error.has_database_code("55P03"), "{error}");
	assert_eq!(f.states(first.id).await, ["pending", "uploaded"]);
	holder.rollback().await.unwrap();
	let mut tx = f.store.control_pool.begin(&f.scope).await.unwrap();
	let picked: Uuid = crate::database::native::query_scalar(&selection)
		.scalar_one(&mut *tx)
		.await
		.unwrap();
	assert_eq!(picked, head);
}
