//! ADR 0209 Q38 tests: waiting team participants release safe Pod/PVC resources
//! under capacity pressure while preserving Task Layers and live processes, and
//! resume seamlessly with or without reopening a Pod.
use super::{final_completion::running, *};
use crate::apps::execution::models::RunInput;
use crate::apps::execution::models::task_pods::LayerCheckpoint;
use aidash_application::tenancy::TenancyScope;
use aidash_domain::capabilities::Digest;
use aidash_domain::deliverable::Completion;
use aidash_domain::scratch::space_base::SpaceBaseManifest;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
use serde_json::{Value, json};
use sha2::Sha256;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::sync::{Notify, oneshot};
use tokio::task::JoinSet;

mod contention;
mod finalization;
mod placement;

#[derive(Default)]
struct StubState {
	largest_free_bytes: Option<u64>,
	// The first capacity refresh after a confirmed purge. The test supplies
	// the new reading only once the competing transaction has the Space.
	after_delete: Option<oneshot::Sender<oneshot::Sender<u64>>>,
	quiescent: bool,
	defer_first_delete: bool,
	archive_ids: Vec<Value>,
	live_blocked_pods: Vec<Uuid>,
	live_blocked_on_pods: Vec<Uuid>,
	layer_gone_pods: Vec<Uuid>,
	deleted_spaces: Vec<String>,
	calls: Vec<String>,
	files: BTreeMap<String, Vec<u8>>,
	pause_manifest: bool,
	checkpoint_gate: Option<(Arc<Notify>, Arc<Notify>)>,
	manifest_entered: Option<Arc<Notify>>,
	manifest_release: Option<Arc<Notify>>,
}

