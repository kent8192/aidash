//! Missing volume recovery, Runner unavailability, missing-blob notice, and
//! vanished volume release (#1731).
use super::machines::{Rig, observed, started as machine_started};
use super::*;
use crate::apps::execution::repositories::reclamation;
use crate::database::test_root;
use aidash_application::ports::capabilities::reclamation::ReclamationRepository as _;
use aidash_domain::agent_result::Notify;
use aidash_domain::scratch::lifecycle::{
	CheckpointKey, CheckpointState, Command, Outcome as LayerOutcome,
};
use serde_json::json;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

#[derive(Clone, Copy)]
enum MissingVolumeReply {
	Tar,
	LayerGone,
	DropConnection,
}

async fn missing_volume_runner(
	checkpoint_mode: Arc<Mutex<MissingVolumeReply>>,
	release_mode: Arc<Mutex<MissingVolumeReply>>,
	payload: Vec<u8>,
) -> String {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	tokio::spawn(async move {
		loop {
			let Ok((mut stream, _)) = listener.accept().await else {
				break;
			};
			let checkpoint_mode = checkpoint_mode.clone();
			let release_mode = release_mode.clone();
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
				let path = head
					.lines()
					.next()
					.and_then(|line| line.split_whitespace().nth(1))
					.unwrap_or("");
				let mode = if path.contains("/pods/stop") {
					let body = json!({"stopped": true, "gone": true}).to_string();
					let response = format!(
						"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
						body.len()
					);
					let _ = stream.write_all(response.as_bytes()).await;
					return;
				} else if path.contains("/layer/checkpoint") {
					*checkpoint_mode.lock().unwrap()
				} else if path.contains("/layer/release") {
					*release_mode.lock().unwrap()
				} else {
					let body = json!({"code": "not_found"}).to_string();
					let response = format!(
						"HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
						body.len()
					);
					let _ = stream.write_all(response.as_bytes()).await;
					return;
				};
				match mode {
					MissingVolumeReply::Tar => {
						let header = format!(
							"HTTP/1.1 200 OK\r\ncontent-type: application/octet-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
							payload.len()
						);
						let _ = stream.write_all(header.as_bytes()).await;
						let _ = stream.write_all(&payload).await;
					}
					MissingVolumeReply::LayerGone => {
						let body = json!({
							"code": "layer_gone",
							"message": "volume is missing"
						})
						.to_string();
						let response = format!(
							"HTTP/1.1 409 Conflict\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
							body.len()
						);
						let _ = stream.write_all(response.as_bytes()).await;
					}
					MissingVolumeReply::DropConnection => {
						drop(stream);
					}
				}
			});
		}
	});
	url
}

#[rstest::rstest]
#[tokio::test]
async fn ended_layer_with_saved_stint_recovers_missing_volume_and_keeps_blob_until_purged(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let checkpoint_mode = Arc::new(Mutex::new(MissingVolumeReply::Tar));
	let release_mode = Arc::new(Mutex::new(MissingVolumeReply::LayerGone));
	let endpoint = missing_volume_runner(
		checkpoint_mode.clone(),
		release_mode,
		tar(&[("work/saved.txt", b"preserved")]),
	)
	.await;
	let rig = Rig::new(&db, Some(&endpoint)).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());

	rig.step(
		layer,
		observed(&placed, machine_started("claim-mv-1"), now),
		now,
	)
	.await;
	let stint = rig.stint(task).await;
	rig.step(layer, Event::StintEnded { stint_id: stint }, now)
		.await;
	// Save the Stint copy through the outbox so core_blobs and provenance exist.
	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
	let stint_cp = rig
		.slot(layer)
		.await
		.checkpoints
		.into_iter()
		.find(|c| c.key == CheckpointKey::Stint(stint))
		.unwrap();
	assert_eq!(stint_cp.state, CheckpointState::Saved);
	let saved_digest = stint_cp.digest.unwrap().parse::<Digest>().unwrap();

	// Now the volume vanishes while ending and taking the Final snapshot from the live Pod.
	*checkpoint_mode.lock().unwrap() = MissingVolumeReply::LayerGone;
	rig.end_task(task).await;
	rig.step(layer, Event::TaskEnded { stop_at: now }, now)
		.await;
	assert_eq!(rig.slot(layer).await.layer.state, LayerState::Saving);

	// Pass 1: TakeSnapshot hits 409 layer_gone -> Recovering + VerifyCopy.
	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
	assert_eq!(rig.slot(layer).await.layer.state, LayerState::Recovering);
	assert!(
		rig.commands(layer)
			.await
			.iter()
			.any(|c| matches!(c, Command::VerifyCopy { .. }))
	);

	// Pass 2: StopPod + VerifyCopy see saved_digest present -> Released(Saved) + ReturnReservation.
	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
	let slot = rig.slot(layer).await;
	assert_eq!(slot.layer.state, LayerState::Released);
	assert_eq!(slot.layer.outcome, Some(LayerOutcome::Saved));
	assert!(!slot.layer.has_volume);
	assert!(slot.layer.lost);
	assert_eq!(
		occupied(&rig.pods().await),
		PodCapacity {
			cpu_millis: 0,
			memory_bytes: 0,
			storage_bytes: 0,
		}
	);
	assert!(rig.commands(layer).await.is_empty());

	// Orphan reclamation keeps the saved Stint blob until the Layer is purged.
	let reclamation = reclamation::Repository::new(&rig.store);
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| reclamation.orphans(outside).await.unwrap(),
	))
	.await;
	let blobs = rig.store.capabilities.blob_store().await.unwrap();
	let mut archive = Vec::new();
	blobs
		.get("acme", saved_digest, None)
		.await
		.unwrap()
		.expect("the saved Stint archive stays stored")
		.read_to_end(&mut archive)
		.await
		.unwrap();
	assert_eq!(archive, tar(&[("work/saved.txt", b"preserved")]));
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		// A raw Stint archive is not a folded version, so `readable` does not
		// count it, although the archive itself is kept.
		let notice = inspection::restart_notice(&mut *tx, task)
			.await
			.unwrap()
			.unwrap()
			.notice()
			.render();
		assert!(notice.contains("The Task Layer volume is missing."));
		assert!(notice.contains("No saved tree is readable."));
		tx.commit().await.unwrap();
	}
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		inspection::purge(&mut tx, rig.space, task, false)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	}
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| reclamation.orphans(outside).await.unwrap(),
	))
	.await;
	assert!(!blobs.exists("acme", saved_digest).await.unwrap());
}

