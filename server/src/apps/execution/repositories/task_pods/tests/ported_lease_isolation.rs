//! Lease isolation, generation fencing, and handover concurrency (#1716b, #1731):
//! a copy verification that runs without a Space lock never blocks healthy lease
//! renewals or expired-lease retirements on other Tasks, and stale Runner
//! observations or older generations are fenced across retirements and handovers.
use super::machines::{
	Gate, GatedBlobs, Rig, catalogue, observation_runner, observed, started as machine_started,
};
use super::*;
use crate::database::test_root;
use aidash_domain::scratch::{
	execution_pod::ExecutionFence,
	lifecycle::{CheckpointKey, CheckpointState, Command},
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

fn complete_snapshot(
	observed_at: i64,
	pods: Vec<Value>,
	volumes: Vec<Value>,
	nodes: Vec<Value>,
) -> Value {
	json!({
		"boot": Uuid::new_v4(),
		"next": 1,
		"observed_at": observed_at,
		"settled_at": observed_at,
		"complete": true,
		"snapshot": {
			"pods": pods,
			"volumes": volumes,
			"nodes": nodes
		},
		"observations": []
	})
}

#[rstest::rstest]
#[tokio::test]
async fn healthy_pod_renews_and_expired_retires_while_copy_verification_is_blocked(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let reply = Arc::new(Mutex::new(Value::Null));
	let endpoint = observation_runner(reply.clone()).await;
	let mut rig = Rig::new(&db, Some(&endpoint)).await;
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

	// Task 1: drives into Recovering with VerifyCopy queued on GatedBlobs.
	let copy_task = rig.task().await;
	let (copy_layer, copy_placed) = rig.place(copy_task).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(
		copy_layer,
		observed(&copy_placed, machine_started("claim-copy"), now),
		now,
	)
	.await;
	let stint = rig.stint(copy_task).await;
	let ended = rig
		.step(copy_layer, Event::StintEnded { stint_id: stint }, now)
		.await;
	let copy_gen = ended.step.slot.layer.task_generation;
	rig.step(
		copy_layer,
		Event::Observed(Observation {
			pod_id: None,
			task_layer_id: Some(copy_layer),
			pod_generation: None,
			task_generation: Some(copy_gen),
			observed_at: now,
			kind: ObservationKind::SnapshotUploaded {
				checkpoint: aidash_domain::scratch::lifecycle::CheckpointKey::Stint(stint),
				digest: Digest::from_bytes([11; 32]).to_string(),
				bytes: 16,
			},
		}),
		now,
	)
	.await;
	rig.step(
		copy_layer,
		Event::Observed(Observation {
			pod_id: None,
			task_layer_id: Some(copy_layer),
			pod_generation: None,
			task_generation: Some(copy_gen),
			observed_at: now,
			kind: ObservationKind::VolumeGone {
				claim_uid: Some("claim-copy".into()),
			},
		}),
		now,
	)
	.await;
	assert!(
		rig.commands(copy_layer)
			.await
			.iter()
			.any(|c| matches!(c, Command::VerifyCopy { .. }))
	);

	// Task 2: running healthy Pod with a near-expiry lease that poll renews.
	let healthy_task = rig.task().await;
	let (healthy_layer, healthy_placed) = rig.place(healthy_task).await;
	rig.step(
		healthy_layer,
		observed(
			&healthy_placed,
			ObservationKind::PodStarted {
				uid: "uid-healthy".into(),
				node: "node-iso-healthy".into(),
				ready: true,
				claim_uid: "claim-healthy".into(),
			},
			now,
		),
		now,
	)
	.await;
	let near_expiry = now + chrono::Duration::seconds(10);
	sqlx::query("UPDATE execution_task_pods SET lease_expires_at = $1 WHERE id = $2")
		.bind(near_expiry)
		.bind(healthy_placed.fence.pod_id)
		.execute(rig.store.pool.fixture_driver())
		.await
		.unwrap();

	// Task 3: running Pod whose lease already elapsed (ensured_at is None so
	// poll's absent() leaves it to events::tick to retire to Lost).
	let lapsed_task = rig.task().await;
	let (lapsed_layer, lapsed_placed) = rig.place(lapsed_task).await;
	rig.step(
		lapsed_layer,
		observed(
			&lapsed_placed,
			ObservationKind::PodStarted {
				uid: "uid-lapsed".into(),
				node: "node-iso-lapsed".into(),
				ready: true,
				claim_uid: "claim-lapsed".into(),
			},
			now,
		),
		now,
	)
	.await;
	sqlx::query("UPDATE execution_task_pods SET lease_expires_at = $1 WHERE id = $2")
		.bind(now - chrono::Duration::seconds(5))
		.bind(lapsed_placed.fence.pod_id)
		.execute(rig.store.pool.fixture_driver())
		.await
		.unwrap();

	*reply.lock().unwrap() = complete_snapshot(
		Utc::now().timestamp(),
		vec![json!({
			"pod_id": healthy_placed.fence.pod_id,
			"task_layer_id": healthy_layer,
			"pod_generation": healthy_placed.fence.pod_generation,
			"task_generation": healthy_placed.fence.task_generation,
			"uid": "uid-healthy",
			"node": "node-iso-healthy",
			"ready": true,
			"claim_uid": "claim-healthy",
			"reservation": {"cpu_millis": 250, "memory_bytes": 536870912},
			"capacity": null
		})],
		vec![
			json!({"task_layer_id": healthy_layer, "claim_uid": "claim-healthy", "bytes": 21474836480_u64}),
			json!({"task_layer_id": lapsed_layer, "claim_uid": "claim-lapsed", "bytes": 21474836480_u64}),
		],
		vec![
			json!({"name": "node-1", "uid": "node-1-uid", "boot_id": "boot-0"}),
			json!({"name": "node-iso-healthy", "uid": "node-iso-healthy-uid", "boot_id": "boot-1"}),
			json!({"name": "node-iso-lapsed", "uid": "node-iso-lapsed-uid", "boot_id": "boot-1"}),
		],
	);

	catalogue(&rig.store, Digest::from_bytes([11; 32])).await;
	let store = rig.store.clone();
	let verifying =
		tokio::spawn(
			async move { test_root(async |outside| outbox::run(outside, &store).await).await },
		);
	gate.entered.notified().await;

	// With VerifyCopy blocked in GatedBlobs, maintain still renews
	// healthy and retires lapsed without waiting on any lock.
	tokio::time::timeout(
		std::time::Duration::from_secs(10),
		test_root(async |outside| maintain(outside, &rig.store).await),
	)
	.await
	.expect("maintain does not wait behind blocked copy verification")
	.unwrap();

	let healthy_pod = rig.slot(healthy_layer).await.pod.unwrap();
	assert_eq!(healthy_pod.state, PodState::Running);
	assert!(
		healthy_pod
			.lease_expires_at
			.is_some_and(|exp| exp > near_expiry)
	);

	let lapsed_slot = rig.slot(lapsed_layer).await;
	let lapsed_pod = lapsed_slot.pod.unwrap();
	assert_eq!(lapsed_pod.state, PodState::Lost);
	assert!(lapsed_pod.lease_expires_at.is_none());
	assert!(!lapsed_pod.retiring.is_empty());
	assert!(lapsed_slot.layer.has_volume);

	gate.release.notify_one();
	verifying.await.unwrap().unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn stale_generation_and_lapsed_lease_are_fenced_while_copy_verification_blocks(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let reply = Arc::new(Mutex::new(Value::Null));
	let endpoint = observation_runner(reply.clone()).await;
	let mut rig = Rig::new(&db, Some(&endpoint)).await;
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

	// Blocked copy verification in the same Space.
	let copy_task = rig.task().await;
	let (copy_layer, copy_placed) = rig.place(copy_task).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(
		copy_layer,
		observed(&copy_placed, machine_started("claim-c2"), now),
		now,
	)
	.await;
	let stint = rig.stint(copy_task).await;
	let ended = rig
		.step(copy_layer, Event::StintEnded { stint_id: stint }, now)
		.await;
	let copy_gen = ended.step.slot.layer.task_generation;
	rig.step(
		copy_layer,
		Event::Observed(Observation {
			pod_id: None,
			task_layer_id: Some(copy_layer),
			pod_generation: None,
			task_generation: Some(copy_gen),
			observed_at: now,
			kind: ObservationKind::SnapshotUploaded {
				checkpoint: aidash_domain::scratch::lifecycle::CheckpointKey::Stint(stint),
				digest: Digest::from_bytes([12; 32]).to_string(),
				bytes: 16,
			},
		}),
		now,
	)
	.await;
	rig.step(
		copy_layer,
		Event::Observed(Observation {
			pod_id: None,
			task_layer_id: Some(copy_layer),
			pod_generation: None,
			task_generation: Some(copy_gen),
			observed_at: now,
			kind: ObservationKind::VolumeGone {
				claim_uid: Some("claim-c2".into()),
			},
		}),
		now,
	)
	.await;

	// Lapsed Pod: expires via tick, after which a late snapshot naming its
	// retired generation cannot revive it.
	let lapsed_task = rig.task().await;
	let (lapsed_layer, lapsed_placed) = rig.place(lapsed_task).await;
	rig.step(
		lapsed_layer,
		observed(
			&lapsed_placed,
			ObservationKind::PodStarted {
				uid: "uid-stale".into(),
				node: "node-iso-stale".into(),
				ready: true,
				claim_uid: "claim-stale".into(),
			},
			now,
		),
		now,
	)
	.await;
	sqlx::query("UPDATE execution_task_pods SET lease_expires_at = $1 WHERE id = $2")
		.bind(now - chrono::Duration::seconds(5))
		.bind(lapsed_placed.fence.pod_id)
		.execute(rig.store.pool.fixture_driver())
		.await
		.unwrap();

	catalogue(&rig.store, Digest::from_bytes([12; 32])).await;
	let store = rig.store.clone();
	let verifying =
		tokio::spawn(
			async move { test_root(async |outside| outbox::run(outside, &store).await).await },
		);
	gate.entered.notified().await;

	test_root(async |outside| events::tick(outside, &rig.store).await)
		.await
		.unwrap();
	let retired_slot = rig.slot(lapsed_layer).await;
	assert_eq!(retired_slot.pod.as_ref().unwrap().state, PodState::Lost);

	// A Runner snapshot carrying the older generation (or expired Pod) is fenced.
	*reply.lock().unwrap() = complete_snapshot(
		Utc::now().timestamp(),
		vec![json!({
			"pod_id": lapsed_placed.fence.pod_id,
			"task_layer_id": lapsed_layer,
			"pod_generation": lapsed_placed.fence.pod_generation,
			"task_generation": lapsed_placed.fence.task_generation,
			"uid": "uid-stale",
			"node": "node-iso-stale",
			"ready": true,
			"claim_uid": "claim-stale",
			"reservation": {"cpu_millis": 250, "memory_bytes": 536870912},
			"capacity": null
		})],
		vec![
			json!({"task_layer_id": lapsed_layer, "claim_uid": "claim-stale", "bytes": 21474836480_u64}),
		],
		vec![
			json!({"name": "node-1", "uid": "node-1-uid", "boot_id": "boot-0"}),
			json!({"name": "node-iso-stale", "uid": "node-iso-stale-uid", "boot_id": "boot-2"}),
		],
	);
	tokio::time::timeout(std::time::Duration::from_secs(10), poll(&rig.store))
		.await
		.expect("poll proceeds while copy verification blocks")
		.unwrap();

	let after = rig.slot(lapsed_layer).await.pod.unwrap();
	assert_eq!(after.state, PodState::Lost);
	assert!(after.lease_expires_at.is_none());
	assert!(matches!(
		test_root(
			async |outside| current_deadline(outside, &rig.store, &lapsed_placed, false).await
		)
		.await,
		Err(Error::Conflict(_))
	));

	gate.release.notify_one();
	verifying.await.unwrap().unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn hand_over_fences_stale_renewal_and_preserves_generation(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let reply = Arc::new(Mutex::new(Value::Null));
	let endpoint = observation_runner(reply.clone()).await;
	let rig = Rig::new(&db, Some(&endpoint)).await;

	let old_task = rig.task().await;
	let (layer, old_placed) = rig.place(old_task).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(
		layer,
		observed(
			&old_placed,
			ObservationKind::PodStarted {
				uid: "uid-ho-1".into(),
				node: "node-iso-ho".into(),
				ready: true,
				claim_uid: "claim-ho".into(),
			},
			now,
		),
		now,
	)
	.await;
	let old_pod_gen = old_placed.fence.pod_generation;
	let old_task_gen = old_placed.fence.task_generation;

	let new_task = rig.task().await;
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		assert!(hand_over(&mut tx, old_task, new_task).await.unwrap());
		tx.commit().await.unwrap();
	}
	let handed = rig.slot(layer).await;
	let new_pod = handed.pod.as_ref().unwrap();
	assert_eq!(new_pod.state, PodState::Stopped);
	assert!(new_pod.generation > old_pod_gen);
	assert!(handed.layer.task_generation > old_task_gen);
	assert_eq!(rig.rows(layer).await.layer.task_id, new_task);

	// Stale observation with the pre-handover generations cannot revive or
	// renew the Stopped Pod or bind back to old_task.
	*reply.lock().unwrap() = complete_snapshot(
		Utc::now().timestamp(),
		vec![json!({
			"pod_id": old_placed.fence.pod_id,
			"task_layer_id": layer,
			"pod_generation": old_pod_gen,
			"task_generation": old_task_gen,
			"uid": "uid-ho-1",
			"node": "node-iso-ho",
			"ready": true,
			"claim_uid": "claim-ho",
			"reservation": {"cpu_millis": 250, "memory_bytes": 536870912},
			"capacity": null
		})],
		vec![json!({"task_layer_id": layer, "claim_uid": "claim-ho", "bytes": 21474836480_u64})],
		vec![json!({"name": "node-iso-ho", "uid": "node-iso-ho-uid", "boot_id": "boot-3"})],
	);
	poll(&rig.store).await.unwrap();

	let after_stale = rig.slot(layer).await;
	let pod_after_stale = after_stale.pod.as_ref().unwrap();
	assert_eq!(pod_after_stale.state, PodState::Stopped);
	assert_eq!(pod_after_stale.generation, new_pod.generation);
	assert!(pod_after_stale.lease_expires_at.is_none());
	assert_eq!(rig.rows(layer).await.layer.task_id, new_task);
	assert!(matches!(
		test_root(async |outside| current_deadline(outside,
			&rig.store,
			&TaskPlacement {
				fence: ExecutionFence {
					task_id: old_task,
					pod_id: old_placed.fence.pod_id,
					pod_generation: old_pod_gen,
					task_generation: old_task_gen,
				},
				..old_placed.clone()
			},
			false,
		)
		.await).await,
		Err(Error::Conflict(msg)) if msg == "stale Task Pod generation"
	));

	// Reusing the row waits while the prior incarnation is still retiring;
	// once PodGone retires it, resuming the successor places on the new generation.
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let waited = try_place(
			&rig.store,
			&mut tx,
			"acme",
			rig.space,
			new_task,
			&rig.settings,
			None,
		)
		.await
		.unwrap();
		assert!(matches!(waited, Err(PlacementWait::Budget)));
		tx.commit().await.unwrap();
	}
	rig.step(
		layer,
		observed(
			&old_placed,
			ObservationKind::PodGone {
				uid: "uid-ho-1".into(),
				reason: PodEndReason::Lost,
			},
			now,
		),
		now,
	)
	.await;
	let (_, resumed) = rig.place(new_task).await;
	assert!(resumed.fence.pod_generation > old_pod_gen);
	*reply.lock().unwrap() = complete_snapshot(
		Utc::now().timestamp(),
		vec![json!({
			"pod_id": resumed.fence.pod_id,
			"task_layer_id": layer,
			"pod_generation": resumed.fence.pod_generation,
			"task_generation": resumed.fence.task_generation,
			"uid": "uid-ho-2",
			"node": "node-iso-ho",
			"ready": true,
			"claim_uid": "claim-ho",
			"reservation": {"cpu_millis": 250, "memory_bytes": 536870912},
			"capacity": null
		})],
		vec![json!({"task_layer_id": layer, "claim_uid": "claim-ho", "bytes": 21474836480_u64})],
		vec![json!({"name": "node-iso-ho", "uid": "node-iso-ho-uid", "boot_id": "boot-3"})],
	);
	poll(&rig.store).await.unwrap();
	let active_after = rig.slot(layer).await.pod.unwrap();
	assert_eq!(active_after.state, PodState::Running);
	assert_eq!(active_after.generation, resumed.fence.pod_generation);
	assert!(active_after.lease_expires_at.is_some());
}

/// E2E run 8 (#1731): an `EnsurePod` slower than a lease holds the Runner's
/// `settled_at` back while `observed_at` moves on. A listed Pod renews its
/// lease from `observed_at`; a Pod asked for after `settled_at` is not gone
/// by its absence until the call settles.
#[rstest::rstest]
#[tokio::test]
async fn a_slow_ensure_holds_back_absence_but_not_the_lease(#[future] database: DatabaseFixture) {
	let db = database.await;
	let reply = Arc::new(Mutex::new(Value::Null));
	let endpoint = observation_runner(reply.clone()).await;
	let rig = Rig::new(&db, Some(&endpoint)).await;
	let now = Utc::now();
	let listed_task = rig.task().await;
	let (listed, listed_placed) = rig.place(listed_task).await;
	let pending_task = rig.task().await;
	let (pending, pending_placed) = rig.place(pending_task).await;
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		for (layer, placed, ago) in [(listed, &listed_placed, 60), (pending, &pending_placed, 10)] {
			lifecycle::record_ensured(
				&mut tx,
				layer,
				placed.fence.pod_generation,
				now - chrono::Duration::seconds(ago),
			)
			.await
			.unwrap();
		}
		tx.commit().await.unwrap();
	}
	let reply_at = |settled_at: i64| {
		json!({
			"boot": Uuid::new_v4(),
			"next": 1,
			"observed_at": now.timestamp(),
			"settled_at": settled_at,
			"complete": true,
			"snapshot": {
				"pods": [{
					"pod_id": listed_placed.fence.pod_id,
					"task_layer_id": listed,
					"pod_generation": listed_placed.fence.pod_generation,
					"task_generation": listed_placed.fence.task_generation,
					"uid": "uid-listed",
					"node": "node-slow",
					"ready": true,
					"claim_uid": "claim-listed",
					"reservation": null,
					"capacity": null
				}],
				"volumes": [{"task_layer_id": listed, "claim_uid": "claim-listed", "bytes": 21474836480_u64}],
				"nodes": [{"name": "node-slow", "uid": "node-slow-uid", "boot_id": "boot-1"}]
			},
			"observations": []
		})
	};
	// Another ensure started 46 s ago and has not returned.
	*reply.lock().unwrap() = reply_at((now - chrono::Duration::seconds(47)).timestamp());
	poll(&rig.store).await.unwrap();
	let pod = rig.slot(listed).await.pod.unwrap();
	assert_eq!(pod.state, PodState::Running);
	assert!(
		pod.lease_expires_at
			.is_some_and(|lease| lease > now + chrono::Duration::seconds(20)),
		"the lease counts from observed_at, not from the pending call: {:?}",
		pod.lease_expires_at
	);
	let waiting = rig.slot(pending).await.pod.unwrap();
	assert_eq!(waiting.state, PodState::Provisioning);
	assert_eq!(waiting.generation, pending_placed.fence.pod_generation);
	// The call returned and the Pod is still not listed: now it is gone.
	*reply.lock().unwrap() = reply_at(now.timestamp());
	poll(&rig.store).await.unwrap();
	let gone = rig.slot(pending).await.pod.unwrap();
	assert!(
		gone.state == PodState::Lost || gone.generation > pending_placed.fence.pod_generation,
		"an unlisted Pod asked for before settled_at is gone: {gone:?}"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn an_in_flight_inventory_cannot_release_a_claim_learned_while_it_waited(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let gate = Arc::new(Gate::default());
	let now = lifecycle::clock(Utc::now());
	let reply = Arc::new(Mutex::new(complete_snapshot(
		now.timestamp(),
		vec![],
		vec![],
		vec![json!({"name":"node-1"})],
	)));
	let endpoint =
		super::machines::gated_stub_runner("/v3/task-pods/observations", reply, Some(gate.clone()))
			.await;
	let rig = Rig::new(&db, Some(&endpoint)).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let store = rig.store.clone();
	let earlier = tokio::spawn(async move { poll(&store).await });
	tokio::time::timeout(std::time::Duration::from_secs(5), gate.entered.notified())
		.await
		.unwrap();
	rig.step(
		layer,
		observed(&placed, machine_started("new-pvc"), now),
		now,
	)
	.await;
	let charged = rig.rows(layer).await.pod.unwrap().storage_bytes;
	assert!(charged > 0);
	gate.release.notify_one();
	earlier.await.unwrap().unwrap();
	let rows = rig.rows(layer).await;
	assert_eq!(rows.layer.claim_uid.as_deref(), Some("new-pvc"));
	// The worker still holds its original placement from before PodStarted.
	let (_, claim) =
		test_root(async |outside| current_deadline(outside, &rig.store, &placed, false).await)
			.await
			.unwrap();
	assert_eq!(claim.as_deref(), Some("new-pvc"));
	assert_eq!(rows.pod.unwrap().storage_bytes, charged);
}

#[rstest::rstest]
#[tokio::test]
async fn a_replayed_node_loss_only_retires_pods_on_the_previous_boot(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let reply = Arc::new(Mutex::new(Value::Null));
	let endpoint = observation_runner(reply.clone()).await;
	let rig = Rig::new(&db, Some(&endpoint)).await;
	let (old, first) = rig.place(rig.task().await).await;
	let (new, second) = rig.place(rig.task().await).await;
	let listed = |layer: Uuid, placement: &TaskPlacement, uid: &str| {
		json!({
			"pod_id":placement.fence.pod_id,"task_layer_id":layer,
			"pod_generation":placement.fence.pod_generation,"task_generation":placement.fence.task_generation,
			"uid":uid,"node":"worker","ready":true,"claim_uid":uid
		})
	};
	let inventory = |pods, boot: &str| {
		complete_snapshot(
			Utc::now().timestamp(),
			pods,
			vec![json!({"claim_uid":"a"}), json!({"claim_uid":"b"})],
			vec![json!({"name":"worker","uid":"same-node","boot_id":boot})],
		)
	};
	*reply.lock().unwrap() = inventory(vec![listed(old, &first, "a")], "before");
	poll(&rig.store).await.unwrap();
	assert_eq!(rig.slot(old).await.pod.unwrap().state, PodState::Running);
	let mut next = inventory(vec![listed(new, &second, "b")], "after");
	next["observations"] = json!([Observation {
		pod_id: None,
		task_layer_id: None,
		pod_generation: None,
		task_generation: None,
		observed_at: Utc::now(),
		kind: ObservationKind::NodeGone {
			node: "worker".into(),
			uid: Some("same-node".into()),
			boot_id: Some("before".into()),
		}
	}]);
	*reply.lock().unwrap() = next;
	for _ in 0..2 {
		poll(&rig.store).await.unwrap();
		assert_eq!(rig.slot(old).await.pod.unwrap().state, PodState::Lost);
		let current = rig.slot(new).await.pod.unwrap();
		assert_eq!(current.state, PodState::Running);
		assert_eq!(current.generation, second.fence.pod_generation);
	}
}

#[rstest::rstest]
#[tokio::test]
async fn a_watched_node_loss_retires_only_the_boot_it_names_without_an_inventory(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let reply = Arc::new(Mutex::new(Value::Null));
	let endpoint = observation_runner(reply.clone()).await;
	let rig = Rig::new(&db, Some(&endpoint)).await;
	let (old, first) = rig.place(rig.task().await).await;
	let (new, second) = rig.place(rig.task().await).await;
	let listed = |layer: Uuid, placement: &TaskPlacement, uid: &str| {
		json!({
			"pod_id":placement.fence.pod_id,"task_layer_id":layer,
			"pod_generation":placement.fence.pod_generation,"task_generation":placement.fence.task_generation,
			"uid":uid,"node":"worker","ready":true,"claim_uid":uid
		})
	};
	// Only the first reply is a complete inventory. Later ones cannot prove
	// absence, so only the watch reports below can retire anything.
	let snapshot = |pods, boot: &str, complete: bool| {
		let mut reply = complete_snapshot(
			Utc::now().timestamp(),
			pods,
			vec![json!({"claim_uid":"a"}), json!({"claim_uid":"b"})],
			vec![json!({"name":"worker","uid":"same-node","boot_id":boot})],
		);
		reply["complete"] = json!(complete);
		reply
	};
	let gone = |uid: Option<&str>, boot_id: Option<&str>| Observation {
		pod_id: None,
		task_layer_id: None,
		pod_generation: None,
		task_generation: None,
		observed_at: Utc::now(),
		kind: ObservationKind::NodeGone {
			node: "worker".into(),
			uid: uid.map(Into::into),
			boot_id: boot_id.map(Into::into),
		},
	};
	*reply.lock().unwrap() = snapshot(vec![listed(old, &first, "a")], "before", true);
	poll(&rig.store).await.unwrap();
	*reply.lock().unwrap() = snapshot(vec![listed(new, &second, "b")], "after", false);
	poll(&rig.store).await.unwrap();
	assert_eq!(rig.slot(old).await.pod.unwrap().state, PodState::Running);
	assert_eq!(rig.slot(new).await.pod.unwrap().state, PodState::Running);
	// A bare name proves nothing about a recorded boot, and another Node
	// object's loss is not this one's. Only the old boot's end retires.
	let mut next = snapshot(vec![listed(new, &second, "b")], "after", false);
	next["observations"] = json!([
		gone(None, None),
		gone(Some("replaced-node"), None),
		gone(Some("same-node"), Some("before")),
	]);
	*reply.lock().unwrap() = next;
	poll(&rig.store).await.unwrap();
	assert_eq!(rig.slot(old).await.pod.unwrap().state, PodState::Lost);
	let current = rig.slot(new).await.pod.unwrap();
	assert_eq!(current.state, PodState::Running);
	assert_eq!(current.generation, second.fence.pod_generation);
}

/// Rewrite a Pod row's node the way a server before boot identities
/// recorded it: the bare node name.
async fn record_bare_node(rig: &Rig, pod_id: Uuid, node: &str) {
	let mut row = rig
		.pods()
		.await
		.into_iter()
		.find(|p| p.id == pod_id)
		.unwrap();
	row.node = Some(node.into());
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	TaskPod::objects()
		.save_with_executor(&mut *tx, &row)
		.await
		.unwrap();
	tx.commit().await.unwrap();
}

/// The node a Pod row records: an incarnation key as JSON, a bare name as
/// a string.
async fn recorded_node(rig: &Rig, pod_id: Uuid) -> Value {
	let pods = rig.pods().await;
	let node = pods
		.iter()
		.find(|p| p.id == pod_id)
		.and_then(|p| p.node.clone())
		.unwrap();
	serde_json::from_str(&node).unwrap_or(Value::String(node))
}

#[rstest::rstest]
#[tokio::test]
async fn a_bare_node_record_learns_its_node_object_but_never_a_boot(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let reply = Arc::new(Mutex::new(Value::Null));
	let endpoint = observation_runner(reply.clone()).await;
	let rig = Rig::new(&db, Some(&endpoint)).await;
	let (layer, placed) = rig.place(rig.task().await).await;
	let inventory = |uid: &str, boot: &str| {
		complete_snapshot(
			Utc::now().timestamp(),
			vec![json!({
				"pod_id":placed.fence.pod_id,"task_layer_id":layer,
				"pod_generation":placed.fence.pod_generation,"task_generation":placed.fence.task_generation,
				"uid":"a","node":"worker","ready":true,"claim_uid":"a"
			})],
			vec![json!({"claim_uid":"a"})],
			vec![json!({"name":"worker","uid":uid,"boot_id":boot})],
		)
	};
	*reply.lock().unwrap() = inventory("node-object", "boot-1");
	poll(&rig.store).await.unwrap();
	record_bare_node(&rig, placed.fence.pod_id, "worker").await;
	assert_eq!(
		recorded_node(&rig, placed.fence.pod_id).await,
		json!("worker")
	);
	// The same Pod reports again: it learns the Node object, not the boot
	// the node runs now, which may be later than the one it started on.
	*reply.lock().unwrap() = inventory("node-object", "boot-2");
	poll(&rig.store).await.unwrap();
	assert_eq!(
		recorded_node(&rig, placed.fence.pod_id).await,
		json!({"name":"worker","uid":"node-object","boot_id":null})
	);
	assert_eq!(rig.slot(layer).await.pod.unwrap().state, PodState::Running);
	// A reboot cannot be attributed to it, but a replaced Node object can.
	*reply.lock().unwrap() = inventory("node-object", "boot-3");
	poll(&rig.store).await.unwrap();
	assert_eq!(rig.slot(layer).await.pod.unwrap().state, PodState::Running);
	*reply.lock().unwrap() = inventory("replacement", "boot-4");
	poll(&rig.store).await.unwrap();
	assert_eq!(rig.slot(layer).await.pod.unwrap().state, PodState::Lost);
}

#[rstest::rstest]
#[tokio::test]
async fn a_replayed_bare_node_loss_never_retires_a_bare_record_beside_an_inventory(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let reply = Arc::new(Mutex::new(Value::Null));
	let endpoint = observation_runner(reply.clone()).await;
	let rig = Rig::new(&db, Some(&endpoint)).await;
	let (layer, placed) = rig.place(rig.task().await).await;
	let pod = json!({
		"pod_id":placed.fence.pod_id,"task_layer_id":layer,
		"pod_generation":placed.fence.pod_generation,"task_generation":placed.fence.task_generation,
		"uid":"a","node":"worker","ready":true,"claim_uid":"a"
	});
	let inventory = |pods| {
		complete_snapshot(
			Utc::now().timestamp(),
			pods,
			vec![json!({"claim_uid":"a"})],
			vec![json!({"name":"worker","uid":"node-object","boot_id":"boot-2"})],
		)
	};
	*reply.lock().unwrap() = inventory(vec![pod]);
	poll(&rig.store).await.unwrap();
	record_bare_node(&rig, placed.fence.pod_id, "worker").await;
	// The Pod is not listed, so its own report cannot rename the record
	// first. A name-only loss the Runner replays may be about an earlier
	// boot than the one this sandbox runs on; the inventory lists the node.
	let mut next = inventory(Vec::new());
	next["observations"] = json!([Observation {
		pod_id: None,
		task_layer_id: None,
		pod_generation: None,
		task_generation: None,
		observed_at: Utc::now(),
		kind: ObservationKind::NodeGone {
			node: "worker".into(),
			uid: None,
			boot_id: None,
		},
	}]);
	for complete in [false, true] {
		next["complete"] = json!(complete);
		*reply.lock().unwrap() = next.clone();
		poll(&rig.store).await.unwrap();
		assert_eq!(rig.slot(layer).await.pod.unwrap().state, PodState::Running);
		assert_eq!(
			recorded_node(&rig, placed.fence.pod_id).await,
			json!("worker")
		);
	}
}

/// ADR 0255 §1c: a copy the store did not hold is recorded as Missing only
/// while the catalogue still names the generation that was asked for. A writer
/// that stored the bytes again meanwhile keeps the copy.
#[rstest::rstest]
#[case::the_catalogue_moved_on(true)]
#[case::the_copy_is_gone(false)]
#[tokio::test]
async fn a_copy_stored_again_during_its_check_is_not_missing(
	#[future] database: DatabaseFixture,
	#[case] repaired: bool,
) {
	let db = database.await;
	let mut rig = Rig::new(&db, None).await;
	let digest = fixtures::store_blobs(&rig.store, "acme", [b"saved copy".to_vec()]).await[0];
	let stored: i64 = sqlx::query_scalar(
		"SELECT storage_generation FROM core_blobs WHERE tenant = 'acme' AND digest = $1",
	)
	.bind(digest.to_string())
	.fetch_one(rig.store.pool.fixture_driver())
	.await
	.unwrap();
	let driver = rig.store.pool.fixture_driver().clone();
	let name_generation = async |generation: i64| {
		sqlx::query(
			"UPDATE core_blobs SET storage_generation = $2 WHERE tenant = 'acme' AND digest = $1",
		)
		.bind(digest.to_string())
		.bind(generation)
		.execute(&driver)
		.await
		.unwrap();
	};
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
	rig.step(
		layer,
		observed(&placed, machine_started("claim-1"), now),
		now,
	)
	.await;
	let stint = rig.stint(task).await;
	let ended = rig
		.step(layer, Event::StintEnded { stint_id: stint }, now)
		.await;
	let generation = ended.step.slot.layer.task_generation;
	for kind in [
		ObservationKind::SnapshotUploaded {
			checkpoint: CheckpointKey::Stint(stint),
			digest: digest.to_string(),
			bytes: 10,
		},
		ObservationKind::VolumeGone {
			claim_uid: Some("claim-1".into()),
		},
	] {
		rig.step(
			layer,
			Event::Observed(Observation {
				pod_id: None,
				task_layer_id: Some(layer),
				pod_generation: None,
				task_generation: Some(generation),
				observed_at: now,
				kind,
			}),
			now,
		)
		.await;
	}
	assert_eq!(rig.slot(layer).await.layer.state, LayerState::Recovering);

	// The catalogue names a generation whose object is lost.
	name_generation(stored + 40).await;
	let store = rig.store.clone();
	let verifying =
		tokio::spawn(
			async move { test_root(async |outside| outbox::run(outside, &store).await).await },
		);
	gate.entered.notified().await;
	if repaired {
		name_generation(stored).await;
	}
	gate.release.notify_one();
	verifying.await.unwrap().unwrap();

	let slot = rig.slot(layer).await;
	let copy = slot
		.checkpoints
		.iter()
		.find(|c| c.key == CheckpointKey::Stint(stint))
		.unwrap();
	if !repaired {
		assert_eq!(copy.state, CheckpointState::Missing);
		assert_eq!(slot.layer.state, LayerState::Stowed);
		assert_eq!(slot.layer.restore, None);
		return;
	}
	assert_eq!(copy.state, CheckpointState::Saved);
	assert_eq!(slot.layer.state, LayerState::Recovering);

	// The command looks again, at the generation the catalogue names now.
	gate.release.notify_one();
	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
	let slot = rig.slot(layer).await;
	assert_eq!(slot.layer.state, LayerState::Stowed);
	assert_eq!(slot.layer.restore, Some(digest.to_string()));
}

#[rstest::rstest]
#[tokio::test]
async fn renewal_passes_a_held_slot_and_cannot_cross_generations(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());
	let first = now - chrono::Duration::seconds(15);
	rig.step(
		layer,
		observed(&placed, machine_started("claim"), first),
		first,
	)
	.await;
	let mut owner = rig
		.store
		.control_pool
		.begin_elsewhere(&rig.scope)
		.await
		.unwrap();
	let before = lifecycle::load(&mut owner, layer).await.unwrap().unwrap();
	let Event::Observed(event) = observed(&placed, machine_started("claim"), now) else {
		unreachable!()
	};
	let mut report = observations::Report::of(event);
	let pod = Some(placed.fence.pod_id);
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	crate::database::sweep::bounded(observations::ingest(&mut tx, Some(layer), pod, &report))
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let deadline = now + LEASE_DURATION;
	assert!(before.pod.unwrap().lease_expires_at.unwrap() < deadline);
	assert_eq!(
		test_root(async |outside| current_deadline(outside, &rig.store, &placed, false).await)
			.await
			.unwrap(),
		(deadline.timestamp(), Some("claim".into()))
	);
	owner.commit().await.unwrap();
	let renewed = rig.rows(layer).await;
	assert_eq!(renewed.pod.unwrap().lease_expires_at, Some(deadline));
	assert!(renewed.layer.last_active_at >= now);
	let after = rig.step(layer, Event::Tick, deadline).await;
	assert_eq!(after.step.slot.pod.unwrap().state, PodState::Lost);
	report.observation.observed_at = Utc::now();
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	observations::ingest(&mut tx, Some(layer), pod, &report)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	assert!(
		rig.slot(layer)
			.await
			.pod
			.unwrap()
			.lease_expires_at
			.is_none()
	);
}

#[rstest::rstest]
#[tokio::test]
async fn stale_volume_gone_revalidates_locked_heartbeat_after_concurrent_renewal(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());
	let initial = now - chrono::Duration::seconds(20);
	let stale_cutoff = now - chrono::Duration::seconds(10);
	let renewed_at = now;

	rig.step(
		layer,
		observed(&placed, machine_started("claim-vg"), initial),
		initial,
	)
	.await;
	let task_generation = rig.slot(layer).await.layer.task_generation;

	// Connection 1 begins ingesting a VolumeGone whose cutoff is newer than
	// `initial` while the lease is still live (so apply_rows's expiry recheck
	// would not fire). Pause right after lifecycle::load's unlocked overlay.
	let (entered, release) = observations::hold_volume_gone_after_load(layer);
	let vg_report = observations::Report::of(Observation {
		pod_id: None,
		task_layer_id: Some(layer),
		pod_generation: None,
		task_generation: Some(task_generation),
		observed_at: stale_cutoff,
		kind: ObservationKind::VolumeGone {
			claim_uid: Some("claim-vg".into()),
		},
	});
	let store_1 = rig.store.clone();
	let scope_1 = rig.scope.clone();
	let vg_task = tokio::spawn(async move {
		let mut tx = store_1.control_pool.begin(&scope_1).await.unwrap();
		observations::ingest(&mut tx, Some(layer), None, &vg_report)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	});

	tokio::time::timeout(std::time::Duration::from_secs(5), entered)
		.await
		.expect("VolumeGone ingest never reached post-load barrier")
		.unwrap();

	// Connection 2 commits a newer unchanged PodStarted pure heartbeat renewal
	// while Connection 1 still holds the slot/Pod/Layer row locks.
	let Event::Observed(started_event) = observed(&placed, machine_started("claim-vg"), renewed_at)
	else {
		unreachable!()
	};
	let renew_report = observations::Report::of(started_event);
	let mut tx2 = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	crate::database::sweep::bounded(observations::ingest(
		&mut tx2,
		Some(layer),
		Some(placed.fence.pod_id),
		&renew_report,
	))
	.await
	.unwrap();
	tx2.commit().await.unwrap();
	assert_eq!(
		test_root(async |outside| current_deadline(outside, &rig.store, &placed, false).await)
			.await
			.unwrap(),
		(
			(renewed_at + LEASE_DURATION).timestamp(),
			Some("claim-vg".into())
		)
	);

	// Resume Connection 1: locking and re-reading the heartbeat must reveal the
	// newer committed renewal and ignore the stale VolumeGone without mutating
	// the Layer or queuing ReturnReservation / StopPod commands.
	let _ = release.send(());
	vg_task.await.unwrap();

	let slot = rig.slot(layer).await;
	assert_eq!(slot.layer.state, LayerState::Active);
	assert!(slot.layer.has_volume);
	assert_eq!(slot.pod.unwrap().state, PodState::Running);
	let commands = rig.commands(layer).await;
	assert!(
		!commands.iter().any(|c| matches!(
			c,
			Command::ReturnReservation { .. } | Command::StopPod { .. }
		)),
		"stale VolumeGone must not queue ReturnReservation or StopPod: {commands:?}"
	);
}