async fn start_stub_runner(state: Arc<Mutex<StubState>>) -> (String, JoinSet<()>) {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	let mut server = JoinSet::new();
	server.spawn(async move {
		let mut connections = JoinSet::new();
		loop {
			while let Some(result) = connections.try_join_next() {
				result.unwrap();
			}
			let Ok((mut stream, _)) = listener.accept().await else {
				break;
			};
			let state = state.clone();
			connections.spawn(async move {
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
				let route = if path == "/v2/storage-capacity" {
					"storage-capacity".to_owned()
				} else {
					path.splitn(5, '/').nth(4).unwrap_or_default().to_owned()
				};

				let (pause, entered, release) = {
					let mut s = state.lock().unwrap();
					s.calls.push(route.clone());
					if route == "layer/checkpoint"
						&& body["inspect_only"] != true
						&& let Some((entered, release)) = s.checkpoint_gate.take()
					{
						(true, Some(entered), Some(release))
					} else if route == "layer/manifest" && s.pause_manifest {
						s.pause_manifest = false;
						(true, s.manifest_entered.clone(), s.manifest_release.clone())
					} else {
						(false, None, None)
					}
				};
				if pause {
					if let Some(n) = entered {
						n.notify_one();
					}
					if let Some(n) = release {
						n.notified().await;
					}
				}

				let refresh = {
					let mut s = state.lock().unwrap();
					if route == "storage-capacity" && !s.deleted_spaces.is_empty() {
						s.after_delete.take()
					} else {
						None
					}
				};
				if let Some(refresh) = refresh {
					let (reply, reading) = oneshot::channel();
					if refresh.send(reply).is_err() {
						return;
					}
					let Ok(free) = reading.await else { return };
					state.lock().unwrap().largest_free_bytes = Some(free);
				}

				let mut status = "200 OK";
				let reply = {
					let mut s = state.lock().unwrap();
					match route.as_str() {
						"storage-capacity" => json!({"largest_free_bytes": s.largest_free_bytes}),
						"layer/quiesce" => {
							let pod_id = body["placement"]["pod_id"]
								.as_str()
								.and_then(|v| Uuid::parse_str(v).ok());
							let blocked = !s.quiescent
								|| pod_id.is_some_and(|id| s.live_blocked_on_pods.contains(&id));
							if blocked && let Some(id) = pod_id {
								s.live_blocked_pods.push(id);
							}
							json!({"quiescent": !blocked})
						}
						"layer/checkpoint" if body["inspect_only"] == true => {
							json!({"claim":"original","data":null,"marker":null,"verified":false})
						}
						"layer/checkpoint" if pause => json!({"local": false}),
						"layer/checkpoint" => {
							s.archive_ids.push(body["stint_id"].clone());
							json!({"local": true, "digest": "a".repeat(64)})
						}
						"layer/manifest" => {
							let gone = body["placement"]["pod_id"]
								.as_str()
								.and_then(|v| Uuid::parse_str(v).ok())
								.is_some_and(|id| s.layer_gone_pods.contains(&id));
							if gone {
								status = "409 Conflict";
								json!({
									"code": "layer_gone",
									"message": "Task Layer volume no longer exists"
								})
							} else {
								let mut offset: u64 = 0;
								let mut entries = Vec::new();
								for (p, bytes) in &s.files {
									let size = bytes.len() as u64;
									entries.push(json!({
										"path": p,
										"kind": "file",
										"offset": offset,
										"size": size,
										"metadata": {}
									}));
									offset += size;
								}
								json!({"entries": entries, "next": null})
							}
						}
						"layer/read" => {
							let offset = body["offset"].as_u64().unwrap_or(0) as usize;
							let limit = body["limit"].as_u64().unwrap_or(0) as usize;
							let mut combined = Vec::new();
							for bytes in s.files.values() {
								combined.extend_from_slice(bytes);
							}
							let end = combined.len().min(offset.saturating_add(limit));
							let slice = &combined[offset.min(end)..end];
							json!({"data": STANDARD.encode(slice)})
						}
						"layer/release" => json!({"released": true}),
						"pods/delete" if std::mem::take(&mut s.defer_first_delete) => {
							status = "409 Conflict";
							json!({"code":"purge_unconfirmed", "message":"Waiting for the original PV"})
						}
						"pods/delete" => {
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
					"HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{payload}",
					payload.len()
				);
				let _ = stream.write_all(response.as_bytes()).await;
				let _ = stream.shutdown().await;
			});
		}
	});
	(url, server)
}

fn pending_for_phase(phase: &str) -> Value {
	use aidash_domain::run_state::{
		ReadyState, ResumeState, RunState, ThinkingState, WaitingState, encode,
	};
	let state = match phase {
		"READY" => RunState::Ready(ReadyState::default()),
		"THINKING" => RunState::Thinking(ThinkingState::default()),
		"TOOL_CALL" => RunState::ToolCall(Box::default()),
		"WAITING" => RunState::Waiting(Box::new(WaitingState::TaskWait {
			wake_at: Utc::now() + chrono::Duration::minutes(30),
			cursor: 0,
			resume: ResumeState::Ready(ReadyState::default()),
		})),
		other => panic!("unsupported test run phase {other}"),
	};
	encode(&state, &Default::default()).unwrap()
}

struct Rig {
	_server: JoinSet<()>,
	store: Store,
	scope: TenancyScope,
	thread_id: Uuid,
	node: aidash_domain::nodes::NodeName,
	space: Uuid,
	settings: ExecutionPodSettings,
	runner: Arc<Mutex<StubState>>,
	_blobs: tempfile::TempDir,
	_transport: aidash_integrations::runner::fixture::Fixture,
}

impl Rig {
	async fn new(db: &DatabaseFixture, runner_state: StubState) -> Self {
		Self::with_connection(db, runner_state, db.connection.clone()).await
	}

	async fn with_connection(
		db: &DatabaseFixture,
		runner_state: StubState,
		connection: reinhardt::db::backends::DatabaseConnection,
	) -> Self {
		let runner = Arc::new(Mutex::new(runner_state));
		let (endpoint, server) = start_stub_runner(runner.clone()).await;
		let transport = aidash_integrations::runner::fixture::Fixture::new(&endpoint).await;
		db.tenant("acme").await;
		let mut store = Store::from_pool(
			connection.into_postgres().unwrap(),
			DeploymentId::parse("aidash://wait-release").unwrap(),
		)
		.await
		.unwrap();
		let blobs = tempfile::tempdir().unwrap();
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
		profile.storage = blobs.path().join("storage");
		store.capabilities = crate::capabilities::Runtime::new(profile)
			.unwrap()
			.with_blob_store(Arc::new(
				aidash_integrations::blob_store::LocalBlobStore::new(blobs.path()).unwrap(),
			))
			.with_runner_tls(transport.tls());
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let thread = store
			.create_thread(&scope, "alice", "Wait Release")
			.await
			.unwrap();
		let space = thread.scratch_space_id;
		let settings = ExecutionPodSettings {
			fallback_images: Vec::new(),
			command_slots: 8,
			scratch_space_id: space.to_string(),
			image: format!("host/image@sha256:{}", "a".repeat(64)),
			cpu: 1,
			cpu_millis: None,
			task_capacity: None,
			task_reservation: Default::default(),
			memory_bytes: 2 << 30,
			// Fits exactly 1 default Pod (20 GiB).
			capacity_bytes: 20 << 30,
			docker_enabled: false,
			tenant_id: Some("acme".into()),
		};
		Self {
			_server: server,
			store,
			scope,
			thread_id: thread.id,
			node: thread.node,
			space,
			settings,
			runner,
			_blobs: blobs,
			_transport: transport,
		}
	}

	async fn insert_run(
		&self,
		task_id: Uuid,
		agent_id: &str,
		phase: &str,
		lease_owner: Option<Uuid>,
	) -> Uuid {
		self.insert_run_in(self.thread_id, task_id, agent_id, phase, lease_owner)
			.await
	}

	async fn insert_run_in(
		&self,
		thread_id: Uuid,
		task_id: Uuid,
		agent_id: &str,
		phase: &str,
		lease_owner: Option<Uuid>,
	) -> Uuid {
		self.insert_at_home(
			thread_id,
			task_id,
			agent_id,
			phase,
			lease_owner,
			format!("{}/{}", self.store.deployment, self.node),
		)
		.await
	}

	async fn insert_at_home(
		&self,
		thread_id: Uuid,
		task_id: Uuid,
		agent_id: &str,
		phase: &str,
		lease_owner: Option<Uuid>,
		home_node: String,
	) -> Uuid {
		let run_id = Uuid::new_v4();
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		crate::database::native::query(
			&Query::insert()
				.into_table(Alias::new("task_executions"))
				.columns([
					Alias::new("id"),
					Alias::new("tenant"),
					Alias::new("task_id"),
					Alias::new("thread_id"),
					Alias::new("node"),
					Alias::new("home_node"),
					Alias::new("agent_id"),
					Alias::new("agent_version"),
					Alias::new("phase"),
					Alias::new("control"),
					Alias::new("pending"),
					Alias::new("lease_owner"),
					Alias::new("lease_until"),
				])
				.values_panic([
					Expr::value(run_id),
					Expr::value("acme"),
					Expr::value(task_id),
					Expr::value(thread_id),
					Expr::value(self.node.as_str()),
					Expr::value(home_node),
					Expr::value(agent_id),
					Expr::value("1"),
					Expr::value(phase),
					Expr::value("ACTIVE"),
					Expr::value(pending_for_phase(phase)),
					Expr::value(lease_owner),
					Expr::value(lease_owner.map(|_| Utc::now() + chrono::Duration::minutes(5))),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		run_id
	}

	async fn stint(&self, tx: &mut crate::database::native::Transaction, run_id: Uuid) -> Uuid {
		let stint_id = Uuid::new_v4();
		let now = Utc::now();
		crate::database::native::query(
			&Query::insert()
				.into_table(Alias::new("stints"))
				.columns([
					Alias::new("id"),
					Alias::new("tenant"),
					Alias::new("run_id"),
					Alias::new("agent_id"),
					Alias::new("agent_version"),
					Alias::new("node"),
					Alias::new("started_at"),
					Alias::new("ended_at"),
					Alias::new("end_reason"),
				])
				.values_panic([
					Expr::value(stint_id),
					Expr::value("acme"),
					Expr::value(run_id),
					Expr::value("reader"),
					Expr::value("1"),
					Expr::value(self.node.as_str()),
					Expr::value(now),
					Expr::value(now),
					Expr::value("task_wait"),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut **tx)
		.await
		.unwrap();
		stint_id
	}

	async fn place_task(&self, task_id: Uuid) -> Option<TaskPlacement> {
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
		.unwrap();
		tx.commit().await.unwrap();
		placed
	}
}

async fn pending_checkpoint(
	rig: &Rig,
	reader_run: Uuid,
	reader_pod: &TaskPlacement,
) -> LayerCheckpoint {
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let stint_id = rig.stint(&mut tx, reader_run).await;
	let now = Utc::now();
	let cp = LayerCheckpoint::build()
		.id(stint_id)
		.tenant("acme")
		.scratch_space_id(rig.space)
		.layer(reader_pod.layer_id)
		.pod_id(reader_pod.fence.pod_id)
		.pod_generation(1)
		.task_generation(1)
		.ended_at(now)
		.retry_at(now)
		.state("pending")
		.digest(None)
		.finish();
	LayerCheckpoint::objects()
		.insert_with_executor(&mut *tx, &cp)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	cp
}

#[rstest::rstest]
#[tokio::test]
async fn checkpoint_pass_advances_one_due_waiter_beyond_a_failing_backlog(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let mut rig = Rig::new(&db, StubState::default()).await;
	rig.settings.capacity_bytes = 200 << 30;
	rig.settings.cpu = 8;
	rig.settings.memory_bytes = 16 << 30;
	let now = Utc::now();
	let mut events = Vec::new();
	// One failing global head, one other background save, one waiter in
	// backoff and two eligible waiters. Only the first eligible waiter may advance.
	for (index, minutes) in [-30, -29, 30, -20, -19].into_iter().enumerate() {
		let task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
		let run = rig.insert_run(task.id, "reader", "TOOL_CALL", None).await;
		let pod = rig.place_task(task.id).await.unwrap();
		let mut event = pending_checkpoint(&rig, run, &pod).await;
		event.retry_at = now + chrono::Duration::minutes(minutes);
		if index > 0 {
			event.state = "uploaded".into();
			event.digest = Some("a".repeat(64));
		}
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		LayerCheckpoint::objects()
			.save_with_executor(&mut *tx, &event)
			.await
			.unwrap();
		if index >= 2 {
			waits::record(
				&mut tx,
				"acme",
				rig.space,
				task.id,
				&rig.settings,
				None,
				waits::WaitKind::Checkpoint,
			)
			.await
			.unwrap();
		}
		tx.commit().await.unwrap();
		events.push(event);
	}

	// The stub omits the pending archive's size. The failed global attempt
	// must keep its retry and still leave the waiter its own delivery turn.
	let failure = checkpoints::deliver(&rig.store).await.unwrap_err();
	assert!(
		matches!(&failure, Error::Json(error) if error.to_string().contains("missing field `bytes`")),
		"{failure:?}"
	);
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let rows = LayerCheckpoint::objects()
		.filter(LayerCheckpoint::field_scratch_space_id().eq(rig.space))
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	let saved = |i: usize| rows.iter().find(|row| row.id == events[i].id).unwrap();
	assert_eq!(saved(0).state, "pending");
	assert!(saved(0).retry_at > now);
	assert_eq!(saved(1).state, "uploaded");
	assert_eq!(saved(2).state, "uploaded");
	assert!(saved(2).retry_at > now + chrono::Duration::minutes(29));
	assert_eq!(saved(3).state, "saved");
	assert_eq!(saved(4).state, "uploaded");
	tx.commit().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn pending_checkpoint_retries_without_capacity_pressure(#[future] database: DatabaseFixture) {
	use crate::apps::execution::repositories::{operations::pods, work_queue_signals};
	let db = database.await;
	let rig = Rig::new(&db, StubState::default()).await;
	let conductor = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let inbox = rig
		.insert_run(
			conductor.id,
			aidash_domain::tool::conductor::ID,
			"WAITING",
			None,
		)
		.await;
	let reader = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let run = rig.insert_run(reader.id, "reader", "TOOL_CALL", None).await;
	let pod = rig.place_task(reader.id).await.unwrap();
	let mut checkpoint = pending_checkpoint(&rig, run, &pod).await;
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	work_queue_signals::mark_work_queue_item(&mut tx, "acme", reader.id)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	let err = pods::test_placement(&rig.store, rig.space, run, reader.id)
		.await
		.unwrap_err();
	assert!(
		matches!(&err, Error::TaskPodCapacityPending(wait) if wait.reason.contains("checkpoint")),
		"{err:?}"
	);
	super::super::wait_release::maintain(&rig.store)
		.await
		.unwrap();
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let notices = RunInput::objects()
		.filter(RunInput::field_run_id().eq(inbox))
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	assert!(
		notices.is_empty(),
		"unexpected Conductor capacity notifications: {}",
		notices.len()
	);
	let now = Utc::now();
	let signals = work_queue_signals::queue_signals(
		&mut tx,
		"acme",
		&[reader.id],
		now - chrono::Duration::minutes(1),
		now,
	)
	.await
	.unwrap();
	assert!(!signals.capacity_waiting);
	checkpoint.state = "uploaded".into();
	checkpoint.digest = Some("a".repeat(64));
	LayerCheckpoint::objects()
		.save_with_executor(&mut *tx, &checkpoint)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(rig.place_task(reader.id).await.unwrap().fence, pod.fence);
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let wait = crate::database::native::query_scalar::<String>(
		&Query::select()
			.column("kind")
			.from("execution_task_capacity_waits")
			.and_where(Expr::col("task_id").eq(Expr::value(reader.id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(&mut *tx)
	.await
	.unwrap();
	assert_eq!(wait, None);
}

#[rstest::rstest]
#[tokio::test]
async fn waiting_holder_releases_preserves_layer_and_folds_on_podless_completion(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(
		&db,
		StubState {
			quiescent: true,
			defer_first_delete: true,
			files: BTreeMap::from([
				(
					"work/shared/reader.txt".into(),
					b"drafted by reader\n".to_vec(),
				),
				("tmp/tool.cache".into(), b"non-work state\n".to_vec()),
			]),
			..Default::default()
		},
	)
	.await;

	let reader = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let reviewer = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let reader_run = rig.insert_run(reader.id, "reader", "WAITING", None).await;
	let _reviewer_run = rig
		.insert_run(reviewer.id, "reviewer", "THINKING", Some(Uuid::new_v4()))
		.await;

	let reader_pod = rig.place_task(reader.id).await.expect("reader placed");
	// Insert a pending checkpoint to verify release cleans it up without blocking or stranding.
	pending_checkpoint(&rig, reader_run, &reader_pod).await;

	assert!(rig.place_task(reviewer.id).await.is_none());
	let deferred = super::super::wait_release::release_for_capacity(
		&rig.store,
		"acme",
		rig.space,
		reviewer.id,
		false,
		Some(&rig.settings),
	)
	.await;
	assert!(matches!(deferred, Err(Error::Runner(_))));
	{
		let state = rig.runner.lock().unwrap();
		assert!(state.deleted_spaces.is_empty());
		assert!(!state.calls.iter().any(|route| route == "layer/release"));
		assert_eq!(state.archive_ids.len(), 1);
	}
	let outcome = super::super::wait_release::release_for_capacity(
		&rig.store,
		"acme",
		rig.space,
		reviewer.id,
		false,
		Some(&rig.settings),
	)
	.await
	.unwrap();
	assert!(outcome.released_any);
	assert!(outcome.live_blocked.is_empty());

	{
		let state = rig.runner.lock().unwrap();
		assert_eq!(state.archive_ids.len(), 2);
		assert!(state.archive_ids[0].is_string());
		assert_eq!(state.archive_ids[0], state.archive_ids[1]);
		assert_eq!(
			state.calls.iter().filter(|r| *r == "layer/release").count(),
			1
		);
		assert!(
			state
				.calls
				.iter()
				.rposition(|r| r == "pods/delete")
				.unwrap() < state
				.calls
				.iter()
				.position(|r| r == "layer/release")
				.unwrap()
		);
	}
	// Reviewer can now claim the 1-Pod Scratch Space.
	assert!(rig.place_task(reviewer.id).await.is_some());

	// Reader's TaskPod and pending checkpoint are deleted, while its TaskLayer is preserved.
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		assert!(
			TaskPod::objects()
				.filter(TaskPod::field_task_id().eq(Some(reader.id)))
				.all_with_executor(&mut *tx)
				.await
				.unwrap()
				.is_empty()
		);
		assert!(
			LayerCheckpoint::objects()
				.filter(LayerCheckpoint::field_layer_id().eq(reader_pod.layer_id))
				.all_with_executor(&mut *tx)
				.await
				.unwrap()
				.is_empty()
		);
		let layer = TaskLayer::objects()
			.filter(TaskLayer::field_id().eq(reader_pod.layer_id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		assert!(layer.released_at.is_some());
		assert!(layer.inherited_version_id.is_some());
		assert!(layer.inherited_snapshot.is_some());
		assert!(layer.patch_version_id.is_some());
		assert!(layer.boot_patch.is_some());
	}

	// Reader resumes and finishes WITHOUT opening a second Pod: fold::complete still folds
	// `work/shared/reader.txt` into the Space Base!
	rig.store
		.complete_from_run(
			&rig.scope,
			reader.id,
			"alice",
			"complete-reader-no-pod",
			&Completion::new(reader.id, "complete-reader-no-pod", "done".into(), None),
			Default::default(),
			None,
			&[],
		)
		.await
		.unwrap();

	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let current = base(&rig.store, &mut tx, "acme", rig.space).await.unwrap();
	let files = fold::load_base(
		&rig.store,
		"acme",
		&current.digest,
		current.manifest_bytes as u64,
	)
	.await
	.unwrap();
	assert!(
		files.contains_key("shared/reader.txt"),
		"expected work/shared/reader.txt to fold even without reopening a Pod: {files:?}"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn released_layer_rebases_cleanly_at_next_stint_and_replaces_pod(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(
		&db,
		StubState {
			quiescent: true,
			files: BTreeMap::from([("work/prewait.txt".into(), b"reader edit\n".to_vec())]),
			..Default::default()
		},
	)
	.await;

	let reader = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let _reader_run = rig.insert_run(reader.id, "reader", "WAITING", None).await;
	let reader_pod = rig.place_task(reader.id).await.unwrap();

	let outcome = super::super::wait_release::release_for_capacity(
		&rig.store,
		"acme",
		rig.space,
		Uuid::new_v4(),
		false,
		Some(&rig.settings),
	)
	.await
	.unwrap();
	assert!(outcome.released_any);

	// Advance Space Base while Reader's TaskPod is released.
	let new_digest = {
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let old = base(&rig.store, &mut tx, "acme", rig.space).await.unwrap();
		let d = aidash_domain::capabilities::Digest::from_bytes(
			<sha2::Sha256 as sha2::Digest>::digest(b"from base").into(),
		);
		bases::store_content(
			&rig.store,
			&mut tx,
			"acme",
			d,
			9,
			Box::pin(std::io::Cursor::new(b"from base".to_vec())),
		)
		.await
		.unwrap();
		let mut next = fold::load_base(&rig.store, "acme", &old.digest, old.manifest_bytes as u64)
			.await
			.unwrap();
		next.insert("base-added.txt".into(), d);
		let v = bases::replace(
			&rig.store,
			&mut tx,
			"acme",
			rig.space,
			Some(old),
			&aidash_domain::scratch::space_base::SpaceBaseManifest::new(next).unwrap(),
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		v.id
	};

	// Reader wakes into a new stint BEFORE opening a Pod: stint::start_task rebases DB state.
	stint::start_task(&rig.store, reader.id, "acme", Uuid::new_v4())
		.await
		.unwrap();

	let resumed = rig.place_task(reader.id).await.expect("resumed Pod placed");
	assert_eq!(resumed.layer_id, reader_pod.layer_id);
	assert_ne!(resumed.fence.pod_id, reader_pod.fence.pod_id);
	assert!(resumed.inherited.is_some());
	assert!(resumed.patch.is_some());

	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let layer = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(resumed.layer_id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert!(layer.released_at.is_none());
	assert_eq!(layer.space_ancestor_id, Some(new_digest));
	let recovered = fold::recovered_version(&rig.store, &mut tx, "acme", rig.space, &layer)
		.await
		.unwrap()
		.unwrap();
	let recovered_files = fold::load_base(
		&rig.store,
		"acme",
		&recovered.digest,
		recovered.manifest_bytes as u64,
	)
	.await
	.unwrap();
	assert!(recovered_files.contains_key("prewait.txt"));
	assert!(recovered_files.contains_key("base-added.txt"));
}

#[rstest::rstest]
#[tokio::test]
async fn waiting_release_skips_a_run_locked_by_a_worker(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(
		&db,
		StubState {
			quiescent: true,
			..Default::default()
		},
	)
	.await;
	let reader = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let reviewer = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	// A different Home can have an older eligible Run for the same Task.
	// Skipping inside the ordered history would wrongly quiesce the Pod.
	rig.insert_at_home(
		rig.thread_id,
		reader.id,
		"old-reader",
		"WAITING",
		None,
		format!("aidash://previous/{}", rig.node),
	)
	.await;
	let run = rig.insert_run(reader.id, "reader", "WAITING", None).await;
	let _reviewer = rig
		.insert_run(reviewer.id, "reviewer", "THINKING", Some(Uuid::new_v4()))
		.await;
	rig.place_task(reader.id).await.expect("reader placed");
	let mut worker = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	crate::database::native::query(
		&Query::select()
			.column("id")
			.from("task_executions")
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.lock(reinhardt::query::LockType::Update)
			.to_string(PostgresQueryBuilder),
	)
	.fetch_optional(&mut *worker)
	.await
	.unwrap()
	.expect("the worker holds the reader Run");
	let release = || {
		super::super::wait_release::release_for_capacity(
			&rig.store,
			"acme",
			rig.space,
			reviewer.id,
			false,
			Some(&rig.settings),
		)
	};
	let skipped = tokio::time::timeout(std::time::Duration::from_secs(5), release())
		.await
		.expect("release must not wait for the worker lock")
		.unwrap();
	assert!(skipped.contended);
	assert!(!skipped.released_any);
	assert!(skipped.live_blocked.is_empty());
	assert!(rig.runner.lock().unwrap().deleted_spaces.is_empty());
	worker.commit().await.unwrap();
	assert!(release().await.unwrap().released_any);
}

#[rstest::rstest]
#[tokio::test]
async fn live_process_blocks_release_identifies_holder_and_notifies_conductor_once(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(
		&db,
		StubState {
			quiescent: false,
			..Default::default()
		},
	)
	.await;

	let conductor_task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let conductor_run = rig
		.insert_run(
			conductor_task.id,
			aidash_domain::tool::conductor::ID,
			"WAITING",
			None,
		)
		.await;
	let reader = running(
		&rig.store,
		&rig.scope,
		rig.thread_id,
		Some(conductor_task.id),
	)
	.await;
	let reviewer = running(
		&rig.store,
		&rig.scope,
		rig.thread_id,
		Some(conductor_task.id),
	)
	.await;
	let _reader_run = rig.insert_run(reader.id, "reader", "WAITING", None).await;
	let _reviewer_run = rig
		.insert_run(reviewer.id, "reviewer", "THINKING", Some(Uuid::new_v4()))
		.await;

	let _reader_pod = rig.place_task(reader.id).await.unwrap();
	let outcome = super::super::wait_release::release_for_capacity(
		&rig.store,
		"acme",
		rig.space,
		reviewer.id,
		false,
		Some(&rig.settings),
	)
	.await
	.unwrap();
	assert!(!outcome.released_any);
	assert!(outcome.live_blocked.contains(&reader.id));
	assert!(rig.runner.lock().unwrap().deleted_spaces.is_empty());

	// Both Scratch Space wait recording and Cluster wait recording name live process + Card + Task.
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let space_wait = waits::record_with_live(
			&mut tx,
			"acme",
			rig.space,
			reviewer.id,
			&rig.settings,
			None,
			waits::WaitKind::Budget,
			&outcome.live_blocked,
		)
		.await
		.unwrap();
		assert!(space_wait.reason.contains(&reader.id.to_string()[..8]));
		assert!(space_wait.reason.contains(&rig.thread_id.to_string()));
		assert!(space_wait.reason.contains("live process prevents release"));

		let cluster_wait = waits::record_with_live(
			&mut tx,
			"acme",
			rig.space,
			reviewer.id,
			&rig.settings,
			Some("Pod admission pending in cluster.".into()),
			waits::WaitKind::Cluster,
			&outcome.live_blocked,
		)
		.await
		.unwrap();
		assert!(
			cluster_wait
				.reason
				.contains("Pod admission pending in cluster.")
		);
		assert!(
			cluster_wait
				.reason
				.contains("live process prevents release")
		);
		tx.commit().await.unwrap();
	}

	// Notify twice in the same wait episode -> exactly one Conductor input emitted.
	super::super::wait_release::notify_unresolvable(
		&rig.store,
		"acme",
		rig.space,
		reviewer.id,
		&outcome.live_blocked,
		false,
	)
	.await
	.unwrap();
	super::super::wait_release::notify_unresolvable(
		&rig.store,
		"acme",
		rig.space,
		reviewer.id,
		&outcome.live_blocked,
		false,
	)
	.await
	.unwrap();

	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let notices: Vec<_> = RunInput::objects()
		.filter(RunInput::field_run_id().eq(conductor_run))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.into_iter()
		.filter(|input| {
			input
				.idempotency_key
				.starts_with(aidash_domain::run_input::TEAM_NOTICE_PREFIX)
		})
		.collect();
	assert_eq!(notices.len(), 1);
	assert!(notices[0].content.contains("live process prevents release"));
}

#[rstest::rstest]
#[tokio::test]
async fn concurrent_wake_during_snapshot_aborts_release_without_deleting_pod(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let entered = Arc::new(Notify::new());
	let release = Arc::new(Notify::new());
	let rig = Rig::new(
		&db,
		StubState {
			quiescent: true,
			files: BTreeMap::from([("work/inprogress.txt".into(), b"keep\n".to_vec())]),
			defer_first_delete: true,
			manifest_entered: Some(entered.clone()),
			manifest_release: Some(release.clone()),
			..Default::default()
		},
	)
	.await;

	let reader = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let reviewer = running(&rig.store, &rig.scope, rig.thread_id, Some(reader.id)).await;
	let reader_run = rig.insert_run(reader.id, "reader", "WAITING", None).await;
	let _reader_pod = rig.place_task(reader.id).await.unwrap();

	// The first delete can remove the PVC before the PV disappears.
	let deferred = super::super::wait_release::release_for_capacity(
		&rig.store,
		"acme",
		rig.space,
		reviewer.id,
		false,
		Some(&rig.settings),
	)
	.await;
	assert!(matches!(deferred, Err(Error::Runner(_))));
	rig.runner.lock().unwrap().pause_manifest = true;

	let store = rig.store.clone();
	let space = rig.space;
	let settings = rig.settings.clone();
	let reviewer_id = reviewer.id;
	let task = tokio::spawn(async move {
		super::super::wait_release::release_for_capacity(
			&store,
			"acme",
			space,
			reviewer_id,
			false,
			Some(&settings),
		)
		.await
		.unwrap()
	});

	// Wait until Phase 2-4 is outside lock_space reading the Snapshot manifest.
	entered.notified().await;
	// Reader concurrently wakes up into TOOL_CALL with an active worker lease.
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		crate::database::native::query(
			&Query::update()
				.table("task_executions")
				.value("phase", "TOOL_CALL")
				.value("pending", pending_for_phase("TOOL_CALL"))
				.value("lease_owner", Uuid::new_v4())
				.value("lease_until", Utc::now() + chrono::Duration::minutes(5))
				.and_where(Expr::col("id").eq(Expr::value(reader_run)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	release.notify_one();

	let outcome = task.await.unwrap();
	assert!(!outcome.released_any);
	{
		let state = rig.runner.lock().unwrap();
		assert!(state.deleted_spaces.is_empty());
		assert_eq!(state.archive_ids.len(), 2);
		assert_eq!(state.archive_ids[0], state.archive_ids[1]);
		assert!(!state.calls.iter().any(|route| route == "layer/release"));
	}

	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let pods = TaskPod::objects()
		.filter(TaskPod::field_task_id().eq(Some(reader.id)))
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	assert_eq!(pods.len(), 1);
	let layer = TaskLayer::objects()
		.filter(TaskLayer::field_task_id().eq(reader.id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert!(layer.released_at.is_none());
	assert!(
		SpaceBaseVersion::objects()
			.filter(SpaceBaseVersion::field_scratch_space_id().eq(rig.space))
			.filter(SpaceBaseVersion::field_is_current().eq(false))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.is_empty(),
		"aborted release must not leave an orphaned SpaceBaseVersion"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn concurrent_resume_and_rewait_during_snapshot_aborts_release(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let entered = Arc::new(Notify::new());
	let release = Arc::new(Notify::new());
	let rig = Rig::new(
		&db,
		StubState {
			quiescent: true,
			files: BTreeMap::from([("work/inprogress.txt".into(), b"keep\n".to_vec())]),
			pause_manifest: true,
			manifest_entered: Some(entered.clone()),
			manifest_release: Some(release.clone()),
			..Default::default()
		},
	)
	.await;

	let reader = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let reviewer = running(&rig.store, &rig.scope, rig.thread_id, Some(reader.id)).await;
	let reader_run = rig.insert_run(reader.id, "reader", "WAITING", None).await;
	let _reader_pod = rig.place_task(reader.id).await.unwrap();

	let store = rig.store.clone();
	let space = rig.space;
	let settings = rig.settings.clone();
	let reviewer_id = reviewer.id;
	let task = tokio::spawn(async move {
		super::super::wait_release::release_for_capacity(
			&store,
			"acme",
			space,
			reviewer_id,
			false,
			Some(&settings),
		)
		.await
		.unwrap()
	});

	entered.notified().await;
	// Reader wakes, resumes its stopped Pod via `place()`, and returns to WAITING
	// before Phase 5 runs: Phase 5 must see the non-stopped Pod and abort cleanly.
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		crate::database::native::query(
			&Query::update()
				.table("task_executions")
				.value("phase", "TOOL_CALL")
				.value("pending", pending_for_phase("TOOL_CALL"))
				.value("lease_owner", Uuid::new_v4())
				.value("lease_until", Utc::now() + chrono::Duration::minutes(5))
				.and_where(Expr::col("id").eq(Expr::value(reader_run)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	assert!(rig.place_task(reader.id).await.is_some());
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		crate::database::native::query(
			&Query::update()
				.table("task_executions")
				.value("phase", "WAITING")
				.value("pending", pending_for_phase("WAITING"))
				.value("lease_owner", Option::<Uuid>::None)
				.value("lease_until", Option::<DateTime<Utc>>::None)
				.and_where(Expr::col("id").eq(Expr::value(reader_run)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	release.notify_one();

	let outcome = task.await.unwrap();
	assert!(!outcome.released_any);
	assert!(rig.runner.lock().unwrap().deleted_spaces.is_empty());

	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let pods = TaskPod::objects()
		.filter(TaskPod::field_task_id().eq(Some(reader.id)))
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	assert_eq!(pods.len(), 1);
	assert_eq!(pods[0].state, "provisioning");
	let layer = TaskLayer::objects()
		.filter(TaskLayer::field_task_id().eq(reader.id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert!(layer.released_at.is_none());
	assert!(
		SpaceBaseVersion::objects()
			.filter(SpaceBaseVersion::field_scratch_space_id().eq(rig.space))
			.filter(SpaceBaseVersion::field_is_current().eq(false))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.is_empty()
	);
}

async fn thread_node(rig: &Rig) -> aidash_domain::nodes::NodeName {
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let node: String = crate::database::native::query_scalar(
		&Query::select()
			.column("node")
			.from("threads")
			.and_where(Expr::col("id").eq(Expr::value(rig.thread_id)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();
	aidash_domain::nodes::NodeName::parse(&node).unwrap()
}

#[rstest::rstest]
#[tokio::test]
async fn nested_task_plan_card_notifies_root_conductor(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db, StubState::default()).await;
	let node = thread_node(&rig).await;

	let conductor_task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let conductor_run = rig
		.insert_run(
			conductor_task.id,
			aidash_domain::tool::conductor::ID,
			"WAITING",
			None,
		)
		.await;

	let (plan_thread, subnode_thread) = {
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		crate::database::native::query(
			&Query::update()
				.table("threads")
				.value("conducted", true)
				.and_where(Expr::col("id").eq(Expr::value(rig.thread_id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		let plan = rig
			.store
			.create_thread_in(
				&mut tx,
				crate::store::ThreadInsert {
					card_thread_id: Some(rig.thread_id),
					id: Uuid::new_v4(),
					tenant: "acme",
					node: &node,
					title: "Task Plan Card",
					scratch_space_id: rig.space,
					created_by: "alice",
				},
			)
			.await
			.unwrap();
		rig.store
			.record_thread_tenant_in(&mut tx, plan.id, "acme", "alice")
			.await
			.unwrap();
		crate::database::native::query(
			&Query::update()
				.table("threads")
				.value("conducted", true)
				.and_where(Expr::col("id").eq(Expr::value(plan.id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		let subnode = rig
			.store
			.create_thread_in(
				&mut tx,
				crate::store::ThreadInsert {
					card_thread_id: Some(plan.id),
					id: Uuid::new_v4(),
					tenant: "acme",
					node: &node,
					title: "Queue Subnode",
					scratch_space_id: rig.space,
					created_by: "alice",
				},
			)
			.await
			.unwrap();
		rig.store
			.record_thread_tenant_in(&mut tx, subnode.id, "acme", "alice")
			.await
			.unwrap();
		tx.commit().await.unwrap();
		(plan.id, subnode.id)
	};
	let _ = plan_thread;

	let waiting = running(&rig.store, &rig.scope, subnode_thread, None).await;
	let holder = running(&rig.store, &rig.scope, subnode_thread, None).await;
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		waits::record_with_live(
			&mut tx,
			"acme",
			rig.space,
			waiting.id,
			&rig.settings,
			None,
			waits::WaitKind::Budget,
			&std::collections::HashSet::from([holder.id]),
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	super::super::wait_release::notify_unresolvable(
		&rig.store,
		"acme",
		rig.space,
		waiting.id,
		&std::collections::HashSet::from([holder.id]),
		false,
	)
	.await
	.unwrap();

	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let notices: Vec<_> = RunInput::objects()
		.filter(RunInput::field_run_id().eq(conductor_run))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.into_iter()
		.filter(|input| {
			input
				.idempotency_key
				.starts_with(aidash_domain::run_input::TEAM_NOTICE_PREFIX)
		})
		.collect();
	assert_eq!(notices.len(), 1);
	assert!(notices[0].content.contains(&waiting.id.to_string()));
	let message_thread = crate::database::native::query_scalar::<Uuid>(
		&Query::select()
			.column("thread_id")
			.from("messages")
			.and_where(Expr::col("idempotency_key").eq(notices[0].idempotency_key.clone()))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();
	assert_eq!(message_thread, rig.thread_id);
}

#[rstest::rstest]
#[tokio::test]
async fn cluster_wide_notify_respects_progressing_holders_in_other_spaces(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, StubState::default()).await;
	let node = thread_node(&rig).await;

	let conductor_task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let conductor_run = rig
		.insert_run(
			conductor_task.id,
			aidash_domain::tool::conductor::ID,
			"WAITING",
			None,
		)
		.await;
	let waiting = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		waits::record(
			&mut tx,
			"acme",
			rig.space,
			waiting.id,
			&rig.settings,
			Some("Pod admission pending in cluster.".into()),
			waits::WaitKind::Cluster,
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	let other_space = Uuid::new_v4();
	let other_thread = {
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		crate::apps::workspaces::repositories::scratch::insert(
			&mut *tx,
			"acme",
			&aidash_domain::scratch::ScratchSpace {
				id: other_space,
				is_default: false,
				node: node.clone(),
				name: "Other Space".into(),
				creator: "alice".into(),
				members: Default::default(),
				state: aidash_domain::scratch::ScratchState::Active,
				revision: 0,
				wipe_generation: 0,
				wipe_completed_generation: 0,
				settings: aidash_domain::scratch::ScratchSettings::for_node(),
				created_at: Utc::now(),
				last_used_at: Utc::now(),
			},
		)
		.await
		.unwrap();
		let th = rig
			.store
			.create_thread_in(
				&mut tx,
				crate::store::ThreadInsert {
					card_thread_id: None,
					id: Uuid::new_v4(),
					tenant: "acme",
					node: &node,
					title: "Other Space Thread",
					scratch_space_id: other_space,
					created_by: "alice",
				},
			)
			.await
			.unwrap();
		rig.store
			.record_thread_tenant_in(&mut tx, th.id, "acme", "alice")
			.await
			.unwrap();
		tx.commit().await.unwrap();
		th
	};

	let other_task = running(&rig.store, &rig.scope, other_thread.id, None).await;
	let other_run = rig
		.insert_run_in(
			other_thread.id,
			other_task.id,
			"worker",
			"TOOL_CALL",
			Some(Uuid::new_v4()),
		)
		.await;
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let other_settings = ExecutionPodSettings {
			scratch_space_id: other_space.to_string(),
			..rig.settings.clone()
		};
		assert!(
			place(
				&rig.store,
				&mut tx,
				"acme",
				other_space,
				other_task.id,
				&other_settings,
			)
			.await
			.unwrap()
			.is_some()
		);
		tx.commit().await.unwrap();
	}

	assert!(
		!super::super::wait_release::release_for_task_outage(&rig.store, "acme", waiting.id)
			.await
			.unwrap()
	);
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let count = RunInput::objects()
			.filter(RunInput::field_run_id().eq(conductor_run))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.into_iter()
			.filter(|input| {
				input
					.idempotency_key
					.starts_with(aidash_domain::run_input::TEAM_NOTICE_PREFIX)
			})
			.count();
		assert_eq!(
			count, 0,
			"progressing holder in another Space must suppress premature Conductor notification"
		);
	}

	// Once the other Space's Run is paused (not progressing and not waiting-idle),
	// cluster-wide wait has no progressing holder and notifies the Conductor.
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		crate::database::native::query(
			&Query::update()
				.table("task_executions")
				.value("control", "PAUSED")
				.and_where(Expr::col("id").eq(Expr::value(other_run)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	assert!(
		!super::super::wait_release::release_for_task_outage(&rig.store, "acme", waiting.id)
			.await
			.unwrap()
	);
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let count = RunInput::objects()
			.filter(RunInput::field_run_id().eq(conductor_run))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.into_iter()
			.filter(|input| {
				input
					.idempotency_key
					.starts_with(aidash_domain::run_input::TEAM_NOTICE_PREFIX)
			})
			.count();
		assert_eq!(count, 1);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn release_for_capacity_stops_once_start_reservation_fits_without_releasing_second_holder(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(
		&db,
		StubState {
			quiescent: true,
			..Default::default()
		},
	)
	.await;
	let settings = ExecutionPodSettings {
		capacity_bytes: 60 << 30,
		task_reservation: aidash_domain::scratch::execution_pod::TaskPodReservation {
			start_cpu_millis: 500,
			floor_cpu_millis: 250,
			start_memory_bytes: 1 << 30,
			floor_memory_bytes: 512 << 20,
		},
		..rig.settings.clone()
	};

	let holder1 = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let holder2 = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let waiter = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let _run1 = rig.insert_run(holder1.id, "reader", "WAITING", None).await;
	let _run2 = rig.insert_run(holder2.id, "reader", "WAITING", None).await;

	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		assert!(
			place(
				&rig.store, &mut tx, "acme", rig.space, holder1.id, &settings
			)
			.await
			.unwrap()
			.is_some()
		);
		assert!(
			place(
				&rig.store, &mut tx, "acme", rig.space, holder2.id, &settings
			)
			.await
			.unwrap()
			.is_some()
		);
		assert!(
			place(&rig.store, &mut tx, "acme", rig.space, waiter.id, &settings)
				.await
				.unwrap()
				.is_none()
		);
		tx.commit().await.unwrap();
	}

	let outcome = super::super::wait_release::release_for_capacity(
		&rig.store,
		"acme",
		rig.space,
		waiter.id,
		false,
		Some(&settings),
	)
	.await
	.unwrap();
	assert!(outcome.released_any);
	assert!(outcome.live_blocked.is_empty());
	assert_eq!(rig.runner.lock().unwrap().deleted_spaces.len(), 1);

	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let pods = TaskPod::objects()
		.filter(TaskPod::field_scratch_space_id().eq(rig.space))
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	assert_eq!(pods.len(), 1);
	let layers = TaskLayer::objects()
		.filter(TaskLayer::field_scratch_space_id().eq(rig.space))
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	assert_eq!(layers.iter().filter(|l| l.released_at.is_some()).count(), 1);
	assert_eq!(layers.iter().filter(|l| l.released_at.is_none()).count(), 1);
	assert!(
		place(&rig.store, &mut tx, "acme", rig.space, waiter.id, &settings)
			.await
			.unwrap()
			.is_some()
	);
	tx.commit().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn maintain_skips_returned_and_backoff_waits_and_processes_active_waits(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(
		&db,
		StubState {
			quiescent: true,
			..Default::default()
		},
	)
	.await;
	let conductor_task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let conductor_run = rig
		.insert_run(
			conductor_task.id,
			aidash_domain::tool::conductor::ID,
			"WAITING",
			None,
		)
		.await;
	let holder = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let holder_run = rig.insert_run(holder.id, "reader", "WAITING", None).await;
	let _holder_pod = rig.place_task(holder.id).await.unwrap();

	let returned_waiter = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let backoff_waiter = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let ended_waiter = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let active_waiter = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		waits::mark_returned(
			&mut tx,
			"acme",
			returned_waiter.id,
			returned_waiter.id,
			&waits::CapacityWait {
				since: Utc::now(),
				reason: "returned".into(),
			},
		)
		.await
		.unwrap();
		waits::record_reported(
			&mut tx,
			"acme",
			backoff_waiter.id,
			waits::WaitKind::Backoff,
			"backoff",
		)
		.await
		.unwrap();
		// Ending a Task leaves its wait as history. It must no longer cause eviction.
		waits::record_reported(
			&mut tx,
			"acme",
			ended_waiter.id,
			waits::WaitKind::Budget,
			"no free storage",
		)
		.await
		.unwrap();
		crate::database::native::query(
			&Query::update()
				.table("tasks")
				.value("status", "CANCELLED")
				.and_where(Expr::col("id").eq(Expr::value(ended_waiter.id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	// Placement can also ask for a notice before the maintenance pass.
	for task in [returned_waiter.id, backoff_waiter.id] {
		super::super::wait_release::notify_unresolvable(
			&rig.store,
			"acme",
			rig.space,
			task,
			&Default::default(),
			true,
		)
		.await
		.unwrap();
	}
	super::super::wait_release::maintain(&rig.store)
		.await
		.unwrap();
	assert!(rig.runner.lock().unwrap().deleted_spaces.is_empty());
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		assert_eq!(
			TaskPod::objects()
				.filter(TaskPod::field_task_id().eq(Some(holder.id)))
				.all_with_executor(&mut *tx)
				.await
				.unwrap()
				.len(),
			1
		);
		assert!(
			RunInput::objects()
				.filter(RunInput::field_run_id().eq(conductor_run))
				.all_with_executor(&mut *tx)
				.await
				.unwrap()
				.is_empty()
		);
		waits::record(
			&mut tx,
			"acme",
			rig.space,
			active_waiter.id,
			&rig.settings,
			None,
			waits::WaitKind::Budget,
		)
		.await
		.unwrap();
		// A sleeping Run can still be waiting for its first command to start.
		crate::database::native::query(
			&Query::insert()
				.into_table(Alias::new("core_operations"))
				.columns(
					[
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
					]
					.map(Alias::new),
				)
				.values_panic([
					Expr::value(Uuid::new_v4()),
					Expr::value(Uuid::new_v4()),
					Expr::value(holder_run),
					Expr::value(Uuid::new_v4()),
					Expr::value("acme"),
					Expr::value("agent"),
					Expr::value(Uuid::new_v4().to_string()),
					Expr::value("fixture"),
					Expr::value("shell"),
					Expr::value("prepared"),
					Expr::value(1_i64),
					Expr::value(1_i64),
					Expr::value(1_i64),
					Expr::value(1_i64),
					Expr::value(json!([])),
					Expr::value(json!({"runtime":"pod"})),
					Expr::value(json!({"status":"prepared"})),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	super::super::wait_release::maintain(&rig.store)
		.await
		.unwrap();
	assert!(
		!rig.runner
			.lock()
			.unwrap()
			.calls
			.iter()
			.any(|route| route == "layer/quiesce"),
		"no quiesce before first ensure"
	);
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		crate::database::native::query(
			&Query::update()
				.table("core_operations")
				.value("state", "cancelled")
				.and_where(Expr::col("run_id").eq(Expr::value(holder_run)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	super::super::wait_release::maintain(&rig.store)
		.await
		.unwrap();
	assert_eq!(rig.runner.lock().unwrap().deleted_spaces.len(), 1);
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	assert!(
		TaskPod::objects()
			.filter(TaskPod::field_task_id().eq(Some(holder.id)))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.is_empty()
	);
	let layer = TaskLayer::objects()
		.filter(TaskLayer::field_task_id().eq(holder.id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert!(layer.released_at.is_some());
}

fn build_test_tar(entries: &[(u8, &str, &[u8])]) -> Vec<u8> {
	let mut out = Vec::new();
	for (kind, path, data) in entries {
		let mut header = [0u8; 512];
		let path_bytes = path.as_bytes();
		assert!(path_bytes.len() <= 100, "test tar path exceeds ustar name");
		header[..path_bytes.len()].copy_from_slice(path_bytes);
		header[100..108].copy_from_slice(b"0000644\0");
		header[108..116].copy_from_slice(b"0000000\0");
		header[116..124].copy_from_slice(b"0000000\0");
		let size = format!("{:011o}\0", data.len());
		header[124..136].copy_from_slice(size.as_bytes());
		header[136..148].copy_from_slice(b"00000000000\0");
		header[148..156].fill(b' ');
		header[156] = *kind;
		header[257..263].copy_from_slice(b"ustar\0");
		header[263..265].copy_from_slice(b"00");
		let sum: u32 = header.iter().map(|b| u32::from(*b)).sum();
		let chk = format!("{sum:06o}\0 ");
		header[148..156].copy_from_slice(chk.as_bytes());
		out.extend_from_slice(&header);
		out.extend_from_slice(data);
		let rem = data.len() % 512;
		if rem != 0 {
			out.resize(out.len() + (512 - rem), 0);
		}
	}
	out.resize(out.len() + 1024, 0);
	out
}

async fn store_blob_bytes(rig: &Rig, data: &[u8]) -> Digest {
	let digest = Digest::from_bytes(Sha256::digest(data).into());
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	super::super::bases::store_content(
		&rig.store,
		&mut tx,
		"acme",
		digest,
		data.len() as u64,
		Box::pin(std::io::Cursor::new(data.to_vec())),
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	digest
}

fn pending_operation_state() -> Value {
	use aidash_domain::run_state::{RunState, ToolCallState, WaitingState, encode};
	let state = RunState::Waiting(Box::new(WaitingState::Operation {
		operation_id: Uuid::new_v4(),
		wake_at: Utc::now() + chrono::Duration::minutes(30),
		resume: Box::new(ToolCallState::default()),
	}));
	encode(&state, &Default::default()).unwrap()
}

#[rstest::rstest]
#[tokio::test]
async fn reclaim_storage_orders_terminal_saved_then_waiting_then_paused_excluding_requester(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let mut files = BTreeMap::new();
	files.insert("work/notes.txt".into(), b"hello".to_vec());
	files.insert("work/sub/code.rs".into(), b"fn main() {}".to_vec());
	let mut rig = Rig::new(
		&db,
		StubState {
			quiescent: true,
			files,
			..Default::default()
		},
	)
	.await;
	rig.settings.cpu = 2;
	rig.settings.memory_bytes = 4 << 30;
	rig.settings.capacity_bytes = 200 << 30;

	let requester = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let paused = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let waiting = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let ended_saved = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let ended_unsaved = running(&rig.store, &rig.scope, rig.thread_id, None).await;

	let _ = rig
		.insert_run(requester.id, "reader", "WAITING", None)
		.await;
	let paused_run = rig.insert_run(paused.id, "reader", "TOOL_CALL", None).await;
	let _ = rig.insert_run(waiting.id, "reader", "WAITING", None).await;
	let saved_run = rig
		.insert_run(ended_saved.id, "reader", "WAITING", None)
		.await;
	let _ = rig
		.insert_run(ended_unsaved.id, "reader", "WAITING", None)
		.await;

	let _req_pod = rig.place_task(requester.id).await.unwrap();
	let paused_pod = rig.place_task(paused.id).await.unwrap();
	let _wait_pod = rig.place_task(waiting.id).await.unwrap();
	let saved_pod = rig.place_task(ended_saved.id).await.unwrap();
	let unsaved_pod = rig.place_task(ended_unsaved.id).await.unwrap();

	// The Runner writes explicit directory headers, including the trailing slash.
	let saved_tar = build_test_tar(&[
		(b'5', "./", b""),
		(b'5', "./work/", b""),
		(b'5', "./work/sub/", b""),
		(b'0', "./work/sub/completed.txt", b"done"),
	]);
	let saved_digest = store_blob_bytes(&rig, &saved_tar).await;
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		crate::database::native::query(
			&Query::update()
				.table("task_executions")
				.value("control", "PAUSED")
				.and_where(Expr::col("id").eq(Expr::value(paused_run)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		for tid in [ended_saved.id, ended_unsaved.id] {
			crate::database::native::query(
				&Query::update()
					.table("tasks")
					.value("status", "COMPLETED")
					.and_where(Expr::col("id").eq(Expr::value(tid)))
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *tx)
			.await
			.unwrap();
		}
		crate::database::native::query(
			&Query::update()
				.table("execution_task_pods")
				.value("state", "stopped")
				.and_where(
					Expr::col("task_id")
						.is_in([Expr::value(ended_saved.id), Expr::value(ended_unsaved.id)]),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();

		let mut saved_layer = TaskLayer::objects()
			.filter(TaskLayer::field_id().eq(saved_pod.layer_id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		let stint_saved = rig.stint(&mut tx, saved_run).await;
		saved_layer.last_stint_id = Some(stint_saved);
		saved_layer.pruned_generation = Some(saved_layer.task_generation);
		TaskLayer::objects()
			.save_with_executor(&mut *tx, &saved_layer)
			.await
			.unwrap();
		LayerCheckpoint::objects()
			.insert_with_executor(
				&mut *tx,
				&LayerCheckpoint::build()
					.id(stint_saved)
					.tenant("acme".to_owned())
					.scratch_space_id(rig.space)
					.layer(saved_pod.layer_id)
					.pod_id(saved_pod.fence.pod_id)
					.pod_generation(saved_pod.fence.pod_generation.get() as i64)
					.task_generation(saved_layer.task_generation)
					.ended_at(Utc::now())
					.retry_at(Utc::now())
					.state("saved".to_owned())
					.digest(Some(saved_digest.to_string()))
					.finish(),
			)
			.await
			.unwrap();

		let mut unsaved_layer = TaskLayer::objects()
			.filter(TaskLayer::field_id().eq(unsaved_pod.layer_id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		unsaved_layer.unsaved_at = Some(Utc::now());
		TaskLayer::objects()
			.save_with_executor(&mut *tx, &unsaved_layer)
			.await
			.unwrap();
		let _ = paused_pod;
		tx.commit().await.unwrap();
	}

	let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
	let handle = recorder.handle();
	let _guard = metrics::set_default_local_recorder(&recorder);

	// A saved row alone cannot authorize deletion. Simulate losing the
	// archive and verify the volume remains until the exact bytes return.
	rig.store
		.capabilities
		.blob_store()
		.await
		.unwrap()
		.delete("acme", saved_digest)
		.await
		.unwrap();
	assert!(
		!super::super::cleanup::release_layer(
			&rig.store,
			"acme",
			rig.space,
			saved_pod.layer_id,
			ended_saved.id
		)
		.await
		.unwrap()
	);
	assert!(rig.runner.lock().unwrap().deleted_spaces.is_empty());
	assert_eq!(store_blob_bytes(&rig, &saved_tar).await, saved_digest);

	// Verification failure installed a real backoff. Replacing the object
	// cannot bypass it. Move the deadline forward without sleeping.
	assert!(
		!super::super::cleanup::release_layer(
			&rig.store,
			"acme",
			rig.space,
			saved_pod.layer_id,
			ended_saved.id,
		)
		.await
		.unwrap()
	);
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let mut due = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(saved_pod.layer_id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert!(due.prune_retry_at.is_some());
	assert!(due.released_at.is_none());
	due.prune_retry_at = Some(Utc::now() - chrono::Duration::seconds(1));
	TaskLayer::objects()
		.save_with_executor(&mut *tx, &due)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	// 1. First reclaim hits terminal saved.
	assert!(
		super::super::wait_release::reclaim_storage(&rig.store, "acme", rig.space, requester.id)
			.await
			.unwrap()
	);
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		assert!(
			TaskPod::objects()
				.filter(TaskPod::field_task_id().eq(Some(ended_saved.id)))
				.all_with_executor(&mut *tx)
				.await
				.unwrap()
				.is_empty()
		);
		let released = TaskLayer::objects()
			.filter(TaskLayer::field_id().eq(saved_pod.layer_id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		assert_eq!(released.restore_bytes, Some(4));
		assert!(released.released_at.is_some());
		assert!(
			!TaskPod::objects()
				.filter(TaskPod::field_task_id().eq(Some(waiting.id)))
				.all_with_executor(&mut *tx)
				.await
				.unwrap()
				.is_empty()
		);
	}

	// 2. Second reclaim hits WAITING (dependency/reply).
	assert!(
		super::super::wait_release::reclaim_storage(&rig.store, "acme", rig.space, requester.id)
			.await
			.unwrap()
	);
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		assert!(
			TaskPod::objects()
				.filter(TaskPod::field_task_id().eq(Some(waiting.id)))
				.all_with_executor(&mut *tx)
				.await
				.unwrap()
				.is_empty()
		);
		assert!(
			!TaskPod::objects()
				.filter(TaskPod::field_task_id().eq(Some(paused.id)))
				.all_with_executor(&mut *tx)
				.await
				.unwrap()
				.is_empty()
		);
	}

	// 3. Third reclaim hits PAUSED (idle, no live process).
	assert!(
		super::super::wait_release::reclaim_storage(&rig.store, "acme", rig.space, requester.id)
			.await
			.unwrap()
	);
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		assert!(
			TaskPod::objects()
				.filter(TaskPod::field_task_id().eq(Some(paused.id)))
				.all_with_executor(&mut *tx)
				.await
				.unwrap()
				.is_empty()
		);
	}

	// 4. Fourth reclaim returns false: requester is excluded and unsaved ended is untouched.
	assert!(
		!super::super::wait_release::reclaim_storage(&rig.store, "acme", rig.space, requester.id)
			.await
			.unwrap()
	);
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		assert!(
			!TaskPod::objects()
				.filter(TaskPod::field_task_id().eq(Some(requester.id)))
				.all_with_executor(&mut *tx)
				.await
				.unwrap()
				.is_empty()
		);
		assert!(
			!TaskPod::objects()
				.filter(TaskPod::field_task_id().eq(Some(ended_unsaved.id)))
				.all_with_executor(&mut *tx)
				.await
				.unwrap()
				.is_empty()
		);
	}

	let metrics_text = handle.render();
	assert!(metrics_text.contains("aidash_task_layer_offloads_total"));
	assert!(metrics_text.contains("tier=\"terminal_saved\""));
	assert!(metrics_text.contains("tier=\"waiting\""));
	assert!(metrics_text.contains("tier=\"paused\""));
	assert!(metrics_text.contains("aidash_task_layer_offload_freed_bytes_total"));
	assert!(metrics_text.contains("aidash_task_layer_offload_restore_bytes"));
}

#[rstest::rstest]
#[tokio::test]
async fn reclaim_storage_skips_non_dependency_waits_paused_leases_and_live_processes(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let mut rig = Rig::new(
		&db,
		StubState {
			quiescent: true,
			..Default::default()
		},
	)
	.await;
	rig.settings.capacity_bytes = 200 << 30;

	let requester = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let op_waiter = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let leased_paused = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let live_paused = running(&rig.store, &rig.scope, rig.thread_id, None).await;

	let _ = rig
		.insert_run(requester.id, "reader", "WAITING", None)
		.await;
	let op_run = rig
		.insert_run(op_waiter.id, "reader", "WAITING", None)
		.await;
	let leased_paused_run = rig
		.insert_run(leased_paused.id, "reader", "WAITING", Some(Uuid::new_v4()))
		.await;
	let live_paused_run = rig
		.insert_run(live_paused.id, "reader", "TOOL_CALL", None)
		.await;

	let _req_pod = rig.place_task(requester.id).await.unwrap();
	let _op_pod = rig.place_task(op_waiter.id).await.unwrap();
	let _leased_pod = rig.place_task(leased_paused.id).await.unwrap();
	let live_paused_pod = rig.place_task(live_paused.id).await.unwrap();
	rig.runner
		.lock()
		.unwrap()
		.live_blocked_on_pods
		.push(live_paused_pod.fence.pod_id);

	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		crate::database::native::query(
			&Query::update()
				.table("task_executions")
				.value("pending", pending_operation_state())
				.and_where(Expr::col("id").eq(Expr::value(op_run)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		crate::database::native::query(
			&Query::update()
				.table("task_executions")
				.value("control", "PAUSED")
				.and_where(
					Expr::col("id")
						.is_in([Expr::value(leased_paused_run), Expr::value(live_paused_run)]),
				)
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	assert!(
		!super::super::wait_release::reclaim_storage(&rig.store, "acme", rig.space, requester.id)
			.await
			.unwrap()
	);
	let runner = rig.runner.lock().unwrap();
	assert!(runner.deleted_spaces.is_empty());
	assert_eq!(runner.live_blocked_pods, vec![live_paused_pod.fence.pod_id]);
}

#[rstest::rstest]
#[tokio::test]
async fn reclaim_storage_protects_missing_volume_without_recoverable_checkpoint(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let mut rig = Rig::new(
		&db,
		StubState {
			quiescent: true,
			..Default::default()
		},
	)
	.await;
	rig.settings.capacity_bytes = 200 << 30;

	let requester = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let prov_task = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let stale_cp_task = running(&rig.store, &rig.scope, rig.thread_id, None).await;

	let _ = rig
		.insert_run(requester.id, "reader", "WAITING", None)
		.await;
	let _ = rig
		.insert_run(prov_task.id, "reader", "WAITING", None)
		.await;
	let stale_run = rig
		.insert_run(stale_cp_task.id, "reader", "WAITING", None)
		.await;

	let _req_pod = rig.place_task(requester.id).await.unwrap();
	let prov_pod = rig.place_task(prov_task.id).await.unwrap();
	let stale_pod = rig.place_task(stale_cp_task.id).await.unwrap();

	let tar = build_test_tar(&[(b'0', "work/a.txt", b"old-cp")]);
	let tar_digest = store_blob_bytes(&rig, &tar).await;

	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		// Stale checkpoint: Layer moved on to a newer Stint whose checkpoint is absent.
		let mut stale_layer = TaskLayer::objects()
			.filter(TaskLayer::field_id().eq(stale_pod.layer_id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		let old_stint = rig.stint(&mut tx, stale_run).await;
		let newer_stint = rig.stint(&mut tx, stale_run).await;
		stale_layer.last_stint_id = Some(newer_stint);
		TaskLayer::objects()
			.save_with_executor(&mut *tx, &stale_layer)
			.await
			.unwrap();
		LayerCheckpoint::objects()
			.insert_with_executor(
				&mut *tx,
				&LayerCheckpoint::build()
					.id(old_stint)
					.tenant("acme".to_owned())
					.scratch_space_id(rig.space)
					.layer(stale_pod.layer_id)
					.pod_id(stale_pod.fence.pod_id)
					.pod_generation(stale_pod.fence.pod_generation.get() as i64)
					.task_generation(stale_layer.task_generation)
					.ended_at(Utc::now())
					.retry_at(Utc::now())
					.state("saved".to_owned())
					.digest(Some(tar_digest.to_string()))
					.finish(),
			)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}

	{
		let mut runner = rig.runner.lock().unwrap();
		runner.layer_gone_pods.push(prov_pod.fence.pod_id);
		runner.layer_gone_pods.push(stale_pod.fence.pod_id);
	}

	assert!(
		!super::super::wait_release::reclaim_storage(&rig.store, "acme", rig.space, requester.id)
			.await
			.unwrap()
	);
	assert!(rig.runner.lock().unwrap().deleted_spaces.is_empty());

	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	for task_id in [prov_task.id, stale_cp_task.id] {
		assert!(
			!TaskPod::objects()
				.filter(TaskPod::field_task_id().eq(Some(task_id)))
				.all_with_executor(&mut *tx)
				.await
				.unwrap()
				.is_empty(),
			"missing volume must remain protected instead of fabricating empty snapshot"
		);
		let layer = TaskLayer::objects()
			.filter(TaskLayer::field_task_id().eq(task_id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		assert!(layer.released_at.is_none());
		assert!(layer.inherited_version_id.is_none());
	}
}

#[rstest::rstest]
#[tokio::test]
async fn reclaim_storage_recovers_missing_volume_via_verified_checkpoint_and_sizes_restore(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let mut rig = Rig::new(
		&db,
		StubState {
			quiescent: true,
			..Default::default()
		},
	)
	.await;
	rig.settings.capacity_bytes = 200 << 30;

	let base_shared_bytes = b"shared-base-file";
	let base_shared_digest = store_blob_bytes(&rig, base_shared_bytes).await;
	let mut initial_files = BTreeMap::new();
	initial_files.insert("base.txt".to_owned(), base_shared_digest);
	let initial_base = {
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let v = super::super::bases::version(
			&rig.store,
			&mut tx,
			"acme",
			rig.space,
			&SpaceBaseManifest::new(initial_files).unwrap(),
			true,
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		v
	};

	let requester = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let target = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let _ = rig
		.insert_run(requester.id, "reader", "WAITING", None)
		.await;
	let target_run = rig.insert_run(target.id, "reader", "WAITING", None).await;

	let _req_pod = rig.place_task(requester.id).await.unwrap();
	let target_pod = rig.place_task(target.id).await.unwrap();

	let work_bytes = b"task-work-payload";
	let inherited_sys_bytes = b"{\"PYTHONPATH\":\"/opt/pkg\"}";
	let tar = build_test_tar(&[
		(b'0', "work/notes.txt", work_bytes),
		(b'0', "custom/env.json", inherited_sys_bytes),
	]);
	let tar_digest = store_blob_bytes(&rig, &tar).await;
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let cp_id = rig.stint(&mut tx, target_run).await;
		let mut layer = TaskLayer::objects()
			.filter(TaskLayer::field_id().eq(target_pod.layer_id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		layer.base_version_id = initial_base.id;
		layer.last_stint_id = Some(cp_id);
		TaskLayer::objects()
			.save_with_executor(&mut *tx, &layer)
			.await
			.unwrap();
		LayerCheckpoint::objects()
			.insert_with_executor(
				&mut *tx,
				&LayerCheckpoint::build()
					.id(cp_id)
					.tenant("acme".to_owned())
					.scratch_space_id(rig.space)
					.layer(target_pod.layer_id)
					.pod_id(target_pod.fence.pod_id)
					.pod_generation(target_pod.fence.pod_generation.get() as i64)
					.task_generation(layer.task_generation)
					.ended_at(Utc::now())
					.retry_at(Utc::now())
					.state("saved".to_owned())
					.digest(Some(tar_digest.to_string()))
					.finish(),
			)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}
	rig.runner
		.lock()
		.unwrap()
		.layer_gone_pods
		.push(target_pod.fence.pod_id);

	assert!(
		super::super::wait_release::reclaim_storage(&rig.store, "acme", rig.space, requester.id)
			.await
			.unwrap()
	);

	let expected_restore = (work_bytes.len() + inherited_sys_bytes.len()) as i64;
	let released_layer = {
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		assert!(
			TaskPod::objects()
				.filter(TaskPod::field_task_id().eq(Some(target.id)))
				.all_with_executor(&mut *tx)
				.await
				.unwrap()
				.is_empty()
		);
		let layer = TaskLayer::objects()
			.filter(TaskLayer::field_task_id().eq(target.id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		assert!(layer.released_at.is_some());
		assert!(layer.inherited_snapshot.is_some());
		assert!(layer.boot_patch.is_some());
		assert_eq!(layer.restore_bytes, Some(expected_restore));
		layer
	};

	// Released layers report non-work system changes cleanly.
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let sys_changes =
		super::super::inspection::system_changes_in(&rig.store, &mut tx, rig.space, target.id)
			.await
			.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(sys_changes.len(), 1);
	assert_eq!(sys_changes[0].path, "/custom/env.json");
	assert!(!sys_changes[0].removed);

	// Restoring onto a fresh Pod carries the exact base_manifest, inherited snapshot, and patch.
	let restored = rig.place_task(target.id).await.unwrap();
	assert_eq!(restored.base_manifest, initial_base.digest);
	assert!(restored.inherited.is_some());
	assert!(restored.patch.is_some());
	assert_eq!(
		restored.inherited.as_ref().unwrap().digest,
		released_layer.inherited_snapshot.as_ref().unwrap().0["digest"]
			.as_str()
			.unwrap()
	);

	// Releasing again, then advancing Space Base + start_task rebases and preserves restore_bytes
	// for Task-owned data while updating base_version_id to the newer Space Base.
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		crate::database::native::query(
			&Query::update()
				.table("execution_task_pods")
				.value("state", "stopped")
				.and_where(Expr::col("id").eq(Expr::value(restored.fence.pod_id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	// The new Pod owns a different generation. Capture it directly so the
	// predecessor checkpoint cannot stand in for a newer writer.
	rig.runner.lock().unwrap().files = BTreeMap::from([
		("work/notes.txt".to_owned(), work_bytes.to_vec()),
		("custom/env.json".to_owned(), inherited_sys_bytes.to_vec()),
	]);
	assert!(
		super::super::wait_release::reclaim_storage(&rig.store, "acme", rig.space, requester.id)
			.await
			.unwrap()
	);
	let extra_base_bytes = b"newer-space-base-file";
	let extra_base_digest = store_blob_bytes(&rig, extra_base_bytes).await;
	let advanced_base = {
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let mut new_base_files = BTreeMap::new();
		new_base_files.insert("base.txt".to_owned(), base_shared_digest);
		new_base_files.insert("new.txt".to_owned(), extra_base_digest);
		let v = bases::replace(
			&rig.store,
			&mut tx,
			"acme",
			rig.space,
			Some(initial_base),
			&SpaceBaseManifest::new(new_base_files).unwrap(),
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		v
	};
	super::super::stint::start_task(&rig.store, target.id, "acme", Uuid::new_v4())
		.await
		.unwrap();
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let rebased_layer = TaskLayer::objects()
		.filter(TaskLayer::field_task_id().eq(target.id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert_eq!(rebased_layer.base_version_id, advanced_base.id);
	assert_eq!(rebased_layer.restore_bytes, Some(expected_restore));
}

#[rstest::rstest]
#[tokio::test]
async fn reclaim_storage_aborts_deletion_on_object_digest_failure_without_orphan_versions(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let mut files = BTreeMap::new();
	files.insert("work/notes.txt".into(), b"hello".to_vec());
	let mut rig = Rig::new(
		&db,
		StubState {
			quiescent: true,
			files,
			..Default::default()
		},
	)
	.await;
	rig.settings.capacity_bytes = 200 << 30;

	let requester = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let victim = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let _ = rig
		.insert_run(requester.id, "reader", "WAITING", None)
		.await;
	let _ = rig.insert_run(victim.id, "reader", "WAITING", None).await;

	let _req_pod = rig.place_task(requester.id).await.unwrap();
	let victim_pod = rig.place_task(victim.id).await.unwrap();

	// Create a base version whose manifest blob exists, while an object blob it
	// references is missing from BlobStore: verify_release_snapshot must abort!
	let missing_obj_digest = store_blob_bytes(&rig, b"missing-blob").await;
	let mut bad_files = BTreeMap::new();
	bad_files.insert("missing.txt".to_owned(), missing_obj_digest);
	let bad_base = {
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let v = super::super::bases::version(
			&rig.store,
			&mut tx,
			"acme",
			rig.space,
			&SpaceBaseManifest::new(bad_files).unwrap(),
			false,
		)
		.await
		.unwrap();
		let mut victim_layer = TaskLayer::objects()
			.filter(TaskLayer::field_id().eq(victim_pod.layer_id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		victim_layer.base_version_id = v.id;
		TaskLayer::objects()
			.save_with_executor(&mut *tx, &victim_layer)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		v
	};

	// Version creation checks the content. Simulate loss only after the
	// manifest is pinned so the failure reaches the offload verifier.
	rig.store
		.capabilities
		.blob_store()
		.await
		.unwrap()
		.delete("acme", missing_obj_digest)
		.await
		.unwrap();
	assert!(
		!super::super::wait_release::reclaim_storage(&rig.store, "acme", rig.space, requester.id)
			.await
			.unwrap()
	);
	{
		let runner = rig.runner.lock().unwrap();
		assert!(runner.deleted_spaces.is_empty());
		assert_eq!(runner.archive_ids.len(), 1);
		assert!(!runner.calls.iter().any(|c| c == "layer/release"));
	}

	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	assert!(
		!TaskPod::objects()
			.filter(TaskPod::field_task_id().eq(Some(victim.id)))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.is_empty()
	);
	let layer = TaskLayer::objects()
		.filter(TaskLayer::field_task_id().eq(victim.id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert!(layer.released_at.is_none());
	// No orphan inherited/patch versions left besides the victim's own pinned `bad_base`.
	let leftovers = SpaceBaseVersion::objects()
		.filter(SpaceBaseVersion::field_scratch_space_id().eq(rig.space))
		.filter(SpaceBaseVersion::field_is_current().eq(false))
		.filter(SpaceBaseVersion::field_id().ne(bad_base.id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	assert!(leftovers.is_empty());
}

#[rstest::rstest]
#[tokio::test]
async fn reclaim_storage_preserves_snapshot_on_deferred_delete_until_retry_succeeds(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let mut files = BTreeMap::new();
	files.insert("work/output.txt".into(), b"data".to_vec());
	let mut rig = Rig::new(
		&db,
		StubState {
			quiescent: true,
			defer_first_delete: true,
			files,
			..Default::default()
		},
	)
	.await;
	rig.settings.capacity_bytes = 200 << 30;

	let requester = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let victim = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let _ = rig
		.insert_run(requester.id, "reader", "WAITING", None)
		.await;
	let _ = rig.insert_run(victim.id, "reader", "WAITING", None).await;
	let _req_pod = rig.place_task(requester.id).await.unwrap();
	let _victim_pod = rig.place_task(victim.id).await.unwrap();

	// First attempt hits 409 on pods/delete: reclaim_storage swallows the transient error
	// and tries any remaining candidates; the snapshot must NOT be released yet.
	assert!(
		!super::super::wait_release::reclaim_storage(&rig.store, "acme", rig.space, requester.id)
			.await
			.unwrap()
	);
	{
		let runner = rig.runner.lock().unwrap();
		assert!(runner.calls.iter().any(|c| c == "pods/delete"));
		assert!(!runner.calls.iter().any(|c| c == "layer/release"));
	}

	// The same archive may be the only copy after the first delete. Force
	// store_content to reject its bytes inside the next persistence transaction.
	async fn set_recorded_size(rig: &Rig, digest: Digest, size: i64) {
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let changed = crate::database::native::query(
			&Query::update()
				.table("core_blobs")
				.value("size", size)
				.and_where(Expr::col("tenant").eq("acme"))
				.and_where(Expr::col("digest").eq(digest.to_string()))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		assert_eq!(changed.rows_affected(), 1);
		tx.commit().await.unwrap();
	}
	let data = b"data";
	let digest = store_blob_bytes(&rig, data).await;
	let size = data.len() as i64;
	set_recorded_size(&rig, digest, size + 1).await;
	{
		assert!(
			!super::super::wait_release::reclaim_storage(
				&rig.store,
				"acme",
				rig.space,
				requester.id
			)
			.await
			.unwrap()
		);
		let runner = rig.runner.lock().unwrap();
		assert_eq!(runner.archive_ids.len(), 2);
		assert_eq!(runner.archive_ids[0], runner.archive_ids[1]);
		assert_eq!(
			runner.calls.iter().filter(|c| *c == "pods/delete").count(),
			1
		);
		assert!(!runner.calls.iter().any(|c| c == "layer/release"));
	}
	set_recorded_size(&rig, digest, size).await;

	// With the metadata repaired the original snapshot can be retired after commit.
	assert!(
		super::super::wait_release::reclaim_storage(&rig.store, "acme", rig.space, requester.id)
			.await
			.unwrap()
	);
	let runner = rig.runner.lock().unwrap();
	assert_eq!(runner.deleted_spaces, vec![rig.space.to_string()]);
	assert_eq!(runner.archive_ids.len(), 3);
	assert_eq!(runner.archive_ids[0], runner.archive_ids[2]);
	assert_eq!(
		runner
			.calls
			.iter()
			.filter(|c| *c == "layer/release")
			.count(),
		1
	);
	let delete_pos = runner
		.calls
		.iter()
		.rposition(|c| c == "pods/delete")
		.unwrap();
	let release_pos = runner
		.calls
		.iter()
		.rposition(|c| c == "layer/release")
		.unwrap();
	assert!(release_pos > delete_pos);
}
