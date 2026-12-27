//! Unsaved Layer capture, delivery, and retry classification (#1731):
//! obsolete snapshot commands on Released or Stowed Layers are dropped without
//! calling the Runner, a prior Stint copy never releases an ended Layer before
//! its Final copy saves, unreachable or stale-generation refusals never count
//! toward failure, and five counted outbox failures move the Layer to Unsaved.
use super::machines::{Rig, observed, started as machine_started};
use super::*;
use crate::apps::execution::models::task_pods::LayerCheckpoint;
use crate::database::test_root;
use aidash_domain::scratch::lifecycle::{
	CheckpointKey, CheckpointState, Command, Outcome as LayerOutcome,
};
use serde_json::json;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

#[derive(Clone, Copy)]
enum CheckpointReply {
	Tar,
	DropStream,
	StaleGeneration,
	Fail500,
}

async fn checkpoint_runner(
	mode: Arc<Mutex<CheckpointReply>>,
	seen_paths: Arc<Mutex<Vec<String>>>,
	payload: Vec<u8>,
) -> String {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	tokio::spawn(async move {
		loop {
			let Ok((mut stream, _)) = listener.accept().await else {
				break;
			};
			let mode = mode.clone();
			let seen_paths = seen_paths.clone();
			let payload = payload.clone();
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
				let first_line = head.lines().next().unwrap_or("");
				let path = first_line
					.split_whitespace()
					.nth(1)
					.unwrap_or("")
					.to_owned();
				seen_paths.lock().unwrap().push(path.clone());
				if !path.contains("/layer/checkpoint") {
					let body = json!({"code": "not_found"}).to_string();
					let response = format!(
						"HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
						body.len()
					);
					let _ = stream.write_all(response.as_bytes()).await;
					return;
				}
				let current = *mode.lock().unwrap();
				match current {
					CheckpointReply::Tar => {
						let header = format!(
							"HTTP/1.1 200 OK\r\ncontent-type: application/octet-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
							payload.len()
						);
						let _ = stream.write_all(header.as_bytes()).await;
						let _ = stream.write_all(&payload).await;
					}
					CheckpointReply::DropStream => {
						drop(stream);
					}
					CheckpointReply::StaleGeneration => {
						let body = json!({
							"code": "stale_generation",
							"message": "older generation still stopping"
						})
						.to_string();
						let response = format!(
							"HTTP/1.1 409 Conflict\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
							body.len()
						);
						let _ = stream.write_all(response.as_bytes()).await;
					}
					CheckpointReply::Fail500 => {
						let body = json!({
							"code": "checkpoint_failed",
							"message": "snapshot stream broke"
						})
						.to_string();
						let response = format!(
							"HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
							body.len()
						);
						let _ = stream.write_all(response.as_bytes()).await;
					}
				}
			});
		}
	});
	url
}

