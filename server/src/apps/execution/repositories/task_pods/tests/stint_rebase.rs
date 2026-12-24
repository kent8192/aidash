//! Stint start pins a live Layer until the outbox has stopped the idle Pod
//! and saved its copy. Placement, Fold and Rebase read from the blob store.
use super::{final_completion::running, *};
use crate::apps::execution::repositories::task_pods::publication::fixtures;
use crate::database::fixture::PoolFixture as _;
use crate::database::test_root;
use aidash_application::tenancy::TenancyScope;
use aidash_domain::agent_result::PodNotice;
use aidash_domain::deliverable::Completion;
use serde_json::{Value, json};
use std::{
	collections::BTreeMap,
	sync::{Arc, Mutex},
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// How the stub Runner answers.
#[derive(Clone, Copy)]
enum Behavior {
	/// Quiesce an idle Pod and stream a file in its checkpoint.
	Answers,
	/// Refuses every layer route as `stale_generation`.
	Refuses,
	/// Answers every layer route `layer_gone`: the volume does not exist.
	Gone,
}

/// One `(route, pod_generation, task_generation)` per request, in order.
type Calls = Arc<Mutex<Vec<(String, i64, i64)>>>;

async fn runner(behavior: Arc<Mutex<Behavior>>) -> (String, Calls) {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	let calls = Calls::default();
	let seen = calls.clone();
	tokio::spawn(async move {
		loop {
			let (mut stream, _) = listener.accept().await.unwrap();
			let (behavior, seen) = (behavior.clone(), seen.clone());
			tokio::spawn(async move {
				let mut raw = Vec::new();
				let (head, length) = loop {
					let mut chunk = [0; 4096];
					let read = stream.read(&mut chunk).await.unwrap();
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
					raw.extend_from_slice(&chunk[..read]);
				}
				let body: Value =
					serde_json::from_slice(&raw[length.0..length.0 + length.1]).unwrap();
				let route = head.split_whitespace().nth(1).unwrap().to_owned();
				let route = route.splitn(5, '/').nth(4).unwrap_or_default().to_owned();
				let pod = body["placement"]["pod_generation"].as_i64().unwrap();
				let task = body["placement"]["task_generation"].as_i64().unwrap();
				seen.lock().unwrap().push((route.clone(), pod, task));
				let (status, kind, reply) = match (*behavior.lock().unwrap(), route.as_str()) {
					(Behavior::Refuses, _) => (
						409,
						"application/json",
						json!({"code":"stale_generation","message":"Task Pod placement has changed"})
							.to_string()
							.into_bytes(),
					),
					(Behavior::Gone, _) => (
						409,
						"application/json",
						json!({"code":"layer_gone","message":"Task Layer volume no longer exists"})
							.to_string()
							.into_bytes(),
					),
					(Behavior::Answers, "layer/quiesce") => (
						200,
						"application/json",
						json!({"quiescent":true}).to_string().into_bytes(),
					),

					(Behavior::Answers, "layer/checkpoint") => {
						(200, "application/x-tar", tar(&[("work/shared/saved.txt", b"saved")]))
					}
					(_, other) => panic!("unexpected Runner route {other}"),
				};
				let head = format!(
					"HTTP/1.1 {status} X\r\ncontent-type: {kind}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
					reply.len()
				);
				stream.write_all(head.as_bytes()).await.unwrap();
				stream.write_all(&reply).await.unwrap();
				stream.shutdown().await.ok();
			});
		}
	});
	(url, calls)
}

struct Rig {
	store: Store,
	scope: TenancyScope,
	space: Uuid,
	task: Uuid,
	settings: ExecutionPodSettings,
	_blobs: tempfile::TempDir,
	_runner: aidash_integrations::runner::fixture::Fixture,
}

impl Rig {
	async fn new(db: &DatabaseFixture, endpoint: &str) -> Self {
		db.tenant("acme").await;
		let mut store = Store::from_pool(
			db.connection.clone().into_postgres().unwrap(),
			DeploymentId::parse("aidash://stint-rebase").unwrap(),
		)
		.await
		.unwrap();
		let blobs = tempfile::tempdir().unwrap();
		let runner = aidash_integrations::runner::fixture::Fixture::new(endpoint).await;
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
			.create_thread(&scope, "alice", "Stint Rebase")
			.await
			.unwrap();
		let task = running(&store, &scope, thread.id, None).await.id;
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
			capacity_bytes: 40 << 30,
			docker_enabled: false,
			tenant_id: Some("acme".into()),
		};
		Self {
			store,
			scope,
			space,
			task,
			settings,
			_blobs: blobs,
			_runner: runner,
		}
	}

	async fn dispatch(&self) {
		// The first pass may claim the snapshot while the stop is still in flight.
		{
			let before = self.layer().await.id;
			test_root(async |outside| outbox::run_layer_now(outside, &self.store, before).await)
				.await
		}
		.unwrap();
		let before = self.layer().await.id;
		test_root(async |outside| outbox::run_layer_now(outside, &self.store, before).await)
			.await
			.unwrap();
	}

	async fn place(&self) -> TaskPlacement {
		super::place_inheriting(
			&self.store,
			&self.scope,
			self.space,
			self.task,
			&self.settings,
		)
		.await
		.unwrap()
		.unwrap()
	}

	/// Another Task's Fold: the Space Base gains a file.
	async fn advance_base(&self, expected: &str) {
		let digest =
			fixtures::store_blobs(&self.store, "acme", [b"folded by another Task".to_vec()]).await
				[0];
		let next = SpaceBaseManifest::new([("dir/file".to_string(), digest)].into()).unwrap();
		test_root(async |outside| {
			self.store
				.publish(
					outside,
					"acme",
					self.space,
					Some(expected.parse().unwrap()),
					&next,
				)
				.await
		})
		.await
		.unwrap();
	}

	/// The Runner reported the Pod started and ready: it is Running.
	async fn run(&self, placed: &TaskPlacement) {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		let generation = placed.fence.pod_generation.get();
		ingest(
			&mut tx,
			placed,
			&pod_report(placed, generation, started(true)),
		)
		.await;
		assert_eq!(pod_row(&mut tx, placed.fence.pod_id).await.state, "running");
		tx.commit().await.unwrap();
	}

	/// The Runner reported the Pod gone, lost: it is Lost.
	async fn lose(&self, placed: &TaskPlacement) {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		let generation = placed.fence.pod_generation.get();
		ingest(
			&mut tx,
			placed,
			&pod_report(placed, generation, gone(PodEndReason::Lost)),
		)
		.await;
		assert_eq!(pod_row(&mut tx, placed.fence.pod_id).await.state, "lost");
		tx.commit().await.unwrap();
	}

	async fn layer(&self) -> TaskLayer {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		TaskLayer::objects()
			.filter(TaskLayer::field_task_id().eq(self.task))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap()
	}

	async fn pod(&self) -> TaskPod {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		TaskPod::objects()
			.filter(TaskPod::field_task_id().eq(Some(self.task)))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap()
	}

	async fn start(&self, stint: Uuid) -> Vec<PodNotice> {
		test_root(async |outside| {
			stint::start_task(outside, &self.store, self.task, "acme", stint).await
		})
		.await
		.unwrap()
	}

	/// The Pod never started and its placement is given up: the Layer is
	/// stowed, the Pod stops, and the volume no sandbox reported is deleted
	/// without a copy.
	async fn retire(&self, placed: &TaskPlacement) {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		retire_provisioning(&mut tx, self.space, self.task)
			.await
			.unwrap();
		let generation = placed.fence.pod_generation.get();
		ingest(
			&mut tx,
			placed,
			&pod_report(placed, generation, gone(PodEndReason::Stopped)),
		)
		.await;
		let rows = lifecycle::load(&mut tx, placed.layer_id)
			.await
			.unwrap()
			.unwrap();
		let deleted = Event::Observed(aidash_domain::scratch::lifecycle::Observation {
			pod_id: None,
			task_layer_id: Some(placed.layer_id),
			pod_generation: None,
			task_generation: std::num::NonZeroU64::new(rows.layer.task_generation as u64),
			observed_at: Utc::now(),
			kind: aidash_domain::scratch::lifecycle::ObservationKind::VolumeGone {
				claim_uid: None,
			},
		});
		lifecycle::apply(&mut tx, placed.layer_id, &deleted, Utc::now())
			.await
			.unwrap()
			.unwrap();
		tx.commit().await.unwrap();
	}

	/// A Stow under storage pressure: the Pod stops, its upper (`files`) is
	/// saved and the volume goes.
	async fn stow(&self, files: &[(&str, &[u8])]) {
		let layer = self.layer().await.id;
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		stow(&self.store, &mut tx, layer, files).await;
		tx.commit().await.unwrap();
	}

	async fn complete(&self) {
		let key = format!("complete-{}", self.task);
		self.store
			.complete_from_run(
				&self.scope,
				self.task,
				"alice",
				&key,
				&Completion::new(self.task, &key, "done".into(), None),
				Default::default(),
				None,
				&[],
			)
			.await
			.unwrap();
	}

	/// `task` runs once and Folds `content` to `shared/notes.txt`.
	async fn fold(&mut self, task: Uuid, content: &[u8]) {
		self.task = task;
		let placed = self.place().await;
		self.run(&placed).await;
		self.stow(&[("work/shared/notes.txt", content)]).await;
		self.complete().await;
		super::settle_trees(&self.store).await;
	}

	/// More root Tasks of the Thread. A completed one may close it, so they start
	/// before.
	async fn more<const N: usize>(&self) -> [Uuid; N] {
		let task =
			test_root(async |outside| self.store.task(outside, &self.scope, self.task).await)
				.await
				.unwrap();
		let mut more = [Uuid::nil(); N];
		for id in &mut more {
			*id = running(&self.store, &self.scope, task.thread_id, None)
				.await
				.id;
		}
		more
	}

	async fn published(&self) -> Option<i64> {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		crate::apps::workspaces::repositories::lineage::outputs::last_space_file_in(
			&mut *tx, "acme", self.space,
		)
		.await
		.unwrap()
	}

	async fn current_files(&self) -> fold::Files {
		let row = test_root(async |outside| {
			bases::ensure(outside, &self.store, "acme", self.space).await
		})
		.await
		.unwrap();
		fold::load_base(&self.store, "acme", &row.digest, row.manifest_bytes as u64)
			.await
			.unwrap()
	}
}

