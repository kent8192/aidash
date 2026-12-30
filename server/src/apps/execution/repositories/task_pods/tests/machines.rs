//! The Task Layer machines through their persistence seam (#1731): every
//! step stores the slot the reducer returned and loads it back unchanged,
//! the outbox survives a restart, Runner observations rebuild the same slot,
//! and an ended Task's Layer releases and returns its reservation (#1577).
use super::{final_completion::running, *};
use crate::apps::execution::{
	models::task_pods::TaskLayerCommand, repositories::operations::pods::RunAuthority,
};
use crate::authorization::{Authorization, access::Access, identity::SubjectIdentity};
use crate::database::fixture::AccessFixture as _;
use crate::database::test_root;
use aidash_application::tenancy::TenancyScope;
use aidash_domain::scratch::lifecycle::{
	CheckpointKey, Command, Observation, ObservationKind, Outcome, PodEndReason, Slot,
};
use aidash_domain::{RunMetadata, RunPhase, entities::RunControl};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// What a Run can lose while work runs with its lease released.
#[derive(Clone, Copy, Debug)]
pub(in super::super) enum Lost {
	/// Its starter may no longer use the Scratch Space.
	Space,
	/// The Run is revoked.
	Run,
	/// Its agent may no longer read the Thread; its starter still may.
	Read,
	/// Its grant is gone.
	Grant,
}

/// A Run a worker leases, with its open Stint.
#[derive(Clone, Debug)]
pub(in super::super) struct Leased {
	pub(in super::super) run: Uuid,
	pub(in super::super) claim: stint::Claim,
}

/// Grant `run`, inserted without an admission, to `alice`, who started it, and
/// its agent, as an admission does. Returns who it acts for and the chain.
pub(in super::super) async fn grant(
	store: &Store,
	run: &RunMetadata,
) -> (SubjectIdentity, Vec<String>) {
	let agent = run.executor_subject(store.deployment.as_str());
	let authorization = Authorization {
		pool: store.pool.clone(),
	};
	let snapshot =
		crate::database::test_root(async |outside| authorization.snapshot(outside, "acme").await)
			.await
			.unwrap();
	let mut bundle = serde_json::to_value(&snapshot.bundle).unwrap();
	if bundle["subjects"].get(&agent).is_none() {
		bundle["subjects"][&agent] = json!({"kind": "agent", "node": run.node});
		authorization
			.replace(
				"acme",
				snapshot.revision,
				serde_json::from_value(bundle).unwrap(),
				"deployment_administrator",
			)
			.await
			.unwrap();
	}
	let credential = test_root(async |outside| {
		authorization
			.issue_credential(outside, "acme", "alice", 3600, "fixture")
			.await
	})
	.await
	.unwrap()
	.credential
	.id;
	let chain = vec!["alice".to_owned(), agent];
	sqlx::query(
		"INSERT INTO authorization_execution (run_id, task_id, thread_id, tenant, credential_id, root_subject, subject_chain)
		 VALUES ($1, $2, $3, 'acme', $4, 'alice', $5)",
	)
	.bind(run.id)
	.bind(run.task_id)
	.bind(run.thread_id)
	.bind(credential)
	.bind(&chain)
	.execute(store.pool.fixture_driver())
	.await
	.unwrap();
	let identity = SubjectIdentity {
		http_session: None,
		credential_id: credential,
		tenant: "acme".into(),
		subject: "alice".into(),
	};
	(identity, chain)
}

pub(in super::super) struct Rig {
	pub(in super::super) store: Store,
	pub(in super::super) scope: TenancyScope,
	pub(in super::super) thread: Uuid,
	pub(in super::super) space: Uuid,
	pub(in super::super) settings: ExecutionPodSettings,
	_blobs: tempfile::TempDir,
	_transport: Option<aidash_integrations::runner::fixture::Fixture>,
}