#[rstest::rstest]
#[tokio::test]
async fn released_and_stowed_layers_drop_obsolete_snapshot_commands(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let mode = Arc::new(Mutex::new(CheckpointReply::Tar));
	let seen = Arc::new(Mutex::new(Vec::new()));
	let endpoint = checkpoint_runner(mode, seen.clone(), tar(&[("work/live.txt", b"ok")])).await;
	let rig = Rig::new(&db, Some(&endpoint)).await;
	let now = lifecycle::clock(Utc::now());

	// 1. Released Layer with an unrun Stint TakeSnapshot queued before release.
	let released_task = rig.task().await;
	let (released_layer, released_placed) = rig.place(released_task).await;
	rig.step(
		released_layer,
		observed(&released_placed, machine_started("claim-r"), now),
		now,
	)
	.await;
	let r_stint = rig.stint(released_task).await;
	rig.step(released_layer, Event::StintEnded { stint_id: r_stint }, now)
		.await;
	rig.end_task(released_task).await;
	rig.step(released_layer, Event::TaskEnded { stop_at: now }, now)
		.await;
	let r_stopped = rig
		.step(
			released_layer,
			observed(
				&released_placed,
				ObservationKind::PodGone {
					uid: "uid-1".into(),
					reason: PodEndReason::Stopped,
				},
				now,
			),
			now,
		)
		.await;
	rig.step(
		released_layer,
		Event::Observed(Observation {
			pod_id: None,
			task_layer_id: Some(released_layer),
			pod_generation: None,
			task_generation: Some(r_stopped.step.slot.layer.task_generation),
			observed_at: now,
			kind: ObservationKind::VolumeGone {
				claim_uid: Some("claim-r".into()),
			},
		}),
		now,
	)
	.await;
	assert_eq!(
		rig.slot(released_layer).await.layer.state,
		LayerState::Released
	);

	// 2. Stowed Layer whose earlier unrun Stint TakeSnapshot stayed in the outbox.
	let stowed_task = rig.task().await;
	let (stowed_layer, stowed_placed) = rig.place(stowed_task).await;
	rig.step(
		stowed_layer,
		observed(&stowed_placed, machine_started("claim-s"), now),
		now,
	)
	.await;
	let s_stint = rig.stint(stowed_task).await;
	rig.step(stowed_layer, Event::StintEnded { stint_id: s_stint }, now)
		.await;
	let waited = rig.step(stowed_layer, Event::Wait, now).await;
	let final_key = waited
		.step
		.commands
		.iter()
		.find_map(|c| match c {
			Command::TakeSnapshot { checkpoint, .. } => Some(*checkpoint),
			_ => None,
		})
		.unwrap();
	let s_gen = waited.step.slot.layer.task_generation;
	rig.step(
		stowed_layer,
		Event::Observed(Observation {
			pod_id: None,
			task_layer_id: Some(stowed_layer),
			pod_generation: None,
			task_generation: Some(s_gen),
			observed_at: now,
			kind: ObservationKind::SnapshotUploaded {
				checkpoint: final_key,
				digest: Digest::from_bytes([3; 32]).to_string(),
				bytes: 12,
			},
		}),
		now,
	)
	.await;
	let stopped = rig
		.step(
			stowed_layer,
			observed(
				&stowed_placed,
				ObservationKind::PodGone {
					uid: "uid-1".into(),
					reason: PodEndReason::Stopped,
				},
				now,
			),
			now,
		)
		.await;
	let s_gen = stopped.step.slot.layer.task_generation;
	rig.step(
		stowed_layer,
		Event::Observed(Observation {
			pod_id: None,
			task_layer_id: Some(stowed_layer),
			pod_generation: None,
			task_generation: Some(s_gen),
			observed_at: now,
			kind: ObservationKind::VolumeGone {
				claim_uid: Some("claim-s".into()),
			},
		}),
		now,
	)
	.await;
	assert_eq!(rig.slot(stowed_layer).await.layer.state, LayerState::Stowed);

	// 3. Live Task with a due Stint TakeSnapshot.
	let live_task = rig.task().await;
	let (live_layer, live_placed) = rig.place(live_task).await;
	rig.step(
		live_layer,
		observed(&live_placed, machine_started("claim-live"), now),
		now,
	)
	.await;
	let live_stint = rig.stint(live_task).await;
	rig.step(
		live_layer,
		Event::StintEnded {
			stint_id: live_stint,
		},
		now,
	)
	.await;

	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();

	let paths = seen.lock().unwrap().clone();
	assert_eq!(paths.len(), 1, "only live_task calls Runner: {paths:?}");
	assert!(paths[0].contains(&live_task.to_string()));
	assert!(!paths[0].contains(&released_task.to_string()));
	assert!(!paths[0].contains(&stowed_task.to_string()));

	assert!(rig.commands(released_layer).await.is_empty());
	assert!(rig.commands(stowed_layer).await.is_empty());
	assert!(rig.commands(live_layer).await.is_empty());

	let live_slot = rig.slot(live_layer).await;
	let saved = live_slot
		.checkpoints
		.iter()
		.find(|c| c.key == CheckpointKey::Stint(live_stint))
		.unwrap();
	assert_eq!(saved.state, CheckpointState::Saved);
	let digest = saved.digest.as_ref().unwrap().parse::<Digest>().unwrap();
	let blobs = rig.store.capabilities.blob_store().await.unwrap();
	assert!(blobs.exists("acme", digest).await.unwrap());
}

#[rstest::rstest]
#[tokio::test]
async fn earlier_saved_stint_does_not_release_an_ended_layer_until_final_copy_saves(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());

	rig.step(
		layer,
		observed(&placed, machine_started("claim-1"), now),
		now,
	)
	.await;
	let stint = rig.stint(task).await;
	let after_stint = rig
		.step(layer, Event::StintEnded { stint_id: stint }, now)
		.await;
	rig.step(
		layer,
		Event::Observed(Observation {
			pod_id: None,
			task_layer_id: Some(layer),
			pod_generation: None,
			task_generation: Some(after_stint.step.slot.layer.task_generation),
			observed_at: now,
			kind: ObservationKind::SnapshotUploaded {
				checkpoint: CheckpointKey::Stint(stint),
				digest: Digest::from_bytes([1; 32]).to_string(),
				bytes: 64,
			},
		}),
		now,
	)
	.await;

	rig.end_task(task).await;
	let ended = rig
		.step(layer, Event::TaskEnded { stop_at: now }, now)
		.await;

	// A Saved Stint copy does not release the ended Layer or drop the volume
	// while the Final checkpoint is still Saving from the live Draining Pod.
	let saving = rig.slot(layer).await;
	assert_eq!(saving.layer.state, LayerState::Saving);
	assert!(saving.layer.has_volume);
	assert!(occupied(&rig.pods().await).storage_bytes > 0);
	let commands = rig.commands(layer).await;
	assert!(commands.iter().any(|c| matches!(
		c,
		Command::TakeSnapshot {
			checkpoint: CheckpointKey::Final(_),
			..
		}
	)));
	assert!(
		!commands
			.iter()
			.any(|c| matches!(c, Command::DeleteVolume { .. }))
	);

	let final_gen = ended.step.slot.layer.task_generation;
	let releasing = rig
		.step(
			layer,
			Event::Observed(Observation {
				pod_id: None,
				task_layer_id: Some(layer),
				pod_generation: None,
				task_generation: Some(final_gen),
				observed_at: now,
				kind: ObservationKind::SnapshotUploaded {
					checkpoint: CheckpointKey::Final(final_gen),
					digest: Digest::from_bytes([2; 32]).to_string(),
					bytes: 128,
				},
			}),
			now,
		)
		.await;
	assert_eq!(releasing.step.slot.layer.state, LayerState::Releasing);
	assert!(
		rig.commands(layer)
			.await
			.iter()
			.any(|c| matches!(c, Command::StopPod { .. }))
	);

	let stopped = rig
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
	assert!(
		rig.commands(layer)
			.await
			.iter()
			.any(|c| matches!(c, Command::DeleteVolume { .. }))
	);

	let release_gen = stopped.step.slot.layer.task_generation;
	rig.step(
		layer,
		Event::Observed(Observation {
			pod_id: None,
			task_layer_id: Some(layer),
			pod_generation: None,
			task_generation: Some(release_gen),
			observed_at: now,
			kind: ObservationKind::VolumeGone {
				claim_uid: Some("claim-1".into()),
			},
		}),
		now,
	)
	.await;
	let released = rig.slot(layer).await;
	assert_eq!(released.layer.state, LayerState::Released);
	assert_eq!(released.layer.outcome, Some(LayerOutcome::Saved));
	assert!(!released.layer.has_volume);
	assert_eq!(
		occupied(&rig.pods().await),
		PodCapacity {
			cpu_millis: 0,
			memory_bytes: 0,
			storage_bytes: 0,
		}
	);
}