#[rstest::rstest]
#[tokio::test]
async fn rebase_pins_until_the_outbox_stops_the_idle_pod_and_saves_a_copy(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (url, calls) = runner(Arc::new(Mutex::new(Behavior::Answers))).await;
	let rig = Rig::new(&db, &url).await;
	let first = rig.place().await;
	rig.run(&first).await;
	let before = rig.layer().await;
	rig.advance_base(&first.base_manifest).await;

	let first_stint = Uuid::new_v4();
	assert_eq!(rig.start(first_stint).await, [PodNotice::RunnerPin]);
	assert_eq!(rig.layer().await.base_version_id, before.base_version_id);
	assert!(calls.lock().unwrap().is_empty());
	rig.dispatch().await;
	assert_eq!(rig.start(first_stint).await, [PodNotice::RunnerPin]);
	// The copy is saved, but its Checkpoint Tree is still being built.
	assert_eq!(rig.start(Uuid::new_v4()).await, [PodNotice::TreePin]);
	assert_eq!(rig.layer().await.base_version_id, before.base_version_id);
	super::settle_trees(&rig.store).await;
	let notices = rig.start(Uuid::new_v4()).await;
	assert!(notices.is_empty(), "{notices:?}");
	let layer = rig.layer().await;
	assert_ne!(layer.base_version_id, before.base_version_id);
	assert_ne!(layer.space_ancestor_id, before.space_ancestor_id);
	let calls = calls.lock().unwrap().clone();
	let routes: Vec<_> = calls.iter().map(|c| c.0.as_str()).collect();
	assert_eq!(routes, ["layer/quiesce", "layer/checkpoint"]);
	// The quiesce ended the incarnation, so the read names the next one.
	let generation = first.fence.pod_generation.get() as i64;
	assert_eq!(calls[0].1, generation);
	assert!(calls[1].1 > generation);
	let pod = rig.pod().await;
	assert_eq!(
		(pod.state.as_str(), pod.generation),
		("stopped", calls[1].1)
	);
}