impl Rig {
	/// A Store over `db`; with `runner`, its Runner answers at that endpoint.
	pub(in super::super) async fn new(db: &DatabaseFixture, runner: Option<&str>) -> Self {
		db.tenant("acme").await;
		let mut store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			DeploymentId::parse("aidash://task-layer-machines").unwrap(),
		)
		.await
		.unwrap();
		let blobs = tempfile::tempdir().unwrap();
		let mut transport = None;
		if let Some(endpoint) = runner {
			let fixture = aidash_integrations::runner::fixture::Fixture::new(endpoint).await;
			let mut profile = (*store.capabilities.0).clone();
			profile.runner = Some(
				serde_json::from_value(json!({
					"endpoint": fixture.endpoint,
					"image": format!("sandbox@sha256:{}", "a".repeat(64)),
					"runtime_class": "fixture",
					"namespace": "fixture"
				}))
				.unwrap(),
			);
			profile.storage = blobs.path().join("storage");
			store.capabilities = crate::capabilities::Runtime::new(profile)
				.unwrap()
				.with_runner_tls(fixture.tls());
			transport = Some(fixture);
		}
		store.capabilities = store.capabilities.clone().with_blob_store(Arc::new(
			aidash_integrations::blob_store::LocalBlobStore::new(blobs.path()).unwrap(),
		));
		let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
		let thread = store
			.create_thread(&scope, "alice", "Task Layer machines")
			.await
			.unwrap();
		let settings = ExecutionPodSettings {
			fallback_images: Vec::new(),
			command_slots: 8,
			scratch_space_id: thread.scratch_space_id.to_string(),
			image: format!("host/image@sha256:{}", "a".repeat(64)),
			cpu: 1,
			cpu_millis: None,
			task_capacity: None,
			task_reservation: aidash_domain::scratch::execution_pod::TaskPodReservation {
				start_cpu_millis: 250,
				floor_cpu_millis: 250,
				start_memory_bytes: 512 << 20,
				floor_memory_bytes: 512 << 20,
			},
			memory_bytes: 4 << 30,
			capacity_bytes: 40 << 30,
			docker_enabled: false,
			tenant_id: Some("acme".into()),
		};
		Self {
			space: thread.scratch_space_id,
			thread: thread.id,
			store,
			scope,
			settings,
			_blobs: blobs,
			_transport: transport,
		}
	}

	/// The root of the Rig's local object store.
	pub(in super::super) fn blob_root(&self) -> &std::path::Path {
		self._blobs.path()
	}

	pub(in super::super) async fn task(&self) -> Uuid {
		running(&self.store, &self.scope, self.thread, None)
			.await
			.id
	}

	/// A running Task under `parent`.
	pub(in super::super) async fn child(&self, parent: Uuid) -> Uuid {
		running(&self.store, &self.scope, self.thread, Some(parent))
			.await
			.id
	}

	/// Place `task` through the production path; the Layer and its Pod row
	/// come from the seam.
	pub(in super::super) async fn place(&self, task: Uuid) -> (Uuid, TaskPlacement) {
		let placed =
			super::place_inheriting(&self.store, &self.scope, self.space, task, &self.settings)
				.await
				.unwrap()
				.expect("an empty Space fits one Task Pod");
		let layer = self.layer_of(task).await;
		(layer, placed)
	}

	pub(in super::super) async fn layer_of(&self, task: Uuid) -> Uuid {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		let layer = TaskLayer::objects()
			.filter(TaskLayer::field_task_id().eq(task))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.expect("the placement made a Task Layer")
			.id;
		tx.commit().await.unwrap();
		layer
	}

	pub(in super::super) async fn rows(&self, layer: Uuid) -> lifecycle::Rows {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		let rows = lifecycle::load(&mut tx, layer).await.unwrap().unwrap();
		tx.commit().await.unwrap();
		rows
	}

	pub(in super::super) async fn slot(&self, layer: Uuid) -> Slot {
		lifecycle::slot_of(&self.rows(layer).await).unwrap()
	}

	/// Apply `event` at `now` and check that the stored rows give back the
	/// slot the reducer returned.
	pub(in super::super) async fn step(
		&self,
		layer: Uuid,
		event: Event,
		now: DateTime<Utc>,
	) -> lifecycle::Applied {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		let applied = lifecycle::apply(&mut tx, layer, &event, now)
			.await
			.unwrap()
			.expect("the Layer exists");
		tx.commit().await.unwrap();
		if !applied
			.step
			.commands
			.iter()
			.any(|c| matches!(c, Command::ForgetLayer))
		{
			assert_eq!(
				self.slot(layer).await,
				applied.step.slot,
				"the rows give back the slot after {}",
				event.name()
			);
		}
		applied
	}

	pub(in super::super) async fn commands(&self, layer: Uuid) -> Vec<Command> {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		let rows = TaskLayerCommand::objects()
			.filter(TaskLayerCommand::field_layer_id().eq(Some(layer)))
			.all_with_executor(&mut *tx)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		rows.into_iter()
			.map(|row| serde_json::from_value(row.command.0).unwrap())
			.collect()
	}

	/// Run the outbox until every command queued for `layer` was tried.
	/// One pass runs a Layer's commands side by side, and the one that finds
	/// the slot locked goes back uncharged for a later pass.
	pub(in super::super) async fn settle_outbox(&self, layer: Uuid) {
		for _ in 0..16 {
			test_root(async |outside| outbox::run(outside, &self.store).await)
				.await
				.unwrap();
			let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
			let untried = TaskLayerCommand::objects()
				.filter(TaskLayerCommand::field_layer_id().eq(Some(layer)))
				.filter(TaskLayerCommand::field_command_kind().eq(lifecycle::LIFECYCLE_COMMANDS))
				.filter(TaskLayerCommand::field_attempts().eq(0))
				.all_with_executor(&mut *tx)
				.await
				.unwrap();
			tx.commit().await.unwrap();
			if untried.is_empty() {
				return;
			}
		}
		panic!("the outbox kept yielding a command of Layer {layer}");
	}

	pub(in super::super) async fn pods(&self) -> Vec<TaskPod> {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		let pods = TaskPod::objects()
			.filter(TaskPod::field_scratch_space_id().eq(self.space))
			.all_with_executor(&mut *tx)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		pods
	}

	pub(in super::super) async fn end_task(&self, task: Uuid) {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		crate::database::lock_order::execute_update_for_mode(
			&mut *tx,
			crate::database::lock_order::LockResource::Tasks,
			vec![crate::database::lock_order::LockKey::Uuid(task)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value("status", "COMPLETED")
					.and_where(Expr::col("id").eq(Expr::value(task)));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	/// An open Stint of `task`'s Run, which a worker holds the lease of.
	pub(in super::super) async fn leased(&self, task: Uuid) -> Leased {
		let pool = self.store.pool.fixture_driver();
		let node: String = sqlx::query_scalar("SELECT node FROM threads WHERE id = $1")
			.bind(self.thread)
			.fetch_one(pool)
			.await
			.unwrap();
		let (token, stint) = (Uuid::new_v4(), Uuid::new_v4());
		let run = RunMetadata {
			id: Uuid::new_v4(),
			task_id: task,
			thread_id: self.thread,
			node: node.parse().unwrap(),
			home_node: format!("{}/{node}", self.store.deployment.as_str()),
			agent_id: "agent".into(),
			agent_version: "1".into(),
			phase: RunPhase::Ready,
			control: RunControl::Active,
			control_revision: 0,
			control_source: Default::default(),
			step: 0,
			revision: 0,
			observed_input_seq: 0,
			ledger_worker_ready: false,
			causes: Default::default(),
			lease_owner: Some(token),
			updated_at: Utc::now(),
		};
		sqlx::query(
			"INSERT INTO task_executions (id, tenant, task_id, thread_id, node, home_node, agent_id, agent_version, phase, control, pending, lease_owner)
			 VALUES ($1, 'acme', $2, $3, $4, $5, 'agent', '1', 'READY', 'ACTIVE', $6, $7)",
		)
		.bind(run.id)
		.bind(task)
		.bind(self.thread)
		.bind(&node)
		.bind(&run.home_node)
		.bind(json!({"data": {}, "state_version": 1}))
		.bind(token)
		.execute(pool)
		.await
		.unwrap();
		sqlx::query(
			"INSERT INTO run_leases (run_id, tenant, owner, until)
			 VALUES ($1, 'acme', $2, now() + interval '1 hour')",
		)
		.bind(run.id)
		.bind(token)
		.execute(pool)
		.await
		.unwrap();
		sqlx::query(
			"INSERT INTO stints (id, tenant, run_id, agent_id, agent_version, node, started_at, lease_owner)
			 VALUES ($1, 'acme', $2, 'agent', '1', $3, now(), $4)",
		)
		.bind(stint)
		.bind(run.id)
		.bind(&node)
		.bind(token)
		.execute(pool)
		.await
		.unwrap();
		let (identity, chain) = grant(&self.store, &run).await;
		let mut access = Access::begin(&self.store, &identity).await.unwrap();
		access.subjects = chain;
		let authority = RunAuthority::of(&access, &run);
		access.finish(Ok(())).await.unwrap();
		Leased {
			run: run.id,
			claim: stint::Claim::new(authority, token, stint),
		}
	}

	/// `leased`'s Run loses what it was authorized by.
	pub(in super::super) async fn lose(&self, leased: &Leased, lost: Lost) {
		let (sql, id) = match lost {
			// It becomes a private Space of somebody else.
			Lost::Space => (
				"UPDATE scratch_spaces SET is_default = false, creator = 'bob' WHERE id = $1",
				self.space,
			),
			Lost::Run => (
				"INSERT INTO egress_run_revocations (run_id, tenant, revoked_at, reason) VALUES ($1, 'acme', now(), 'fixture')",
				leased.run,
			),
			Lost::Grant => (
				"DELETE FROM authorization_execution WHERE run_id = $1",
				leased.run,
			),
			Lost::Read => return self.deny_the_agent_its_thread().await,
		};
		sqlx::query(sql)
			.bind(id)
			.execute(self.store.pool.fixture_driver())
			.await
			.unwrap();
	}

	/// The policy stops every agent, and nobody else, from reading Threads.
	async fn deny_the_agent_its_thread(&self) {
		let authorization = Authorization {
			pool: self.store.pool.clone(),
		};
		let snapshot = crate::database::test_root(async |outside| {
			authorization.snapshot(outside, "acme").await
		})
		.await
		.unwrap();
		let mut bundle = serde_json::to_value(&snapshot.bundle).unwrap();
		let agents: Vec<_> = bundle["subjects"]
			.as_object()
			.unwrap()
			.iter()
			.filter(|(_, subject)| subject["kind"] == "agent")
			.map(|(id, _)| id.clone())
			.collect();
		let policies = bundle["policies"].as_array_mut().unwrap();
		if policies.iter().any(|policy| policy["id"] == "no-thread") {
			return;
		}
		policies.push(json!({
			"id": "no-thread",
			"effect": "deny",
			"subjects": {"ids": agents},
			"actions": ["thread.read"],
			"resources": {"kinds": ["thread"]},
		}));
		authorization
			.replace(
				"acme",
				snapshot.revision,
				serde_json::from_value(bundle).unwrap(),
				"deployment_administrator",
			)
			.await
			.unwrap();
	}

	/// Another worker takes `leased`'s Run over.
	pub(in super::super) async fn take_over(&self, leased: &Leased) {
		sqlx::query("UPDATE task_executions SET lease_owner = $1 WHERE id = $2")
			.bind(Uuid::new_v4())
			.bind(leased.run)
			.execute(self.store.pool.fixture_driver())
			.await
			.unwrap();
	}

	/// A finished Stint of `task`, so a Stint checkpoint can name it.
	pub(in super::super) async fn stint(&self, task: Uuid) -> Uuid {
		let pool = self.store.pool.fixture_driver();
		let node: String = sqlx::query_scalar("SELECT node FROM threads WHERE id = $1")
			.bind(self.thread)
			.fetch_one(pool)
			.await
			.unwrap();
		let home = format!("aidash://machines/{node}");
		let run_id = Uuid::new_v4();
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		crate::database::lock_order::execute_insert_for_mode(
			&mut *tx,
			crate::database::lock_order::LockResource::TaskExecutions,
			vec![crate::database::lock_order::LockKey::Uuid(run_id)],
			crate::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|insert| {
				insert
					.columns([
						"id",
						"tenant",
						"task_id",
						"thread_id",
						"node",
						"home_node",
						"agent_id",
						"agent_version",
						"phase",
						"control",
						"pending",
					])
					.values_panic([
						Expr::value(run_id),
						Expr::value("acme"),
						Expr::value(task),
						Expr::value(self.thread),
						Expr::value(&node),
						Expr::value(&home),
						Expr::value("agent"),
						Expr::value("1"),
						Expr::value("FAILED"),
						Expr::value("ACTIVE"),
						Expr::value(json!({"data": {}, "state_version": 1})),
					])
					.on_conflict(
						reinhardt::query::OnConflict::columns(["home_node", "task_id"])
							.do_nothing()
							.to_owned(),
					);
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		let run: Uuid = sqlx::query_scalar(
			"SELECT id FROM task_executions WHERE home_node = $1 AND task_id = $2",
		)
		.bind(&home)
		.bind(task)
		.fetch_one(pool)
		.await
		.unwrap();
		let stint = Uuid::new_v4();
		sqlx::query(
			"INSERT INTO stints (id, tenant, run_id, agent_id, agent_version, node, started_at, ended_at, end_reason)
			 VALUES ($1, 'acme', $2, 'agent', '1', $3, now(), now(), 'stopped')",
		)
		.bind(stint)
		.bind(run)
		.bind(&node)
		.execute(pool)
		.await
		.unwrap();
		stint
	}
}

pub(in super::super) fn observed(
	placed: &TaskPlacement,
	kind: ObservationKind,
	at: DateTime<Utc>,
) -> Event {
	Event::Observed(Observation {
		pod_id: Some(placed.fence.pod_id),
		task_layer_id: None,
		pod_generation: Some(placed.fence.pod_generation),
		task_generation: Some(placed.fence.task_generation),
		observed_at: at,
		kind,
	})
}

pub(in super::super) fn started(claim: &str) -> ObservationKind {
	ObservationKind::PodStarted {
		uid: "uid-1".into(),
		node: "node-1".into(),
		ready: true,
		claim_uid: claim.into(),
	}
}

/// Every step of an ended Task's Layer, from placement to release, stores
/// rows that load back as the slot the reducer returned; the Pod drains at
/// the Task's stop time, not before.
#[rstest::rstest]
#[tokio::test]
async fn task_end_drains_the_pod_at_its_stop_time_and_every_step_round_trips(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	assert!(
		rig.commands(layer).await.iter().any(|c| matches!(
			c,
			Command::EnsurePod {
				claim_uid: None,
				..
			}
		)),
		"the placement asks the Runner for the Pod"
	);
	let now = lifecycle::clock(Utc::now());
	rig.step(layer, observed(&placed, started("claim-1"), now), now)
		.await;
	assert_eq!(
		rig.slot(layer).await.layer.claim_uid.as_deref(),
		Some("claim-1")
	);
	let stop_at = now + chrono::Duration::seconds(40);
	rig.step(layer, Event::TaskEnded { stop_at }, now).await;
	// The Runner keeps reporting the running Pod, which renews its lease.
	let later = now + chrono::Duration::seconds(20);
	rig.step(layer, observed(&placed, started("claim-1"), later), later)
		.await;
	let before = rig.step(layer, Event::Tick, later).await;
	assert_eq!(
		before.step.slot.pod.as_ref().unwrap().state,
		PodState::Running,
		"a Live preview keeps the Pod until the stop time (ADR 0181)"
	);
	rig.step(
		layer,
		observed(&placed, started("claim-1"), stop_at),
		stop_at,
	)
	.await;
	let at = rig.step(layer, Event::Tick, stop_at).await;
	assert_eq!(at.step.slot.pod.as_ref().unwrap().state, PodState::Draining);
	assert_eq!(at.step.slot.layer.state, LayerState::Saving);
	assert!(
		!rig.commands(layer)
			.await
			.iter()
			.any(|c| matches!(c, Command::StopPod { .. })),
		"pre-stop checkpoint guard holds the live Pod until Final saves (ADR 0278)"
	);
	let key = at
		.step
		.commands
		.iter()
		.find_map(|c| match c {
			Command::TakeSnapshot { checkpoint, .. } => Some(*checkpoint),
			_ => None,
		})
		.expect("the final copy is taken from the live Draining Pod");
	let saved = rig
		.step(
			layer,
			Event::Observed(Observation {
				pod_id: None,
				task_layer_id: Some(layer),
				pod_generation: None,
				task_generation: Some(at.step.slot.layer.task_generation),
				observed_at: stop_at,
				kind: ObservationKind::SnapshotUploaded {
					checkpoint: key,
					digest: Digest::from_bytes([3; 32]).to_string(),
					bytes: 10,
				},
			}),
			stop_at,
		)
		.await;
	assert_eq!(saved.step.slot.layer.state, LayerState::Releasing);
	assert!(
		rig.commands(layer)
			.await
			.iter()
			.any(|c| matches!(c, Command::StopPod { .. })),
		"StopPod fires once the final checkpoint is saved"
	);
	let gone = rig
		.step(
			layer,
			observed(
				&placed,
				ObservationKind::PodGone {
					uid: "uid-1".into(),
					reason: PodEndReason::Stopped,
				},
				stop_at,
			),
			stop_at,
		)
		.await;
	let released = rig
		.step(
			layer,
			Event::Observed(Observation {
				pod_id: None,
				task_layer_id: Some(layer),
				pod_generation: None,
				task_generation: Some(gone.step.slot.layer.task_generation),
				observed_at: stop_at,
				kind: ObservationKind::VolumeGone {
					claim_uid: Some("claim-1".into()),
				},
			}),
			stop_at,
		)
		.await;
	assert_eq!(released.step.slot.layer.state, LayerState::Released);
	assert_eq!(released.step.slot.layer.outcome, Some(Outcome::Saved));
	assert_eq!(occupied(&rig.pods().await).storage_bytes, 0);
}

/// #1577: an ended Task whose claim is confirmed missing releases (Recovering,
/// then Released) and its storage reservation disappears. The Task end comes
/// from the database feed, as in production.
#[rstest::rstest]
#[tokio::test]
async fn an_ended_task_with_a_missing_claim_releases_and_returns_its_reservation(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(layer, observed(&placed, started("claim-1"), now), now)
		.await;
	assert!(occupied(&rig.pods().await).storage_bytes > 0);
	rig.end_task(task).await;
	test_root(async |outside| events::deliver(outside, &rig.store).await)
		.await
		.unwrap();
	let slot = rig.slot(layer).await;
	assert!(slot.layer.task_ended, "the Task end feed reached the Layer");
	assert_eq!(slot.pod.as_ref().unwrap().state, PodState::Draining);
	let missing = rig
		.step(
			layer,
			Event::Observed(Observation {
				pod_id: None,
				task_layer_id: Some(layer),
				pod_generation: None,
				task_generation: Some(slot.layer.task_generation),
				observed_at: now,
				kind: ObservationKind::VolumeGone {
					claim_uid: Some("claim-1".into()),
				},
			}),
			now,
		)
		.await;
	assert!(missing.step.slot.layer.lost);
	assert!(matches!(
		missing.step.slot.layer.state,
		LayerState::Recovering | LayerState::Released
	));
	// The Pod's end is still unproved; once it is, nothing holds the Layer.
	let done = rig
		.step(
			layer,
			observed(
				&placed,
				ObservationKind::PodGone {
					uid: "uid-1".into(),
					reason: PodEndReason::Stopped,
				},
				now,
			),
			now,
		)
		.await;
	assert_eq!(done.step.slot.layer.state, LayerState::Released);
	assert_eq!(done.step.slot.layer.outcome, Some(Outcome::Missing));
	assert_eq!(
		occupied(&rig.pods().await).storage_bytes,
		0,
		"the storage reservation went with the volume"
	);
}

/// A command committed before a crash runs after the restart: the outbox
/// row outlives the process that queued it, and the answer moves the Layer.
#[rstest::rstest]
#[tokio::test]
async fn a_command_committed_before_a_crash_runs_after_the_restart(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(layer, observed(&placed, started("claim-1"), now), now)
		.await;
	let stint = rig.stint(task).await;
	let ended = rig
		.step(layer, Event::StintEnded { stint_id: stint }, now)
		.await;
	let digest = Digest::from_bytes([9; 32]);
	rig.step(
		layer,
		Event::Observed(Observation {
			pod_id: None,
			task_layer_id: Some(layer),
			pod_generation: None,
			task_generation: Some(ended.step.slot.layer.task_generation),
			observed_at: now,
			kind: ObservationKind::SnapshotUploaded {
				checkpoint: CheckpointKey::Stint(stint),
				digest: digest.to_string(),
				bytes: 10,
			},
		}),
		now,
	)
	.await;
	// The volume vanishes: the newest copy is verified from the outbox.
	let lost = rig
		.step(
			layer,
			Event::Observed(Observation {
				pod_id: None,
				task_layer_id: Some(layer),
				pod_generation: None,
				task_generation: Some(ended.step.slot.layer.task_generation),
				observed_at: now,
				kind: ObservationKind::VolumeGone {
					claim_uid: Some("claim-1".into()),
				},
			}),
			now,
		)
		.await;
	assert_eq!(lost.step.slot.layer.state, LayerState::Recovering);
	assert!(
		rig.commands(layer)
			.await
			.iter()
			.any(|c| matches!(c, Command::VerifyCopy { .. })),
		"the check is committed with the transition"
	);
	// The process that committed it stops here. A new one runs the outbox:
	// the copy is not in the blob store, so the Layer starts over.
	rig.settle_outbox(layer).await;
	assert!(
		!rig.commands(layer)
			.await
			.iter()
			.any(|c| matches!(c, Command::VerifyCopy { .. })),
		"the answered command is forgotten"
	);
	let slot = rig.slot(layer).await;
	assert_ne!(slot.layer.state, LayerState::Recovering);
	assert!(
		slot.checkpoints
			.iter()
			.all(|c| c.state != aidash_domain::scratch::lifecycle::CheckpointState::Saved),
		"a copy the blob store does not hold is not counted as saved"
	);
}

/// A Runner that only answers the observation poll, with what the test put
/// in `reply`.
pub(super) async fn observation_runner(reply: Arc<Mutex<Value>>) -> String {
	stub_runner("/v3/task-pods/observations", reply).await
}

/// A Runner that answers only requests whose path contains `route`, with
/// what the test put in `reply`; anything else is 404.
pub(super) async fn stub_runner(route: &'static str, reply: Arc<Mutex<Value>>) -> String {
	gated_stub_runner(route, reply, None).await
}

pub(super) async fn gated_stub_runner(
	route: &'static str,
	reply: Arc<Mutex<Value>>,
	gate: Option<Arc<Gate>>,
) -> String {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	tokio::spawn(async move {
		loop {
			let Ok((mut stream, _)) = listener.accept().await else {
				break;
			};
			let gate = gate.clone();
			let reply = reply.clone();
			tokio::spawn(async move {
				let mut raw = Vec::new();
				loop {
					let mut chunk = [0; 4096];
					let read = stream.read(&mut chunk).await.unwrap_or(0);
					if read == 0 {
						return;
					}
					raw.extend_from_slice(&chunk[..read]);
					if raw.windows(4).any(|w| w == b"\r\n\r\n") {
						break;
					}
				}
				let head = String::from_utf8_lossy(&raw);
				let (status, body) = if head.contains(route) {
					if let Some(gate) = gate {
						gate.entered.notify_one();
						gate.release.notified().await;
					}
					("200 OK", reply.lock().unwrap().to_string())
				} else {
					("404 Not Found", json!({"code": "not_found"}).to_string())
				};
				let response = format!(
					"HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
					body.len()
				);
				let _ = stream.write_all(response.as_bytes()).await;
			});
		}
	});
	url
}

/// A restarted Runner (new boot, empty event list) whose first complete
/// snapshot lists the same Pod and volume brings the slot to the same state
/// as the poll before the restart: nothing is lost or ended by the restart.
#[rstest::rstest]
#[tokio::test]
async fn a_new_runner_boot_with_a_complete_snapshot_reaches_the_same_slot(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let reply = Arc::new(Mutex::new(Value::Null));
	let endpoint = observation_runner(reply.clone()).await;
	let rig = Rig::new(&db, Some(&endpoint)).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	{
		// The Runner acknowledged the EnsurePod.
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		lifecycle::record_ensured(
			&mut tx,
			layer,
			placed.fence.pod_generation,
			Utc::now() - chrono::Duration::seconds(5),
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}
	let snapshot = |boot: Uuid, next: u64| {
		json!({
			"boot": boot,
			"next": next,
			"observed_at": Utc::now().timestamp(),
			"settled_at": Utc::now().timestamp(),
			"complete": true,
			"snapshot": {
				"pods": [{
					"pod_id": placed.fence.pod_id,
					"task_layer_id": layer,
					"pod_generation": placed.fence.pod_generation,
					"task_generation": placed.fence.task_generation,
					"uid": "uid-1",
					"node": "node-1",
					"ready": true,
					"claim_uid": "claim-1",
					"reservation": {"cpu_millis": 250, "memory_bytes": 536870912},
					"capacity": null
				}],
				"volumes": [{"task_layer_id": layer, "claim_uid": "claim-1", "bytes": 21474836480_u64}],
				"nodes": [{"name": "node-1", "uid": "node-uid", "boot_id": "boot-1"}]
			},
			"observations": []
		})
	};
	*reply.lock().unwrap() = snapshot(Uuid::new_v4(), 7);
	poll(&rig.store).await.unwrap();
	let before = rig.slot(layer).await;
	assert_eq!(before.pod.as_ref().unwrap().state, PodState::Running);
	assert_eq!(before.layer.claim_uid.as_deref(), Some("claim-1"));
	// The Runner restarts: a new boot, a cursor from zero, the same objects.
	*reply.lock().unwrap() = snapshot(Uuid::new_v4(), 1);
	poll(&rig.store).await.unwrap();
	let after = rig.slot(layer).await;
	assert_eq!(after.layer, before.layer);
	assert_eq!(after.checkpoints, before.checkpoints);
	let (mut a, mut b) = (after.pod.unwrap(), before.pod.unwrap());
	// Only the lease moves on with the newer observation.
	assert!(a.lease_expires_at >= b.lease_expires_at);
	a.lease_expires_at = None;
	b.lease_expires_at = None;
	assert_eq!(a, b);
}

/// The Runner reports how long a Pod ran no command and the server stops it
/// after five minutes (ADR 0181). It asks once, however often the poll repeats.
#[rstest::rstest]
#[tokio::test]
async fn a_pod_without_a_command_for_five_minutes_is_asked_to_stop_once(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let reply = Arc::new(Mutex::new(Value::Null));
	let endpoint = observation_runner(reply.clone()).await;
	let rig = Rig::new(&db, Some(&endpoint)).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let snapshot = |ready: bool, idle: Option<u64>| {
		let mut pod = json!({
			"pod_id": placed.fence.pod_id,
			"task_layer_id": layer,
			"pod_generation": placed.fence.pod_generation,
			"task_generation": placed.fence.task_generation,
			"uid": "uid-1",
			"node": "node-1",
			"ready": ready,
			"claim_uid": "claim-1",
			"reservation": {"cpu_millis": 250, "memory_bytes": 536870912},
			"capacity": null
		});
		if let Some(idle) = idle {
			pod["idle_seconds"] = json!(idle);
		}
		json!({
			"boot": Uuid::new_v4(),
			"next": 1,
			"observed_at": Utc::now().timestamp(),
			"settled_at": Utc::now().timestamp() - 60,
			"complete": true,
			"snapshot": {
				"pods": [pod],
				"volumes": [{"task_layer_id": layer, "claim_uid": "claim-1", "bytes": 21474836480_u64}],
				"nodes": [{"name": "node-1", "uid": "node-uid", "boot_id": "boot-1"}]
			},
			"observations": []
		})
	};
	let stop = Command::IdleStop {
		pod_generation: placed.fence.pod_generation,
	};
	let asked = async |ready, idle| {
		*reply.lock().unwrap() = snapshot(ready, idle);
		poll(&rig.store).await.unwrap();
		let commands = rig.commands(layer).await;
		commands.iter().filter(|command| **command == stop).count()
	};
	assert_eq!(asked(true, None).await, 0, "an unknown idle time");
	assert_eq!(asked(true, Some(299)).await, 0);
	assert_eq!(asked(false, Some(300)).await, 0, "a Pod that is not ready");
	assert_eq!(asked(true, Some(300)).await, 1);
	assert_eq!(
		asked(true, Some(305)).await,
		1,
		"the request is still queued"
	);
	let slot = rig.slot(layer).await;
	assert_eq!(slot.pod.unwrap().state, PodState::Running);
}

/// The current Pod can be unschedulable while the old generation still
/// counts against capacity. Confirming its retirement frees only that Pod.
#[rstest::rstest]
#[tokio::test]
async fn retiring_pod_confirmation_preserves_the_successors_capacity_wait(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let task = rig.task().await;
	let next = rig.task().await;
	let (layer, first) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(layer, observed(&first, started("claim-1"), now), now)
		.await;
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	assert!(hand_over(&mut tx, task, next).await.unwrap());
	tx.commit().await.unwrap();
	let replacement = rig
		.step(
			layer,
			Event::Place {
				pod_id: first.fence.pod_id,
			},
			now,
		)
		.await;
	let pod = replacement.step.slot.pod.as_ref().unwrap();
	assert_eq!(pod.retiring.len(), 1);
	assert!(pod.generation > first.fence.pod_generation);

	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let current = existing(&mut *tx, rig.space, next).await.unwrap();
	let mut waiting = pod_report(
		&current,
		pod.generation.get(),
		ObservationKind::PodStarted {
			uid: "uid-2".into(),
			node: String::new(),
			ready: false,
			claim_uid: "claim-1".into(),
		},
	);
	waiting.capacity = Some(Some(PodCapacityReport::Unschedulable));
	ingest(&mut tx, &current, &waiting).await;
	let sql = Query::select()
		.column("kind")
		.from("execution_task_capacity_waits")
		.and_where(Expr::col("task_id").eq(Expr::value(next)))
		.to_string(PostgresQueryBuilder);
	let reason = || crate::database::native::query_scalar::<String>(&sql);
	assert_eq!(
		reason().scalar_one(&mut *tx).await.unwrap(),
		"unschedulable"
	);
	let ended = pod_report(
		&first,
		first.fence.pod_generation.get(),
		ObservationKind::TerminationConfirmed {
			uid: "uid-1".into(),
		},
	);
	ingest(&mut tx, &first, &ended).await;
	let rows = lifecycle::load(&mut tx, layer).await.unwrap().unwrap();
	let slot = lifecycle::slot_of(&rows).unwrap();
	assert!(slot.pod.unwrap().retiring.is_empty());
	assert_eq!(
		reason().scalar_one(&mut *tx).await.unwrap(),
		"unschedulable"
	);

	// TerminationConfirmed only applies to a Draining Pod. A current
	// unscheduled Pod disappears through the Runner's PodGone report.
	let gone = pod_report(
		&current,
		pod.generation.get(),
		ObservationKind::PodGone {
			uid: "uid-2".into(),
			reason: PodEndReason::Lost,
		},
	);
	ingest(&mut tx, &current, &gone).await;
	assert_eq!(reason().scalar_optional(&mut *tx).await.unwrap(), None);
	tx.commit().await.unwrap();
}

/// #1716b: verifying a copy holds no Space lock, so a placement in the same
/// Space goes on meanwhile.
#[rstest::rstest]
#[tokio::test]
async fn a_placement_in_the_space_proceeds_while_a_copy_is_verified(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let mut rig = Rig::new(&db, None).await;
	let gate = Arc::new(Gate::default());
	let inner = rig.store.capabilities.blob_store().await.unwrap();
	rig.store.capabilities = rig
		.store
		.capabilities
		.clone()
		.with_blob_store(Arc::new(GatedBlobs {
			inner,
			gate: gate.clone(),
		}));
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(layer, observed(&placed, started("claim-1"), now), now)
		.await;
	let stint = rig.stint(task).await;
	let ended = rig
		.step(layer, Event::StintEnded { stint_id: stint }, now)
		.await;
	let generation = ended.step.slot.layer.task_generation;
	rig.step(
		layer,
		Event::Observed(Observation {
			pod_id: None,
			task_layer_id: Some(layer),
			pod_generation: None,
			task_generation: Some(generation),
			observed_at: now,
			kind: ObservationKind::SnapshotUploaded {
				checkpoint: CheckpointKey::Stint(stint),
				digest: Digest::from_bytes([5; 32]).to_string(),
				bytes: 10,
			},
		}),
		now,
	)
	.await;
	rig.step(
		layer,
		Event::Observed(Observation {
			pod_id: None,
			task_layer_id: Some(layer),
			pod_generation: None,
			task_generation: Some(generation),
			observed_at: now,
			kind: ObservationKind::VolumeGone {
				claim_uid: Some("claim-1".into()),
			},
		}),
		now,
	)
	.await;
	catalogue(&rig.store, Digest::from_bytes([5; 32])).await;
	let store = rig.store.clone();
	let verifying =
		tokio::spawn(
			async move { test_root(async |outside| outbox::run(outside, &store).await).await },
		);
	gate.entered.notified().await;
	// The copy is being checked now. Another Task of the Space is placed.
	let other = rig.task().await;
	let placed_other = tokio::time::timeout(std::time::Duration::from_secs(10), async {
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let placed = place(&rig.store, &mut tx, "acme", rig.space, other, &rig.settings)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		placed
	})
	.await
	.expect("the placement does not wait for the copy check");
	assert!(placed_other.is_some());
	gate.release.notify_one();
	verifying.await.unwrap().unwrap();
}

/// Catalogue `digest` without its bytes, so checking it asks the store.
pub(super) async fn catalogue(store: &Store, digest: Digest) {
	sqlx::query(
		"INSERT INTO core_blobs (tenant, digest, size, storage_generation) \
		 VALUES ('acme', $1, 16, 1)",
	)
	.bind(digest.to_string())
	.execute(store.pool.fixture_driver())
	.await
	.unwrap();
}

#[derive(Default)]
pub(super) struct Gate {
	pub(super) entered: tokio::sync::Notify,
	pub(super) release: tokio::sync::Notify,
}

/// A blob store that waits at the gate before it says whether it holds an
/// object.
pub(super) struct GatedBlobs {
	pub(super) inner: Arc<dyn aidash_application::ports::blob_store::BlobStore>,
	pub(super) gate: Arc<Gate>,
}

#[async_trait::async_trait]
impl aidash_application::ports::blob_store::BlobStore for GatedBlobs {
	async fn put_if_absent(
		&self,
		tenant: &str,
		digest: Digest,
		size: u64,
		input: aidash_application::ports::blob_store::BlobReader,
	) -> aidash_application::Result<aidash_application::ports::blob_store::PutResult> {
		self.inner.put_if_absent(tenant, digest, size, input).await
	}
	async fn get(
		&self,
		tenant: &str,
		digest: Digest,
		range: Option<std::ops::Range<u64>>,
	) -> aidash_application::Result<Option<aidash_application::ports::blob_store::BlobReader>> {
		self.inner.get(tenant, digest, range).await
	}
	async fn exists(&self, tenant: &str, digest: Digest) -> aidash_application::Result<bool> {
		self.gate.entered.notify_one();
		self.gate.release.notified().await;
		self.inner.exists(tenant, digest).await
	}
	async fn delete(&self, tenant: &str, digest: Digest) -> aidash_application::Result<()> {
		self.inner.delete(tenant, digest).await
	}
	async fn delete_tenant(&self, tenant: &str) -> aidash_application::Result<()> {
		self.inner.delete_tenant(tenant).await
	}
	async fn put_if_absent_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
		size: u64,
		generation: aidash_application::ports::blob_store::StorageGeneration,
		input: aidash_application::ports::blob_store::BlobReader,
	) -> aidash_application::Result<aidash_application::ports::blob_store::PutResult> {
		self.inner
			.put_if_absent_at(io, tenant, digest, size, generation, input)
			.await
	}
	async fn get_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
		generation: aidash_application::ports::blob_store::StorageGeneration,
		range: Option<std::ops::Range<u64>>,
	) -> aidash_application::Result<Option<aidash_application::ports::blob_store::BlobReader>> {
		self.inner
			.get_at(io, tenant, digest, generation, range)
			.await
	}
	async fn exists_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
		generation: aidash_application::ports::blob_store::StorageGeneration,
	) -> aidash_application::Result<bool> {
		self.gate.entered.notify_one();
		self.gate.release.notified().await;
		self.inner.exists_at(io, tenant, digest, generation).await
	}
	async fn delete_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		digest: aidash_domain::capabilities::Digest,
		generation: aidash_application::ports::blob_store::StorageGeneration,
	) -> aidash_application::Result<()> {
		self.inner.delete_at(io, tenant, digest, generation).await
	}
	async fn stage_stream_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		tenant: &str,
		input: aidash_application::ports::blob_store::BlobReader,
	) -> aidash_application::Result<aidash_application::ports::blob_store::StagedBlob> {
		self.inner.stage_stream_at(io, tenant, input).await
	}
	async fn publish_staged_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		staged: aidash_application::ports::blob_store::StagedBlob,
		generation: aidash_application::ports::blob_store::StorageGeneration,
	) -> aidash_application::Result<aidash_application::ports::blob_store::PutResult> {
		self.inner.publish_staged_at(io, staged, generation).await
	}
	async fn abort_staged_at(
		&self,
		io: aidash_application::ports::blob_store::OutsideIo<'_>,
		staged: aidash_application::ports::blob_store::StagedBlob,
	) -> aidash_application::Result<()> {
		self.inner.abort_staged_at(io, staged).await
	}
}

