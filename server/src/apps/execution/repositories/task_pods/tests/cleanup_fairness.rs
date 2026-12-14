//! Fairness regression tests for ended Task Layer cleanup, release, and retake (#1708).
use super::{final_completion::running, *};
use crate::apps::execution::models::task_pods::LayerCheckpoint;
use aidash_application::tenancy::TenancyScope;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

#[derive(Default)]
struct StubState {
	failing_prune: BTreeSet<Uuid>,
	failing_delete: BTreeSet<Uuid>,
	calls: Vec<(String, Uuid)>,
}

async fn stub_runner(state: Arc<Mutex<StubState>>) -> String {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	tokio::spawn(async move {
		loop {
			let Ok((mut stream, _)) = listener.accept().await else {
				break;
			};
			let state = state.clone();
			tokio::spawn(async move {
				let mut raw = Vec::new();
				let (head, length) = loop {
					let mut chunk = [0; 4096];
					let read = stream.read(&mut chunk).await.unwrap();
					if read == 0 {
						return;
					}
					raw.extend_from_slice(&chunk[..read]);
					if let Some(end) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
						let head = String::from_utf8_lossy(&raw[..end]).to_string();
						let length = head
							.lines()
							.find_map(|l| {
								l.to_ascii_lowercase()
									.strip_prefix("content-length:")
									.map(|v| v.trim().parse::<usize>().unwrap())
							})
							.unwrap_or(0);
						break (head, (end + 4, length));
					}
				};
				while raw.len() < length.0 + length.1 {
					let mut chunk = [0; 4096];
					let read = stream.read(&mut chunk).await.unwrap();
					if read == 0 {
						break;
					}
					raw.extend_from_slice(&chunk[..read]);
				}
				let body: Value =
					serde_json::from_slice(&raw[length.0..length.0 + length.1]).unwrap();
				let route = head.split_whitespace().nth(1).unwrap().to_owned();
				let route = route.splitn(5, '/').nth(4).unwrap_or_default().to_owned();
				let pod_id: Uuid = body["placement"]["pod_id"]
					.as_str()
					.unwrap()
					.parse()
					.unwrap();
				let (status, reply) = {
					let mut guard = state.lock().unwrap();
					guard.calls.push((route.clone(), pod_id));
					match route.as_str() {
						"layer/checkpoint" => (
							200,
							json!({
								"claim": "original",
								"data": null,
								"marker": null,
								"verified": false,
								"versions": null
							}),
						),
						"layer/prune-chunk" => (200, json!({})),
						"layer/prune" => {
							if guard.failing_prune.contains(&pod_id) {
								(
									503,
									json!({"code": "runner_unavailable", "message": "prune failed"}),
								)
							} else {
								(200, json!({"pruned": true}))
							}
						}
						"pods/delete" => {
							if guard.failing_delete.contains(&pod_id) {
								(
									503,
									json!({"code": "runner_unavailable", "message": "delete failed"}),
								)
							} else {
								(200, json!({"deleted": true}))
							}
						}
						other => panic!("unexpected Runner route {other}"),
					}
				};
				let reply = reply.to_string();
				let message = format!(
					"HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
					reply.len()
				);
				stream.write_all(message.as_bytes()).await.unwrap();
				stream.shutdown().await.ok();
			});
		}
	});
	url
}

struct Rig {
	store: Store,
	scope: TenancyScope,
	thread_id: Uuid,
	space: Uuid,
	runner_state: Arc<Mutex<StubState>>,
	_blobs: tempfile::TempDir,
	_runner: aidash_integrations::runner::fixture::Fixture,
}

