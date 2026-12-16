//! Provisioning and active lease renewal isolation across concurrent Space
//! verification, generation fences, and expiry (#1617).
use super::{final_completion::running, *};
use aidash_application::ports::blob_store::{BlobReader, BlobStore, PutResult};
use aidash_application::tenancy::TenancyScope;
use aidash_domain::capabilities::Digest;
use aidash_domain::scratch::space_base::SpaceBaseManifest;
use reinhardt::query::{Expr, PostgresQueryBuilder, Query};
use serde_json::{Value, json};
use sha2::Sha256;
use std::ops::Range;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::Notify;

#[derive(Default)]
struct RunnerState {
	reported: Vec<Value>,
	confirmations: Vec<Value>,
	deleted_spaces: Vec<String>,
}

async fn start_stub_runner(state: Arc<Mutex<RunnerState>>) -> String {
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
				let body: Value = serde_json::from_slice(&raw[length.0..length.0 + length.1])
					.unwrap_or(Value::Null);
				let path = head
					.split_whitespace()
					.nth(1)
					.unwrap_or_default()
					.to_owned();
				let reply = {
					let mut s = state.lock().unwrap();
					match path.as_str() {
						"/v3/task-pods/leases" => json!({
							"observed_at": Utc::now().timestamp(),
							"pods": s.reported.clone(),
						}),
						"/v3/task-pods/leases/confirm" => {
							s.confirmations.push(body);
							json!({"confirmed": true})
						}
						_ if path.ends_with("/layer/checkpoint")
							&& body["inspect_only"] == true =>
						{
							json!({"claim":"original","data":null,"marker":null,"verified":false})
						}
						_ if path.ends_with("/pods/delete") => {
							if let Some(space) = body["scratch_space_id"].as_str() {
								s.deleted_spaces.push(space.to_owned());
							}
							json!({"deleted": true})
						}
						other => panic!("unexpected stub Runner route {other}"),
					}
				};
				let payload = reply.to_string();
				let response = format!(
					"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
					payload.len()
				);
				let _ = stream.write_all(response.as_bytes()).await;
				let _ = stream.shutdown().await;
			});
		}
	});
	url
}

struct BlockingGate {
	digest: Digest,
	entered: Arc<Notify>,
	release: Arc<Notify>,
}

struct BlockingBlobStore {
	inner: Arc<dyn BlobStore>,
	gate: Mutex<Option<BlockingGate>>,
	corrupted: Mutex<Option<(Digest, Vec<u8>)>>,
}

impl BlockingBlobStore {
	fn new(inner: Arc<dyn BlobStore>) -> Self {
		Self {
			inner,
			gate: Mutex::new(None),
			corrupted: Mutex::new(None),
		}
	}

	fn arm(&self, digest: Digest) -> (Arc<Notify>, Arc<Notify>) {
		let entered = Arc::new(Notify::new());
		let release = Arc::new(Notify::new());
		*self.gate.lock().unwrap() = Some(BlockingGate {
			digest,
			entered: entered.clone(),
			release: release.clone(),
		});
		(entered, release)
	}

	async fn wait_if_armed(&self, digest: Digest) {
		let gate = {
			let mut guard = self.gate.lock().unwrap();
			if guard.as_ref().is_some_and(|g| g.digest == digest) {
				guard.take()
			} else {
				None
			}
		};
		if let Some(gate) = gate {
			gate.entered.notify_one();
			gate.release.notified().await;
		}
	}

	fn corrupt(&self, digest: Digest, bytes: Vec<u8>) {
		*self.corrupted.lock().unwrap() = Some((digest, bytes));
	}
}

#[async_trait::async_trait]
impl BlobStore for BlockingBlobStore {
	async fn put_if_absent(
		&self,
		tenant: &str,
		digest: Digest,
		size: u64,
		input: BlobReader,
	) -> aidash_application::Result<PutResult> {
		self.wait_if_armed(digest).await;
		self.inner.put_if_absent(tenant, digest, size, input).await
	}

	async fn get(
		&self,
		tenant: &str,
		digest: Digest,
		range: Option<Range<u64>>,
	) -> aidash_application::Result<Option<BlobReader>> {
		self.wait_if_armed(digest).await;
		let corrupted = self.corrupted.lock().unwrap().clone();
		if let Some((target, bytes)) = corrupted
			&& target == digest
		{
			return Ok(Some(Box::pin(std::io::Cursor::new(bytes))));
		}
		self.inner.get(tenant, digest, range).await
	}