async fn backdate_retry_and_tick(rig: &Rig, layer: Uuid) {
	let past = Utc::now() - chrono::Duration::seconds(5);
	sqlx::query("UPDATE execution_layer_checkpoints SET retry_at = $1 WHERE layer_id = $2")
		.bind(past)
		.bind(layer)
		.execute(rig.store.pool.fixture_driver())
		.await
		.unwrap();
	test_root(async |outside| events::tick(outside, &rig.store).await)
		.await
		.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn five_outbox_failures_leave_layer_unsaved_while_uncounted_retries_keep_saving(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let mode = Arc::new(Mutex::new(CheckpointReply::DropStream));
	let seen = Arc::new(Mutex::new(Vec::new()));
	let endpoint = checkpoint_runner(mode.clone(), seen, Vec::new()).await;
	let rig = Rig::new(&db, Some(&endpoint)).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());

	rig.step(
		layer,
		observed(&placed, machine_started("claim-u"), now),
		now,
	)
	.await;
	rig.end_task(task).await;
	rig.step(layer, Event::TaskEnded { stop_at: now }, now)
		.await;

	// Unreachable Runner (Transport): never counts toward the 5-failure limit.
	for _ in 0..6 {
		test_root(async |outside| outbox::run(outside, &rig.store).await)
			.await
			.unwrap();
		let rows = rig.rows(layer).await;
		let cp = rows.checkpoints.last().unwrap();
		assert_eq!(cp.attempts, 0);
		assert_eq!(cp.state, "pending");
		assert!(!cp.requested);
		assert_eq!(rows.layer.state, LayerState::Saving.as_str());
		assert!(!unsaved::discardable(&rows.layer));
		backdate_retry_and_tick(&rig, layer).await;
	}

	// StaleGeneration refusal: also uncounted.
	*mode.lock().unwrap() = CheckpointReply::StaleGeneration;
	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
	{
		let rows = rig.rows(layer).await;
		let cp = rows.checkpoints.last().unwrap();
		assert_eq!(cp.attempts, 0);
		assert_eq!(rows.layer.state, LayerState::Saving.as_str());
		assert!(!unsaved::discardable(&rows.layer));
	}
	backdate_retry_and_tick(&rig, layer).await;

	// Counted Runner failures: each counted failure marks the checkpoint lost
	// with a retry deadline, keeping Saving until the 5th failure moves to Unsaved.
	*mode.lock().unwrap() = CheckpointReply::Fail500;
	for attempt in 1..=4 {
		test_root(async |outside| outbox::run(outside, &rig.store).await)
			.await
			.unwrap();
		let rows = rig.rows(layer).await;
		let cp = rows.checkpoints.last().unwrap();
		assert_eq!(cp.attempts, attempt);
		assert_eq!(cp.state, "lost");
		assert!(cp.retry_at.is_some());
		assert_eq!(rows.layer.state, LayerState::Saving.as_str());
		assert!(!unsaved::discardable(&rows.layer));
		backdate_retry_and_tick(&rig, layer).await;
	}

	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
	let final_rows = rig.rows(layer).await;
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let persisted_cp = LayerCheckpoint::objects()
		.filter(LayerCheckpoint::field_layer_id().eq(layer))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	tx.commit().await.unwrap();
	assert_eq!(persisted_cp.attempts, 5);
	assert_eq!(persisted_cp.state, "lost");
	assert_eq!(final_rows.layer.state, LayerState::Unsaved.as_str());
	assert!(final_rows.layer.has_volume);
	assert!(unsaved::discardable(&final_rows.layer));
	assert!(occupied(&rig.pods().await).storage_bytes > 0);
}
