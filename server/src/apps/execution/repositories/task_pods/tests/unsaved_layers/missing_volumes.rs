//! Regression tests for releasing ended Task Layers whose storage claim went
//! missing (#1577) through real Postgres, blob store, Runner HTTP boundary and
//! normal `checkpoints::deliver` / `cleanup::deliver` / `unsaved::retake` calls.
use super::*;
use crate::apps::execution::models::task_pods::{LayerCapture, LayerCheckpoint};
use crate::apps::execution::repositories::reclamation;
use aidash_application::ports::capabilities::reclamation::ReclamationRepository as _;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use reinhardt_test::msw::{InterceptedRequest, MockResponse, MockServiceWorker, rest};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use tokio::io::AsyncReadExt as _;

const LAYER_STORAGE_BYTES: u64 = 20 << 30;

#[derive(Clone)]
enum CheckpointReply {
	Missing,
	MissingVerified {
		data: Vec<u8>,
		marker: Vec<u8>,
		base: Uuid,
		inherited: Option<Uuid>,
	},
	MissingUnverified {
		data: Vec<u8>,
	},
	Unidentified,
	Unavailable,
}

#[derive(Clone, Copy)]
enum PruneReply {
	LayerGone,
	ClaimReturned,
	Unavailable,
}

/// What a replaced Pod's folder holds (#1710).
#[derive(Clone)]
enum PriorReply {
	Absent,
	Verified { data: Vec<u8>, marker: Vec<u8> },
	Mismatch,
}

#[derive(Clone)]
struct RunnerPlan {
	checkpoint: CheckpointReply,
	prune: PruneReply,
	prior: PriorReply,
	releases: usize,
	/// The 1-based release call that fails once, after earlier calls removed
	/// their archives.
	fail_release: Option<usize>,
}

struct MissingRig {
	f: Fixture,
	plan: Arc<Mutex<RunnerPlan>>,
	worker: MockServiceWorker,
	_tls: aidash_integrations::runner::fixture::Fixture,
}

fn sha256_hex(bytes: &[u8]) -> String {
	Digest::from_bytes(sha2::Sha256::digest(bytes).into()).to_string()
}

fn json_status(status: u16, body: Value) -> MockResponse {
	MockResponse::json(body).with_status(status)
}

fn unavailable() -> MockResponse {
	json_status(
		503,
		json!({"code": "runner_unavailable", "message": "runner unavailable"}),
	)
}

fn read_chunk(bytes: &[u8], body: &Value) -> MockResponse {
	let offset = body["offset"].as_u64().unwrap_or(0) as usize;
	let limit = body["limit"].as_u64().unwrap_or(1 << 20) as usize;
	let start = offset.min(bytes.len());
	let end = start.saturating_add(limit).min(bytes.len());
	MockResponse::json(json!({ "data": STANDARD.encode(&bytes[start..end]) }))
}