#[rstest::rstest]
#[tokio::test]
async fn runner_unavailability_on_snapshot_keeps_reservation_and_saved_checkpoint(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let checkpoint_mode = Arc::new(Mutex::new(MissingVolumeReply::Tar));
	let release_mode = Arc::new(Mutex::new(MissingVolumeReply::LayerGone));
	let endpoint = missing_volume_runner(
		checkpoint_mode.clone(),
		release_mode,
		tar(&[("work/kept.txt", b"safe")]),
	)
	.await;
	let rig = Rig::new(&db, Some(&endpoint)).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());

	rig.step(
		layer,
		observed(&placed, machine_started("claim-mv-2"), now),
		now,
	)
	.await;
	let stint = rig.stint(task).await;
	rig.step(layer, Event::StintEnded { stint_id: stint }, now)
		.await;
	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
	let saved_digest = rig
		.slot(layer)
		.await
		.checkpoints
		.into_iter()
		.find(|c| c.key == CheckpointKey::Stint(stint))
		.unwrap()
		.digest
		.unwrap()
		.parse::<Digest>()
		.unwrap();

	*checkpoint_mode.lock().unwrap() = MissingVolumeReply::DropConnection;
	rig.end_task(task).await;
	rig.step(layer, Event::TaskEnded { stop_at: now }, now)
		.await;

	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
	let slot = rig.slot(layer).await;
	assert_eq!(slot.layer.state, LayerState::Saving);
	assert!(slot.layer.has_volume);
	let final_cp = slot.checkpoints.last().unwrap();
	assert_eq!(final_cp.state, CheckpointState::Pending);
	assert_eq!(final_cp.attempts, 0);
	assert!(
		occupied(&rig.pods().await).storage_bytes > 0,
		"storage reservation remains held while Runner is unreachable"
	);
	let blobs = rig.store.capabilities.blob_store().await.unwrap();
	assert!(blobs.exists("acme", saved_digest).await.unwrap());
}

