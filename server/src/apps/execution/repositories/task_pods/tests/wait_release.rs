//! Stow of idle holders under capacity pressure (ADR 0209 Q38, #1731): a
//! waiting or paused participant's Task Layer is stowed through the Layer
//! machine (`Wait`), never while a live process uses it, and the Conductor
//! hears once when a wait cannot resolve on its own. The Runner side of a
//! Stow (drain, copy, volume deletion) runs from the outbox; these tests
//! apply its answers directly.
use super::{final_completion::running, *};
use crate::apps::execution::models::RunInput;
use crate::database::test_root;
use aidash_application::tenancy::TenancyScope;
use aidash_domain::deliverable::Completion;
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::task::JoinSet;

mod contention;
mod finalization;
mod placement;

#[derive(Default)]
struct StubState {
	largest_free_bytes: Option<u64>,
	calls: Vec<String>,
	refresh: Option<tokio::sync::oneshot::Sender<tokio::sync::oneshot::Sender<u64>>>,
	checkpoint_gate: Option<Arc<super::machines::Gate>>,
}

// A0 uses the normal TLS client, including detached CSI observations.
async fn capacity_runner(state: Arc<Mutex<StubState>>) -> (String, JoinSet<()>) {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	let mut server = JoinSet::new();
	server.spawn(async move {
		let mut connections = JoinSet::new();
		while let Ok((mut stream, _)) = listener.accept().await {
			while let Some(result) = connections.try_join_next() {
				result.unwrap();
			}
			let state = state.clone();
			connections.spawn(async move {
				let mut header = Vec::new();
				while !header.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
					let mut chunk = [0; 4096];
					let read = stream.read(&mut chunk).await.unwrap_or(0);
					if read == 0 {
						return;
					}
					header.extend_from_slice(&chunk[..read]);
				}
				let path = String::from_utf8_lossy(&header)
					.split_whitespace()
					.nth(1)
					.unwrap()
					.to_owned();
				let split = header.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
				let length = String::from_utf8_lossy(&header[..split])
					.lines()
					.filter_map(|line| line.split_once(':'))
					.find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
					.map_or(0, |(_, value)| value.trim().parse::<usize>().unwrap());
				if header.len() < split + length {
					let mut rest = vec![0; split + length - header.len()];
					stream.read_exact(&mut rest).await.unwrap();
				}
				let (free, refresh, gate) = {
					let mut stub = state.lock().unwrap();
					stub.calls.push(path.clone());
					(
						stub.largest_free_bytes,
						if path == "/v2/storage-capacity" {
							stub.refresh.take()
						} else {
							None
						},
						stub.checkpoint_gate.clone(),
					)
				};
				let (status, kind, body) = if path == "/v2/storage-capacity" {
					let free = if let Some(sender) = refresh {
						let (tx, rx) = tokio::sync::oneshot::channel();
						sender.send(tx).unwrap();
						let free = rx.await.unwrap();
						state.lock().unwrap().largest_free_bytes = Some(free);
						Some(free)
					} else {
						free
					};
					(
						"200 OK",
						"application/json",
						json!({"largest_free_bytes":free}).to_string().into_bytes(),
					)
				} else if path.ends_with("/layer/checkpoint") {
					if let Some(gate) = gate {
						gate.entered.notify_one();
						gate.release.notified().await;
					}
					(
						"200 OK",
						"application/x-tar",
						tar(&[("work/shared/source.txt", b"preserved")]),
					)
				} else if path.ends_with("/pods/stop") {
					(
						"200 OK",
						"application/json",
						json!({"stopped":true,"gone":true}).to_string().into_bytes(),
					)
				} else if path.ends_with("/layer/release") {
					(
						"200 OK",
						"application/json",
						json!({"released":true}).to_string().into_bytes(),
					)
				} else {
					(
						"404 Not Found",
						"application/json",
						json!({"code":"not_found"}).to_string().into_bytes(),
					)
				};
				let mut response = format!(
					"HTTP/1.1 {status}\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
					body.len()
				)
				.into_bytes();
				response.extend(body);
				let _ = stream.write_all(&response).await;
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
	async fn new(db: &DatabaseFixture) -> Self {
		Self::with_connection(db, StubState::default(), db.connection.clone()).await
	}

	async fn with_connection(
		db: &DatabaseFixture,
		runner_state: StubState,
		connection: reinhardt::db::backends::DatabaseConnection,
	) -> Self {
		let runner = Arc::new(Mutex::new(runner_state));
		let (endpoint, server) = capacity_runner(runner.clone()).await;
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
		crate::database::lock_order::execute_fresh_row(
			&mut *tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			crate::database::lock_order::LockKey::Uuid(run_id),
			None,
			|insert| {
				insert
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
					]);
			},
		)
		.await
		.unwrap();
		if let Some(owner) = lease_owner {
			crate::database::native::query(
				&Query::insert()
					.into_table(Alias::new("run_leases"))
					.columns(["run_id", "tenant", "owner", "until"].map(Alias::new))
					.values_panic([
						Expr::value(run_id),
						Expr::value("acme"),
						Expr::value(owner),
						Expr::value(Utc::now() + chrono::Duration::minutes(5)),
					])
					.to_string(PostgresQueryBuilder),
			)
			.execute(&mut *tx)
			.await
			.unwrap();
		}
		tx.commit().await.unwrap();
		run_id
	}

	async fn place_task(&self, task_id: Uuid) -> Option<TaskPlacement> {
		self.place_with(task_id, &self.settings).await
	}

	async fn place_with(
		&self,
		task_id: Uuid,
		settings: &ExecutionPodSettings,
	) -> Option<TaskPlacement> {
		super::place_inheriting(&self.store, &self.scope, self.space, task_id, settings)
			.await
			.unwrap()
			.ok()
	}

	/// The Runner reported the Pod started with its volume: it is Running.
	async fn start_pod(&self, placed: &TaskPlacement) {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		let report = pod_report(
			placed,
			placed.fence.pod_generation.get(),
			ObservationKind::PodStarted {
				uid: format!("uid-{}", placed.fence.pod_id),
				node: "node-1".into(),
				ready: true,
				claim_uid: format!("claim-{}", placed.layer_id),
			},
		);
		ingest(&mut tx, placed, &report).await;
		tx.commit().await.unwrap();
	}

	async fn layer(&self, task: Uuid) -> TaskLayer {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		let layer = TaskLayer::objects()
			.filter(TaskLayer::field_task_id().eq(task))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		tx.commit().await.unwrap();
		layer
	}

	/// The Layer of `task` is being stowed: Saving for a Stow, its Pod
	/// draining.
	async fn assert_stowing(&self, task: Uuid) {
		let layer = self.layer(task).await;
		assert_eq!(
			(layer.state.as_str(), layer.purpose.as_deref()),
			("saving", Some("stow"))
		);
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		let pod = TaskPod::objects()
			.filter(TaskPod::field_task_id().eq(Some(task)))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		tx.commit().await.unwrap();
		assert_eq!(pod.state, "draining");
	}

	/// What the outbox and the Runner do for a Stow: the Pod stops, the copy
	/// is saved and the volume goes. The Layer ends Stowed.
	async fn finish_stow(&self, task: Uuid) {
		let layer = self.layer(task).await.id;
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		stow(&self.store, &mut tx, layer, &[]).await;
		tx.commit().await.unwrap();
	}

	/// A Live preview that runs in `run`'s Pod.
	async fn live_preview(&self, run: Uuid) {
		sqlx::query(
			"INSERT INTO core_live_previews (id,tenant,run_id,port,state,idle_seconds,absolute_seconds,started_at,last_request_at,expires_at) VALUES ($1,'acme',$2,3000,'running',900,7200,$3,$3,$4)",
		)
		.bind(Uuid::new_v4())
		.bind(run)
		.bind(Utc::now())
		.bind(Utc::now() + chrono::Duration::hours(1))
		.execute(self.store.pool.fixture_driver())
		.await
		.unwrap();
	}
}

/// Drive a stow into `Saving`: under ADR 0278, `Event::Wait` holds the live
/// Pod in `Draining` and queues the pre-stop final checkpoint in the durable
/// outbox before stopping the Pod.
async fn pending_checkpoint(
	rig: &Rig,
	placed: &TaskPlacement,
) -> crate::apps::execution::models::task_pods::LayerCheckpoint {
	rig.start_pod(placed).await;
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	lifecycle::apply(&mut tx, placed.layer_id, &Event::Wait, Utc::now())
		.await
		.unwrap()
		.unwrap();
	let rows = lifecycle::load(&mut tx, placed.layer_id)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(rows.layer.state, "saving");
	let checkpoint = rows.checkpoints.last().unwrap().clone();
	assert_eq!(checkpoint.state, "pending");
	tx.commit().await.unwrap();
	checkpoint
}

async fn release(
	rig: &Rig,
	waiting: Uuid,
	settings: &ExecutionPodSettings,
) -> super::super::wait_release::ReleaseOutcome {
	test_root(async |outside| {
		super::super::wait_release::release_for_capacity(
			outside,
			&rig.store,
			"acme",
			rig.space,
			waiting,
			false,
			Some(settings),
		)
		.await
	})
	.await
	.unwrap()
}

async fn reclaim(rig: &Rig, requester: Uuid) -> bool {
	test_root(async |outside| {
		super::super::wait_release::reclaim_storage(
			outside, &rig.store, "acme", rig.space, requester,
		)
		.await
	})
	.await
	.unwrap()
}

/// Whether `task` still has a Task Layer being used: Active.
async fn active(rig: &Rig, task: Uuid) -> bool {
	rig.layer(task).await.state == "active"
}

#[rstest::rstest]
#[tokio::test]
async fn a_waiting_holder_is_stowed_and_the_waiter_places_once_its_volume_goes(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let reader = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let reviewer = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	rig.insert_run(reader.id, "reader", "WAITING", None).await;
	rig.insert_run(reviewer.id, "reviewer", "THINKING", Some(Uuid::new_v4()))
		.await;
	let reader_pod = rig.place_task(reader.id).await.expect("reader placed");
	rig.start_pod(&reader_pod).await;
	assert!(rig.place_task(reviewer.id).await.is_none());

	let outcome = release(&rig, reviewer.id, &rig.settings).await;
	assert!(outcome.released_any);
	assert!(outcome.live_blocked.is_empty());
	rig.assert_stowing(reader.id).await;
	// The draining Pod still holds its room, and the room being freed is
	// not freed twice.
	assert!(rig.place_task(reviewer.id).await.is_none());
	assert!(!release(&rig, reviewer.id, &rig.settings).await.released_any);

	rig.finish_stow(reader.id).await;
	let stowed = rig.layer(reader.id).await;
	assert!(!stowed.has_volume);
	assert!(
		stowed.restore.is_some(),
		"the next placement restores the copy"
	);
	// Reviewer can now claim the 1-Pod Scratch Space.
	assert!(rig.place_task(reviewer.id).await.is_some());
}

#[rstest::rstest]
#[tokio::test]
async fn waiting_release_skips_a_run_locked_by_a_worker(#[future] database: DatabaseFixture) {
	let db = database.await;
	let rig = Rig::new(&db).await;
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
	let mut worker = rig
		.store
		.control_pool
		.begin_elsewhere(&rig.scope)
		.await
		.unwrap();
	crate::database::lock_order::query_one(
		&mut *worker,
		crate::database::lock_order::LockResource::TaskExecutions,
		vec![crate::database::lock_order::LockKey::Uuid(run)],
		crate::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column("id")
			.from("task_executions")
			.and_where(Expr::col("id").eq(Expr::value(run)))
			.to_owned(),
	)
	.await
	.unwrap();
	let skipped = tokio::time::timeout(
		std::time::Duration::from_secs(5),
		release(&rig, reviewer.id, &rig.settings),
	)
	.await
	.expect("release must not wait for the worker lock");
	assert!(skipped.contended);
	assert!(!skipped.released_any);
	assert!(skipped.live_blocked.is_empty());
	assert!(rig.runner.lock().unwrap().calls.is_empty());
	assert!(active(&rig, reader.id).await);
	worker.commit().await.unwrap();
	assert!(release(&rig, reviewer.id, &rig.settings).await.released_any);
	rig.assert_stowing(reader.id).await;
}

#[rstest::rstest]
#[tokio::test]
async fn live_process_blocks_release_identifies_holder_and_notifies_conductor_once(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;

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
	let reader_run = rig.insert_run(reader.id, "reader", "WAITING", None).await;
	let _reviewer_run = rig
		.insert_run(reviewer.id, "reviewer", "THINKING", Some(Uuid::new_v4()))
		.await;

	let _reader_pod = rig.place_task(reader.id).await.unwrap();
	rig.live_preview(reader_run).await;
	let outcome = release(&rig, reviewer.id, &rig.settings).await;
	assert!(!outcome.released_any);
	assert!(outcome.live_blocked.contains(&reader.id));
	assert!(active(&rig, reader.id).await);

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
	for _ in 0..2 {
		test_root(async |outside| {
			super::super::wait_release::notify_unresolvable(
				outside,
				&rig.store,
				"acme",
				rig.space,
				reviewer.id,
				&outcome.live_blocked,
				false,
			)
			.await
		})
		.await
		.unwrap();
	}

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
	let rig = Rig::new(&db).await;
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
		crate::database::lock_order::execute_update_for_mode(
			&mut *tx,
			crate::database::lock_order::LockResource::Threads,
			vec![crate::database::lock_order::LockKey::Uuid(rig.thread_id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value("conducted", true)
					.and_where(Expr::col("id").eq(Expr::value(rig.thread_id)));
			},
		)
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
					completion_review: None,
				},
			)
			.await
			.unwrap();
		rig.store
			.record_thread_tenant_in(&mut tx, plan.id, "acme", "alice")
			.await
			.unwrap();
		crate::database::lock_order::execute_update_for_mode(
			&mut *tx,
			crate::database::lock_order::LockResource::Threads,
			vec![crate::database::lock_order::LockKey::Uuid(plan.id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value("conducted", true)
					.and_where(Expr::col("id").eq(Expr::value(plan.id)));
			},
		)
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
					completion_review: None,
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

	test_root(async |outside| {
		super::super::wait_release::notify_unresolvable(
			outside,
			&rig.store,
			"acme",
			rig.space,
			waiting.id,
			&std::collections::HashSet::from([holder.id]),
			false,
		)
		.await
	})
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
	let rig = Rig::new(&db).await;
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
					completion_review: None,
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
	test_root(async |outside| ensure_base(outside, &rig.store, "acme", other_space).await).await;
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
		!test_root(async |outside| {
			super::super::wait_release::release_for_task_outage(
				outside, &rig.store, "acme", waiting.id,
			)
			.await
		})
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
		crate::database::lock_order::execute_update_for_mode(
			&mut *tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(other_run)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value("control", "PAUSED")
					.value("control_source", "system")
					.value_expr(
						reinhardt::query::Alias::new("control_revision"),
						Expr::cust("CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN control_revision + 1 ELSE control_revision END"),
					)
					.and_where(Expr::col("id").eq(Expr::value(other_run)));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	assert!(
		!test_root(async |outside| {
			super::super::wait_release::release_for_task_outage(
				outside, &rig.store, "acme", waiting.id,
			)
			.await
		})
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
async fn release_for_capacity_stops_once_start_reservation_fits_without_stowing_second_holder(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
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
	rig.insert_run(holder1.id, "reader", "WAITING", None).await;
	rig.insert_run(holder2.id, "reader", "WAITING", None).await;
	for holder in [holder1.id, holder2.id] {
		let placed = rig.place_with(holder, &settings).await.unwrap();
		rig.start_pod(&placed).await;
	}
	assert!(rig.place_with(waiter.id, &settings).await.is_none());

	let outcome = release(&rig, waiter.id, &settings).await;
	assert!(outcome.released_any);
	assert!(outcome.live_blocked.is_empty());
	let mut stowing = Vec::new();
	for holder in [holder1.id, holder2.id] {
		if !active(&rig, holder).await {
			stowing.push(holder);
		}
	}
	assert_eq!(stowing.len(), 1, "one Stow frees the room the waiter needs");
	rig.assert_stowing(stowing[0]).await;
	rig.finish_stow(stowing[0]).await;
	assert!(rig.place_with(waiter.id, &settings).await.is_some());
}

#[rstest::rstest]
#[tokio::test]
async fn maintain_skips_returned_and_backoff_waits_and_processes_active_waits(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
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
	// Its Pod is still starting: a queued first command is about to use it.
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
		crate::database::lock_order::execute_update_for_mode(
			&mut *tx,
			crate::database::lock_order::LockResource::Tasks,
			vec![crate::database::lock_order::LockKey::Uuid(ended_waiter.id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value("status", "CANCELLED")
					.and_where(Expr::col("id").eq(Expr::value(ended_waiter.id)));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	// Placement can also ask for a notice before the maintenance pass.
	for task in [returned_waiter.id, backoff_waiter.id] {
		test_root(async |outside| {
			super::super::wait_release::notify_unresolvable(
				outside,
				&rig.store,
				"acme",
				rig.space,
				task,
				&Default::default(),
				true,
			)
			.await
		})
		.await
		.unwrap();
	}
	test_root(async |outside| super::super::wait_release::maintain(outside, &rig.store).await)
		.await
		.unwrap();
	assert!(active(&rig, holder.id).await);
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
	test_root(async |outside| super::super::wait_release::maintain(outside, &rig.store).await)
		.await
		.unwrap();
	assert!(
		active(&rig, holder.id).await,
		"no Stow before the first command starts"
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

	test_root(async |outside| super::super::wait_release::maintain(outside, &rig.store).await)
		.await
		.unwrap();
	rig.assert_stowing(holder.id).await;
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

/// A waiting holder with a live Pod keeps its volume while the Space has room,
/// and gives it back through a saved copy once the storage runs short.
#[rstest::rstest]
#[tokio::test]
async fn a_waiting_holder_keeps_its_volume_until_storage_pressure_requests_a_checkpoint(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let holder = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let requester = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	rig.insert_run(holder.id, "reader", "WAITING", None).await;
	let placed = rig.place_task(holder.id).await.unwrap();
	rig.start_pod(&placed).await;
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let reserved = pod_row(&mut tx, placed.fence.pod_id).await.storage_bytes;
	assert!(reserved > 0);
	tx.commit().await.unwrap();

	let mut settings = ExecutionPodSettings {
		cpu: 2,
		memory_bytes: 4 << 30,
		capacity_bytes: 200 << 30,
		..rig.settings.clone()
	};
	assert!(!release(&rig, requester.id, &settings).await.released_any);
	assert!(active(&rig, holder.id).await);
	settings.capacity_bytes = reserved as u64;
	assert!(release(&rig, requester.id, &settings).await.released_any);
	rig.assert_stowing(holder.id).await;
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let rows = lifecycle::load(&mut tx, placed.layer_id)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(rows.checkpoints.last().unwrap().state, "pending");
	assert_eq!(rows.pod.unwrap().storage_bytes, reserved);
	tx.commit().await.unwrap();
	assert!(rig.place_task(requester.id).await.is_none());
	verify_stow(&rig, &placed, requester.id, reserved).await;
}

/// A Pod that ended before it reported its volume leaves the reservation behind.
/// It goes only when storage is short, and there is no copy to take: no command
/// ran in it.
#[rstest::rstest]
#[case::cluster(PodEndReason::Lost, "lost", true)]
#[case::space(PodEndReason::Stopped, "stopped", false)]
#[tokio::test]
async fn the_reservation_of_a_pod_that_never_started_goes_under_storage_pressure(
	#[future] database: DatabaseFixture,
	#[case] reason: PodEndReason,
	#[case] state: &str,
	#[case] cluster: bool,
) {
	let db = database.await;
	let rig = Rig::new(&db).await;
	let holder = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let requester = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	rig.insert_run(holder.id, "reader", "WAITING", None).await;
	let placed = rig.place_task(holder.id).await.unwrap();
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let report = pod_report(
		&placed,
		placed.fence.pod_generation.get(),
		ObservationKind::PodGone {
			uid: format!("uid-{}", placed.fence.pod_id),
			reason,
		},
	);
	ingest(&mut tx, &placed, &report).await;
	let pod = pod_row(&mut tx, placed.fence.pod_id).await;
	assert_eq!(pod.state, state);
	assert!(pod.storage_bytes > 0);
	tx.commit().await.unwrap();

	let mut settings = rig.settings.clone();
	settings.capacity_bytes = 200 << 30;
	settings.memory_bytes = 1;
	assert!(!release(&rig, requester.id, &settings).await.released_any);
	assert!(active(&rig, holder.id).await);
	settings.capacity_bytes = pod.storage_bytes as u64;
	settings.memory_bytes = rig.settings.memory_bytes;
	if cluster {
		use super::super::{cluster, wait_release::release_for_capacity};
		let observe = |free: u64| {
			let reading = cluster::observe(
				&rig.store,
				std::time::Instant::now(),
				&json!({"largest_free_bytes": free}),
			)
			.unwrap();
			assert_eq!(reading.free, Some(free));
		};
		// A submitted operation or startup outage has no volume request,
		// even when CSI reports no room. A sized request must still be
		// short when selecting the holder.
		let needed = settings.task_capacity.unwrap_or_default().storage_bytes;
		for (free, request) in [
			(Some(0), None),
			(Some(needed), Some(&settings)),
			(None, Some(&settings)),
		] {
			match free {
				Some(bytes) => observe(bytes),
				None => cluster::invalidate(&rig.store),
			}
			let outcome = test_root(async |outside| {
				release_for_capacity(
					outside,
					&rig.store,
					"acme",
					rig.space,
					requester.id,
					true,
					request,
				)
				.await
			})
			.await
			.unwrap();
			assert!(
				!outcome.released_any,
				"free={free:?}, sized={}",
				request.is_some()
			);
			assert!(active(&rig, holder.id).await);
		}
		observe(needed - 1);
	}
	let outcome = test_root(async |outside| {
		super::super::wait_release::release_for_capacity(
			outside,
			&rig.store,
			"acme",
			rig.space,
			requester.id,
			cluster,
			Some(&settings),
		)
		.await
	})
	.await
	.unwrap();
	assert!(outcome.released_any);
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let rows = lifecycle::load(&mut tx, placed.layer_id)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(rows.layer.state, "releasing");
	assert_eq!(rows.layer.purpose.as_deref(), Some("stow"));
	assert!(rows.checkpoints.is_empty());
	assert_eq!(rows.pod.unwrap().storage_bytes, pod.storage_bytes);
	tx.commit().await.unwrap();
	assert!(rig.place_task(requester.id).await.is_none());

	test_root(async |outside| {
		super::super::outbox::run_layer_now(outside, &rig.store, placed.layer_id).await
	})
	.await
	.unwrap();
	let stowed = rig.layer(holder.id).await;
	assert_eq!(stowed.state, "stowed");
	assert!(!stowed.has_volume);
	assert_eq!(stowed.restore, None);
	assert!(rig.place_task(requester.id).await.is_some());
}

/// Exercise the checkpoint, Pod-gone and volume-gone answers on separate outbox
/// passes, then read the archive named by the holder's next EnsurePod command.
async fn verify_stow(rig: &Rig, placed: &TaskPlacement, requester: Uuid, reserved: i64) {
	use super::super::{outbox, snapshot};
	use crate::apps::execution::models::task_pods::TaskLayerCommand;
	use aidash_domain::scratch::lifecycle::Command;
	use sha2::{Digest as _, Sha256};

	let layer = placed.layer_id;
	let holder = placed.fence.task_id;
	let canary = b"preserved";
	let expected =
		Digest::from_bytes(Sha256::digest(tar(&[("work/shared/source.txt", canary)])).into());
	// The fixture Runner streams its nonempty upper to the real blob store.
	test_root(async |outside| outbox::run_layer_now(outside, &rig.store, layer).await)
		.await
		.unwrap();
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let saved = lifecycle::load(&mut tx, layer).await.unwrap().unwrap();
	let checkpoint = saved.checkpoints.last().unwrap();
	assert_eq!(checkpoint.state, "saved");
	assert_eq!(checkpoint.digest, Some(expected.to_string()));
	assert_eq!(saved.layer.state, "releasing");
	assert!(saved.layer.has_volume);
	assert_eq!(saved.pod.unwrap().storage_bytes, reserved);
	tx.commit().await.unwrap();
	assert!(rig.place_task(requester).await.is_none());

	// The copy is safe, so the Pod stops, and its volume goes after it.
	test_root(async |outside| outbox::run_layer_now(outside, &rig.store, layer).await)
		.await
		.unwrap();
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	assert_eq!(pod_row(&mut tx, placed.fence.pod_id).await.state, "stopped");
	tx.commit().await.unwrap();
	assert!(rig.layer(holder).await.has_volume);

	test_root(async |outside| outbox::run_layer_now(outside, &rig.store, layer).await)
		.await
		.unwrap();
	let stowed = rig.layer(holder).await;
	assert_eq!(stowed.state, "stowed");
	assert!(!stowed.has_volume);
	assert_eq!(stowed.restore, Some(expected.to_string()));
	assert!(
		rig.runner
			.lock()
			.unwrap()
			.calls
			.iter()
			.any(|path| path.ends_with("/layer/release"))
	);
	let next = rig.place_task(requester).await.expect("the volume is gone");
	rig.start_pod(&next).await;
	rig.finish_stow(requester).await;

	let resumed = resume(&rig.store, &rig.scope, rig.space, holder, &rig.settings).await;
	assert_eq!(resumed.layer_id, layer);
	assert!(resumed.fence.pod_generation > placed.fence.pod_generation);
	assert_eq!(
		patched(&rig.store, &resumed).await.get("shared/source.txt"),
		Some(&Some(canary.to_vec())),
		"the new volume gets the saved file"
	);
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let commands = TaskLayerCommand::objects()
		.filter(TaskLayerCommand::field_layer_id().eq(Some(layer)))
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let restore = commands
		.into_iter()
		.find_map(
			|row| match serde_json::from_value::<Command>(row.command.0).unwrap() {
				Command::EnsurePod {
					pod_generation,
					restore: Some(digest),
					fresh: false,
					..
				} if pod_generation == resumed.fence.pod_generation => Some(digest.parse::<Digest>().unwrap()),
				_ => None,
			},
		)
		.expect("the new Pod must restore the saved upper");
	assert_eq!(restore, expected);
	let blobs = rig.store.capabilities.blob_store().await.unwrap();
	let spool = snapshot::spool_verified_blob(blobs.as_ref(), "acme", restore)
		.await
		.unwrap();
	let entries = spool.members().await.unwrap();
	let snapshot::Entry::File { offset, size } = entries["work/shared/source.txt"].entry else {
		panic!("the saved file must survive the restore");
	};
	assert_eq!(spool.read(offset, size).await.unwrap().as_slice(), canary);
}

#[rstest::rstest]
#[tokio::test]
async fn reclaim_storage_stows_waiting_then_paused_holders_excluding_requester_and_ended_tasks(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let mut rig = Rig::new(&db).await;
	rig.settings.cpu = 2;
	rig.settings.memory_bytes = 4 << 30;
	rig.settings.capacity_bytes = 200 << 30;

	let requester = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let paused = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let waiting = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let ended = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	rig.insert_run(requester.id, "reader", "WAITING", None)
		.await;
	let paused_run = rig.insert_run(paused.id, "reader", "TOOL_CALL", None).await;
	rig.insert_run(waiting.id, "reader", "WAITING", None).await;
	rig.insert_run(ended.id, "reader", "WAITING", None).await;
	for task in [requester.id, paused.id, waiting.id, ended.id] {
		let placed = rig.place_task(task).await.unwrap();
		rig.start_pod(&placed).await;
	}
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		crate::database::lock_order::execute_update_for_mode(
			&mut *tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(paused_run)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value("control", "PAUSED")
					.value("control_source", "system")
					.value_expr(
						reinhardt::query::Alias::new("control_revision"),
						Expr::cust("CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN control_revision + 1 ELSE control_revision END"),
					)
					.and_where(Expr::col("id").eq(Expr::value(paused_run)));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		// An ended Task's Layer is released by its own machine at the
		// Task's stop time, never stowed for room.
		crate::database::lock_order::execute_update_for_mode(
			&mut *tx,
			crate::database::lock_order::LockResource::Tasks,
			vec![crate::database::lock_order::LockKey::Uuid(ended.id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value("status", "COMPLETED")
					.and_where(Expr::col("id").eq(Expr::value(ended.id)));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
	let handle = recorder.handle();
	let _guard = metrics::set_default_local_recorder(&recorder);

	// 1. The first reclaim stows the WAITING (dependency/reply) holder.
	assert!(reclaim(&rig, requester.id).await);
	rig.assert_stowing(waiting.id).await;
	assert!(active(&rig, paused.id).await);
	// 2. The second stows the idle PAUSED one.
	assert!(reclaim(&rig, requester.id).await);
	rig.assert_stowing(paused.id).await;
	// 3. Nothing is left: the requester is excluded and the ended Task is
	// not a holder.
	assert!(!reclaim(&rig, requester.id).await);
	assert!(active(&rig, requester.id).await);
	assert!(active(&rig, ended.id).await);

	let metrics_text = handle.render();
	assert!(metrics_text.contains("aidash_task_layer_offloads_total"));
	assert!(metrics_text.contains("tier=\"waiting\""));
	assert!(metrics_text.contains("tier=\"paused\""));
	assert!(metrics_text.contains("outcome=\"stowing\""));
	assert!(metrics_text.contains("aidash_task_layer_offload_freed_bytes_total"));
}

#[rstest::rstest]
#[tokio::test]
async fn reclaim_storage_skips_non_dependency_waits_paused_leases_and_live_processes(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let mut rig = Rig::new(&db).await;
	rig.settings.capacity_bytes = 200 << 30;

	let requester = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let op_waiter = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let leased_paused = running(&rig.store, &rig.scope, rig.thread_id, None).await;
	let live_paused = running(&rig.store, &rig.scope, rig.thread_id, None).await;

	rig.insert_run(requester.id, "reader", "WAITING", None)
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
	for task in [requester.id, op_waiter.id, leased_paused.id, live_paused.id] {
		rig.place_task(task).await.unwrap();
	}
	rig.live_preview(live_paused_run).await;
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		crate::database::lock_order::execute_update_for_mode(
			&mut *tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(op_run)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value("pending", pending_operation_state())
					.and_where(Expr::col("id").eq(Expr::value(op_run)));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let paused_runs =
			crate::database::lock_order::SortedIds::new([leased_paused_run, live_paused_run]);
		crate::database::lock_order::execute_update_for_mode(
			&mut *tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			paused_runs
				.iter()
				.copied()
				.map(crate::database::lock_order::LockKey::Uuid)
				.collect(),
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value("control", "PAUSED")
					.value("control_source", "system")
					.value_expr(
						reinhardt::query::Alias::new("control_revision"),
						Expr::cust("CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN control_revision + 1 ELSE control_revision END"),
					)
					.and_where(Expr::col("id").is_in(paused_runs.iter().copied().map(Expr::value)));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	assert!(!reclaim(&rig, requester.id).await);
	for task in [op_waiter.id, leased_paused.id, live_paused.id] {
		assert!(active(&rig, task).await);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn sweep_pressure_keeps_a_busy_reservation_and_stows_an_independent_holder(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let mut rig = Rig::new(&db).await;
	rig.settings.cpu = 2;
	rig.settings.memory_bytes = 4 << 30;
	rig.settings.capacity_bytes = 200 << 30;
	let requester = running(&rig.store, &rig.scope, rig.thread_id, None)
		.await
		.id;
	let busy = running(&rig.store, &rig.scope, rig.thread_id, None)
		.await
		.id;
	let free = running(&rig.store, &rig.scope, rig.thread_id, None)
		.await
		.id;
	for task in [busy, free] {
		rig.insert_run(task, "reader", "WAITING", None).await;
		rig.start_pod(&rig.place_task(task).await.unwrap()).await;
	}
	let before = rig.layer(busy).await;
	assert!(before.storage_bytes > 0);
	let mut holder = rig
		.store
		.control_pool
		.begin_elsewhere(&rig.scope)
		.await
		.unwrap();
	assert_eq!(
		crate::database::lock_order::queries::query_all_models::<TaskPod>(
			&mut *holder,
			crate::database::lock_order::LockResource::ExecutionTaskPods,
			vec![crate::database::lock_order::LockKey::All],
			crate::database::lock_order::LockMode::Update,
			None,
			reinhardt::query::Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(reinhardt::query::Alias::new(TaskPod::table_name()))
				.and_where(reinhardt::query::Expr::col("task_id").eq(Expr::value(busy)))
				.order_by("id", reinhardt::query::Order::Asc)
				.to_owned(),
			Some("id"),
		)
		.await
		.unwrap()
		.len(),
		1
	);
	let attempt = || {
		tokio::time::timeout(
			std::time::Duration::from_secs(5),
			test_root(async |outside| {
				super::super::wait_release::reclaim_storage(
					outside, &rig.store, "acme", rig.space, requester,
				)
				.await
			}),
		)
	};
	assert!(attempt().await.unwrap().unwrap());
	rig.assert_stowing(free).await;
	let refusal = attempt().await.unwrap().unwrap_err();
	assert!(crate::database::sweep::busy(&refusal));
	assert_eq!(rig.layer(busy).await, before);
	assert!(rig.runner.lock().unwrap().calls.is_empty());
	holder.rollback().await.unwrap();
	assert!(attempt().await.unwrap().unwrap());
	rig.assert_stowing(busy).await;
}