fn register_runner_routes(worker: &MockServiceWorker, plan: &Arc<Mutex<RunnerPlan>>) {
	let p = plan.clone();
	worker.handle(
		rest::post("/v3/tasks/:task/layer/checkpoint").respond_with(
			move |req: &InterceptedRequest| {
				let body = req.body_json::<Value>().unwrap_or(Value::Null);
				let inspect = body.get("inspect_only") == Some(&Value::Bool(true));
				match &p.lock().unwrap().checkpoint {
					CheckpointReply::Unavailable => unavailable(),
					CheckpointReply::Missing if inspect => MockResponse::json(
						json!({"claim": "missing", "data": null, "marker": null, "verified": false, "versions": null}),
					),
					CheckpointReply::MissingVerified {
						data,
						marker,
						base,
						inherited,
					} if inspect => MockResponse::json(json!({
						"claim": "missing",
						"data": {"digest": sha256_hex(data), "bytes": data.len()},
						"marker": {"digest": sha256_hex(marker), "bytes": marker.len()},
						"verified": true,
						"versions": {"base": base, "inherited": inherited},
					})),
					CheckpointReply::MissingUnverified { data } if inspect => MockResponse::json(json!({
						"claim": "missing",
						"data": {"digest": sha256_hex(data), "bytes": data.len()},
						"marker": null,
						"verified": false,
						"versions": null,
					})),
					CheckpointReply::Unidentified if inspect => MockResponse::json(
						json!({"claim": "unidentified", "data": null, "marker": null, "verified": false, "versions": null}),
					),
					_ => json_status(
						409,
						json!({"code": "layer_gone", "message": "Task Layer volume claim is missing"}),
					),
				}
			},
		),
	);

	let p = plan.clone();
	worker.handle(rest::post("/v3/tasks/:task/layer/read").respond_with(
		move |req: &InterceptedRequest| {
			let body = req.body_json::<Value>().unwrap_or(Value::Null);
			let is_marker = body.get("marker") == Some(&Value::Bool(true));
			match &p.lock().unwrap().checkpoint {
				CheckpointReply::MissingVerified { data, marker, .. } => {
					read_chunk(if is_marker { marker } else { data }, &body)
				}
				CheckpointReply::MissingUnverified { data } if !is_marker => {
					read_chunk(data, &body)
				}
				CheckpointReply::Unavailable => unavailable(),
				_ => json_status(
					409,
					json!({"code": "layer_gone", "message": "Task Layer archive is missing"}),
				),
			}
		},
	));

	let p = plan.clone();
	worker.handle(rest::post("/v3/tasks/:task/layer/prior").respond_with(
		move |req: &InterceptedRequest| {
			let body = req.body_json::<Value>().unwrap_or(Value::Null);
			let read = body["action"] == "read";
			match &p.lock().unwrap().prior {
				PriorReply::Absent => MockResponse::json(
					json!({"pod": "absent", "data": null, "marker": null, "verified": false}),
				),
				PriorReply::Verified { data, marker } if read => {
					let is_marker = body.get("marker") == Some(&Value::Bool(true));
					read_chunk(if is_marker { marker } else { data }, &body)
				}
				PriorReply::Verified { data, marker } => MockResponse::json(json!({
					"pod": "present",
					"data": {"digest": sha256_hex(data), "bytes": data.len()},
					"marker": {"digest": sha256_hex(marker), "bytes": marker.len()},
					"verified": true,
				})),
				PriorReply::Mismatch => json_status(
					409,
					json!({
						"code": "stale_generation",
						"message": "The replaced Pod does not hold this Task Layer",
						"detail": {"reason": "prior_pod_mismatch"},
					}),
				),
			}
		},
	));

	let p = plan.clone();
	worker.handle(rest::post("/v3/tasks/:task/layer/release").respond_with(
		move |_: &InterceptedRequest| {
			let mut plan = p.lock().unwrap();
			plan.releases += 1;
			if plan.fail_release == Some(plan.releases) {
				return unavailable();
			}
			// The Runner deletes the archive and its marker.
			if matches!(
				plan.checkpoint,
				CheckpointReply::MissingVerified { .. } | CheckpointReply::MissingUnverified { .. }
			) {
				plan.checkpoint = CheckpointReply::Missing;
			}
			MockResponse::json(json!({"released": true}))
		},
	));

	let p = plan.clone();
	worker.handle(
		rest::post("/v3/tasks/:task/layer/prune-chunk").respond_with(
			move |_: &InterceptedRequest| match p.lock().unwrap().prune {
				PruneReply::Unavailable => unavailable(),
				PruneReply::LayerGone | PruneReply::ClaimReturned => {
					MockResponse::json(json!(true))
				}
			},
		),
	);

	let p = plan.clone();
	worker.handle(rest::post("/v3/tasks/:task/layer/prune").respond_with(
		move |req: &InterceptedRequest| {
			let body = req.body_json::<Value>().unwrap_or(Value::Null);
			match p.lock().unwrap().prune {
				PruneReply::Unavailable => unavailable(),
				PruneReply::LayerGone => json_status(
					409,
					json!({"code": "layer_gone", "message": "Task Layer volume claim is missing"}),
				),
				PruneReply::ClaimReturned
					if body.get("confirm_missing") == Some(&Value::Bool(true)) =>
				{
					json_status(
						409,
						json!({"code": "layer_present", "message": "Task Layer volume still exists"}),
					)
				}
				PruneReply::ClaimReturned => MockResponse::json(json!({"pruned": true})),
			}
		},
	));
}

impl MissingRig {
	async fn new(db: &DatabaseFixture, checkpoint: CheckpointReply, prune: PruneReply) -> Self {
		let mut f = Fixture::new(db).await;
		let plan = Arc::new(Mutex::new(RunnerPlan {
			checkpoint,
			prune,
			prior: PriorReply::Absent,
			releases: 0,
			fail_release: None,
		}));
		let worker = MockServiceWorker::new();
		register_runner_routes(&worker, &plan);
		worker.start().await;
		let tls = aidash_integrations::runner::fixture::Fixture::new(&worker.url()).await;
		let mut profile = (*f.store.capabilities.0).clone();
		profile.runner = Some(
			serde_json::from_value(json!({
				"endpoint": tls.endpoint,
				"image": format!("sandbox@sha256:{}", "a".repeat(64)),
				"runtime_class": "fixture",
				"namespace": "fixture",
			}))
			.unwrap(),
		);
		profile.storage = f._blobs.path().join("storage");
		let blobs = f.store.capabilities.blob_store().await.unwrap();
		f.store.capabilities = crate::capabilities::Runtime::new(profile)
			.unwrap()
			.with_blob_store(blobs)
			.with_runner_tls(tls.tls());
		Self {
			f,
			plan,
			worker,
			_tls: tls,
		}
	}

	async fn ended_layer(&self, pruned: bool) -> (TaskLayer, TaskPod) {
		let (mut layer, pod) = self.f.ended_layer().await;
		if !pruned {
			layer.pruned_generation = None;
			let mut tx = self
				.f
				.store
				.control_pool
				.begin(&self.f.scope)
				.await
				.unwrap();
			TaskLayer::objects()
				.save_with_executor(&mut *tx, &layer)
				.await
				.unwrap();
			tx.commit().await.unwrap();
		}
		(layer, pod)
	}