/// A Thread wipe checks every Task Layer that holds a volume or a copy, not
/// only Active ones. A Layer being saved with its volume, and then the same
/// Layer Stowed with a saved copy, each keep the wipe from completing: the
/// first cannot be cleared without a sandbox, the second's copy would bring
/// the Thread's files back on restore.
#[rstest::rstest]
#[tokio::test]
async fn a_thread_wipe_waits_for_a_saving_volume_and_a_stowed_copy(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	// The volume is there and carries no receipt of this wipe.
	let reply = Arc::new(Mutex::new(json!({"wiped": false, "volume": "present"})));
	let endpoint = stub_runner("/files/clear-status", reply.clone()).await;
	let rig = Rig::new(&db, Some(&endpoint)).await;
	use reinhardt::query::{
		Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
	};
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	crate::database::lock_order::execute_update_for_mode(
		&mut *tx,
		crate::database::lock_order::LockResource::Threads,
		vec![crate::database::lock_order::LockKey::Uuid(rig.thread)],
		crate::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value("scratch_wipe_requested", true)
				.and_where(Expr::col("id").eq(Expr::value(rig.thread)));
		},
	)
	.await
	.unwrap();
	let ticket = crate::database::native::query_scalar::<String>(
		&Query::select()
			.expr(Expr::col("xmin").cast_as("text"))
			.from("threads")
			.and_where(Expr::col("id").eq(Expr::value(rig.thread)))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let request = ThreadWipe {
		tenant: "acme",
		thread: rig.thread,
		space: rig.space,
		ticket: &ticket,
		generation: 0,
		deleted: false,
	};
	let wipe = async || {
		test_root(async |outside| {
			wipe_thread(outside, &rig.store, &request, Some(&rig.settings)).await
		})
		.await
		.expect_err("the wipe must not complete")
		.to_string()
	};
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(layer, observed(&placed, started("claim-1"), now), now)
		.await;
	let saving = rig.step(layer, Event::Wait, now).await;
	assert_eq!(saving.step.slot.layer.state, LayerState::Saving);
	assert!(rig.rows(layer).await.layer.has_volume);
	let error = wipe().await;
	assert!(error.contains("is saving with its volume"), "{error}");

	let key = saving
		.step
		.commands
		.iter()
		.find_map(|c| match c {
			Command::TakeSnapshot { checkpoint, .. } => Some(*checkpoint),
			_ => None,
		})
		.expect("the stow copy is taken from the live Draining Pod");
	let saved = rig
		.step(
			layer,
			Event::Observed(Observation {
				pod_id: None,
				task_layer_id: Some(layer),
				pod_generation: None,
				task_generation: Some(saving.step.slot.layer.task_generation),
				observed_at: now,
				kind: ObservationKind::SnapshotUploaded {
					checkpoint: key,
					digest: Digest::from_bytes([4; 32]).to_string(),
					bytes: 10,
				},
			}),
			now,
		)
		.await;
	let gone = rig
		.step(
			layer,
			observed(
				&placed,
				ObservationKind::PodGone {
					uid: "uid-1".into(),
					reason: PodEndReason::Stopped,
				},
				now,
			),
			now,
		)
		.await;
	// The volume goes once the copy is saved and the Pod stops; the copy stays.
	let _ = saved;
	let stowed = if gone.step.slot.layer.state == LayerState::Stowed {
		gone
	} else {
		rig.step(
			layer,
			Event::Observed(Observation {
				pod_id: None,
				task_layer_id: Some(layer),
				pod_generation: None,
				task_generation: Some(gone.step.slot.layer.task_generation),
				observed_at: now,
				kind: ObservationKind::VolumeGone {
					claim_uid: Some("claim-1".into()),
				},
			}),
			now,
		)
		.await
	};
	assert_eq!(stowed.step.slot.layer.state, LayerState::Stowed);
	assert!(!rig.rows(layer).await.layer.has_volume);
	assert!(stowed.step.slot.layer.restore.is_some() || stowed.step.slot.newest_saved().is_some());
	// An absent claim is no proof either: the Runner says so for a Layer
	// whose copy lives on.
	*reply.lock().unwrap() = json!({"wiped": false, "volume": "absent"});
	let error = wipe().await;
	assert!(error.contains("stored copy"), "{error}");
}