	async fn exists(&self, tenant: &str, digest: Digest) -> aidash_application::Result<bool> {
		self.inner.exists(tenant, digest).await
	}

	async fn delete(&self, tenant: &str, digest: Digest) -> aidash_application::Result<()> {
		self.inner.delete(tenant, digest).await
	}

	async fn delete_tenant(&self, tenant: &str) -> aidash_application::Result<()> {
		self.inner.delete_tenant(tenant).await
	}
}

struct Rig {
	store: Store,
	scope: TenancyScope,
	thread_id: Uuid,
	space: Uuid,
	settings: ExecutionPodSettings,
	runner: Arc<Mutex<RunnerState>>,
	blobs: Arc<BlockingBlobStore>,
	_temp: tempfile::TempDir,
	_transport: aidash_integrations::runner::fixture::Fixture,
}

impl Rig {
	async fn new(db: &DatabaseFixture) -> Self {
		let runner = Arc::new(Mutex::new(RunnerState::default()));
		let endpoint = start_stub_runner(runner.clone()).await;
		let transport = aidash_integrations::runner::fixture::Fixture::new(&endpoint).await;
		db.tenant("acme").await;
		let mut store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			DeploymentId::parse("aidash://lease-isolation").unwrap(),
		)
		.await
		.unwrap();
		let temp = tempfile::tempdir().unwrap();
		let local: Arc<dyn BlobStore> =
			Arc::new(aidash_integrations::blob_store::LocalBlobStore::new(temp.path()).unwrap());
		let blobs = Arc::new(BlockingBlobStore::new(local));
		let mut profile = (*store.capabilities.0).clone();
		profile.runner = Some(
			serde_json::from_value(json!({
				"endpoint": transport.endpoint,
				"image": format!("sandbox@sha256:{}", "a".repeat(64)),
				"runtime_class": "fixture",
				"namespace": "fixture"
			}))
			.unwrap(),
		);
		profile.storage = temp.path().join("storage");
		store.capabilities = crate::capabilities::Runtime::new(profile)
			.unwrap()
			.with_blob_store(blobs.clone())
			.with_runner_tls(transport.tls());
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let thread = store
			.create_thread(&scope, "alice", "Lease Isolation")
			.await
			.unwrap();
		let space = thread.scratch_space_id;
		let settings = ExecutionPodSettings {
			fallback_images: Vec::new(),
			command_slots: 8,
			scratch_space_id: space.to_string(),
			image: format!("host/image@sha256:{}", "a".repeat(64)),
			cpu: 4,
			cpu_millis: None,
			task_capacity: None,
			task_reservation: Default::default(),
			memory_bytes: 8 << 30,
			capacity_bytes: 120 << 30,
			docker_enabled: false,
			tenant_id: Some("acme".into()),
		};
		Self {
			store,
			scope,
			thread_id: thread.id,
			space,
			settings,
			runner,
			blobs,
			_temp: temp,
			_transport: transport,
		}
	}

	async fn pruned_dead_layer(&self, content: &[u8]) -> (TaskLayer, TaskPod, Digest) {
		let task = running(&self.store, &self.scope, self.thread_id, None).await;
		let digest = Digest::from_bytes(Sha256::digest(content).into());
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
		bases::store_content(
			&self.store,
			&mut tx,
			"acme",
			digest,
			content.len() as u64,
			Box::pin(std::io::Cursor::new(content.to_vec())),
		)
		.await
		.unwrap();
		let manifest =
			SpaceBaseManifest::new([("verified/object.bin".to_owned(), digest)].into()).unwrap();
		let version = bases::version(&self.store, &mut tx, "acme", self.space, &manifest, false)
			.await
			.unwrap();
		let mut layer = new_layer(
			Uuid::new_v4(),
			"acme",
			self.space,
			task.id,
			version.id,
			&version,
			None,
			20 << 30,
		);
		layer.pruned_generation = Some(layer.task_generation);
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
			.state("stopped".to_owned())
			.image(self.settings.image.clone())
			.cpu_millis(1000)
			.memory_bytes(2 << 30)
			.storage_bytes(20 << 30)
			.start_cpu_millis(Some(250))
			.floor_cpu_millis(Some(100))
			.start_memory_bytes(Some(512 << 20))
			.floor_memory_bytes(Some(256 << 20))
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
		(layer, pod, digest)
	}

	async fn place_task(&self, task_id: Uuid) -> TaskPlacement {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		let placed = place(
			&self.store,
			&mut tx,
			"acme",
			self.space,
			task_id,
			&self.settings,
		)
		.await
		.unwrap()
		.expect("Space has budget for another Task Pod");
		tx.commit().await.unwrap();
		placed
	}

	async fn pod(&self, pod_id: Uuid) -> Option<TaskPod> {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		TaskPod::objects()
			.filter(TaskPod::field_id().eq(pod_id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
	}

	async fn layer(&self, layer_id: Uuid) -> TaskLayer {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		TaskLayer::objects()
			.filter(TaskLayer::field_id().eq(layer_id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap()
	}

	async fn set_lease(&self, pod_id: Uuid, deadline: Option<DateTime<Utc>>) {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		let mut pod = TaskPod::objects()
			.filter(TaskPod::field_id().eq(pod_id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		pod.lease_expires_at = deadline;
		TaskPod::objects()
			.save_with_executor(&mut *tx, &pod)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}
}

fn micros(at: DateTime<Utc>) -> DateTime<Utc> {
	DateTime::from_timestamp_micros(at.timestamp_micros()).unwrap()
}

#[rstest::rstest]
#[tokio::test]
async fn healthy_pod_renews_while_space_verification_blocks_cleanup(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let (dead_layer, dead_pod, verified_digest) =
		rig.pruned_dead_layer(b"pruned layer bytes").await;

	let healthy_task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let healthy = rig.place_task(healthy_task.id).await;
	let soon = micros(Utc::now() + chrono::Duration::seconds(5));
	rig.set_lease(healthy.fence.pod_id, Some(soon)).await;

	// Include an already-expired Pod in the same Space to prove expiry lock contention
	// does not stall maintenance or block healthy Pod renewal either.
	let expired_task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let expired = rig.place_task(expired_task.id).await;
	let lapsed = micros(Utc::now() - chrono::Duration::seconds(5));
	rig.set_lease(expired.fence.pod_id, Some(lapsed)).await;

	// Report both the cleanup-locked dead Pod and the unrelated healthy Pod.
	rig.runner.lock().unwrap().reported = vec![
		json!({
			"pod_id": dead_pod.id,
			"generation": dead_pod.generation,
			"ended": "stopped",
			"gone": true,
		}),
		json!({
			"pod_id": healthy.fence.pod_id,
			"generation": healthy.fence.pod_generation.get(),
			"ready": false,
		}),
	];

	let (entered, release) = rig.blobs.arm(verified_digest);
	let store = rig.store.clone();
	let space = rig.space;
	let dead_layer_id = dead_layer.id;
	let dead_task_id = dead_layer.task_id;
	let cleanup_task = tokio::spawn(async move {
		cleanup::release_layer(&store, "acme", space, dead_layer_id, dead_task_id).await
	});

	// Verification itself releases all locks. Contend the Space independently.
	tokio::time::timeout(std::time::Duration::from_secs(15), entered.notified())
		.await
		.expect("cleanup must enter the verified object read");
	let mut competing = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	assert!(
		try_lock_space(&mut *competing, "acme", space)
			.await
			.unwrap()
	);

	tokio::time::timeout(std::time::Duration::from_secs(5), maintain(&rig.store))
		.await
		.expect("lease maintenance must not block on Space verification")
		.unwrap();

	// Keep verification blocked past the original deadline and check that the
	// renewed incarnation remains live without releasing its neighbour.
	if let Ok(delay) = (soon - Utc::now()).to_std() {
		tokio::time::sleep(delay).await;
	}
	let renewed = rig.pod(healthy.fence.pod_id).await.unwrap();
	assert_eq!(renewed.generation, 1);
	assert_eq!(renewed.state, "provisioning");
	assert!(
		renewed.lease_expires_at.unwrap() > soon + chrono::Duration::seconds(15),
		"healthy Pod lease must extend while Space verification blocks cleanup"
	);
	let still_expired = rig.pod(expired.fence.pod_id).await.unwrap();
	assert_eq!(still_expired.lease_expires_at, Some(lapsed));
	assert_eq!(still_expired.generation, 1);

	{
		let runner = rig.runner.lock().unwrap();
		assert_eq!(runner.confirmations.len(), 1);
		let confirmed = runner.confirmations[0]["pods"].as_array().unwrap();
		assert_eq!(
			confirmed,
			&vec![json!({
				"pod_id": healthy.fence.pod_id,
				"generation": 1,
			})]
		);
	}

	competing.rollback().await.unwrap();
	release.notify_one();
	assert!(cleanup_task.await.unwrap().unwrap());
	assert!(rig.pod(dead_pod.id).await.is_none());
	assert!(rig.layer(dead_layer.id).await.released_at.is_some());

	// Once verification releases the Space lock, the next pass retires the expired Pod.
	maintain(&rig.store).await.unwrap();
	let lost = rig.pod(expired.fence.pod_id).await.unwrap();
	assert_eq!(lost.state, "lost");
	assert_eq!(lost.generation, 2);
	assert!(lost.lease_expires_at.is_none());
}

#[rstest::rstest]
#[tokio::test]
async fn stale_generation_and_lapsed_lease_are_fenced_while_space_verification_blocks(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let (dead_layer, dead_pod, verified_digest) =
		rig.pruned_dead_layer(b"fenced verification").await;

	let healthy_task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let healthy = rig.place_task(healthy_task.id).await;
	let soon = micros(Utc::now() + chrono::Duration::seconds(5));
	rig.set_lease(healthy.fence.pod_id, Some(soon)).await;

	// Pod whose generation has already advanced past the Runner's report.
	let fenced_task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let fenced = rig.place_task(fenced_task.id).await;
	let replacement_task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		assert!(
			hand_over(&mut tx, fenced_task.id, replacement_task.id)
				.await
				.unwrap()
		);
		tx.commit().await.unwrap();
	}

	// Pod whose lease already lapsed before maintenance runs, still reported live by Runner.
	let lapsed_task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let lapsed = rig.place_task(lapsed_task.id).await;
	let past = micros(Utc::now() - chrono::Duration::seconds(5));
	rig.set_lease(lapsed.fence.pod_id, Some(past)).await;

	rig.runner.lock().unwrap().reported = vec![
		json!({
			"pod_id": healthy.fence.pod_id,
			"generation": 1,
			"ready": false,
		}),
		json!({
			"pod_id": fenced.fence.pod_id,
			"generation": 1,
			"ready": true,
		}),
		json!({
			"pod_id": lapsed.fence.pod_id,
			"generation": 1,
			"ready": false,
		}),
	];

	let (entered, release) = rig.blobs.arm(verified_digest);
	let store = rig.store.clone();
	let space = rig.space;
	let dead_layer_id = dead_layer.id;
	let dead_task_id = dead_layer.task_id;
	let cleanup_task = tokio::spawn(async move {
		cleanup::release_layer(&store, "acme", space, dead_layer_id, dead_task_id).await
	});
	tokio::time::timeout(std::time::Duration::from_secs(15), entered.notified())
		.await
		.expect("cleanup must enter the verified object read");
	let mut competing = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	assert!(
		try_lock_space(&mut *competing, "acme", space)
			.await
			.unwrap()
	);

	tokio::time::timeout(std::time::Duration::from_secs(5), maintain(&rig.store))
		.await
		.expect("lease maintenance must not block on Space verification")
		.unwrap();

	let renewed = rig.pod(healthy.fence.pod_id).await.unwrap();
	assert!(renewed.lease_expires_at.unwrap() > soon + chrono::Duration::seconds(15));

	let fenced_row = rig.pod(fenced.fence.pod_id).await.unwrap();
	assert_eq!(fenced_row.generation, 2);
	assert_eq!(fenced_row.state, "lost");
	assert!(fenced_row.lease_expires_at.is_none());

	let lapsed_row = rig.pod(lapsed.fence.pod_id).await.unwrap();
	assert_eq!(
		lapsed_row.lease_expires_at,
		Some(past),
		"lapsed lease must never be revived while Space lock is held"
	);

	{
		let runner = rig.runner.lock().unwrap();
		assert_eq!(runner.confirmations.len(), 1);
		assert_eq!(
			runner.confirmations[0]["pods"].as_array().unwrap(),
			&vec![json!({"pod_id": healthy.fence.pod_id, "generation": 1})]
		);
		assert_eq!(
			runner.confirmations[0]["retire"].as_array().unwrap(),
			&vec![json!({"pod_id": fenced.fence.pod_id, "generation": 1})]
		);
	}

	competing.rollback().await.unwrap();
	release.notify_one();
	assert!(cleanup_task.await.unwrap().unwrap());
	assert!(rig.pod(dead_pod.id).await.is_none());

	// Once Space lock is free, maintenance marks the lapsed Pod lost and fences its Layer generation.
	maintain(&rig.store).await.unwrap();
	let lost = rig.pod(lapsed.fence.pod_id).await.unwrap();
	assert_eq!(lost.state, "lost");
	assert_eq!(lost.generation, 2);
	assert!(lost.lease_expires_at.is_none());
	assert_eq!(rig.layer(lapsed.layer_id).await.task_generation, 2);
}

#[rstest::rstest]
#[tokio::test]
async fn replaced_or_corrupted_object_during_verification_retains_layer_without_releasing(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let (dead_layer, dead_pod, verified_digest) = rig.pruned_dead_layer(b"original content").await;

	let healthy_task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let healthy = rig.place_task(healthy_task.id).await;
	let soon = micros(Utc::now() + chrono::Duration::seconds(5));
	rig.set_lease(healthy.fence.pod_id, Some(soon)).await;
	rig.runner.lock().unwrap().reported = vec![json!({
		"pod_id": healthy.fence.pod_id,
		"generation": 1,
		"ready": false,
	})];

	let (entered, release) = rig.blobs.arm(verified_digest);
	let store = rig.store.clone();
	let space = rig.space;
	let dead_layer_id = dead_layer.id;
	let dead_task_id = dead_layer.task_id;
	let cleanup_task = tokio::spawn(async move {
		cleanup::release_layer(&store, "acme", space, dead_layer_id, dead_task_id).await
	});
	tokio::time::timeout(std::time::Duration::from_secs(15), entered.notified())
		.await
		.expect("cleanup must enter the verified object read");

	// Replace the verified object's bytes while verification is in progress,
	// and confirm the healthy Pod still renews concurrently.
	rig.blobs
		.corrupt(verified_digest, b"tampered replacement".to_vec());
	tokio::time::timeout(std::time::Duration::from_secs(5), maintain(&rig.store))
		.await
		.unwrap()
		.unwrap();
	assert!(
		rig.pod(healthy.fence.pod_id)
			.await
			.unwrap()
			.lease_expires_at
			.unwrap() > soon + chrono::Duration::seconds(15)
	);

	release.notify_one();
	assert!(
		!cleanup_task.await.unwrap().unwrap(),
		"corrupted object must fail verification and retain the Layer"
	);
	assert!(rig.pod(dead_pod.id).await.is_some());
	let retained = rig.layer(dead_layer.id).await;
	assert!(retained.released_at.is_none());
	assert!(retained.prune_retry_at.is_some());
	assert!(rig.runner.lock().unwrap().deleted_spaces.is_empty());
}

#[rstest::rstest]
#[tokio::test]
async fn hand_over_fences_stale_renewal_and_preserves_generation(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let task_a = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let task_b = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let placed = rig.place_task(task_a.id).await;
	let soon = micros(Utc::now() + chrono::Duration::seconds(5));
	rig.set_lease(placed.fence.pod_id, Some(soon)).await;

	rig.runner.lock().unwrap().reported = vec![json!({
		"pod_id": placed.fence.pod_id,
		"generation": 1,
		"ready": true,
	})];

	// Hand over before maintenance commits, advancing both Pod and Task generations.
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		assert!(hand_over(&mut tx, task_a.id, task_b.id).await.unwrap());
		tx.commit().await.unwrap();
	}

	maintain(&rig.store).await.unwrap();

	let pod = rig.pod(placed.fence.pod_id).await.unwrap();
	assert_eq!(pod.task_id, Some(task_b.id));
	assert_eq!(pod.generation, 2);
	assert_eq!(pod.state, "lost");
	assert!(pod.lease_expires_at.is_none());
	assert_eq!(rig.layer(placed.layer_id).await.task_generation, 2);

	let runner = rig.runner.lock().unwrap();
	assert_eq!(runner.confirmations.len(), 1);
	assert!(
		runner.confirmations[0]["pods"]
			.as_array()
			.unwrap()
			.is_empty()
	);
	assert_eq!(
		runner.confirmations[0]["retire"].as_array().unwrap(),
		&vec![json!({"pod_id": placed.fence.pod_id, "generation": 1})]
	);
}

#[rstest::rstest]
#[tokio::test]
async fn restart_during_storage_verification_keeps_the_new_owners_volume(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let (layer, pod, digest) = rig.pruned_dead_layer(b"restart with my work").await;
	let next = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let (entered, resume) = rig.blobs.arm(digest);
	let restart = async {
		entered.notified().await;
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		assert!(hand_over(&mut tx, layer.task_id, next.id).await.unwrap());
		tx.commit().await.unwrap();
		resume.notify_one();
	};
	let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
		tokio::join!(
			cleanup::release_layer(&rig.store, "acme", rig.space, layer.id, layer.task_id),
			restart
		)
	})
	.await
	.expect("verification must release both the Task and the Space");
	assert!(!result.unwrap());
	let retained = rig.layer(layer.id).await;
	assert_eq!(retained.task_id, next.id);
	assert_eq!(retained.task_generation, layer.task_generation + 1);
	assert_eq!(retained.base_version_id, layer.base_version_id);
	assert!(retained.released_at.is_none());
	assert_eq!(rig.pod(pod.id).await.unwrap().task_id, Some(next.id));
	assert!(rig.runner.lock().unwrap().deleted_spaces.is_empty());
}

#[rstest::rstest]
#[tokio::test]
async fn thread_wipe_cannot_publish_across_a_new_scratch_generation(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let content = b"shared";
	let digest = Digest::from_bytes(Sha256::digest(content).into());
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	bases::store_content(
		&rig.store,
		&mut tx,
		"acme",
		digest,
		content.len() as u64,
		Box::pin(std::io::Cursor::new(content.to_vec())),
	)
	.await
	.unwrap();
	crate::database::native::query(
		&Query::update()
			.table("threads")
			.value("scratch_wipe_requested", true)
			.and_where(Expr::col("id").eq(Expr::value(rig.thread_id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	let ticket = crate::database::native::query_scalar::<String>(
		&Query::select()
			.expr(Expr::col("xmin").cast_as("text"))
			.from("threads")
			.and_where(Expr::col("id").eq(Expr::value(rig.thread_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let kept = "shared/keep".to_owned();
	let original = SpaceBaseManifest::new(
		[
			(format!("threads/{}/remove", rig.thread_id), digest),
			(kept.clone(), digest),
		]
		.into(),
	)
	.unwrap();
	let before = rig
		.store
		.publish("acme", rig.space, None, &original)
		.await
		.unwrap();
	let (entered, resume) = rig.blobs.arm(before);
	let advance = async {
		entered.notified().await;
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		assert!(try_lock_space(&mut *tx, "acme", rig.space).await.unwrap());
		crate::database::native::query(
			&Query::update()
				.table("scratch_spaces")
				.value("wipe_generation", 1_i64)
				.value("wipe_completed_generation", 1_i64)
				.and_where(Expr::col("id").eq(Expr::value(rig.space)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		resume.notify_one();
	};
	let mut wipe = ThreadWipe {
		tenant: "acme",
		space: rig.space,
		thread: rig.thread_id,
		ticket: &ticket,
		generation: 0,
		deleted: false,
	};
	let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
		tokio::join!(wipe_thread(&rig.store, &wipe, Some(&rig.settings)), advance)
	})
	.await
	.unwrap();
	assert!(matches!(result, Err(Error::TransactionPending)));
	let current = || async {
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let version = base(&rig.store, &mut tx, "acme", rig.space).await.unwrap();
		let pending = crate::database::native::query_scalar::<bool>(
			&Query::select()
				.column("scratch_wipe_requested")
				.from("threads")
				.and_where(Expr::col("id").eq(Expr::value(rig.thread_id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		(version.digest, pending)
	};
	assert_eq!(current().await, (before.to_string(), true));
	// Retry against the new Scratch generation. This time supersede only
	// the Thread ticket while the replacement manifest is being uploaded.
	wipe.generation = 1;
	let retained = SpaceBaseManifest::new([(kept, digest)].into()).unwrap();
	let expected = Digest::from_bytes(Sha256::digest(retained.canonical_bytes()).into());
	let (uploading, resume) = rig.blobs.arm(expected);
	let reissue = async {
		uploading.notified().await;
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		assert!(try_lock_space(&mut *tx, "acme", rig.space).await.unwrap());
		crate::database::native::query(
			&Query::update()
				.table("threads")
				.value("scratch_wipe_requested", true)
				.and_where(Expr::col("id").eq(Expr::value(rig.thread_id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		let ticket = crate::database::native::query_scalar::<String>(
			&Query::select()
				.expr(Expr::col("xmin").cast_as("text"))
				.from("threads")
				.and_where(Expr::col("id").eq(Expr::value(rig.thread_id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		resume.notify_one();
		ticket
	};
	let (result, next) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
		tokio::join!(wipe_thread(&rig.store, &wipe, Some(&rig.settings)), reissue)
	})
	.await
	.unwrap();
	assert_ne!(ticket, next);
	assert!(matches!(result, Err(Error::TransactionPending)));
	assert_eq!(current().await, (before.to_string(), true));

	wipe.ticket = &next;
	wipe_thread(&rig.store, &wipe, Some(&rig.settings))
		.await
		.unwrap();
	assert_eq!(current().await, (expected.to_string(), false));
}

#[rstest::rstest]
#[tokio::test]
async fn sweep_release_passes_a_locked_task_and_returns_after_unlock(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let (first, first_pod, _) = rig.pruned_dead_layer(b"held").await;
	let (other, other_pod, _) = rig.pruned_dead_layer(b"free").await;
	let mut holder = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	assert!(
		inspection::task_info(&mut *holder, first.task_id, true)
			.await
			.unwrap()
			.is_some()
	);
	tokio::time::timeout(
		std::time::Duration::from_secs(5),
		cleanup::release(&rig.store),
	)
	.await
	.expect("a busy Task must not stop the release sweep")
	.unwrap();
	assert!(rig.pod(first_pod.id).await.is_some());
	assert!(rig.layer(first.id).await.released_at.is_none());
	assert!(rig.pod(other_pod.id).await.is_none());
	assert!(rig.layer(other.id).await.released_at.is_some());
	holder.rollback().await.unwrap();
	cleanup::release(&rig.store).await.unwrap();
	assert!(rig.pod(first_pod.id).await.is_none());
	assert!(rig.layer(first.id).await.released_at.is_some());
	assert_eq!(rig.runner.lock().unwrap().deleted_spaces.len(), 2);
}

#[rstest::rstest]
#[tokio::test]
async fn sweep_rechecks_the_pod_after_storage_and_passes_a_late_blocker(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let (first, busy, digest) = rig.pruned_dead_layer(b"checked first").await;
	let (second, free, _) = rig.pruned_dead_layer(b"still eligible").await;
	let before = rig.layer(first.id).await;
	let (entered, resume) = rig.blobs.arm(digest);
	let block = async {
		entered.notified().await;
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let rows = TaskPod::objects()
			.filter(TaskPod::field_id().eq(busy.id))
			.select_for_update()
			.nowait()
			.all_with_executor(&mut *tx)
			.await
			.expect("the verification read must not own the Pod");
		assert_eq!(rows.len(), 1);
		resume.notify_one();
		tx
	};
	let (attempt, blocker) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
		tokio::join!(cleanup::release(&rig.store), block)
	})
	.await
	.expect("a late conflict must leave the rest of the page runnable");
	attempt.unwrap();
	assert_eq!(rig.layer(first.id).await, before);
	assert!(rig.pod(busy.id).await.is_some());
	assert!(rig.layer(second.id).await.released_at.is_some());
	assert!(rig.pod(free.id).await.is_none());
	assert_eq!(rig.runner.lock().unwrap().deleted_spaces.len(), 1);
	blocker.rollback().await.unwrap();
	cleanup::release(&rig.store).await.unwrap();
	assert!(rig.pod(busy.id).await.is_none());
	assert!(rig.layer(first.id).await.released_at.is_some());
	assert_eq!(rig.runner.lock().unwrap().deleted_spaces.len(), 2);
}

#[rstest::rstest]
#[tokio::test]
async fn sweep_warm_retirement_keeps_a_busy_generation_charged_and_applies_other_receipts(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let (_, template, _) = rig.pruned_dead_layer(b"reserved").await;
	let (busy, free, replaced) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	for id in [busy, free, replaced] {
		let mut pod = template.clone();
		pod.id = id;
		pod.task_id = None;
		pod.layer_id = None;
		pod.state = "pooled".into();
		pod.lease_expires_at = Some(Utc::now() + LEASE_DURATION);
		pod.generation = if id == replaced { 2 } else { 1 };
		TaskPod::objects()
			.insert_with_executor(&mut *tx, &pod)
			.await
			.unwrap();
	}
	tx.commit().await.unwrap();

	let mut holder = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let locked = TaskPod::objects()
		.filter(TaskPod::field_id().eq(busy))
		.select_for_update()
		.all_with_executor(&mut *holder)
		.await
		.unwrap();
	assert_eq!(locked.len(), 1);
	// The capacity decision requires the complete ledger. It must not
	// drain or reuse a partial set of spare Pods.
	let refusal = tokio::time::timeout(
		std::time::Duration::from_secs(3),
		pool::drain_unused(&rig.store, "acme", rig.space),
	)
	.await
	.expect("warm capacity inspection must yield")
	.unwrap_err();
	assert!(refusal.has_database_code("55P03"), "{refusal}");
	assert_eq!(rig.pod(free).await.unwrap().state, "pooled");
	holder.rollback().await.unwrap();
	assert!(
		pool::drain_unused(&rig.store, "acme", rig.space)
			.await
			.unwrap()
	);
	assert_eq!(rig.pod(free).await.unwrap().state, "draining");

	// Once retired by the Runner, each fenced receipt is independent.
	let mut holder = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let locked = TaskPod::objects()
		.filter(TaskPod::field_id().eq(busy))
		.select_for_update()
		.all_with_executor(&mut *holder)
		.await
		.unwrap();
	assert_eq!(locked.len(), 1);
	let apply = || {
		pool::finish_retirements(
			&rig.store,
			"acme",
			rig.space,
			vec![(busy, 1), (free, 1), (replaced, 1)],
		)
	};
	tokio::time::timeout(std::time::Duration::from_secs(3), apply())
		.await
		.expect("one locked Pod must not delay other retirement receipts")
		.unwrap();
	assert_eq!(rig.pod(busy).await.unwrap().state, "draining");
	assert!(rig.pod(free).await.is_none());
	assert_eq!(rig.pod(replaced).await.unwrap().generation, 2);
	holder.rollback().await.unwrap();
	apply().await.unwrap();
	assert!(rig.pod(busy).await.is_none());
	assert_eq!(rig.pod(replaced).await.unwrap().generation, 2);
}

#[rstest::rstest]
#[tokio::test]
async fn sweep_implicit_write_wait_is_bounded_and_does_not_change_foreground_transactions(
	#[future] database: DatabaseFixture,
) {
	use crate::database::{native, sweep};
	use reinhardt::query::{IntoIden as _, SimpleExpr};

	let db = database.await;
	let rig = Rig::new(&db).await;
	let (_, pod, _) = rig.pruned_dead_layer(b"held").await;
	let mut holder = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let rows = TaskPod::objects()
		.filter(TaskPod::field_id().eq(pod.id))
		.select_for_update()
		.all_with_executor(&mut *holder)
		.await
		.unwrap();
	assert_eq!(rows.len(), 1);
	let setting = Query::select()
		.expr(SimpleExpr::FunctionCall(
			"current_setting".into_iden(),
			vec![Expr::value("lock_timeout").into()],
		))
		.to_string(PostgresQueryBuilder);
	let ordinary: String = native::query_scalar(&setting)
		.scalar_one(&mut *holder)
		.await
		.unwrap();

	let mut bounded = sweep::bounded(rig.store.control_pool.begin(&rig.scope))
		.await
		.unwrap();
	let budget: String = native::query_scalar(&setting)
		.scalar_one(&mut *bounded)
		.await
		.unwrap();
	assert_eq!(budget, "1ms");
	let update = Query::update()
		.table("execution_task_pods")
		.value("state", "lost")
		.and_where(Expr::col("id").eq(Expr::value(pod.id)))
		.to_string(PostgresQueryBuilder);
	let result = tokio::time::timeout(
		std::time::Duration::from_secs(3),
		native::query(&update).execute(&mut *bounded),
	)
	.await
	.expect("implicit UPDATE must yield");
	let Err(error) = result else {
		panic!("updated a locked Pod")
	};
	assert!(sweep::busy(&error), "{error}");
	assert!(error.is_transient_database());
	bounded.rollback().await.unwrap();
	holder.rollback().await.unwrap();
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let restored: String = native::query_scalar(&setting)
		.scalar_one(&mut *tx)
		.await
		.unwrap();
	assert_eq!(restored, ordinary);
	tx.commit().await.unwrap();
	assert_eq!(rig.pod(pod.id).await.unwrap().state, pod.state);
}
