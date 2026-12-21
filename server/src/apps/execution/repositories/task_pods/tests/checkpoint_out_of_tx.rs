//! Regression tests for #2101 (ADR 0220 / ADR 0224):
//! - Child placement / `Guard::mount_task_layer` must download, parse, and
//!   upload saved checkpoint blobs outside all DB transactions and locks.
//! - Re-materializing already-registered checkpoint blobs must not re-upload
//!   them.
//! - Source checkpoint advancement during out-of-transaction materialization
//!   must retry and materialize the newer checkpoint.
//! - `stint::start_task` must read saved checkpoints and measure restore bytes
//!   outside Space/Layer locks.
//! - `snapshot.rs` tar/file/SHA-256 work must not starve concurrent async tasks
//!   on a single-threaded Tokio runtime.
use super::{
	machines::{Gate, Rig as MachineRig, observed, started},
	*,
};
use crate::{
	apps::execution::models::task_pods::LayerCheckpoint,
	authorization::execution::Guard,
	database::{native, provider_io},
};
use aidash_application::{
	ports::blob_store::{BlobReader, BlobStore, PutResult},
	tenancy::TenancyScope,
};
use aidash_domain::scratch::lifecycle::CheckpointState;
use reinhardt::query::{
	Expr, IntoIden as _, LockBehavior, LockType, PostgresQueryBuilder, Query, SimpleExpr,
};
use serde_json::json;
use sha2::Sha256;
use std::{
	collections::{HashMap, HashSet},
	ops::Range,
	sync::{Arc, Mutex},
	time::Duration,
};
use tokio::{
	io::{AsyncReadExt as _, AsyncWriteExt as _},
	task::JoinSet,
	time::timeout,
};

const TEST_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Default)]
struct SpyState {
	get_calls: Vec<Digest>,
	put_calls: Vec<Digest>,
	open_tx_on_get: Vec<(Digest, usize)>,
	open_tx_on_put: Vec<(Digest, usize)>,
	get_gates: HashMap<Digest, Arc<Gate>>,
	put_gates: HashMap<Digest, Arc<Gate>>,
}

struct SpyBlobStore {
	inner: Arc<dyn BlobStore>,
	state: Mutex<SpyState>,
}

impl SpyBlobStore {
	fn new(inner: Arc<dyn BlobStore>) -> Self {
		Self {
			inner,
			state: Mutex::new(SpyState::default()),
		}
	}

	fn arm_get(&self, digest: Digest) -> Arc<Gate> {
		let gate = Arc::new(Gate::default());
		self.state
			.lock()
			.unwrap()
			.get_gates
			.insert(digest, gate.clone());
		gate
	}

	fn arm_put(&self, digest: Digest) -> Arc<Gate> {
		let gate = Arc::new(Gate::default());
		self.state
			.lock()
			.unwrap()
			.put_gates
			.insert(digest, gate.clone());
		gate
	}

	fn reset_counts(&self) {
		let mut state = self.state.lock().unwrap();
		state.get_calls.clear();
		state.put_calls.clear();
		state.open_tx_on_get.clear();
		state.open_tx_on_put.clear();
	}

	fn put_calls(&self) -> Vec<Digest> {
		self.state.lock().unwrap().put_calls.clone()
	}

	fn open_tx_on_get(&self) -> Vec<(Digest, usize)> {
		self.state.lock().unwrap().open_tx_on_get.clone()
	}

	fn open_tx_on_put(&self) -> Vec<(Digest, usize)> {
		self.state.lock().unwrap().open_tx_on_put.clone()
	}
}

#[async_trait::async_trait]
impl BlobStore for SpyBlobStore {
	async fn put_if_absent(
		&self,
		tenant: &str,
		digest: Digest,
		size: u64,
		input: BlobReader,
	) -> aidash_application::Result<PutResult> {
		let open = provider_io::open();
		let gate = {
			let mut state = self.state.lock().unwrap();
			state.put_calls.push(digest);
			state.open_tx_on_put.push((digest, open));
			state.put_gates.remove(&digest)
		};
		if let Some(gate) = gate {
			gate.entered.notify_one();
			gate.release.notified().await;
		}
		self.inner.put_if_absent(tenant, digest, size, input).await
	}