#[rstest::rstest]
#[tokio::test]
async fn missing_saved_blob_resolves_missing_and_blocks_hand_over(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());

	rig.step(
		layer,
		observed(&placed, machine_started("claim-mv-3"), now),
		now,
	)
	.await;
	let stint = rig.stint(task).await;
	let ended = rig
		.step(layer, Event::StintEnded { stint_id: stint }, now)
		.await;
	let task_gen = ended.step.slot.layer.task_generation;
	// Record metadata pointing to a digest whose blob object is absent from storage.
	rig.step(
		layer,
		Event::Observed(Observation {
			pod_id: None,
			task_layer_id: Some(layer),
			pod_generation: None,
			task_generation: Some(task_gen),
			observed_at: now,
			kind: ObservationKind::SnapshotUploaded {
				checkpoint: CheckpointKey::Stint(stint),
				digest: Digest::from_bytes([9; 32]).to_string(),
				bytes: 64,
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
			task_generation: Some(task_gen),
			observed_at: now,
			kind: ObservationKind::VolumeGone {
				claim_uid: Some("claim-mv-3".into()),
			},
		}),
		now,
	)
	.await;
	assert_eq!(rig.slot(layer).await.layer.state, LayerState::Recovering);

	rig.settle_outbox(layer).await;
	rig.end_task(task).await;
	rig.step(layer, Event::TaskEnded { stop_at: now }, now)
		.await;
	rig.step(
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
	let slot = rig.slot(layer).await;
	assert_eq!(slot.layer.state, LayerState::Released);
	assert_eq!(slot.layer.outcome, Some(LayerOutcome::Missing));
	assert!(!slot.layer.has_volume);
	assert!(slot.layer.lost);
	assert_eq!(
		occupied(&rig.pods().await),
		PodCapacity {
			cpu_millis: 0,
			memory_bytes: 0,
			storage_bytes: 0,
		}
	);

	let successor = rig.task().await;
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let notice = inspection::restart_notice(&mut *tx, task)
		.await
		.unwrap()
		.unwrap()
		.notice()
		.render();
	assert!(notice.contains("No saved tree is readable."));
	assert!(matches!(
		hand_over(&mut tx, task, successor).await,
		Err(Error::Conflict(msg)) if msg.contains("\"fresh\"")
	));
}

/// A Layer whose volume vanished gets a new one with its next Pod, and from
/// then on no longer reports a missing volume.
#[rstest::rstest]
#[tokio::test]
async fn a_layer_that_started_afresh_reports_no_missing_volume(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());
	let notice = async || {
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let notice = inspection::restart_notice(&mut *tx, task)
			.await
			.unwrap()
			.map(|notice| notice.notice().render());
		tx.commit().await.unwrap();
		notice
	};
	rig.step(
		layer,
		observed(&placed, machine_started("claim-gone"), now),
		now,
	)
	.await;
	rig.step(
		layer,
		observed(
			&placed,
			ObservationKind::VolumeGone {
				claim_uid: Some("claim-gone".into()),
			},
			now,
		),
		now,
	)
	.await;
	rig.step(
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
	assert_eq!(rig.slot(layer).await.layer.state, LayerState::Stowed);
	assert!(
		notice()
			.await
			.unwrap()
			.contains("The Task Layer volume is missing.")
	);
	let row = rig.rows(layer).await.layer;
	assert_eq!(inspection::volume_status(&row).as_deref(), Some("missing"));

	let pod_id = rig.pods().await[0].id;
	rig.step(layer, Event::Place { pod_id }, now).await;
	let row = rig.rows(layer).await.layer;
	assert!(row.lost && row.has_volume);
	assert_eq!(notice().await, None);
	assert_eq!(inspection::volume_status(&row), None);
	inspection::require_complete(&row).unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn delete_volume_returning_layer_gone_completes_release(#[future] database: DatabaseFixture) {
	let db = database.await;
	let checkpoint_mode = Arc::new(Mutex::new(MissingVolumeReply::Tar));
	let release_mode = Arc::new(Mutex::new(MissingVolumeReply::LayerGone));
	let endpoint = missing_volume_runner(
		checkpoint_mode,
		release_mode,
		tar(&[("work/final.txt", b"complete")]),
	)
	.await;
	let rig = Rig::new(&db, Some(&endpoint)).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());

	rig.step(
		layer,
		observed(&placed, machine_started("claim-mv-4"), now),
		now,
	)
	.await;
	rig.end_task(task).await;
	rig.step(layer, Event::TaskEnded { stop_at: now }, now)
		.await;
	assert_eq!(rig.slot(layer).await.layer.state, LayerState::Saving);

	// Pass 1: Final TakeSnapshot succeeds -> Releasing with StopPod.
	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
	assert_eq!(rig.slot(layer).await.layer.state, LayerState::Releasing);
	assert!(
		rig.commands(layer)
			.await
			.iter()
			.any(|c| matches!(c, Command::StopPod { .. }))
	);

	// Pass 2: StopPod confirms PodGone -> DeleteVolume queued.
	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
	assert!(
		rig.commands(layer)
			.await
			.iter()
			.any(|c| matches!(c, Command::DeleteVolume { .. }))
	);

	// Pass 3: DeleteVolume hits 409 layer_gone -> Released(Saved), reservation freed.
	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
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
	assert!(rig.commands(layer).await.is_empty());
}