/// Only the Layer of an ended Task that could not be saved is discardable: a
/// running Task's Recovering Layer or a waiting Task's Unsaved one is not, so
/// the discard API and the list of Layers to decide on share one gate.
#[rstest::rstest]
#[tokio::test]
async fn only_an_ended_tasks_unsaved_layer_is_discardable(#[future] database: DatabaseFixture) {
	use crate::apps::execution::repositories::task_pods::unsaved::discardable;
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let task = rig.task().await;
	let (layer, _) = rig.place(task).await;
	let row = rig.rows(layer).await.layer;
	let gate = |state: LayerState, ended: bool, discarded: bool| {
		let mut layer = row.clone();
		layer.state = state.as_str().to_owned();
		layer.task_ended = ended;
		layer.discarded = discarded;
		discardable(&layer)
	};
	for state in [LayerState::Unsaved, LayerState::Recovering] {
		assert!(
			!gate(state, false, false),
			"{state:?} of a Task that has not ended"
		);
		assert!(gate(state, true, false), "{state:?} of an ended Task");
		assert!(!gate(state, true, true), "{state:?} already discarded");
	}
	for state in [
		LayerState::Active,
		LayerState::Saving,
		LayerState::Stowed,
		LayerState::Releasing,
		LayerState::Released,
	] {
		assert!(!gate(state, true, false), "{state:?}");
	}
}