	async fn save_checkpoint(
		&self,
		layer: &TaskLayer,
		pod: &TaskPod,
		bytes: &[u8],
		minutes: i64,
	) -> (Uuid, Digest) {
		let stint = self.f.stint(layer.task_id, minutes).await;
		let digest = Digest::from_bytes(sha2::Sha256::digest(bytes).into());
		let ended = Utc::now() - chrono::Duration::minutes(minutes);
		let mut tx = self
			.f
			.store
			.control_pool
			.begin(&self.f.scope)
			.await
			.unwrap();
		bases::store_content(
			&self.f.store,
			&mut tx,
			"acme",
			digest,
			bytes.len() as u64,
			Box::pin(std::io::Cursor::new(bytes.to_vec())),
		)
		.await
		.unwrap();
		let event = LayerCheckpoint::build()
			.id(stint)
			.tenant("acme".to_owned())
			.scratch_space_id(layer.scratch_space_id)
			.layer(layer.id)
			.pod_id(pod.id)
			.pod_generation(pod.generation)
			.task_generation(layer.task_generation)
			.ended_at(ended)
			.retry_at(ended)
			.state("saved".to_owned())
			.digest(Some(digest.to_string()))
			.finish();
		LayerCheckpoint::objects()
			.insert_with_executor(&mut *tx, &event)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		(stint, digest)
	}

	async fn try_place_competitor(&self) -> Option<TaskPlacement> {
		let input = NewTask {
			title: "Competitor".into(),
			description: "Needs Task Layer room".into(),
			goal: Some("ship".into()),
			task_model: None,
			requirements: json!({}),
			dependencies: Vec::new(),
			parent_id: None,
		};
		let task = self
			.f
			.store
			.create_task(&self.f.scope, self.f.thread.id, &input, "alice", None)
			.await
			.unwrap();
		let space = self.f.thread.scratch_space_id;
		let settings = ExecutionPodSettings {
			fallback_images: Vec::new(),
			command_slots: 8,
			scratch_space_id: space.to_string(),
			image: format!("host/image@sha256:{}", "a".repeat(64)),
			cpu: 1,
			cpu_millis: None,
			task_capacity: Some(PodCapacity {
				cpu_millis: 1000,
				memory_bytes: 2 << 30,
				storage_bytes: LAYER_STORAGE_BYTES,
			}),
			task_reservation: TaskPodReservation {
				start_cpu_millis: 1000,
				floor_cpu_millis: 250,
				start_memory_bytes: 2 << 30,
				floor_memory_bytes: 512 << 20,
			},
			memory_bytes: 2 << 30,
			capacity_bytes: LAYER_STORAGE_BYTES,
			docker_enabled: false,
			tenant_id: Some("acme".into()),
		};
		let mut tx = self
			.f
			.store
			.control_pool
			.begin(&self.f.scope)
			.await
			.unwrap();
		let placed = place(&self.f.store, &mut tx, "acme", space, task.id, &settings)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		placed
	}

	async fn pod(&self, layer_id: Uuid) -> Option<TaskPod> {
		let mut tx = self
			.f
			.store
			.control_pool
			.begin(&self.f.scope)
			.await
			.unwrap();
		TaskPod::objects()
			.filter(TaskPod::field_layer_id().eq(Some(layer_id)))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
	}

