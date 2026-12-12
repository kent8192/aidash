//! A Stint Rebase after the Pod stopped and its lease lapsed (#1426): it completes when the
//! Runner adopts the placement, and pins the Task to its previous Space Base when it cannot.
use super::{final_completion::running, *};
use aidash_application::tenancy::TenancyScope;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// How the stub Runner answers placements.
#[derive(Clone, Copy)]
enum Behavior {
	/// Follows the Runner's adoption rule: a strictly newer generation of the same Layer is
	/// adopted on `layer/quiesce` and the snapshot routes, and any other placement is refused.
	Adopts,
	/// Refuses every layer route as `stale_generation`.
	Refuses,
}

/// One `(route, pod_generation, task_generation)` per request, in order.
type Calls = Arc<Mutex<Vec<(String, i64, i64)>>>;

async fn runner(behavior: Arc<Mutex<Behavior>>, marker: (i64, i64)) -> (String, Calls) {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	let calls = Calls::default();
	let seen = calls.clone();
	let marker = Arc::new(Mutex::new(marker));
	tokio::spawn(async move {
		loop {
			let (mut stream, _) = listener.accept().await.unwrap();
			let (behavior, seen, marker) = (behavior.clone(), seen.clone(), marker.clone());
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
				let adopts = matches!(*behavior.lock().unwrap(), Behavior::Adopts) && {
					let mut marker = marker.lock().unwrap();
					let allowed = (pod, task) == *marker || (pod > marker.0 && task > marker.1);
					if allowed {
						*marker = (pod, task);
					}
					allowed
				};
				let (status, reply) = if !adopts {
					(
						409,
						json!({"code":"stale_generation","message":"Task Pod placement has changed"}),
					)
				} else {
					(
						200,
						match route.as_str() {
							"layer/quiesce" => json!({"quiescent":true}),
							"layer/checkpoint" => json!({"local":false}),
							"layer/manifest" => json!({"entries":[],"next":null}),
							"layer/release" => json!({"released":true}),
							other => panic!("unexpected Runner route {other}"),
						},
					)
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

	async fn place(&self) -> TaskPlacement {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		let placement = place(
			&self.store,
			&mut tx,
			"acme",
			self.space,
			self.task,
			&self.settings,
		)
		.await
		.unwrap()
		.unwrap();
		tx.commit().await.unwrap();
		placement
	}

	/// Another Task's Fold: the Space Base gains a file.
	async fn advance_base(&self, expected: &str) {
		let content = b"folded by another Task";
		let digest = Digest::from_bytes(sha2::Sha256::digest(content).into());
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		bases::store_content(
			&self.store,
			&mut tx,
			"acme",
			digest,
			content.len() as u64,
			Box::pin(std::io::Cursor::new(content.as_slice())),
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
		let next = SpaceBaseManifest::new([("dir/file".to_string(), digest)].into()).unwrap();
		self.store
			.publish("acme", self.space, Some(expected.parse().unwrap()), &next)
			.await
			.unwrap();
	}

	/// The Pod stopped, then its provisioning lease lapsed without the Runner adopting it.
	/// Each lapse is observed by the next `place`, which raises the generation again.
	async fn stopped_then_lapsed(&self, first: &TaskPlacement) -> TaskPlacement {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		assert!(
			!renew(
				&mut tx,
				&Renewal {
					pod_id: first.fence.pod_id,
					generation: first.fence.pod_generation.get() as i64,
					ready: true,
					ended: Some(PodEnd::Stopped),
					..Default::default()
				},
				Utc::now()
			)
			.await
			.unwrap()
		);
		tx.commit().await.unwrap();
		self.advance_base(&first.base_manifest).await;
		let second = self.place().await;
		self.expire(&second).await;
		let third = self.place_after_backoff().await;
		assert!(third.fence.pod_generation > second.fence.pod_generation);
		assert!(third.fence.pod_generation.get() >= 3);
		third
	}

	/// The first `place` observes the lapsed lease and refuses while the
	/// placement backoff runs. A lost Pod also needs retirement (#1503 D12, D15).
	async fn place_after_backoff(&self) -> TaskPlacement {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		let refused = place(
			&self.store,
			&mut tx,
			"acme",
			self.space,
			self.task,
			&self.settings,
		)
		.await
		.unwrap();
		assert!(
			refused.is_none(),
			"a lapsed lease waits out the placement backoff"
		);
		let mut pod = TaskPod::objects()
			.filter(TaskPod::field_task_id().eq(Some(self.task)))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		pod.next_placement_at = Some(Utc::now() - chrono::Duration::seconds(1));
		TaskPod::objects()
			.save_with_executor(&mut *tx, &pod)
			.await
			.unwrap();
		assert_eq!(pod.state, "lost");
		assert!(
			place(
				&self.store,
				&mut tx,
				"acme",
				self.space,
				self.task,
				&self.settings
			)
			.await
			.unwrap()
			.is_none(),
			"ending backoff alone cannot release the old reservation"
		);
		let gone = Renewal {
			pod_id: pod.id,
			generation: pod.generation - 1,
			ended: Some(PodEnd::Lost),
			gone: true,
			..Default::default()
		};
		assert!(!renew(&mut tx, &gone, Utc::now()).await.unwrap());
		tx.commit().await.unwrap();
		self.place().await
	}

	async fn expire(&self, placement: &TaskPlacement) {
		let mut tx = self.store.control_pool.begin(&self.scope).await.unwrap();
		let mut pod = TaskPod::objects()
			.filter(TaskPod::field_id().eq(placement.fence.pod_id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		pod.lease_expires_at = Some(Utc::now() - chrono::Duration::seconds(1));
		TaskPod::objects()
			.save_with_executor(&mut *tx, &pod)
			.await
			.unwrap();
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

	async fn start(&self, stint: Uuid) -> Vec<String> {
		stint::start_task(&self.store, self.task, "acme", stint)
			.await
			.unwrap()
	}
}

#[rstest::rstest]
#[tokio::test]
async fn a_rebase_completes_after_the_pod_stopped_and_its_lease_lapsed(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let behavior = Arc::new(Mutex::new(Behavior::Adopts));
	let (url, calls) = runner(behavior, (1, 1)).await;
	let rig = Rig::new(&db, &url).await;
	let first = rig.place().await;
	let before = rig.layer().await;
	let third = rig.stopped_then_lapsed(&first).await;
	assert_eq!(rig.pod().await.state, "provisioning");

	let notices = rig.start(Uuid::new_v4()).await;

	assert!(notices.is_empty(), "{notices:?}");
	let layer = rig.layer().await;
	assert_ne!(layer.base_version_id, before.base_version_id);
	assert_ne!(layer.space_ancestor_id, before.space_ancestor_id);
	// The placement was never ensured, so the Runner adopted it on quiesce, then on the snapshot.
	let routes: Vec<_> = calls.lock().unwrap().iter().map(|c| c.0.clone()).collect();
	assert_eq!(routes.first().map(String::as_str), Some("layer/quiesce"));
	assert!(routes.contains(&"layer/manifest".to_owned()));
	assert_eq!(
		calls.lock().unwrap()[0].1,
		third.fence.pod_generation.get() as i64
	);
	assert_eq!(rig.pod().await.state, "stopped");
}

#[rstest::rstest]
#[tokio::test]
async fn a_runner_that_cannot_adopt_pins_the_stint_and_the_next_stint_retries(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let behavior = Arc::new(Mutex::new(Behavior::Refuses));
	let (url, calls) = runner(behavior.clone(), (1, 1)).await;
	let rig = Rig::new(&db, &url).await;
	let first = rig.place().await;
	let before = rig.layer().await;
	rig.stopped_then_lapsed(&first).await;
	let pod_before = rig.pod().await;
	let stint = Uuid::new_v4();

	// Quiesce is refused on a provisioning Pod.
	let notices = rig.start(stint).await;
	assert_eq!(notices, [stint::RUNNER_PIN_NOTICE]);
	let layer = rig.layer().await;
	assert_eq!(layer.base_version_id, before.base_version_id);
	assert_eq!(layer.space_ancestor_id, before.space_ancestor_id);
	assert_eq!(layer.last_stint_id, Some(stint));
	let pod = rig.pod().await;
	assert_eq!(
		(pod.generation, pod.state.as_str()),
		(pod_before.generation, "provisioning")
	);
	assert_eq!(calls.lock().unwrap().len(), 1);
	// The same Stint answers from its record and does not call the Runner again.
	assert_eq!(rig.start(stint).await, [stint::RUNNER_PIN_NOTICE]);
	assert_eq!(calls.lock().unwrap().len(), 1);

	// A lost Pod skips quiesce, and the snapshot is refused.
	rig.expire(&rig.place().await).await;
	let lost = rig.pod().await;
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	assert!(
		!renew(
			&mut tx,
			&Renewal {
				pod_id: lost.id,
				generation: lost.generation,
				ready: true,
				..Default::default()
			},
			Utc::now()
		)
		.await
		.unwrap()
	);
	tx.commit().await.unwrap();
	assert_eq!(rig.pod().await.state, "lost");
	let second = Uuid::new_v4();
	assert_eq!(rig.start(second).await, [stint::RUNNER_PIN_NOTICE]);
	let layer = rig.layer().await;
	assert_eq!(layer.base_version_id, before.base_version_id);
	assert_eq!(layer.space_ancestor_id, before.space_ancestor_id);
	assert_eq!(rig.pod().await.state, "lost");

	// The Runner recovers; the pinned Task Layer takes in the Space Base at the next Stint.
	*behavior.lock().unwrap() = Behavior::Adopts;
	let third = Uuid::new_v4();
	rig.place_after_backoff().await;
	let notices = rig.start(third).await;
	assert!(notices.is_empty(), "{notices:?}");
	assert_ne!(rig.layer().await.base_version_id, before.base_version_id);
}