#[rstest::rstest]
#[tokio::test]
async fn a_runner_refusal_pins_the_stint_and_the_next_stint_retries(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let behavior = Arc::new(Mutex::new(Behavior::Refuses));
	let (url, calls) = runner(behavior.clone()).await;
	let rig = Rig::new(&db, &url).await;
	let first = rig.place().await;
	rig.run(&first).await;
	let before = rig.layer().await;
	rig.advance_base(&first.base_manifest).await;
	let stint = Uuid::new_v4();

	assert_eq!(rig.start(stint).await, [PodNotice::RunnerPin]);
	assert!(calls.lock().unwrap().is_empty());
	rig.dispatch().await;
	assert_eq!(rig.pod().await.state, "running");
	assert_eq!(rig.layer().await.base_version_id, before.base_version_id);
	let attempted = calls.lock().unwrap().len();
	assert!(attempted > 0);
	assert_eq!(rig.start(stint).await, [PodNotice::RunnerPin]);
	assert_eq!(calls.lock().unwrap().len(), attempted);

	rig.lose(&first).await;
	assert_eq!(rig.start(Uuid::new_v4()).await, [PodNotice::RunnerPin]);
	assert_eq!(
		rig.layer().await.space_ancestor_id,
		before.space_ancestor_id
	);
	*behavior.lock().unwrap() = Behavior::Answers;
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	lifecycle::apply(
		&mut tx,
		first.layer_id,
		&Event::Tick,
		Utc::now() + chrono::Duration::minutes(1),
	)
	.await
	.unwrap();
	// Make the command queued by the advanced clock due to the outbox.
	crate::database::native::query(
		&Query::update()
			.table("execution_task_layer_commands")
			.value_expr("next_attempt_at", Expr::value(Utc::now()))
			.and_where(Expr::col("layer_id").eq(Expr::value(first.layer_id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	rig.dispatch().await;
	super::settle_trees(&rig.store).await;
	let notices = rig.start(Uuid::new_v4()).await;
	assert!(notices.is_empty(), "{notices:?}");
	assert_ne!(rig.layer().await.base_version_id, before.base_version_id);
}

#[rstest::rstest]
#[tokio::test]
async fn completion_resumes_fold_after_outbox_saves_the_live_layer(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (url, calls) = runner(Arc::new(Mutex::new(Behavior::Answers))).await;
	let rig = Rig::new(&db, &url).await;
	let first = rig.place().await;
	rig.run(&first).await;
	rig.complete().await;
	assert!(rig.layer().await.fold_pending);
	assert!(calls.lock().unwrap().is_empty());
	assert!(rig.current_files().await.is_empty());
	rig.dispatch().await;
	// The saved copy is folded once its Checkpoint Tree is built.
	assert!(rig.layer().await.fold_pending);
	super::settle_trees(&rig.store).await;
	assert!(!rig.layer().await.fold_pending);
	assert_eq!(
		rig.current_files().await.get("shared/saved.txt"),
		Some(&Digest::from_bytes(sha2::Sha256::digest(b"saved").into()))
	);
	assert_eq!(calls.lock().unwrap().len(), 1);
}

#[rstest::rstest]
#[tokio::test]
async fn child_waits_once_then_mounts_the_saved_parent_copy(#[future] database: DatabaseFixture) {
	let db = database.await;
	let (url, calls) = runner(Arc::new(Mutex::new(Behavior::Answers))).await;
	let mut rig = Rig::new(&db, &url).await;
	rig.settings.cpu = 4;
	rig.settings.memory_bytes = 8 << 30;
	rig.settings.capacity_bytes = 128 << 30;
	let first = rig.place().await;
	rig.run(&first).await;
	let parent = crate::database::test_root(async |outside| {
		rig.store.task(outside, &rig.scope, rig.task).await
	})
	.await
	.unwrap();
	let child = running(&rig.store, &rig.scope, parent.thread_id, Some(parent.id)).await;
	for _ in 0..2 {
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let result = try_place(
			&rig.store,
			&mut tx,
			"acme",
			rig.space,
			child.id,
			&rig.settings,
			None,
		)
		.await
		.unwrap();
		assert!(matches!(result, Err(PlacementWait::Checkpoint(_))));
		tx.commit().await.unwrap();
	}
	assert!(calls.lock().unwrap().is_empty());
	rig.dispatch().await;
	// The saved copy's tree is built off the placement path (ADR 0255 §3c);
	// the child waits on it once more, then adopts it.
	let waited =
		super::place_inheriting(&rig.store, &rig.scope, rig.space, child.id, &rig.settings)
			.await
			.unwrap();
	assert!(matches!(waited, Err(PlacementWait::Checkpoint(Some(_)))));
	super::settle_trees(&rig.store).await;
	let placed =
		super::place_inheriting(&rig.store, &rig.scope, rig.space, child.id, &rig.settings)
			.await
			.unwrap()
			.unwrap();
	let files = fold::load_base(
		&rig.store,
		"acme",
		&placed.base_manifest,
		placed.manifest_bytes,
	)
	.await
	.unwrap();
	assert_eq!(
		files.get("shared/saved.txt"),
		Some(&Digest::from_bytes(sha2::Sha256::digest(b"saved").into()))
	);
	assert_eq!(calls.lock().unwrap().len(), 1);
}

#[rstest::rstest]
#[tokio::test]
async fn a_stowed_layer_is_rebased_from_its_saved_copy(#[future] database: DatabaseFixture) {
	let db = database.await;
	let (url, calls) = runner(Arc::new(Mutex::new(Behavior::Gone))).await;
	let rig = Rig::new(&db, &url).await;
	let first = rig.place().await;
	rig.run(&first).await;
	rig.stow(&[("work/dir/file", b"written before the Stow")])
		.await;
	let before = rig.layer().await;
	rig.advance_base(&first.base_manifest).await;

	assert_eq!(rig.start(Uuid::new_v4()).await, [PodNotice::TreePin]);
	super::settle_trees(&rig.store).await;
	let notices = rig.start(Uuid::new_v4()).await;

	// Only the saved copy holds the Task's `dir/file`, which another Task's
	// Fold also wrote: the Rebase sees the conflict and keeps the Task pinned.
	assert_eq!(notices.len(), 1, "{notices:?}");
	assert!(
		matches!(
			&notices[0],
			PodNotice::RebaseConflicts { paths }
				if paths.iter().any(|path| path.starts_with("dir/file"))
		),
		"{notices:?}"
	);
	let layer = rig.layer().await;
	assert_eq!(layer.state, "stowed");
	assert_eq!(layer.base_version_id, before.base_version_id);
	assert_eq!(layer.space_ancestor_id, before.space_ancestor_id);
	// The volume is gone, so the Runner is never asked.
	assert!(calls.lock().unwrap().is_empty());
}

#[rstest::rstest]
#[tokio::test]
async fn a_task_that_ends_stowed_folds_its_saved_copy(#[future] database: DatabaseFixture) {
	let db = database.await;
	let (url, calls) = runner(Arc::new(Mutex::new(Behavior::Gone))).await;
	let rig = Rig::new(&db, &url).await;
	let first = rig.place().await;
	rig.run(&first).await;
	let content: &[u8] = b"kept in the saved copy";
	rig.stow(&[("work/shared/notes.txt", content)]).await;

	rig.complete().await;
	assert!(rig.layer().await.fold_pending);
	super::settle_trees(&rig.store).await;

	// The root Task's Fold read the saved copy: its file is in the Space Base.
	let expected = Digest::from_bytes(sha2::Sha256::digest(content).into());
	assert_eq!(
		rig.current_files().await.get("shared/notes.txt"),
		Some(&expected)
	);
	assert!(calls.lock().unwrap().is_empty());
}

/// Three Tasks Fold X, then Y, then X again at one path. Every Layer knows on which
/// of them its Space Base rests, although the last one brings the first version of
/// the Space Base back. Only a file it still has from there is unchanged.
#[rstest::rstest]
#[tokio::test]
async fn a_layer_knows_the_fold_behind_the_file_it_left_alone(#[future] database: DatabaseFixture) {
	let db = database.await;
	let (url, _calls) = runner(Arc::new(Mutex::new(Behavior::Gone))).await;
	let mut rig = Rig::new(&db, &url).await;
	let thread = crate::database::test_root(async |outside| {
		rig.store.task(outside, &rig.scope, rig.task).await
	})
	.await
	.unwrap()
	.thread_id;
	let mut later = Vec::new();
	for _ in 0..3 {
		later.push(running(&rig.store, &rig.scope, thread, None).await.id);
	}
	let digest = |content: &[u8]| -> String {
		Digest::from_bytes(sha2::Sha256::digest(content).into()).to_string()
	};
	let mut rests_on = Vec::new();
	for (content, next) in [b"x", b"y", b"x"].into_iter().zip(later) {
		let placed = rig.place().await;
		rig.run(&placed).await;
		rests_on.push(rig.layer().await.space_ancestor_seq);
		rig.stow(&[("work/shared/notes.txt", content.as_slice())])
			.await;
		rig.complete().await;
		super::settle_trees(&rig.store).await;
		rig.task = next;
	}
	rig.place().await;
	rests_on.push(rig.layer().await.space_ancestor_seq);
	assert_eq!(rests_on[0], None);
	assert!(
		rests_on.is_sorted_by(|before, after| before < after),
		"{rests_on:?}"
	);

	let (x, y) = (digest(b"x"), digest(b"y"));
	for (path, content, kept) in [
		("shared/notes.txt", &x, true),
		("shared/notes.txt", &y, false),
		("shared/copy.txt", &x, false),
	] {
		let found = crate::database::test_root(async |outside| {
			unchanged(
				outside,
				&rig.store,
				"acme",
				rig.task,
				BTreeMap::from([(path, content.as_str())]),
			)
			.await
		})
		.await
		.unwrap();
		assert_eq!(
			found.base_of(path).map(|base| (base.space_id, base.seq)),
			rests_on[3].filter(|_| kept).map(|seq| (rig.space, seq)),
			"{path} {content}"
		);
	}
}

/// One Layer stays while others Fold Y and then X again. The Space Base has the same
/// version as before, but the file the Layer left alone is the one of the last Fold.
/// The Pod keeps running, because its files are right.
#[rstest::rstest]
#[tokio::test]
async fn a_kept_layer_follows_a_space_base_that_returned(#[future] database: DatabaseFixture) {
	let db = database.await;
	let (url, calls) = runner(Arc::new(Mutex::new(Behavior::Gone))).await;
	let mut rig = Rig::new(&db, &url).await;
	let first = rig.task;
	let [kept, second, third] = rig.more().await;
	rig.fold(first, b"x").await;
	rig.task = kept;
	let placed = rig.place().await;
	rig.run(&placed).await;
	assert!(rig.start(Uuid::new_v4()).await.is_empty());
	let before = rig.layer().await;
	assert_eq!(before.space_ancestor_seq, rig.published().await);

	rig.fold(second, b"y").await;
	rig.fold(third, b"x").await;
	rig.task = kept;
	let notices = rig.start(Uuid::new_v4()).await;

	assert!(notices.is_empty(), "{notices:?}");
	let layer = rig.layer().await;
	assert_eq!(layer.id, before.id);
	assert_eq!(layer.space_ancestor_id, before.space_ancestor_id);
	assert_eq!(layer.base_version_id, before.base_version_id);
	assert!(layer.space_ancestor_seq > before.space_ancestor_seq);
	assert_eq!(layer.space_ancestor_seq, rig.published().await);
	assert_eq!(rig.pod().await.state, "running");
	assert!(calls.lock().unwrap().is_empty());
	let x = Digest::from_bytes(sha2::Sha256::digest(b"x").into()).to_string();
	let found = crate::database::test_root(async |outside| {
		unchanged(
			outside,
			&rig.store,
			"acme",
			kept,
			BTreeMap::from([("shared/notes.txt", x.as_str())]),
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(
		found.base_of("shared/notes.txt").map(|base| base.seq),
		layer.space_ancestor_seq
	);
}

/// A Task writes the content back that its Space Base had. That is the file it
/// started from, unless others published the path since, also with that content.
#[rstest::rstest]
#[case::untouched(false)]
#[case::published_since(true)]
#[tokio::test]
async fn a_fold_of_old_content_is_a_new_file_after_others_published_the_path(
	#[future] database: DatabaseFixture,
	#[case] others: bool,
) {
	let db = database.await;
	let (url, _calls) = runner(Arc::new(Mutex::new(Behavior::Gone))).await;
	let mut rig = Rig::new(&db, &url).await;
	let first = rig.task;
	let [writer, second, third] = rig.more().await;
	rig.fold(first, b"x").await;
	rig.task = writer;
	let placed = rig.place().await;
	rig.run(&placed).await;
	if others {
		rig.fold(second, b"y").await;
		rig.fold(third, b"x").await;
	}
	let before = rig.published().await;
	rig.task = writer;
	rig.stow(&[("work/shared/notes.txt", b"x")]).await;
	rig.complete().await;
	super::settle_trees(&rig.store).await;
	assert_eq!(rig.published().await > before, others);
}

/// A Layer whose Pod never started is Stowed without a copy: no Stint wrote
/// to it, so its next incarnation starts fresh. Its Rebase and its Fold read
/// the lowers and the patch, as for a Layer without a Pod, and never ask the
/// Runner or pin the Task.
#[rstest::rstest]
#[tokio::test]
async fn a_layer_stowed_without_a_copy_rebases_and_folds_from_its_lowers(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (url, calls) = runner(Arc::new(Mutex::new(Behavior::Gone))).await;
	let rig = Rig::new(&db, &url).await;
	let first = rig.place().await;
	rig.retire(&first).await;
	let before = rig.layer().await;
	assert_eq!(
		(
			before.state.as_str(),
			before.restore.as_deref(),
			before.has_volume
		),
		("stowed", None, false)
	);
	rig.advance_base(&first.base_manifest).await;

	let notices = rig.start(Uuid::new_v4()).await;

	assert!(notices.is_empty(), "{notices:?}");
	let layer = rig.layer().await;
	assert_ne!(layer.base_version_id, before.base_version_id);
	assert_ne!(layer.space_ancestor_id, before.space_ancestor_id);

	// The Task ends while Stowed: the completion succeeds and leaves the
	// Layer row its Pod row names to the machines.
	rig.complete().await;
	assert_eq!(rig.layer().await.id, before.id);
	assert!(calls.lock().unwrap().is_empty());
}

#[rstest::rstest]
#[case::legacy(false)]
#[case::staged(true)]
#[tokio::test]
async fn publication_binds_child_completion_before_the_outbox_finishes_its_fold(
	#[future] database: DatabaseFixture,
	#[case] staged: bool,
) {
	let db = database.await;
	let (url, calls) = runner(Arc::new(Mutex::new(Behavior::Answers))).await;
	let mut rig = Rig::new(&db, &url).await;
	let parent = crate::database::test_root(async |outside| {
		rig.store.task(outside, &rig.scope, rig.task).await
	})
	.await
	.unwrap();
	rig.task = running(&rig.store, &rig.scope, parent.thread_id, Some(parent.id))
		.await
		.id;
	let placed = rig.place().await;
	rig.run(&placed).await;
	if !staged {
		rig.store.pool = rig.store.pool.clone().with_legacy_events();
	}
	rig.complete().await;
	let pending = rig.layer().await;
	assert!(pending.fold_pending);
	assert!(pending.result_version_id.is_none());
	assert!(calls.lock().unwrap().is_empty());
	let events = test_root(async |outside| {
		rig.store
			.events(outside, &rig.scope, 0, Some(parent.thread_id), 1000)
			.await
	})
	.await
	.unwrap();
	let completions: Vec<_> = events
		.iter()
		.filter(|e| e.kind == "task.completed" && e.data["task"]["id"] == json!(rig.task))
		.collect();
	assert_eq!(completions.len(), 1);
	assert_eq!(pending.completion_sequence, Some(completions[0].sequence));
	rig.dispatch().await;
	super::settle_trees(&rig.store).await;
	let saved = rig.layer().await;
	assert!(!saved.fold_pending);
	assert!(saved.result_version_id.is_some());
	assert_eq!(saved.completion_sequence, pending.completion_sequence);
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let waiting = stint::pending(&mut tx, rig.space, parent.id).await.unwrap();
	assert_eq!(waiting.len(), 1);
	assert_eq!(waiting[0].id, pending.id);
	assert_eq!(
		waiting[0].completion_sequence,
		Some(completions[0].sequence)
	);
	tx.commit().await.unwrap();
	assert_eq!(calls.lock().unwrap().len(), 1);
}