/// Place the Task Pod of `leased`'s Run in `space`, as its worker does.
async fn place_leased(
	rig: &Rig,
	leased: &Leased,
	space: &aidash_domain::scratch::ScratchSpace,
	task: Uuid,
) -> Result<TaskPlacement> {
	test_root(async |outside| {
		crate::apps::execution::repositories::operations::pods::place(
			outside,
			&rig.store,
			leased.claim.authority(),
			&Default::default(),
			space,
			"acme",
			task,
			&rig.settings.image,
			&mut rig.settings.clone(),
		)
		.await
	})
	.await
}

async fn space_of(rig: &Rig) -> aidash_domain::scratch::ScratchSpace {
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let space =
		crate::apps::workspaces::repositories::scratch::hold_for_use(&mut *tx, "acme", rig.space)
			.await
			.unwrap()
			.unwrap();
	tx.commit().await.unwrap();
	space
}

/// Placement prepares inherited trees and the Runner stages the Layer with the
/// Run's lease released. A Run that lost its authority meanwhile gets no Pod,
/// and the Layer that was staged for it is not recorded as mounted.
#[rstest::rstest]
#[case::space(Lost::Space)]
#[case::run(Lost::Run)]
#[case::thread(Lost::Read)]
#[case::grant(Lost::Grant)]
#[tokio::test]
async fn a_run_without_authority_is_neither_placed_nor_mounted(
	#[future] database: DatabaseFixture,
	#[case] lost: Lost,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (mounting, placing) = (rig.task().await, rig.task().await);
	let (layer, staged) = rig.place(mounting).await;
	let before = rig.rows(layer).await.layer;
	let (mount, placer) = (rig.leased(mounting).await, rig.leased(placing).await);
	let space = space_of(&rig).await;
	rig.lose(&mount, lost).await;
	rig.lose(&placer, lost).await;

	let mounted = test_root(async |outside| {
		stint::mounted(outside, &rig.store, "acme", &staged, Some(&mount.claim)).await
	})
	.await;
	assert!(
		matches!(&mounted, Err(error) if error.is_forbidden()),
		"{mounted:?}"
	);
	assert_eq!(rig.rows(layer).await.layer, before);

	let placed = place_leased(&rig, &placer, &space, placing).await;
	assert!(
		matches!(&placed, Err(error) if error.is_forbidden()),
		"{placed:?}"
	);
	assert_eq!(rig.pods().await.len(), 1, "only the first Task has a Pod");
}