	async fn checkpoint_row(&self, id: Uuid) -> LayerCheckpoint {
		let mut tx = self
			.f
			.store
			.control_pool
			.begin(&self.f.scope)
			.await
			.unwrap();
		LayerCheckpoint::objects()
			.filter(LayerCheckpoint::field_id().eq(id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap()
	}

	async fn captures(&self, layer_id: Uuid) -> Vec<LayerCapture> {
		let mut tx = self
			.f
			.store
			.control_pool
			.begin(&self.f.scope)
			.await
			.unwrap();
		LayerCapture::objects()
			.filter(LayerCapture::field_layer_id().eq(layer_id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
	}

	async fn blob_bytes(&self, digest: Digest) -> Option<Vec<u8>> {
		let store = self.f.store.capabilities.blob_store().await.unwrap();
		let mut reader = store.get("acme", digest, None).await.unwrap()?;
		let mut bytes = Vec::new();
		reader.read_to_end(&mut bytes).await.unwrap();
		Some(bytes)
	}

	async fn reclaim(&self) {
		reclamation::Repository::new(&self.f.store)
			.orphans()
			.await
			.unwrap();
	}

	fn route_calls(&self, path: &str) -> Vec<Value> {
		self.worker
			.calls_to(path)
			.all()
			.into_iter()
			.map(|call| call.body_json::<Value>().unwrap_or(Value::Null))
			.collect()
	}

	/// Distinct Stints the Runner was asked to release, failed calls included.
	fn released_stints(&self) -> BTreeSet<String> {
		self.route_calls("/v3/tasks/:task/layer/release")
			.into_iter()
			.filter_map(|body| body["stint_id"].as_str().map(str::to_owned))
			.collect()
	}

	async fn retry_cleanup_now(&self, layer_id: Uuid) {
		let mut retry = self.f.layer(layer_id).await;
		assert!(retry.prune_retry_at.is_some());
		retry.prune_retry_at = Some(Utc::now());
		let mut tx = self
			.f
			.store
			.control_pool
			.begin(&self.f.scope)
			.await
			.unwrap();
		TaskLayer::objects()
			.save_with_executor(&mut *tx, &retry)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}

	async fn assert_preserving(&self, layer_id: Uuid, event_id: Uuid, expected_event: &str) {
		let layer = self.f.layer(layer_id).await;
		assert_eq!(layer.volume_status.as_deref(), Some("preserving"));
		assert!(layer.released_at.is_none());
		assert!(self.pod(layer_id).await.is_some());
		assert_eq!(self.checkpoint_row(event_id).await.state, expected_event);
	}

	async fn assert_released(
		&self,
		layer_id: Uuid,
		saved_id: Uuid,
		saved_digest: Digest,
		saved: &[u8],
	) {
		assert!(self.pod(layer_id).await.is_none());
		let released = self.f.layer(layer_id).await;
		assert!(released.released_at.is_some());
		assert_eq!(released.volume_status.as_deref(), Some("missing"));
		assert!(released.unsaved_at.is_none() && released.discarded_at.is_none());
		assert!(self.try_place_competitor().await.is_some());
		let saved_row = self.checkpoint_row(saved_id).await;
		assert_eq!(saved_row.state, "saved");
		assert_eq!(
			saved_row.digest.as_deref(),
			Some(saved_digest.to_string().as_str())
		);
		self.reclaim().await;
		assert_eq!(self.blob_bytes(saved_digest).await.as_deref(), Some(saved));
	}

	async fn assert_blocked(
		&self,
		layer_id: Uuid,
		expected_status: Option<&str>,
		saved_id: Uuid,
		saved_digest: Digest,
		saved: &[u8],
		pending_id: Uuid,
	) {
		assert!(self.pod(layer_id).await.is_some());
		let layer = self.f.layer(layer_id).await;
		assert!(layer.released_at.is_none());
		assert_eq!(layer.volume_status.as_deref(), expected_status);
		assert!(self.try_place_competitor().await.is_none());
		assert_eq!(self.checkpoint_row(saved_id).await.state, "saved");
		assert_eq!(self.checkpoint_row(pending_id).await.state, "pending");
		self.reclaim().await;
		assert_eq!(self.blob_bytes(saved_digest).await.as_deref(), Some(saved));
	}
}

#[rstest::rstest]
#[tokio::test]
async fn ended_stopped_layer_with_saved_and_pending_checkpoints_releases_missing_volume_and_keeps_saved_bytes(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = MissingRig::new(&db, CheckpointReply::Missing, PruneReply::LayerGone).await;
	let (layer, pod) = rig.ended_layer(false).await;
	let saved_bytes = b"prior-saved-layer-archive";
	let (saved_id, saved_digest) = rig.save_checkpoint(&layer, &pod, saved_bytes, 30).await;
	let pending_id = rig.f.checkpoint(&layer, &pod, "pending", 10).await;
	assert!(rig.try_place_competitor().await.is_none());

	checkpoints::deliver(&rig.f.store).await.unwrap();
	rig.assert_preserving(layer.id, pending_id, "pending").await;

	cleanup::deliver(&rig.f.store).await.unwrap();
	rig.assert_released(layer.id, saved_id, saved_digest, saved_bytes)
		.await;
	assert_eq!(rig.checkpoint_row(pending_id).await.state, "missing");

	let captures = rig.captures(layer.id).await;
	assert!(captures.iter().any(|c| c.stint_id == saved_id
		&& c.kind == "verified"
		&& c.digest.as_deref() == Some(saved_digest.to_string().as_str())));
	assert!(
		captures
			.iter()
			.any(|c| c.stint_id == pending_id && c.kind == "uncaptured" && c.digest.is_none())
	);
	assert!(
		rig.route_calls("/v3/tasks/:task/layer/checkpoint")
			.iter()
			.any(|b| b.get("inspect_only") == Some(&Value::Bool(true)))
	);
	assert!(
		rig.route_calls("/v3/tasks/:task/layer/prune")
			.iter()
			.any(|b| b.get("confirm_missing") == Some(&Value::Bool(true)))
	);
}

#[rstest::rstest]
#[tokio::test]
async fn already_pruned_retake_on_missing_volume_releases_pod_and_keeps_saved_history(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = MissingRig::new(&db, CheckpointReply::Missing, PruneReply::LayerGone).await;
	let (mut layer, pod) = rig.ended_layer(true).await;
	let saved_bytes = b"already-pruned-saved-archive";
	let (saved_id, saved_digest) = rig.save_checkpoint(&layer, &pod, saved_bytes, 30).await;
	let lost_id = rig.f.checkpoint(&layer, &pod, "lost", 10).await;

	layer.retake_attempts = Some(0);
	let mut tx = rig.f.store.control_pool.begin(&rig.f.scope).await.unwrap();
	TaskLayer::objects()
		.save_with_executor(&mut *tx, &layer)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	rig.f.due(layer.id).await;
	assert!(rig.try_place_competitor().await.is_none());

	unsaved::retake(&rig.f.store).await.unwrap();
	checkpoints::deliver(&rig.f.store).await.unwrap();
	rig.assert_preserving(layer.id, lost_id, "pending").await;

	cleanup::deliver(&rig.f.store).await.unwrap();
	rig.assert_released(layer.id, saved_id, saved_digest, saved_bytes)
		.await;
	assert_eq!(rig.checkpoint_row(lost_id).await.state, "missing");
	assert!(
		rig.captures(layer.id)
			.await
			.iter()
			.any(|c| c.stint_id == lost_id && c.kind == "uncaptured")
	);
}

#[rstest::rstest]
#[tokio::test]
async fn actual_prune_encountering_layer_gone_transitions_to_preserving_then_releases(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = MissingRig::new(&db, CheckpointReply::Missing, PruneReply::LayerGone).await;
	let (layer, pod) = rig.ended_layer(false).await;
	let saved_bytes = b"actual-prune-layer-gone-saved";
	let (saved_id, saved_digest) = rig.save_checkpoint(&layer, &pod, saved_bytes, 30).await;
	let lost_id = rig.f.checkpoint(&layer, &pod, "lost", 10).await;
	assert!(rig.try_place_competitor().await.is_none());

	cleanup::deliver(&rig.f.store).await.unwrap();
	rig.assert_preserving(layer.id, lost_id, "lost").await;
	assert!(rig.try_place_competitor().await.is_none());

	cleanup::deliver(&rig.f.store).await.unwrap();
	rig.assert_released(layer.id, saved_id, saved_digest, saved_bytes)
		.await;
	assert_eq!(rig.checkpoint_row(lost_id).await.state, "missing");
}

#[rstest::rstest]
#[case::released(false)]
#[case::release_interrupted(true)]
#[tokio::test]
async fn missing_volume_with_verified_marker_and_archive_recovers_both_before_release(
	#[case] interrupted: bool,
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let archive_bytes = b"verified-recovered-layer-archive-payload".to_vec();
	let marker_bytes = b"{\"stint\":\"verified\",\"complete\":true}".to_vec();
	let archive_digest = Digest::from_bytes(sha2::Sha256::digest(&archive_bytes).into());
	let marker_digest = Digest::from_bytes(sha2::Sha256::digest(&marker_bytes).into());
	let rig = MissingRig::new(&db, CheckpointReply::Missing, PruneReply::LayerGone).await;
	let (layer, pod) = rig.ended_layer(false).await;
	let saved_bytes = b"earlier-saved-checkpoint";
	let (saved_id, saved_digest) = rig.save_checkpoint(&layer, &pod, saved_bytes, 30).await;
	let store = &rig.f.store;
	let mut tx = store.control_pool.begin(&rig.f.scope).await.unwrap();
	let mut versions = Vec::new();
	for path in ["prior-base", "inherited"] {
		let manifest = SpaceBaseManifest::new(std::collections::BTreeMap::from([(
			path.to_owned(),
			saved_digest,
		)]))
		.unwrap();
		let version = bases::version(
			store,
			&mut tx,
			"acme",
			layer.scratch_space_id,
			&manifest,
			false,
		)
		.await
		.unwrap();
		versions.push(version);
	}
	tx.commit().await.unwrap();
	rig.plan.lock().unwrap().checkpoint = CheckpointReply::MissingVerified {
		data: archive_bytes.clone(),
		marker: marker_bytes.clone(),
		base: versions[0].id,
		inherited: Some(versions[1].id),
	};
	let pending_id = rig.f.checkpoint(&layer, &pod, "pending", 10).await;

	checkpoints::deliver(&rig.f.store).await.unwrap();
	rig.assert_preserving(layer.id, pending_id, "pending").await;

	// The first pass only commits the Tenant copies and the recovered digest;
	// the Runner keeps its own copies.
	cleanup::deliver(&rig.f.store).await.unwrap();
	rig.assert_preserving(layer.id, pending_id, "uploaded")
		.await;
	assert!(rig.released_stints().is_empty());
	assert_eq!(
		rig.checkpoint_row(pending_id).await.digest.as_deref(),
		Some(archive_digest.to_string().as_str())
	);
	if interrupted {
		// The first release removes its archive, then the transaction rolls
		// back. The retry finds no Runner copy and still keeps the recovery.
		rig.plan.lock().unwrap().fail_release = Some(2);
		assert!(cleanup::deliver(&rig.f.store).await.is_err());
		rig.assert_preserving(layer.id, pending_id, "uploaded")
			.await;
		rig.retry_cleanup_now(layer.id).await;
	}

	cleanup::deliver(&rig.f.store).await.unwrap();
	rig.assert_released(layer.id, saved_id, saved_digest, saved_bytes)
		.await;
	// The fixture reports the same archive for every Stint.
	assert_eq!(
		rig.released_stints(),
		BTreeSet::from([saved_id.to_string(), pending_id.to_string()])
	);
	let mut tx = store.control_pool.begin(&rig.f.scope).await.unwrap();
	bases::collect_versions(&mut *tx, layer.scratch_space_id)
		.await
		.unwrap();
	for version in &versions {
		assert_eq!(
			stint::version(&mut tx, version.id).await.unwrap().digest,
			version.digest
		);
	}
	tx.commit().await.unwrap();
	rig.reclaim().await;
	for version in &versions {
		assert!(
			rig.blob_bytes(version.digest.parse().unwrap())
				.await
				.is_some()
		);
	}
	let recovered = rig.checkpoint_row(pending_id).await;
	assert_eq!(recovered.state, "saved");
	assert_eq!(
		recovered.digest.as_deref(),
		Some(archive_digest.to_string().as_str())
	);
	assert!(rig.captures(layer.id).await.iter().any(|c| {
		c.stint_id == pending_id
			&& c.kind == "verified"
			&& c.base_version_id == Some(versions[0].id)
			&& c.inherited_version_id == Some(versions[1].id)
			&& c.digest.as_deref() == Some(archive_digest.to_string().as_str())
	}));
	assert_eq!(
		rig.blob_bytes(archive_digest).await.as_deref(),
		Some(archive_bytes.as_slice())
	);
	assert_eq!(
		rig.blob_bytes(marker_digest).await.as_deref(),
		Some(marker_bytes.as_slice())
	);
	assert!(
		rig.route_calls("/v3/tasks/:task/layer/read")
			.iter()
			.any(|b| b.get("marker") == Some(&Value::Bool(true)))
	);
}

#[rstest::rstest]
#[tokio::test]
async fn missing_volume_with_unverified_archive_preserves_material_without_marking_saved(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let unverified_bytes = b"unverified-partial-archive-without-marker".to_vec();
	let unverified_digest = Digest::from_bytes(sha2::Sha256::digest(&unverified_bytes).into());
	let rig = MissingRig::new(
		&db,
		CheckpointReply::MissingUnverified {
			data: unverified_bytes.clone(),
		},
		PruneReply::LayerGone,
	)
	.await;
	let (layer, pod) = rig.ended_layer(false).await;
	let saved_bytes = b"prior-saved-before-unverified";
	let (saved_id, saved_digest) = rig.save_checkpoint(&layer, &pod, saved_bytes, 30).await;
	let pending_id = rig.f.checkpoint(&layer, &pod, "pending", 10).await;

	checkpoints::deliver(&rig.f.store).await.unwrap();
	cleanup::deliver(&rig.f.store).await.unwrap();
	rig.assert_preserving(layer.id, pending_id, "pending").await;
	assert!(rig.released_stints().is_empty());
	cleanup::deliver(&rig.f.store).await.unwrap();
	rig.assert_released(layer.id, saved_id, saved_digest, saved_bytes)
		.await;
	assert_eq!(
		rig.released_stints(),
		BTreeSet::from([saved_id.to_string(), pending_id.to_string()])
	);
	assert_eq!(rig.checkpoint_row(pending_id).await.state, "missing");
	assert!(rig.captures(layer.id).await.iter().any(|c| {
		c.stint_id == pending_id
			&& c.kind == "unverified_archive"
			&& c.digest.as_deref() == Some(unverified_digest.to_string().as_str())
	}));
	assert_eq!(
		rig.blob_bytes(unverified_digest).await.as_deref(),
		Some(unverified_bytes.as_slice())
	);
}

#[rstest::rstest]
#[tokio::test]
async fn runner_unavailability_preserves_reservation_and_saved_checkpoint(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = MissingRig::new(&db, CheckpointReply::Unavailable, PruneReply::Unavailable).await;
	let (layer, pod) = rig.ended_layer(false).await;
	let saved_bytes = b"saved-while-runner-unavailable";
	let (saved_id, saved_digest) = rig.save_checkpoint(&layer, &pod, saved_bytes, 30).await;
	let pending_id = rig.f.checkpoint(&layer, &pod, "pending", 10).await;

	assert!(checkpoints::deliver(&rig.f.store).await.is_err());
	let _ = cleanup::deliver(&rig.f.store).await;
	rig.assert_blocked(
		layer.id,
		None,
		saved_id,
		saved_digest,
		saved_bytes,
		pending_id,
	)
	.await;
}

#[rstest::rstest]
#[case::during_inventory(true)]
#[case::at_final_check(false)]
#[tokio::test]
async fn returning_claim_at_prune_stops_missing_volume_release(
	#[case] during_inventory: bool,
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = MissingRig::new(&db, CheckpointReply::Missing, PruneReply::LayerGone).await;
	let (layer, pod) = rig.ended_layer(false).await;
	let saved_bytes = b"saved-when-claim-returns";
	let (saved_id, saved_digest) = rig.save_checkpoint(&layer, &pod, saved_bytes, 30).await;
	let pending_id = rig.f.checkpoint(&layer, &pod, "pending", 10).await;

	checkpoints::deliver(&rig.f.store).await.unwrap();
	rig.assert_preserving(layer.id, pending_id, "pending").await;
	{
		let mut plan = rig.plan.lock().unwrap();
		if during_inventory {
			plan.checkpoint = CheckpointReply::Unidentified;
		}
		plan.prune = PruneReply::ClaimReturned;
	}
	cleanup::deliver(&rig.f.store).await.unwrap();

	rig.assert_blocked(
		layer.id,
		Some("unidentified"),
		saved_id,
		saved_digest,
		saved_bytes,
		pending_id,
	)
	.await;
}

#[rstest::rstest]
#[tokio::test]
async fn missing_saved_body_requires_a_successful_runner_search_before_release(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = MissingRig::new(&db, CheckpointReply::Missing, PruneReply::LayerGone).await;
	let (layer, pod) = rig.ended_layer(false).await;
	let (saved, digest) = rig
		.save_checkpoint(&layer, &pod, b"no remaining copies", 30)
		.await;
	let pending = rig.f.checkpoint(&layer, &pod, "pending", 10).await;
	let store = &rig.f.store;
	store
		.capabilities
		.blob_store()
		.await
		.unwrap()
		.delete("acme", digest)
		.await
		.unwrap();
	checkpoints::deliver(store).await.unwrap();
	rig.plan.lock().unwrap().checkpoint = CheckpointReply::Unavailable;
	assert!(cleanup::deliver(store).await.is_err());
	rig.assert_preserving(layer.id, pending, "pending").await;
	assert!(rig.captures(layer.id).await.is_empty());

	// Advance only the retry clock. The normal delivery performs all state transitions.
	let mut retry = rig.f.layer(layer.id).await;
	assert!(retry.prune_retry_at.is_some());
	retry.prune_retry_at = Some(Utc::now());
	let mut tx = store.control_pool.begin(&rig.f.scope).await.unwrap();
	TaskLayer::objects()
		.save_with_executor(&mut *tx, &retry)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	rig.plan.lock().unwrap().checkpoint = CheckpointReply::Missing;
	cleanup::deliver(store).await.unwrap();
	assert!(rig.pod(layer.id).await.is_none());
	let prior = rig.checkpoint_row(saved).await;
	assert_eq!(prior.state, "saved");
	assert_eq!(prior.digest, Some(digest.to_string()));
	let history = rig.captures(layer.id).await;
	for kind in ["verified", "subsequent_loss"] {
		assert!(history.iter().any(|c| c.stint_id == saved
			&& c.kind == kind
			&& c.digest == prior.digest
			&& c.base_version_id.is_none()));
	}
	let mut tx = store.control_pool.begin(&rig.f.scope).await.unwrap();
	let notice = inspection::restart_notice(store, &mut *tx, layer.task_id)
		.await
		.unwrap()
		.unwrap();
	assert!(notice.contains("No saved tree"));
	let error = hand_over(&mut tx, layer.task_id, Uuid::new_v4())
		.await
		.unwrap_err();
	assert!(error.to_string().contains("fresh"));
}

#[rstest::rstest]
#[tokio::test]
async fn replacement_loses_its_volume_after_prune_and_keeps_the_original_bytes(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = MissingRig::new(&db, CheckpointReply::Missing, PruneReply::ClaimReturned).await;
	let (layer, pod) = rig.ended_layer(false).await;
	let bytes = b"saved before the prune";
	let (stint, digest) = rig.save_checkpoint(&layer, &pod, bytes, 30).await;
	let store = &rig.f.store;
	cleanup::deliver(store).await.unwrap();
	assert_eq!(rig.checkpoint_row(stint).await.state, "pending");
	assert_eq!(
		rig.f.layer(layer.id).await.pruned_generation,
		Some(layer.task_generation)
	);
	rig.reclaim().await;
	assert_eq!(
		rig.blob_bytes(digest).await.as_deref(),
		Some(bytes.as_slice())
	);
	rig.plan.lock().unwrap().prune = PruneReply::LayerGone;
	checkpoints::deliver(store).await.unwrap();
	cleanup::deliver(store).await.unwrap();
	assert_eq!(rig.checkpoint_row(stint).await.state, "missing");
	assert!(rig.pod(layer.id).await.is_none());
	rig.reclaim().await;
	assert_eq!(
		rig.blob_bytes(digest).await.as_deref(),
		Some(bytes.as_slice())
	);
	let mut tx = store.control_pool.begin(&rig.f.scope).await.unwrap();
	inspection::purge(
		store,
		&mut *tx,
		"acme",
		layer.scratch_space_id,
		layer.task_id,
		false,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	rig.reclaim().await;
	assert!(rig.blob_bytes(digest).await.is_none());
}

#[rstest::rstest]
#[tokio::test]
async fn a_network_layer_without_pending_deliveries_can_still_lose_its_claim(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = MissingRig::new(&db, CheckpointReply::Missing, PruneReply::LayerGone).await;
	let (layer, pod) = rig.ended_layer(true).await;
	let event = rig.f.checkpoint(&layer, &pod, "network", 10).await;
	cleanup::deliver(&rig.f.store).await.unwrap();
	rig.assert_preserving(layer.id, event, "network").await;
	cleanup::deliver(&rig.f.store).await.unwrap();
	assert_eq!(rig.checkpoint_row(event).await.state, "missing");
	assert!(rig.pod(layer.id).await.is_none());
	assert!(rig.try_place_competitor().await.is_some());
}

/// A Pod that an earlier restart replaced; its row is gone (#1710).
fn replaced(pod: &TaskPod) -> TaskPod {
	TaskPod {
		id: Uuid::new_v4(),
		generation: 1,
		..pod.clone()
	}
}

#[rstest::rstest]
#[tokio::test]
async fn a_replaced_pods_saved_checkpoint_is_settled_by_the_tenant_copy(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = MissingRig::new(&db, CheckpointReply::Missing, PruneReply::LayerGone).await;
	let (layer, pod) = rig.ended_layer(false).await;
	let earlier = replaced(&pod);
	let saved_bytes = b"saved-by-the-replaced-pod";
	let (saved_id, saved_digest) = rig.save_checkpoint(&layer, &earlier, saved_bytes, 30).await;
	let lost_id = rig.f.checkpoint(&layer, &pod, "lost", 10).await;

	cleanup::deliver(&rig.f.store).await.unwrap();
	rig.assert_preserving(layer.id, lost_id, "lost").await;
	cleanup::deliver(&rig.f.store).await.unwrap();

	rig.assert_released(layer.id, saved_id, saved_digest, saved_bytes)
		.await;
	assert!(rig.route_calls("/v3/tasks/:task/layer/prior").is_empty());
	assert_eq!(rig.checkpoint_row(lost_id).await.state, "missing");
}

#[rstest::rstest]
#[case::recovered(true)]
#[case::absent(false)]
#[tokio::test]
async fn a_replaced_pods_unsaved_stint_is_looked_up_in_its_folder_before_release(
	#[case] recovered: bool,
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = MissingRig::new(&db, CheckpointReply::Missing, PruneReply::LayerGone).await;
	let (layer, pod) = rig.ended_layer(false).await;
	let earlier = replaced(&pod);
	let saved_bytes = b"saved-by-the-current-pod";
	let (saved_id, saved_digest) = rig.save_checkpoint(&layer, &pod, saved_bytes, 5).await;
	let lost_id = rig.f.checkpoint(&layer, &earlier, "lost", 30).await;
	let data = b"archive-left-on-the-replaced-pod".to_vec();
	let marker = format!(
		r#"{{"local":true,"layer_id":"{}","stint_id":"{lost_id}"}}"#,
		layer.id
	)
	.into_bytes();
	if recovered {
		rig.plan.lock().unwrap().prior = PriorReply::Verified {
			data: data.clone(),
			marker: marker.clone(),
		};
	}

	// Preservation commits an imported copy before a later pass releases.
	for _ in 0..3 {
		cleanup::deliver(&rig.f.store).await.unwrap();
	}

	rig.assert_released(layer.id, saved_id, saved_digest, saved_bytes)
		.await;
	let asked = rig.route_calls("/v3/tasks/:task/layer/prior");
	assert!(asked.iter().any(|b| b["action"] == "inspect"
		&& b["pod_id"] == earlier.id.to_string()
		&& b["pod_generation"] == 1
		&& b["stint_id"] == lost_id.to_string()));
	let row = rig.checkpoint_row(lost_id).await;
	let captures = rig.captures(layer.id).await;
	if recovered {
		let digest: Digest = sha256_hex(&data).parse().unwrap();
		assert_eq!(row.state, "saved");
		assert_eq!(row.digest.as_deref(), Some(digest.to_string().as_str()));
		assert_eq!(
			rig.blob_bytes(digest).await.as_deref(),
			Some(data.as_slice())
		);
		assert!(
			captures
				.iter()
				.any(|c| c.stint_id == lost_id && c.kind == "verified" && c.pod_id == earlier.id)
		);
	} else {
		assert_eq!(row.state, "missing");
		assert!(
			captures
				.iter()
				.any(|c| c.stint_id == lost_id && c.kind == "uncaptured")
		);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn a_refused_prior_lookup_keeps_the_reservation_and_shows_why(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = MissingRig::new(&db, CheckpointReply::Missing, PruneReply::LayerGone).await;
	let (layer, pod) = rig.ended_layer(false).await;
	let earlier = replaced(&pod);
	let lost_id = rig.f.checkpoint(&layer, &earlier, "lost", 30).await;
	rig.plan.lock().unwrap().prior = PriorReply::Mismatch;

	cleanup::deliver(&rig.f.store).await.unwrap();
	rig.assert_preserving(layer.id, lost_id, "lost").await;
	assert!(cleanup::deliver(&rig.f.store).await.is_err());

	rig.assert_preserving(layer.id, lost_id, "lost").await;
	let blocked = rig.f.layer(layer.id).await;
	assert!(
		blocked
			.preservation_blocked
			.as_deref()
			.is_some_and(|why| why.contains("does not hold this Task Layer")),
		"{:?}",
		blocked.preservation_blocked
	);
	assert!(unsaved::stuck(&blocked));
	assert!(rig.try_place_competitor().await.is_none());
}

#[rstest::rstest]
#[case::new_checkpoint(false)]
#[case::legacy_mixed_generation(true)]
#[tokio::test]
async fn claim_loss_after_prune_checks_the_original_pod_generation(
	#[case] legacy: bool,
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = MissingRig::new(&db, CheckpointReply::Missing, PruneReply::ClaimReturned).await;
	let (layer, pod) = rig.ended_layer(false).await;
	let old = replaced(&pod);
	let (id, digest) = rig.save_checkpoint(&layer, &old, b"old archive", 30).await;
	let store = &rig.f.store;
	cleanup::deliver(store).await.unwrap();
	let mut event = rig.checkpoint_row(id).await;
	assert_eq!(event.state, "pending");
	assert_eq!(event.pod_generation, pod.generation);
	if legacy {
		event.pod_id = old.id;
		let mut tx = store.control_pool.begin(&rig.f.scope).await.unwrap();
		LayerCheckpoint::objects()
			.save_with_executor(&mut *tx, &event)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	} else {
		assert_eq!(event.pod_id, pod.id);
	}
	rig.plan.lock().unwrap().prune = PruneReply::LayerGone;
	checkpoints::deliver(store).await.unwrap();
	cleanup::deliver(store).await.unwrap();
	let calls = rig.route_calls("/v3/tasks/:task/layer/prior");
	assert_eq!(calls.len(), 1, "{calls:?}");
	assert_eq!(calls[0]["pod_id"], old.id.to_string());
	assert_eq!(calls[0]["pod_generation"], old.generation);
	assert!(rig.pod(layer.id).await.is_none());
	assert_eq!(rig.blob_bytes(digest).await.unwrap(), b"old archive");
}