	async fn get(
		&self,
		tenant: &str,
		digest: Digest,
		range: Option<Range<u64>>,
	) -> aidash_application::Result<Option<BlobReader>> {
		let open = provider_io::open();
		let gate = {
			let mut state = self.state.lock().unwrap();
			state.get_calls.push(digest);
			state.open_tx_on_get.push((digest, open));
			state.get_gates.remove(&digest)
		};
		if let Some(gate) = gate {
			gate.entered.notify_one();
			gate.release.notified().await;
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

async fn ensure_stub_runner() -> (String, JoinSet<()>) {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	let mut server = JoinSet::new();
	server.spawn(async move {
		while let Ok((mut stream, _)) = listener.accept().await {
			tokio::spawn(async move {
				let mut header = Vec::new();
				while !header.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
					let mut chunk = [0; 4096];
					let read = stream.read(&mut chunk).await.unwrap_or(0);
					if read == 0 {
						return;
					}
					header.extend_from_slice(&chunk[..read]);
				}
				let header_text = String::from_utf8_lossy(&header);
				let mut parts = header_text
					.lines()
					.next()
					.unwrap_or_default()
					.split_whitespace();
				let method = parts.next().unwrap_or_default().to_owned();
				let path = parts.next().unwrap_or_default().to_owned();
				let split = header.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
				let length = String::from_utf8_lossy(&header[..split])
					.lines()
					.filter_map(|line| line.split_once(':'))
					.find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
					.map_or(0, |(_, value)| value.trim().parse::<usize>().unwrap_or(0));
				if header.len() < split + length {
					let mut rest = vec![0; split + length - header.len()];
					let _ = stream.read_exact(&mut rest).await;
				}
				let response = if method == "HEAD" && path.starts_with("/v3/spaces/") {
					"HTTP/1.1 200 OK\r\nTus-Resumable: 1.0.0\r\nUpload-Offset: 1\r\nUpload-Length: 1\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
						.to_owned()
				} else if path.ends_with("/pods/ensure") {
					let body = json!({
						"protocol": "aidash-runner/3",
						"pod": "pod-1",
						"claim": "claim-1",
					})
					.to_string();
					format!(
						"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
						body.len()
					)
				} else {
					let body = json!({"code": "not_found"}).to_string();
					format!(
						"HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
						body.len()
					)
				};
				let _ = stream.write_all(response.as_bytes()).await;
			});
		}
	});
	(url, server)
}

async fn save_checkpoint_blob(
	rig: &MachineRig,
	blobs: &dyn BlobStore,
	layer_id: Uuid,
	pod_id: Uuid,
	task_generation: i64,
	position: i64,
	files: &[(&str, &[u8])],
) -> Digest {
	let archive = tar(files);
	let digest = Digest::from_bytes(Sha256::digest(&archive).into());
	let size = archive.len() as u64;
	blobs
		.put_if_absent(
			"acme",
			digest,
			size,
			Box::pin(std::io::Cursor::new(archive)),
		)
		.await
		.unwrap();
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	bases::register_content(&rig.store, &mut tx, "acme", digest, size)
		.await
		.unwrap();
	let row = LayerCheckpoint::build()
		.id(Uuid::new_v4())
		.tenant("acme".to_owned())
		.scratch_space_id(rig.space)
		.layer(layer_id)
		.pod_id(Some(pod_id))
		.pod_generation(Some(1))
		.task_generation(task_generation)
		.ended_at(Utc::now())
		.retry_at(None)
		.state(CheckpointState::Saved.as_str().to_owned())
		.digest(Some(digest.to_string()))
		.kind("copy".to_owned())
		.stint_id(None)
		.final_generation(None)
		.position(position)
		.requested(false)
		.attempts(0)
		.finish();
	LayerCheckpoint::objects()
		.insert_with_executor(&mut *tx, &row)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	digest
}

async fn assert_space_pod_layer_unlocked(
	observer: &crate::database::native::Pool,
	scope: &TenancyScope,
	space: Uuid,
	layer_id: Uuid,
) {
	let mut tx = observer.begin(scope).await.unwrap();
	let key = SimpleExpr::FunctionCall(
		"hashtextextended".into_iden(),
		vec![
			Expr::value(format!("task-pods:acme:{space}")).into(),
			Expr::value(0_i64).into(),
		],
	);
	let locked: bool = native::query_scalar(
		&Query::select()
			.expr(SimpleExpr::FunctionCall(
				"pg_try_advisory_xact_lock".into_iden(),
				vec![key],
			))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();
	assert!(
		locked,
		"Space advisory lock must not be held during checkpoint blob I/O"
	);
	let pod_ids: Vec<Uuid> = native::query_scalar(
		&Query::select()
			.column("id")
			.from("execution_task_pods")
			.and_where(Expr::col("layer_id").eq(Expr::value(layer_id)))
			.lock(LockType::Update)
			.lock_behavior(LockBehavior::Nowait)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
	.await
	.expect("execution_task_pods row must not be locked during checkpoint blob I/O");
	assert!(!pod_ids.is_empty());
	let layer_ids: Vec<Uuid> = native::query_scalar(
		&Query::select()
			.column("id")
			.from("execution_task_layers")
			.and_where(Expr::col("id").eq(Expr::value(layer_id)))
			.lock(LockType::Update)
			.lock_behavior(LockBehavior::Nowait)
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(&mut *tx)
	.await
	.expect("execution_task_layers row must not be locked during checkpoint blob I/O");
	assert_eq!(layer_ids, vec![layer_id]);
	tx.rollback().await.unwrap();
}

async fn register_reader_agent(
	federation: &crate::federation::Federation,
) -> crate::registry::Entry {
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let model_config = json!({
		"provider": "openai_compatible",
		"model_id": "fixture",
		"endpoint": "http://127.0.0.1:9/v1",
		"streaming": false,
		"context_window": 128000,
		"provider_max_output_tokens": 4096,
		"modalities": ["text"],
		"cost": {},
	});
	for (kind, id, config) in [
		("model", "cp-test-model", model_config),
		(
			"agent",
			"cp-test-reader",
			json!({
				"model": {"id": "cp-test-model", "version": "1.0.0"},
				"instructions": "Checkpoint test reader",
				"bindings": [],
				"remove_default": [],
			}),
		),
	] {
		federation
			.registry
			.register(
				&tenant,
				serde_json::from_value(json!({
					"id": id,
					"version": "1.0.0",
					"kind": kind,
					"name": {"en": id},
					"description": {"en": "Checkpoint placement fixture"},
					"capabilities": [],
					"languages": ["en"],
					"schema": {"type": "object"},
					"config": config,
				}))
				.unwrap(),
			)
			.await
			.unwrap();
	}
	federation
		.registry
		.get(&tenant, "cp-test-reader", "1.0.0")
		.await
		.unwrap()
}

async fn admitted_reader_run(
	federation: &crate::federation::Federation,
	rig: &MachineRig,
	parent_id: Uuid,
	agent: &crate::registry::Entry,
) -> (Uuid, aidash_domain::Run) {
	let task = rig
		.store
		.create_task(
			&rig.scope,
			rig.thread,
			&aidash_domain::NewTask {
				title: "Reader".into(),
				description: "Read checkpoint".into(),
				requirements: json!({}),
				goal: None,
				dependencies: vec![],
				parent_id: Some(parent_id),
				task_model: None,
			},
			"alice",
			None,
		)
		.await
		.unwrap();
	let run = crate::tenant_roots::admitted_run(federation, "acme", &task, agent).await;
	(task.id, run)
}

#[rstest::rstest]
#[tokio::test]
async fn mount_task_layer_materializes_and_reuses_checkpoint_without_holding_locks_or_tx(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (url, _server) = ensure_stub_runner().await;
	let mut rig = MachineRig::new(&db, Some(&url)).await;
	rig.settings.capacity_bytes = 120 << 30;
	let raw_blobs = rig.store.capabilities.blob_store().await.unwrap();
	let spy = Arc::new(SpyBlobStore::new(raw_blobs.clone()));
	rig.enable_admission(spy.clone());
	let federation = db.federation(rig.store.clone()).bind_in_process();
	let agent = register_reader_agent(&federation).await;
	let observer = db.pool().await;

	let feeder = rig.task().await;
	let (feeder_layer, feeder_placed) = rig.place(feeder).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(
		feeder_layer,
		observed(&feeder_placed, started("claim-feeder"), now),
		now,
	)
	.await;
	let files = [
		("work/shared/a.txt", b"alpha checkpoint file".as_slice()),
		("work/shared/b.txt", b"beta checkpoint file".as_slice()),
		("work/shared/c.txt", b"gamma checkpoint file".as_slice()),
	];
	let checkpoint_digest = save_checkpoint_blob(
		&rig,
		raw_blobs.as_ref(),
		feeder_layer,
		feeder_placed.fence.pod_id,
		feeder_placed.fence.task_generation.get() as i64,
		1,
		&files,
	)
	.await;
	let file_a_digest = Digest::from_bytes(Sha256::digest(files[0].1).into());

	// Work Queue item referencing feeder + first reader child.
	let item = rig.task().await;
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		record_layer_source(&mut tx, "acme", item, feeder)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}
	let (reader1, run1) = admitted_reader_run(&federation, &rig, item, &agent).await;
	let guard1 = Guard::begin(&federation, &run1).await.unwrap();
	assert!(guard1.transaction_active().await);

	let get_gate = spy.arm_get(checkpoint_digest);
	let put_gate = spy.arm_put(file_a_digest);
	spy.reset_counts();

	timeout(TEST_TIMEOUT, async {
		let mut mount = Box::pin(guard1.mount_task_layer(&federation.store, "acme", true));
		tokio::select! {
			result = &mut mount => panic!("mount finished before download gate: {result:?}"),
			() = get_gate.entered.notified() => {}
		}
		assert_space_pod_layer_unlocked(&observer, &rig.scope, rig.space, feeder_layer).await;
		get_gate.release.notify_one();

		tokio::select! {
			result = &mut mount => panic!("mount finished before upload gate: {result:?}"),
			() = put_gate.entered.notified() => {}
		}
		assert_space_pod_layer_unlocked(&observer, &rig.scope, rig.space, feeder_layer).await;
		put_gate.release.notify_one();

		mount.await.expect("first mount_task_layer must succeed");
	})
	.await
	.expect("first mount_task_layer timed out");

	assert!(
		spy.open_tx_on_get().iter().all(|(_, open)| *open == 0),
		"checkpoint get ran with open tx(s): {:?}",
		spy.open_tx_on_get()
	);
	assert!(
		spy.open_tx_on_put().iter().all(|(_, open)| *open == 0),
		"checkpoint put_if_absent ran with open tx(s): {:?}",
		spy.open_tx_on_put()
	);
	assert!(
		guard1.transaction_active().await,
		"Guard must rejoin its Access transaction after mount_task_layer"
	);
	guard1.finish(Ok(())).await.unwrap();

	let child1_layer = rig.rows(rig.layer_of(reader1).await).await.layer;
	let child1_base = {
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		stint::version(&mut tx, child1_layer.base_version_id)
			.await
			.unwrap()
	};
	let child1_files = fold::load_base(
		&rig.store,
		"acme",
		&child1_base.digest,
		child1_base.manifest_bytes as u64,
	)
	.await
	.unwrap();
	for (path, content) in files {
		let rel = path.strip_prefix("work/").unwrap();
		assert_eq!(
			child1_files.get(rel),
			Some(&Digest::from_bytes(Sha256::digest(content).into())),
			"missing materialized file {rel}"
		);
	}

	// Second independent Work Queue item referencing the same feeder checkpoint:
	// all file/layout/manifest blobs are already in core_blobs, so no
	// put_if_absent should occur and no lock/tx should be held during get.
	let item2 = rig.task().await;
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		record_layer_source(&mut tx, "acme", item2, feeder)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}
	let (_reader2, run2) = admitted_reader_run(&federation, &rig, item2, &agent).await;
	let guard2 = Guard::begin(&federation, &run2).await.unwrap();
	let get_gate2 = spy.arm_get(checkpoint_digest);
	spy.reset_counts();

	timeout(TEST_TIMEOUT, async {
		let mut mount = Box::pin(guard2.mount_task_layer(&federation.store, "acme", true));
		tokio::select! {
			result = &mut mount => panic!("second mount finished before download gate: {result:?}"),
			() = get_gate2.entered.notified() => {}
		}
		assert_space_pod_layer_unlocked(&observer, &rig.scope, rig.space, feeder_layer).await;
		get_gate2.release.notify_one();
		mount.await.expect("second mount_task_layer must succeed");
	})
	.await
	.expect("second mount_task_layer timed out");
	guard2.finish(Ok(())).await.unwrap();

	let expected_skipped: HashSet<Digest> = files
		.iter()
		.map(|(_, content)| Digest::from_bytes(Sha256::digest(content).into()))
		.collect();
	let reuploaded: Vec<Digest> = spy
		.put_calls()
		.into_iter()
		.filter(|d| expected_skipped.contains(d))
		.collect();
	assert!(
		reuploaded.is_empty(),
		"re-materialization must not re-upload blobs already in core_blobs: {reuploaded:?}"
	);
	assert!(
		spy.open_tx_on_get().iter().all(|(_, open)| *open == 0),
		"re-materialization get ran with open tx(s): {:?}",
		spy.open_tx_on_get()
	);
}

#[rstest::rstest]
#[tokio::test]
async fn placement_retries_when_source_checkpoint_advances_during_materialization(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (url, _server) = ensure_stub_runner().await;
	let mut rig = MachineRig::new(&db, Some(&url)).await;
	rig.settings.capacity_bytes = 120 << 30;
	let raw_blobs = rig.store.capabilities.blob_store().await.unwrap();
	let spy = Arc::new(SpyBlobStore::new(raw_blobs.clone()));
	rig.enable_admission(spy.clone());
	let federation = db.federation(rig.store.clone()).bind_in_process();
	let agent = register_reader_agent(&federation).await;

	let feeder = rig.task().await;
	let (feeder_layer, feeder_placed) = rig.place(feeder).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(
		feeder_layer,
		observed(&feeder_placed, started("claim-feeder"), now),
		now,
	)
	.await;
	let v1_digest = save_checkpoint_blob(
		&rig,
		raw_blobs.as_ref(),
		feeder_layer,
		feeder_placed.fence.pod_id,
		feeder_placed.fence.task_generation.get() as i64,
		1,
		&[("work/shared/v1.txt", b"old checkpoint")],
	)
	.await;

	let item = rig.task().await;
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		record_layer_source(&mut tx, "acme", item, feeder)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}
	let (reader, run) = admitted_reader_run(&federation, &rig, item, &agent).await;
	let guard = Guard::begin(&federation, &run).await.unwrap();
	let gate = spy.arm_get(v1_digest);

	timeout(TEST_TIMEOUT, async {
		let mut mount = Box::pin(guard.mount_task_layer(&federation.store, "acme", true));
		tokio::select! {
			result = &mut mount => panic!("mount finished before gate: {result:?}"),
			() = gate.entered.notified() => {}
		}
		// Advance source checkpoint while placement holds no DB lock.
		save_checkpoint_blob(
			&rig,
			raw_blobs.as_ref(),
			feeder_layer,
			feeder_placed.fence.pod_id,
			feeder_placed.fence.task_generation.get() as i64,
			2,
			&[("work/shared/v2.txt", b"new checkpoint")],
		)
		.await;
		gate.release.notify_one();
		mount.await.expect("mount must retry and succeed with v2");
	})
	.await
	.expect("placement retry timed out");
	guard.finish(Ok(())).await.unwrap();

	let layer = rig.rows(rig.layer_of(reader).await).await.layer;
	let base = {
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		stint::version(&mut tx, layer.base_version_id)
			.await
			.unwrap()
	};
	let files = fold::load_base(&rig.store, "acme", &base.digest, base.manifest_bytes as u64)
		.await
		.unwrap();
	assert!(files.contains_key("shared/v2.txt"), "{files:?}");
	assert!(!files.contains_key("shared/v1.txt"), "{files:?}");
}

#[rstest::rstest]
#[tokio::test]
async fn stint_start_reads_checkpoint_and_restore_bytes_without_holding_locks(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (url, _server) = ensure_stub_runner().await;
	let mut rig = MachineRig::new(&db, Some(&url)).await;
	let raw_blobs = rig.store.capabilities.blob_store().await.unwrap();
	let spy = Arc::new(SpyBlobStore::new(raw_blobs.clone()));
	rig.store.capabilities = rig.store.capabilities.clone().with_blob_store(spy.clone());
	let observer = db.pool().await;

	// Case 1: stopped Layer with saved checkpoint & advanced Space Base -> effective_work out of tx.
	let task = rig.task().await;
	let (layer_id, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(layer_id, observed(&placed, started("claim-1"), now), now)
		.await;
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let mut rows = lifecycle::load(&mut tx, layer_id).await.unwrap().unwrap();
		rows.layer.has_volume = false;
		rows.layer.claim_uid = None;
		rows.layer.state = LayerState::Stowed.as_str().to_owned();
		let pod = rows.pod.as_mut().unwrap();
		pod.state = PodState::Stopped.as_str().to_owned();
		pod.lease_expires_at = None;
		pod.uid = None;
		pod.node = None;
		pod.ready = false;
		pod.ensured_at = None;
		TaskLayer::objects()
			.save_with_executor(&mut *tx, &rows.layer)
			.await
			.unwrap();
		TaskPod::objects()
			.save_with_executor(&mut *tx, rows.pod.as_ref().unwrap())
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}
	let file_data = b"effective work out of tx";
	let cp_digest = save_checkpoint_blob(
		&rig,
		raw_blobs.as_ref(),
		layer_id,
		placed.fence.pod_id,
		placed.fence.task_generation.get() as i64,
		1,
		&[("work/shared/eff.txt", file_data)],
	)
	.await;
	let file_digest = Digest::from_bytes(Sha256::digest(file_data).into());
	// Advance Space Base so stint::start_task must inspect saved checkpoint.
	{
		let other = b"space base advanced";
		let d = Digest::from_bytes(Sha256::digest(other).into());
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		bases::store_content(
			&rig.store,
			&mut tx,
			"acme",
			d,
			other.len() as u64,
			Box::pin(std::io::Cursor::new(other.to_vec())),
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		let next = SpaceBaseManifest::new([("other.txt".into(), d)].into()).unwrap();
		use aidash_application::scratch::space_base::SpaceBaseRepository;
		rig.store
			.publish(
				"acme",
				rig.space,
				Some(placed.base_manifest.parse().unwrap()),
				&next,
			)
			.await
			.unwrap();
	}
	let stint_id = rig.stint(task).await;
	let get_gate = spy.arm_get(cp_digest);
	let put_gate = spy.arm_put(file_digest);
	spy.reset_counts();

	timeout(TEST_TIMEOUT, async {
		let mut start = Box::pin(stint::start_task(&rig.store, task, "acme", stint_id));
		tokio::select! {
			result = &mut start => panic!("stint start finished before get gate: {result:?}"),
			() = get_gate.entered.notified() => {}
		}
		assert_space_pod_layer_unlocked(&observer, &rig.scope, rig.space, layer_id).await;
		get_gate.release.notify_one();

		tokio::select! {
			result = &mut start => panic!("stint start finished before put gate: {result:?}"),
			() = put_gate.entered.notified() => {}
		}
		assert_space_pod_layer_unlocked(&observer, &rig.scope, rig.space, layer_id).await;
		put_gate.release.notify_one();

		start.await.expect("stint start must succeed");
	})
	.await
	.expect("stint start timed out");

	assert!(
		spy.open_tx_on_get().iter().any(|(d, _)| *d == cp_digest),
		"expected checkpoint get for {cp_digest}"
	);
	assert!(
		spy.open_tx_on_get()
			.iter()
			.filter(|(d, _)| *d == cp_digest)
			.all(|(_, open)| *open == 0),
		"checkpoint get ran with open tx(s): {:?}",
		spy.open_tx_on_get()
	);
	assert!(
		spy.open_tx_on_put().iter().any(|(d, _)| *d == file_digest),
		"expected file put_if_absent for {file_digest}"
	);
	assert!(
		spy.open_tx_on_put()
			.iter()
			.filter(|(d, _)| *d == file_digest)
			.all(|(_, open)| *open == 0),
		"checkpoint file put_if_absent ran with open tx(s): {:?}",
		spy.open_tx_on_put()
	);
	let after = rig.rows(layer_id).await.layer;
	assert_eq!(after.last_stint_id, Some(stint_id));

	// Case 2: volume-free Layer with stint_delta checkpoint digest and no saved
	// copy -> compute_restore_bytes must download and parse tar out of tx.
	let task2 = rig.task().await;
	let (layer2_id, _placed2) = rig.place(task2).await;
	let delta_data = b"restore bytes measured out of tx";
	let delta_tar = tar(&[("work/shared/delta.txt", delta_data)]);
	let delta_digest = Digest::from_bytes(Sha256::digest(&delta_tar).into());
	let delta_size = delta_tar.len() as u64;
	raw_blobs
		.put_if_absent(
			"acme",
			delta_digest,
			delta_size,
			Box::pin(std::io::Cursor::new(delta_tar)),
		)
		.await
		.unwrap();
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		bases::register_content(&rig.store, &mut tx, "acme", delta_digest, delta_size)
			.await
			.unwrap();
		let mut rows = lifecycle::load(&mut tx, layer2_id).await.unwrap().unwrap();
		rows.layer.has_volume = false;
		rows.layer.claim_uid = None;
		rows.layer.state = LayerState::Stowed.as_str().to_owned();
		rows.layer.stint_delta = Some(delta_digest.to_string());
		rows.layer.restore_bytes = None;
		let pod = rows.pod.as_mut().unwrap();
		pod.state = PodState::Stopped.as_str().to_owned();
		pod.lease_expires_at = None;
		pod.uid = None;
		pod.node = None;
		pod.ready = false;
		pod.ensured_at = None;
		TaskLayer::objects()
			.save_with_executor(&mut *tx, &rows.layer)
			.await
			.unwrap();
		TaskPod::objects()
			.save_with_executor(&mut *tx, rows.pod.as_ref().unwrap())
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}
	// Advance Space Base again so stint::start_task enters the rebase branch.
	{
		let other2 = b"space base advanced again";
		let d2 = Digest::from_bytes(Sha256::digest(other2).into());
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let current_base = base(&rig.store, &mut tx, "acme", rig.space).await.unwrap();
		bases::store_content(
			&rig.store,
			&mut tx,
			"acme",
			d2,
			other2.len() as u64,
			Box::pin(std::io::Cursor::new(other2.to_vec())),
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		let next = SpaceBaseManifest::new([("other2.txt".into(), d2)].into()).unwrap();
		use aidash_application::scratch::space_base::SpaceBaseRepository;
		rig.store
			.publish(
				"acme",
				rig.space,
				Some(current_base.digest.parse().unwrap()),
				&next,
			)
			.await
			.unwrap();
	}
	let stint2 = rig.stint(task2).await;
	let delta_gate = spy.arm_get(delta_digest);
	spy.reset_counts();

	timeout(TEST_TIMEOUT, async {
		let mut start = Box::pin(stint::start_task(&rig.store, task2, "acme", stint2));
		tokio::select! {
			result = &mut start => panic!("stint start 2 finished before get gate: {result:?}"),
			() = delta_gate.entered.notified() => {}
		}
		assert_space_pod_layer_unlocked(&observer, &rig.scope, rig.space, layer2_id).await;
		delta_gate.release.notify_one();
		start.await.expect("stint start 2 must succeed");
	})
	.await
	.expect("stint start 2 timed out");

	assert!(
		spy.open_tx_on_get().iter().any(|(d, _)| *d == delta_digest),
		"expected delta checkpoint get for {delta_digest}"
	);
	assert!(
		spy.open_tx_on_get()
			.iter()
			.filter(|(d, _)| *d == delta_digest)
			.all(|(_, open)| *open == 0),
		"delta checkpoint get ran with open tx(s): {:?}",
		spy.open_tx_on_get()
	);
	let after2 = rig.rows(layer2_id).await.layer;
	assert_eq!(after2.last_stint_id, Some(stint2));
	assert_eq!(after2.restore_bytes, Some(delta_data.len() as i64));
}