/// A placement and a mount belong to the worker that asked for them. One that
/// lost the Run, or whose Stint ended, while the tree was prepared or the
/// Layer staged records neither.
#[rstest::rstest]
#[case::taken_over("UPDATE task_executions SET lease_owner = gen_random_uuid() WHERE id = $1")]
#[case::expired("UPDATE run_leases SET until = now() - interval '1 second' WHERE run_id = $1")]
#[case::stopped(
	"UPDATE task_executions SET control = 'PAUSED', control_source = 'system', control_revision = CASE WHEN control IS DISTINCT FROM 'PAUSED' THEN control_revision + 1 ELSE control_revision END WHERE id = $1"
)]
#[case::stint_ended("UPDATE stints SET ended_at = now(), end_reason = 'stopped' WHERE run_id = $1")]
#[tokio::test]
async fn a_worker_that_lost_its_run_neither_places_nor_mounts(
	#[future] database: DatabaseFixture,
	#[case] lost: &'static str,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (mounting, placing) = (rig.task().await, rig.task().await);
	let (layer, staged) = rig.place(mounting).await;
	let before = rig.rows(layer).await.layer;
	let (mount, placer) = (rig.leased(mounting).await, rig.leased(placing).await);
	let space = space_of(&rig).await;
	for run in [mount.run, placer.run] {
		let changed = sqlx::query(lost)
			.bind(run)
			.execute(rig.store.pool.fixture_driver())
			.await
			.unwrap();
		assert_eq!(changed.rows_affected(), 1);
	}

	let mounted = test_root(async |outside| {
		stint::mounted(outside, &rig.store, "acme", &staged, Some(&mount.claim)).await
	})
	.await;
	let placed = place_leased(&rig, &placer, &space, placing).await;

	for refused in [mounted, placed.map(drop)] {
		assert!(
			matches!(&refused, Err(crate::Error::Conflict(reason)) if reason == "worker lease lost"),
			"{refused:?}"
		);
	}
	assert_eq!(rig.rows(layer).await.layer, before);
	assert_eq!(rig.pods().await.len(), 1, "only the first Task has a Pod");
}

/// A revocation and a transaction that commits work for the Run exclude each
/// other: the revocation waits for the commit, and nothing commits after it.
#[rstest::rstest]
#[tokio::test]
async fn a_revocation_waits_for_work_the_run_is_committing(#[future] database: DatabaseFixture) {
	use crate::apps::execution::repositories::operations::read_recheck::mark_revoked;
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let task = rig.task().await;
	let leased = rig.leased(task).await;
	let authority = leased.claim.authority();
	let mut committing = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	authority.hold(&mut committing).await.unwrap();

	let (store, run) = (rig.store.clone(), leased.run);
	let mut revoking = tokio::spawn(crate::database::run_owner(crate::database::run_root(
		async move |outside| mark_revoked(outside, &store, "acme", run).await,
	)));
	assert!(
		tokio::time::timeout(std::time::Duration::from_millis(500), &mut revoking)
			.await
			.is_err(),
		"the Run was revoked under work that is committing"
	);
	committing.commit().await.unwrap();
	revoking.await.unwrap().unwrap();

	let mut late = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let refused = authority.hold(&mut late).await.map(drop);
	assert!(
		matches!(&refused, Err(error) if error.is_forbidden()),
		"{refused:?}"
	);
}