impl Rig {
	async fn new(db: &DatabaseFixture) -> Self {
		db.tenant("acme").await;
		let mut store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			DeploymentId::parse("aidash://cleanup-fairness").unwrap(),
		)
		.await
		.unwrap();
		let runner_state = Arc::new(Mutex::new(StubState::default()));
		let endpoint = stub_runner(runner_state.clone()).await;
		let blobs = tempfile::tempdir().unwrap();
		let runner = aidash_integrations::runner::fixture::Fixture::new(&endpoint).await;
		let mut profile = (*store.capabilities.0).clone();
		profile.runner = Some(
			serde_json::from_value(json!({
				"endpoint": runner.endpoint,
				"image": format!("sandbox@sha256:{}", "a".repeat(64)),
				"runtime_class": "fixture",
				"namespace": "fixture"
			}))
			.unwrap(),
		);
		profile.storage = blobs.path().join("storage");
		store.capabilities = crate::capabilities::Runtime::new(profile)
			.unwrap()
			.with_blob_store(Arc::new(
				aidash_integrations::blob_store::LocalBlobStore::new(blobs.path()).unwrap(),
			))
			.with_runner_tls(runner.tls());
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let thread = store
			.create_thread(&scope, "alice", "Cleanup Fairness")
			.await
			.unwrap();
		Self {
			store,
			scope,
			thread_id: thread.id,
			space: thread.scratch_space_id,
			runner_state,
			_blobs: blobs,
			_runner: runner,
		}
	}

	async fn ended_layer(
		&self,
		last_active_at: DateTime<Utc>,
		pruned: bool,
		prune_retry_at: Option<DateTime<Utc>>,
	) -> (TaskLayer, TaskPod) {
		let task = running(&self.store, &self.scope, self.thread_id, None).await;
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
		let lower = base(&self.store, &mut tx, "acme", self.space)
			.await
			.unwrap();
		let mut layer = new_layer(
			Uuid::new_v4(),
			"acme",
			self.space,
			task.id,
			lower.id,
			&lower,
			None,
			0,
		);
		layer.last_active_at = last_active_at;
		layer.prune_retry_at = prune_retry_at;
		if pruned {
			layer.pruned_generation = Some(layer.task_generation);
		}
		TaskLayer::objects()
			.insert_with_executor(&mut *tx, &layer)
			.await
			.unwrap();
		let pod = TaskPod::build()
			.id(Uuid::new_v4())
			.tenant("acme".to_owned())
			.scratch_space_id(self.space)
			.layer_id(Some(layer.id))
			.task_id(Some(task.id))
			.generation(1)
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
			.last_active_at(last_active_at)
			.finish();
		TaskPod::objects()
			.insert_with_executor(&mut *tx, &pod)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		(layer, pod)
	}

	async fn add_lost_checkpoint(&self, layer: &TaskLayer, pod: &TaskPod) -> Uuid {
		let pool = self.store.pool.fixture_driver();
		let node: String = sqlx::query_scalar("SELECT node FROM threads WHERE id = $1")
			.bind(self.thread_id)
			.fetch_one(pool)
			.await
			.unwrap();
		let home = format!("aidash://fairness/{node}");
		sqlx::query(
			"INSERT INTO task_executions (id, tenant, task_id, thread_id, node, home_node, agent_id, agent_version, phase, control, pending)
			 VALUES ($1, 'acme', $2, $3, $4, $5, 'agent', '1', 'FAILED', 'ACTIVE', $6)
			 ON CONFLICT (home_node, task_id) DO NOTHING",
		)
		.bind(Uuid::new_v4())
		.bind(layer.task_id)
		.bind(self.thread_id)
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
		.bind(layer.task_id)
		.fetch_one(pool)
		.await
		.unwrap();
		let stint = Uuid::new_v4();
		let ended = Utc::now() - chrono::Duration::minutes(5);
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
		let event = LayerCheckpoint::build()
			.id(stint)
			.tenant("acme".to_owned())
			.scratch_space_id(layer.scratch_space_id)
			.layer_id(layer.id)
			.pod_id(pod.id)
			.pod_generation(1)
			.task_generation(layer.task_generation)
			.ended_at(ended)
			.retry_at(ended)
			.state("lost".to_owned())
			.digest(None)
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

	async fn checkpoint_state(&self, id: Uuid) -> String {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		LayerCheckpoint::objects()
			.filter(LayerCheckpoint::field_id().eq(id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap()
			.state
	}
}

#[rstest::rstest]
#[tokio::test]
async fn cleanup_deliver_prioritizes_untouched_layers_and_rotates_due_failing_layers(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let now = Utc::now();

	// 4 older failing Task Layers whose 15s prune_retry_at has expired, in
	// non-trivial order relative to last_active_at vs prune_retry_at.
	let mut old_pods = Vec::new();
	for (idx, (active_mins, retry_secs)) in [(60, 4), (59, 10), (58, 8), (57, 6)].iter().enumerate()
	{
		let (_layer, pod) = rig
			.ended_layer(
				now - chrono::Duration::minutes(*active_mins),
				false,
				Some(now - chrono::Duration::seconds(*retry_secs)),
			)
			.await;
		rig.runner_state
			.lock()
			.unwrap()
			.failing_prune
			.insert(pod.id);
		old_pods.push((idx, *retry_secs, pod.id));
	}

	// A newer healthy ended Task Layer that has never been retried.
	let (healthy, healthy_pod) = rig
		.ended_layer(now - chrono::Duration::minutes(5), false, None)
		.await;

	// First sweep picks the NULL prune_retry_at healthy layer despite older due failing layers.
	cleanup::deliver(&rig.store).await.unwrap();
	let updated = rig.layer(healthy.id).await;
	assert_eq!(updated.pruned_generation, Some(updated.task_generation));
	assert!(updated.prune_retry_at.is_none());

	// And release deletes its volume immediately.
	cleanup::release(&rig.store).await.unwrap();
	assert!(rig.layer(healthy.id).await.released_at.is_some());
	assert!(
		rig.runner_state
			.lock()
			.unwrap()
			.calls
			.contains(&("pods/delete".to_owned(), healthy_pod.id))
	);

	// Subsequent sweeps rotate through the 4 due failing layers in prune_retry_at ASC order:
	// earliest due retry (-10s, -8s, -6s, -4s) rather than repeating the oldest last_active_at.
	rig.runner_state.lock().unwrap().calls.clear();
	for _ in 0..4 {
		assert!(cleanup::deliver(&rig.store).await.is_err());
	}
	let prune_order: Vec<Uuid> = rig
		.runner_state
		.lock()
		.unwrap()
		.calls
		.iter()
		.filter(|(route, _)| route == "layer/prune")
		.map(|(_, pod_id)| *pod_id)
		.collect();
	old_pods.sort_by_key(|(_, retry_secs, _)| std::cmp::Reverse(*retry_secs));
	let expected: Vec<Uuid> = old_pods.into_iter().map(|(_, _, id)| id).collect();
	assert_eq!(prune_order, expected);
}

#[rstest::rstest]
#[tokio::test]
async fn cleanup_release_backs_off_failures_and_does_not_starve_healthy_layers(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let now = Utc::now();

	// Older pruned layers whose volume deletion fails, already due from a prior failure.
	let (old_1, old_pod_1) = rig
		.ended_layer(
			now - chrono::Duration::minutes(60),
			true,
			Some(now - chrono::Duration::seconds(10)),
		)
		.await;
	let (old_2, old_pod_2) = rig
		.ended_layer(
			now - chrono::Duration::minutes(50),
			true,
			Some(now - chrono::Duration::seconds(5)),
		)
		.await;
	{
		let mut guard = rig.runner_state.lock().unwrap();
		guard.failing_delete.insert(old_pod_1.id);
		guard.failing_delete.insert(old_pod_2.id);
	}

	// Newer healthy pruned layer with prune_retry_at IS NULL.
	let (healthy_1, _) = rig
		.ended_layer(now - chrono::Duration::minutes(5), true, None)
		.await;

	cleanup::release(&rig.store).await.unwrap();
	assert!(rig.layer(healthy_1.id).await.released_at.is_some());
	assert!(rig.layer(old_1.id).await.released_at.is_none());
	assert!(rig.layer(old_2.id).await.released_at.is_none());

	// Even when an older failing layer starts with prune_retry_at IS NULL,
	// failing release backs it off by ~15s so the next tick releases a newer healthy layer.
	let (failing_fresh, failing_fresh_pod) = rig
		.ended_layer(now - chrono::Duration::minutes(40), true, None)
		.await;
	rig.runner_state
		.lock()
		.unwrap()
		.failing_delete
		.insert(failing_fresh_pod.id);
	let (healthy_2, _) = rig
		.ended_layer(now - chrono::Duration::minutes(2), true, None)
		.await;

	assert!(cleanup::release(&rig.store).await.is_err());
	let backed_off = rig.layer(failing_fresh.id).await;
	assert!(backed_off.released_at.is_none());
	assert!(
		backed_off
			.prune_retry_at
			.is_some_and(|at| at > Utc::now() + chrono::Duration::seconds(5))
	);

	cleanup::release(&rig.store).await.unwrap();
	assert!(rig.layer(healthy_2.id).await.released_at.is_some());
}

#[rstest::rstest]
#[tokio::test]
async fn unsaved_retake_prioritizes_untouched_lost_layers_and_rotates_due_layers(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let now = Utc::now();

	// Two older layers whose retakes are already due: old_2 is due earlier (-20s)
	// than old_1 (-5s), even though old_1 has older last_active_at.
	let (mut old_1, pod_1) = rig
		.ended_layer(now - chrono::Duration::minutes(60), true, None)
		.await;
	let cp_1 = rig.add_lost_checkpoint(&old_1, &pod_1).await;
	old_1.retake_attempts = Some(1);
	old_1.retake_at = Some(now - chrono::Duration::seconds(5));

	let (mut old_2, pod_2) = rig
		.ended_layer(now - chrono::Duration::minutes(50), true, None)
		.await;
	let cp_2 = rig.add_lost_checkpoint(&old_2, &pod_2).await;
	old_2.retake_attempts = Some(1);
	old_2.retake_at = Some(now - chrono::Duration::seconds(20));

	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	TaskLayer::objects()
		.save_with_executor(&mut *tx, &old_1)
		.await
		.unwrap();
	TaskLayer::objects()
		.save_with_executor(&mut *tx, &old_2)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	// A newer layer with a lost checkpoint and retake_at IS NULL.
	let (fresh, fresh_pod) = rig
		.ended_layer(now - chrono::Duration::minutes(10), true, None)
		.await;
	let cp_fresh = rig.add_lost_checkpoint(&fresh, &fresh_pod).await;

	// First retake picks fresh (NULL retake_at), setting retake_attempts = 0 and future retake_at.
	unsaved::retake(&rig.store).await.unwrap();
	let fresh_after = rig.layer(fresh.id).await;
	assert_eq!(fresh_after.retake_attempts, Some(0));
	assert!(fresh_after.retake_at.is_some_and(|at| at > Utc::now()));
	assert_eq!(rig.checkpoint_state(cp_fresh).await, "lost");
	assert_eq!(rig.checkpoint_state(cp_1).await, "lost");
	assert_eq!(rig.checkpoint_state(cp_2).await, "lost");

	// Second retake picks old_2 (earlier retake_at = -20s < -5s), transitioning its checkpoint.
	unsaved::retake(&rig.store).await.unwrap();
	assert_eq!(rig.checkpoint_state(cp_2).await, "pending");
	assert_eq!(rig.checkpoint_state(cp_1).await, "lost");

	// Third retake picks old_1.
	unsaved::retake(&rig.store).await.unwrap();
	assert_eq!(rig.checkpoint_state(cp_1).await, "pending");
}

/// End-to-end verification through `operations::task_layer_checkpoints`:
/// with >= 9 older failing layers cycling in the 2-second background loop
/// (exceeding the 15-second prune backoff), a newer healthy ended layer still
/// completes pruning and volume release immediately instead of starving.
#[rstest::rstest]
#[tokio::test]
async fn e2e_task_layer_checkpoints_loop_does_not_starve_healthy_layer(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let now = Utc::now();

	let mut older = Vec::new();
	for idx in 0..9_i64 {
		let (layer, pod) = rig
			.ended_layer(
				now - chrono::Duration::minutes(60 - idx),
				false,
				Some(now - chrono::Duration::seconds(10 - idx)),
			)
			.await;
		rig.runner_state
			.lock()
			.unwrap()
			.failing_prune
			.insert(pod.id);
		older.push((layer.id, pod.id));
	}

	let (healthy, healthy_pod) = rig
		.ended_layer(now - chrono::Duration::minutes(1), false, None)
		.await;

	let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
	let store = rig.store.clone();
	let worker = tokio::spawn(async move {
		crate::apps::execution::capabilities::services::operations::task_layer_checkpoints(
			&store, stop_rx,
		)
		.await
	});

	let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(25);
	loop {
		let current = rig.layer(healthy.id).await;
		if current.pruned_generation == Some(current.task_generation)
			&& current.released_at.is_some()
		{
			break;
		}
		assert!(
			tokio::time::Instant::now() < deadline,
			"healthy ended Task Layer was starved behind failing older layers: {:?}",
			current.prune_retry_at
		);
		tokio::time::sleep(std::time::Duration::from_millis(200)).await;
	}

	let _ = stop_tx.send(true);
	worker.await.unwrap().unwrap();

	let calls = rig.runner_state.lock().unwrap().calls.clone();
	let first_prune_pod = calls
		.iter()
		.find(|(route, _)| route == "layer/prune")
		.map(|(_, pod_id)| *pod_id);
	assert_eq!(
		first_prune_pod,
		Some(healthy_pod.id),
		"untouched NULL prune_retry_at layer must be pruned before due failing layers"
	);
	assert!(calls.contains(&("pods/delete".to_owned(), healthy_pod.id)));
	for (old_layer, _) in older {
		let row = rig.layer(old_layer).await;
		assert!(row.pruned_generation.is_none());
		assert!(row.released_at.is_none());
	}
}
