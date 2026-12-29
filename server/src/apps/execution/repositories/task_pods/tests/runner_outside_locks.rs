//! #1735: a Runner stalled mid-copy or deleting a volume must leave the
//! Scratch Space available. Placement and Stint start only queue Runner work.
use super::machines::{Gate, Rig, observed, started};
use super::*;
use crate::apps::execution::repositories::task_pods::publication::fixtures;
use crate::database::test_root;
use crate::{apps::execution::models::task_pods::TaskLayerCommand, database::sweep};
use aidash_domain::agent_result::Notify;
use aidash_domain::scratch::lifecycle::{Command, Outcome};
use bytes::Bytes;
use futures_util::{StreamExt as _, stream};
use http_body_util::{BodyExt as _, Full, StreamBody};
use hyper::{
	Request, Response,
	body::{Frame, Incoming},
	service::service_fn,
};
use hyper_util::rt::TokioIo;
use serde_json::json;
use std::{
	convert::Infallible,
	sync::{Arc, Mutex},
	time::Duration,
};
use tokio::time::timeout;

const CONCURRENT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Default)]
struct RunnerControl {
	snapshot: Gate,
	missing: std::sync::atomic::AtomicBool,
	delete: Gate,
	calls: Mutex<Vec<String>>,
}

impl RunnerControl {
	fn calls(&self) -> Vec<String> {
		self.calls.lock().unwrap().clone()
	}
}

async fn barrier_runner(
	db: &DatabaseFixture,
	payload: Vec<u8>,
	block: bool,
) -> (Rig, Arc<RunnerControl>, tokio::task::JoinSet<()>) {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	let rig = Rig::new(db, Some(&url)).await;
	let control = Arc::new(RunnerControl::default());
	let runner = control.clone();
	let payload = Bytes::from(payload);
	// Dropping the set also cancels a stalled request on assertion failure.
	let mut server = tokio::task::JoinSet::new();
	server.spawn(async move {
		while let Ok((socket, _)) = listener.accept().await {
			let handler = service_fn(|request: Request<Incoming>| {
				let control = runner.clone();
				let payload = payload.clone();
				async move {
					let (parts, body) = request.into_parts();
					body.collect().await.unwrap();
					let path = parts.uri.path();
					control.calls.lock().unwrap().push(path.to_owned());
					let response = if path.ends_with("/layer/checkpoint")
						&& control.missing.load(std::sync::atomic::Ordering::Acquire)
					{
						control.snapshot.entered.notify_one();
						control.snapshot.release.notified().await;
						Response::builder()
							.status(409)
							.header("content-type", "application/json")
							.body(
								Full::new(Bytes::from(
									json!({
										"code":"layer_gone","message":"the old placement no longer has a volume"
									})
									.to_string(),
								))
								.boxed_unsync(),
							)
							.unwrap()
					} else if path.ends_with("/layer/checkpoint") {
						// Send the tar header before stalling the rest of the body.
						let header = payload.slice(..512);
						let frames = stream::once(async move { Ok(Frame::data(header)) }).chain(
							stream::once(async move {
								if block {
									control.snapshot.entered.notify_one();
									control.snapshot.release.notified().await;
								}
								Ok::<_, Infallible>(Frame::data(payload.slice(512..)))
							}),
						);
						Response::builder()
							.header("content-type", "application/x-tar")
							.body(StreamBody::new(frames).boxed_unsync())
							.unwrap()
					} else {
						let (status, reply) = if path.ends_with("/pods/stop") {
							(200, json!({"stopped": true, "gone": true}))
						} else if path.ends_with("/layer/release") {
							if block {
								control.delete.entered.notify_one();
								control.delete.release.notified().await;
							}
							(200, json!({"released": true}))
						} else {
							(404, json!({"code": "not_found"}))
						};
						Response::builder()
							.status(status)
							.header("content-type", "application/json")
							.body(Full::new(Bytes::from(reply.to_string())).boxed_unsync())
							.unwrap()
					};
					Ok::<_, Infallible>(response)
				}
			});
			hyper::server::conn::http1::Builder::new()
				.keep_alive(false)
				.serve_connection(TokioIo::new(socket), handler)
				.await
				.unwrap();
		}
	});
	(rig, control, server)
}

/// Drive only the first Layer's outbox so the concurrent placement's EnsurePod
/// cannot be mistaken for part of the operation under test.
async fn place_during_call(rig: &Rig, first_layer: Uuid, gate: &Gate) {
	let other = rig.task().await;
	let stint = rig.stint(other).await;
	// The outbox has a root of its own, so it runs on a task of its own.
	let mut job = tokio::spawn({
		let store = rig.store.clone();
		async move {
			test_root(async |outside| outbox::run_layer_now(outside, &store, first_layer).await)
				.await
		}
	});
	let concurrent = async {
		timeout(CONCURRENT_TIMEOUT, gate.entered.notified())
			.await
			.expect("Runner reached the barrier");
		timeout(CONCURRENT_TIMEOUT, async {
			let (layer, _) = rig.place(other).await;
			let notices = test_root(async |outside| {
				stint::start_task(outside, &rig.store, other, "acme", stint).await
			})
			.await
			.unwrap();
			assert!(notices.is_empty(), "{notices:?}");
			assert_eq!(rig.rows(layer).await.layer.last_stint_id, Some(stint));
		})
		.await
		.expect("placement and Stint start must finish while the Runner is blocked");
	};
	tokio::select! {
		result = &mut job => panic!("outbox finished before barrier release: {result:?}"),
		() = concurrent => {}
	}
	gate.release.notify_one();
	timeout(CONCURRENT_TIMEOUT, job)
		.await
		.expect("outbox completed after release")
		.expect("the outbox task ran to its end")
		.unwrap();
}

async fn advance_base(rig: &Rig, expected: &str) {
	let digest =
		fixtures::store_blobs(&rig.store, "acme", [b"folded by another Task".to_vec()]).await[0];
	let next = SpaceBaseManifest::new([("dir/file".to_string(), digest)].into()).unwrap();
	test_root(async |outside| {
		rig.store
			.publish(
				outside,
				"acme",
				rig.space,
				Some(expected.parse().unwrap()),
				&next,
			)
			.await
	})
	.await
	.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn second_task_places_and_starts_stint_while_snapshot_stream_and_delete_block_on_runner(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let payload = tar(&[("work/shared/notes.txt", b"first task work")]);
	let expected = Digest::from_bytes(sha2::Sha256::digest(&payload).into()).to_string();
	let (mut rig, control, _server) = barrier_runner(&db, payload, true).await;
	// Fit all three Tasks simultaneously while the first holds its reservation
	// through snapshot + delete.
	rig.settings.capacity_bytes = 80 << 30;

	let first = rig.task().await;
	let (first_layer, first_placed) = rig.place(first).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(
		first_layer,
		observed(&first_placed, started("claim-1"), now),
		now,
	)
	.await;
	rig.end_task(first).await;
	let saving = rig
		.step(first_layer, Event::TaskEnded { stop_at: now }, now)
		.await;
	assert_eq!(saving.step.slot.layer.state, LayerState::Saving);
	assert!(
		rig.commands(first_layer)
			.await
			.iter()
			.any(|c| matches!(c, Command::TakeSnapshot { .. }))
	);

	place_during_call(&rig, first_layer, &control.snapshot).await;
	let after_snapshot = rig.slot(first_layer).await;
	assert_eq!(after_snapshot.layer.state, LayerState::Releasing);
	assert_eq!(
		after_snapshot
			.newest_saved()
			.and_then(|c| c.digest.as_deref()),
		Some(expected.as_str()),
		"snapshot completion must record the digest of the entire stream"
	);
	assert!(
		rig.commands(first_layer)
			.await
			.iter()
			.any(|c| matches!(c, Command::StopPod { .. })),
		"snapshot completion must enqueue StopPod through lifecycle::next (ADR 0278)"
	);

	// Stop the Pod before confirming its ephemeral volume is gone.
	test_root(async |outside| outbox::run_layer_now(outside, &rig.store, first_layer).await)
		.await
		.unwrap();
	assert!(
		rig.commands(first_layer)
			.await
			.iter()
			.any(|c| matches!(c, Command::DeleteVolume { .. })),
		"PodGone must enqueue DeleteVolume through lifecycle::next"
	);

	place_during_call(&rig, first_layer, &control.delete).await;
	let after_delete = rig.slot(first_layer).await;
	assert_eq!(after_delete.layer.state, LayerState::Released);
	assert_eq!(after_delete.layer.outcome, Some(Outcome::Saved));
	assert!(!after_delete.layer.has_volume);
	assert!(after_delete.layer.claim_uid.is_none());
	assert!(
		rig.commands(first_layer).await.is_empty(),
		"all completed outbox commands for the first Layer must be forgotten"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn child_task_placement_waits_for_parent_take_snapshot_then_places_from_saved_digest(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let file_bytes = b"written in parent upper";
	let payload = tar(&[("work/shared/from-parent.txt", file_bytes)]);
	let expected = Digest::from_bytes(sha2::Sha256::digest(&payload).into());
	let (rig, control, _server) = barrier_runner(&db, payload, false).await;

	let parent = rig.task().await;
	let (parent_layer, parent_placed) = rig.place(parent).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(
		parent_layer,
		observed(&parent_placed, started("claim-parent"), now),
		now,
	)
	.await;
	assert!(
		rig.slot(parent_layer).await.newest_saved().is_none(),
		"parent must start with no saved copy"
	);

	let child = super::final_completion::running(&rig.store, &rig.scope, rig.thread, Some(parent))
		.await
		.id;

	// Target Q5 A: child placement without a parent saved copy returns a wait
	// and records TakeSnapshot on the parent Layer without calling the Runner.
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let waited = try_place(
			&rig.store,
			&mut tx,
			"acme",
			rig.space,
			child,
			&rig.settings,
			None,
		)
		.await
		.unwrap();
		assert!(
			matches!(waited, Err(PlacementWait::Checkpoint(Some(_)))),
			"child placement when parent has no saved copy must return PlacementWait::Checkpoint"
		);
		tx.commit().await.unwrap();
	}
	assert!(
		control.calls().is_empty(),
		"child placement wait must not call the Runner under lock: {:?}",
		control.calls()
	);
	assert!(
		rig.commands(parent_layer)
			.await
			.iter()
			.any(|c| matches!(c, Command::TakeSnapshot { .. })),
		"child placement wait must record TakeSnapshot on the parent Layer"
	);

	// Outbox saves the parent's copy; retrying placement succeeds from the
	// saved copy's digest without calling the Runner again.
	test_root(async |outside| outbox::run_layer_now(outside, &rig.store, parent_layer).await)
		.await
		.unwrap();
	let calls = control.calls();
	assert!(
		matches!(calls.as_slice(), [path] if path.ends_with("/layer/checkpoint")),
		"{calls:?}"
	);
	let saved = rig.slot(parent_layer).await;
	assert_eq!(
		saved.newest_saved().and_then(|c| c.digest.as_deref()),
		Some(expected.to_string().as_str())
	);
	let blobs = rig.store.capabilities.blob_store().await.unwrap();
	assert!(blobs.exists("acme", expected).await.unwrap());

	settle_trees(&rig.store).await;
	let (_, placed_child) = rig.place(child).await;
	assert_eq!(control.calls(), calls, "retry must use the saved copy");
	let manifest = aidash_application::scratch::space_base::read_manifest(
		blobs.as_ref(),
		"acme",
		placed_child.base_manifest.parse().unwrap(),
		placed_child.manifest_bytes,
	)
	.await
	.unwrap();
	let expected_file = Digest::from_bytes(sha2::Sha256::digest(file_bytes).into());
	assert_eq!(
		manifest
			.files()
			.find(|(path, _)| *path == "shared/from-parent.txt")
			.map(|(_, digest)| digest),
		Some(expected_file),
		"child placement base manifest must come from parent's saved copy"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn stint_start_when_space_base_moved_pins_and_records_idle_stop_and_take_snapshot(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (rig, control, _server) = barrier_runner(&db, tar(&[]), false).await;

	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(layer, observed(&placed, started("claim-1"), now), now)
		.await;
	let before = rig.rows(layer).await.layer;
	advance_base(&rig, &placed.base_manifest).await;

	let stint_id = rig.stint(task).await;
	let notices = timeout(
		CONCURRENT_TIMEOUT,
		test_root(async |outside| {
			stint::start_task(outside, &rig.store, task, "acme", stint_id).await
		}),
	)
	.await
	.expect("Stint starts without waiting for a snapshot")
	.unwrap();

	assert!(
		control.calls().is_empty(),
		"stint::start_task must not call the Runner under the Space lock: {:?}",
		control.calls()
	);
	assert!(
		notices.iter().any(|n| n
			.notice()
			.render()
			.contains("pinned to its previous Space Base")),
		"expected pin notice when Space Base moved, got {notices:?}"
	);
	let after = rig.rows(layer).await.layer;
	assert_eq!(
		after.base_version_id, before.base_version_id,
		"Stint must start pinned to the previous Space Base"
	);
	assert_eq!(after.space_ancestor_id, before.space_ancestor_id);

	assert_eq!(after.last_stint_id, Some(stint_id));
	let commands = rig.commands(layer).await;
	// Under ADR 0278, Stint rebase queues IdleStop first; once quiesce_layer
	// freezes the live Pod, Event::Wait schedules the Final snapshot before
	// StopPod and DeleteVolume.
	let idle = json!({"IdleStop": {"pod_generation": placed.fence.pod_generation}});
	assert!(
		commands
			.iter()
			.any(|cmd| serde_json::to_value(cmd).unwrap() == idle),
		"{commands:?}"
	);
}

async fn pending_snapshots(rig: &Rig, count: usize, claim: &str) -> Uuid {
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(layer, observed(&placed, started(claim), now), now)
		.await;
	// Remove the obsolete Ensure before measuring snapshot attempts.
	test_root(async |outside| outbox::run_layer_now(outside, &rig.store, layer).await)
		.await
		.unwrap();
	assert!(rig.commands(layer).await.is_empty());
	for _ in 0..count {
		let stint_id = rig.stint(task).await;
		rig.step(
			layer,
			Event::StintEnded { stint_id },
			lifecycle::clock(Utc::now()),
		)
		.await;
	}
	layer
}

async fn due(rig: &Rig, layer: Uuid) -> Vec<TaskLayerCommand> {
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let rows = TaskLayerCommand::objects()
		.filter(TaskLayerCommand::field_layer_id().eq(Some(layer)))
		.order_by(&["created_at", "id"])
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	rows
}

#[rstest::rstest]
#[tokio::test]
async fn sweep_checkpoint_never_overtakes_a_locked_head_on_the_same_layer(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (rig, control, _server) = barrier_runner(&db, tar(&[]), false).await;
	let first = pending_snapshots(&rig, 2, "claim-a").await;
	let second = pending_snapshots(&rig, 1, "claim-b").await;
	let commands = due(&rig, first).await;
	assert_eq!(commands.len(), 2);
	let pending = rig.rows(first).await.checkpoints;
	let mut holder = rig
		.store
		.control_pool
		.begin_elsewhere(&rig.scope)
		.await
		.unwrap();
	assert_eq!(
		crate::database::lock_order::queries::query_all_models::<TaskLayerCommand>(
			&mut *holder,
			crate::database::lock_order::LockResource::ExecutionTaskLayerCommands,
			vec![crate::database::lock_order::LockKey::Uuid(commands[0].id)],
			crate::database::lock_order::LockMode::Update,
			None,
			reinhardt::query::Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(reinhardt::query::Alias::new(TaskLayerCommand::table_name()))
				.and_where(reinhardt::query::Expr::col("id").eq(Expr::value(commands[0].id)))
				.order_by("id", reinhardt::query::Order::Asc)
				.to_owned(),
			Some("id"),
		)
		.await
		.unwrap()
		.len(),
		1
	);
	timeout(
		CONCURRENT_TIMEOUT,
		test_root(async |outside| outbox::run(outside, &rig.store).await),
	)
	.await
	.unwrap()
	.unwrap();
	assert_eq!(rig.rows(second).await.checkpoints[0].state, "saved");
	assert_eq!(rig.rows(first).await.checkpoints, pending);
	let refusal = timeout(
		CONCURRENT_TIMEOUT,
		test_root(async |outside| outbox::run_layer_now(outside, &rig.store, first).await),
	)
	.await
	.unwrap()
	.unwrap_err();
	assert!(sweep::busy(&refusal));
	assert_eq!(due(&rig, first).await, commands);
	assert_eq!(control.calls().len(), 1);
	holder.rollback().await.unwrap();
	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
	let after = rig.rows(first).await.checkpoints;
	assert_eq!(after[0].state, "saved");
	assert_eq!(after[1], pending[1]);
	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
	assert!(
		rig.rows(first)
			.await
			.checkpoints
			.iter()
			.all(|c| c.state == "saved")
	);
	assert_eq!(control.calls().len(), 3);
	assert!(due(&rig, first).await.is_empty());
}

#[rstest::rstest]
#[tokio::test]
async fn sweep_busy_snapshot_receipt_restores_the_due_command_without_a_failure(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (rig, control, _server) = barrier_runner(&db, tar(&[]), true).await;
	let layer = pending_snapshots(&rig, 1, "claim-a").await;
	let commands = due(&rig, layer).await;
	let pending = rig.rows(layer).await.checkpoints;
	let hold = async {
		control.snapshot.entered.notified().await;
		let mut holder = rig
			.store
			.control_pool
			.begin_elsewhere(&rig.scope)
			.await
			.unwrap();
		assert_eq!(
			crate::database::lock_order::queries::query_all_models::<TaskLayer>(
				&mut *holder,
				crate::database::lock_order::LockResource::ExecutionTaskLayers,
				vec![crate::database::lock_order::LockKey::Uuid(layer)],
				crate::database::lock_order::LockMode::Update,
				None,
				reinhardt::query::Query::select()
					.column(reinhardt::query::ColumnRef::Asterisk)
					.from(reinhardt::query::Alias::new(TaskLayer::table_name()))
					.and_where(reinhardt::query::Expr::col("id").eq(Expr::value(layer)))
					.order_by("id", reinhardt::query::Order::Asc)
					.to_owned(),
				Some("id"),
			)
			.await
			.unwrap()
			.len(),
			1
		);
		control.snapshot.release.notify_one();
		holder
	};
	let outbox_task = tokio::spawn({
		let store = rig.store.clone();
		async move {
			test_root(async |outside| outbox::run_layer_now(outside, &store, layer).await).await
		}
	});
	let (holder, result) = timeout(CONCURRENT_TIMEOUT, async {
		let (holder, joined) = tokio::join!(hold, outbox_task);
		(holder, joined.unwrap())
	})
	.await
	.unwrap();
	assert!(sweep::busy(&result.unwrap_err()));
	holder.rollback().await.unwrap();
	assert_eq!(rig.rows(layer).await.checkpoints, pending);
	assert_eq!(
		due(&rig, layer).await,
		commands,
		"busy acknowledgement must not cost an hour or a retry"
	);
	control.snapshot.release.notify_one();
	timeout(
		CONCURRENT_TIMEOUT,
		test_root(async |outside| outbox::run_layer_now(outside, &rig.store, layer).await),
	)
	.await
	.unwrap()
	.unwrap();
	assert_eq!(rig.rows(layer).await.checkpoints[0].state, "saved");
	assert_eq!(control.calls().len(), 2);
	assert!(due(&rig, layer).await.is_empty());
}

#[rstest::rstest]
#[tokio::test]
async fn sweep_late_snapshot_cannot_acknowledge_a_new_delivery_lease(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (rig, control, _server) = barrier_runner(&db, tar(&[]), true).await;
	let layer = pending_snapshots(&rig, 1, "claim-a").await;
	let pending = rig.rows(layer).await.checkpoints;
	let handover = async {
		control.snapshot.entered.notified().await;
		// Move directly to the persisted state after the lease expired
		// and a second worker claimed the same command.
		let mut replacement = due(&rig, layer).await.pop().unwrap();
		assert_eq!(replacement.attempts, 1);
		replacement.attempts += 1;
		replacement.next_attempt_at += chrono::Duration::hours(1);
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		TaskLayerCommand::objects()
			.save_with_executor(&mut *tx, &replacement)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		control.snapshot.release.notify_one();
		replacement
	};
	let outbox_task = tokio::spawn({
		let store = rig.store.clone();
		async move {
			test_root(async |outside| outbox::run_layer_now(outside, &store, layer).await).await
		}
	});
	let (replacement, delivery) = timeout(CONCURRENT_TIMEOUT, async {
		let (replacement, joined) = tokio::join!(handover, outbox_task);
		(replacement, joined.unwrap())
	})
	.await
	.unwrap();
	delivery.unwrap();
	assert_eq!(due(&rig, layer).await, vec![replacement]);
	assert_eq!(rig.rows(layer).await.checkpoints, pending);
}

#[rstest::rstest]
#[tokio::test]
async fn sweep_stale_stint_request_does_not_delay_the_current_final_snapshot(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (rig, control, _server) = barrier_runner(&db, tar(&[]), false).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(layer, observed(&placed, started("closing"), now), now)
		.await;
	let stint_id = rig.stint(task).await;
	rig.step(layer, Event::StintEnded { stint_id }, now).await;
	rig.end_task(task).await;
	rig.step(layer, Event::TaskEnded { stop_at: now }, now)
		.await;
	let pending = rig.slot(layer).await;
	assert_eq!(pending.checkpoints.len(), 2);
	assert!(pending.checkpoints.iter().all(|c| c.requested));
	timeout(
		CONCURRENT_TIMEOUT,
		test_root(async |outside| outbox::run_layer_now(outside, &rig.store, layer).await),
	)
	.await
	.unwrap()
	.unwrap();
	let saved = rig.slot(layer).await;
	assert_eq!(saved.layer.state, LayerState::Releasing);
	assert_eq!(
		saved.newest_saved().unwrap().key,
		aidash_domain::scratch::lifecycle::CheckpointKey::Final(saved.layer.task_generation)
	);
	assert_eq!(control.calls().len(), 1);
	assert!(
		rig.commands(layer)
			.await
			.iter()
			.any(|c| matches!(c, Command::StopPod { .. }))
	);
}

/// A successor can take the Space while a snapshot streams. A late receipt
/// may settle the old command, but must never install its bytes on that Task.
#[rstest::rstest]
#[case::stream(false)]
#[case::missing_claim(true)]
#[tokio::test]
async fn delayed_checkpoint_cannot_acknowledge_a_retired_generation(
	#[case] missing: bool,
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (rig, control, _server) =
		barrier_runner(&db, tar(&[("work/shared/old", b"previous owner")]), true).await;
	control
		.missing
		.store(missing, std::sync::atomic::Ordering::Release);
	let layer = pending_snapshots(&rig, 1, "old").await;
	let before = rig.rows(layer).await;
	let next = rig.task().await;
	let restart = async {
		control.snapshot.entered.notified().await;
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		assert!(
			hand_over(&mut tx, before.layer.task_id, next)
				.await
				.unwrap()
		);
		tx.commit().await.unwrap();
		let committed = rig.rows(layer).await;
		control.snapshot.release.notify_one();
		committed
	};
	let outbox_task = tokio::spawn({
		let store = rig.store.clone();
		async move {
			test_root(async |outside| outbox::run_layer_now(outside, &store, layer).await).await
		}
	});
	let (committed, delivery) = timeout(CONCURRENT_TIMEOUT, async {
		let (committed, joined) = tokio::join!(restart, outbox_task);
		(committed, joined.unwrap())
	})
	.await
	.unwrap();
	delivery.unwrap();
	let after = rig.rows(layer).await;
	assert_eq!(after.layer.task_id, next);
	assert!(after.layer.task_generation > before.layer.task_generation);
	assert_eq!(after.layer.base_version_id, before.layer.base_version_id);
	assert_eq!(after.layer.state, LayerState::Stowed.as_str());
	assert!(!after.layer.has_volume);
	assert_eq!(after.pod.as_ref().unwrap().task_id, Some(next));
	assert!(after.layer.claim_uid.is_none());
	assert_eq!(
		after.pod.as_ref().unwrap().storage_bytes,
		committed.pod.as_ref().unwrap().storage_bytes
	);
	assert_eq!(control.calls().len(), 1);
	// With a retained volume, HandedOver immediately reissues the
	// pending Stint snapshot. Only the successor command may survive.
	let previous = lifecycle::slot_of(&before).unwrap();
	let successor = lifecycle::slot_of(&committed).unwrap();
	assert_eq!(previous.checkpoints.len(), 1);
	assert_eq!(successor.checkpoints.len(), 1);
	let checkpoint = previous.checkpoints[0].key;
	assert_eq!(successor.checkpoints[0].key, checkpoint);
	assert_eq!(
		committed.checkpoints[0].task_generation,
		committed.layer.task_generation
	);
	assert_eq!(
		committed.checkpoints[0].pod_generation,
		committed.pod.as_ref().map(|p| p.generation)
	);
	let snapshots: Vec<_> = rig
		.commands(layer)
		.await
		.into_iter()
		.filter(|command| matches!(command, Command::TakeSnapshot { .. }))
		.collect();
	assert_eq!(
		snapshots,
		[Command::TakeSnapshot {
			checkpoint,
			task_generation: successor.layer.task_generation,
		}]
	);
	assert_eq!(after.checkpoints, committed.checkpoints);
	assert!(after.checkpoints.iter().all(|c| c.digest.is_none()));
	assert_eq!(after.layer.stint_delta, None);
	assert!(
		control
			.calls()
			.iter()
			.all(|p| p.ends_with("/layer/checkpoint"))
	);
	// Under ADR 0278, handover ends the predecessor Pod and its ephemeral
	// volume (state = Stowed, has_volume = false). When the abandoned Stint
	// checkpoint's retry timer expires, Tick settles it to Missing instead of
	// requesting another snapshot from a gone volume.
	let deadline = after.checkpoints[0].retry_at.unwrap();
	let retake = rig.step(layer, Event::Tick, deadline).await;
	assert!(
		!retake
			.step
			.commands
			.iter()
			.any(|command| matches!(command, Command::TakeSnapshot { .. })),
		"no snapshot can be retaken once handover retired the ephemeral volume: {:?}",
		retake.step.commands
	);
	let retaken = rig.rows(layer).await;
	assert_eq!(retaken.checkpoints[0].state, "missing");
}

/// The commands of `layer` are due now, whatever they wait for.
async fn make_due(rig: &Rig, layer: Uuid) {
	sqlx::query(
		&Query::update()
			.table("execution_task_layer_commands")
			.value("next_attempt_at", Utc::now())
			.and_where(Expr::col("layer_id").eq(Expr::value(layer)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(rig.store.pool.fixture_driver())
	.await
	.unwrap();
}

/// A Pod that gets ready while its volume is read has installed the patch, and
/// a command may have written over it. A copy recorded as one from before that
/// would have the patch laid over those writes, so it is taken again. While the
/// Pod still starts no command runs, and the copy counts as one without it.
#[rstest::rstest]
#[case::it_still_starts(false)]
#[case::it_gets_ready(true)]
#[tokio::test]
async fn a_copy_is_taken_again_when_its_pod_gets_ready_meanwhile(
	#[case] gets_ready: bool,
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let archive = tar(&[("work/patched.txt", b"written by a command")]);
	let (rig, control, _server) = barrier_runner(&db, archive, true).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let report = async |ready| {
		let now = lifecycle::clock(Utc::now());
		rig.step(layer, observed(&placed, super::started(ready), now), now)
			.await;
	};
	let patch =
		json!({"id": Uuid::new_v4(), "digest": "", "manifest_bytes": 0, "restore_bytes": 0});
	sqlx::query("UPDATE execution_task_layers SET boot_patch = $1 WHERE id = $2")
		.bind(patch)
		.bind(layer)
		.execute(rig.store.pool.fixture_driver())
		.await
		.unwrap();
	report(false).await;
	// The Runner has made the Pod, so only the snapshot is left to ask for.
	sqlx::query("DELETE FROM execution_task_layer_commands WHERE layer_id = $1")
		.bind(layer)
		.execute(rig.store.pool.fixture_driver())
		.await
		.unwrap();
	let stint_id = rig.stint(task).await;
	rig.step(
		layer,
		Event::StintEnded { stint_id },
		lifecycle::clock(Utc::now()),
	)
	.await;

	let outbox_task = tokio::spawn({
		let store = rig.store.clone();
		async move {
			test_root(async |outside| outbox::run_layer_now(outside, &store, layer).await).await
		}
	});
	timeout(CONCURRENT_TIMEOUT, async {
		control.snapshot.entered.notified().await;
		if gets_ready {
			report(true).await;
		}
		control.snapshot.release.notify_one();
		outbox_task.await.unwrap().unwrap();
	})
	.await
	.unwrap();

	if gets_ready {
		let waiting = rig.rows(layer).await.checkpoints.remove(0);
		assert_eq!(waiting.state, "pending");
		assert_eq!(waiting.digest, None);
		assert_eq!(live_snapshot_reservations(&rig, layer).await, 0);
		rig.step(layer, Event::Tick, waiting.retry_at.unwrap())
			.await;
		make_due(&rig, layer).await;
		control.snapshot.release.notify_one();
		test_root(async |outside| outbox::run_layer_now(outside, &rig.store, layer).await)
			.await
			.unwrap();
	}
	let rows = rig.rows(layer).await;
	let copy = &rows.checkpoints[0];
	assert_eq!(copy.state, "saved");
	let captured = boot_patch::BootPatch::captured(copy).unwrap();
	let lacks = boot_patch::lacking(&rows.layer, copy.id, captured.as_ref()).unwrap();
	assert_eq!(
		lacks.is_some(),
		!gets_ready,
		"the patch goes over the copy only while no command wrote"
	);
}

/// Files left under the Rig's object store root `dir`.
fn files_under(dir: &std::path::Path) -> usize {
	let Ok(entries) = std::fs::read_dir(dir) else {
		return 0;
	};
	entries
		.map(|entry| entry.unwrap().path())
		.map(|path| if path.is_dir() { files_under(&path) } else { 1 })
		.sum()
}

/// The storage generation the Tenant's catalogue holds `digest` at.
/// The Rig's own setup already catalogues other blobs.
async fn catalogued(rig: &Rig, digest: &str) -> Option<i64> {
	crate::database::native::query_as::<(String, i64)>(
		&Query::select()
			.columns(["digest", "storage_generation"])
			.from("core_blobs")
			.and_where(Expr::col("tenant").eq("acme"))
			.and_where(Expr::col("digest").eq(digest))
			.to_string(PostgresQueryBuilder),
	)
	.columns(&["digest", "storage_generation"])
	.fetch_optional(rig.store.pool.in_scope(&rig.scope))
	.await
	.unwrap()
	.map(|(_, generation)| generation)
}

async fn used_bytes(rig: &Rig) -> i64 {
	crate::database::native::query_scalar::<i64>(
		&Query::select()
			.column("used_bytes")
			.from("core_quotas")
			.and_where(Expr::col("tenant").eq("acme"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_optional(rig.store.pool.in_scope(&rig.scope))
	.await
	.unwrap()
	.unwrap_or(0)
}

/// Whether any generation of `digest` is stored.
async fn stored(rig: &Rig, digest: &str) -> bool {
	rig.store
		.capabilities
		.blob_store()
		.await
		.unwrap()
		.exists("acme", digest.parse().unwrap())
		.await
		.unwrap()
}

async fn snapshot_reservations(rig: &Rig) -> Vec<Uuid> {
	crate::database::native::query_scalar(
		&Query::select()
			.column("id")
			.from("core_blob_uploads")
			.and_where(Expr::col("tenant").eq("acme"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(rig.store.pool.in_scope(&rig.scope))
	.await
	.unwrap()
}

#[rstest::rstest]
#[tokio::test]
async fn sweep_snapshot_publishes_its_stream_through_a_promoted_reservation(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let payload = tar(&[("notes.txt", b"two-phase snapshot")]);
	let digest = crate::apps::execution::repositories::capability_objects::digest(&payload);
	let (rig, control, _server) = barrier_runner(&db, payload.clone(), false).await;
	let layer = pending_snapshots(&rig, 1, "claim-a").await;
	let before = used_bytes(&rig).await;

	test_root(async |outside| outbox::run_layer_now(outside, &rig.store, layer).await)
		.await
		.unwrap();

	let saved = &rig.rows(layer).await.checkpoints[0];
	assert_eq!(saved.state, "saved");
	assert_eq!(saved.digest.as_deref(), Some(digest.as_str()));
	let row = catalogued(&rig, &digest).await;
	assert!(
		row.is_some_and(|generation| generation > 0),
		"a snapshot is catalogued at its storage generation: {row:?}"
	);
	assert!(snapshot_reservations(&rig).await.is_empty());
	assert_eq!(files_under(&rig.blob_root().join("temporary")), 0);
	let mut stored = Vec::new();
	tokio::io::AsyncReadExt::read_to_end(
		&mut rig
			.store
			.capabilities
			.blob_store()
			.await
			.unwrap()
			.get("acme", digest.parse().unwrap(), None)
			.await
			.unwrap()
			.expect("the published generation is readable"),
		&mut stored,
	)
	.await
	.unwrap();
	assert_eq!(stored, payload);
	assert_eq!(used_bytes(&rig).await - before, payload.len() as i64);
	assert_eq!(control.calls().len(), 1);
	assert!(due(&rig, layer).await.is_empty());
}

#[rstest::rstest]
#[tokio::test]
async fn sweep_snapshot_of_a_collected_digest_defers_without_leaving_bytes(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let payload = tar(&[("notes.txt", b"collected while snapshotting")]);
	let digest = crate::apps::execution::repositories::capability_objects::digest(&payload);
	let (rig, control, _server) = barrier_runner(&db, payload.clone(), false).await;
	let layer = pending_snapshots(&rig, 1, "claim-a").await;
	let pending = rig.rows(layer).await.checkpoints;
	// A collector holds a deleting marker for the very digest.
	let marker = |insert: bool| {
		if insert {
			Query::insert()
				.into_table("core_blob_deletions")
				.columns([
					"tenant",
					"digest",
					"deletion_generation",
					"storage_generation",
					"size",
					"catalogued",
				])
				.values_expr(vec![
					Expr::value("acme").into(),
					Expr::value(digest.clone()).into(),
					Expr::value(1_i64).into(),
					Expr::value(1_i64).into(),
					Expr::value(payload.len() as i64).into(),
					Expr::value(false).into(),
				])
				.unwrap()
				.to_string(PostgresQueryBuilder)
		} else {
			Query::delete()
				.from_table("core_blob_deletions")
				.and_where(Expr::col("tenant").eq("acme"))
				.to_string(PostgresQueryBuilder)
		}
	};
	sqlx::query(&marker(true))
		.execute(rig.store.pool.fixture_driver())
		.await
		.unwrap();

	test_root(async |outside| outbox::run_layer_now(outside, &rig.store, layer).await)
		.await
		.unwrap();

	// The reservation was refused as retryable: nothing was catalogued or
	// reserved, the staged stream was discarded, and the command waits.
	assert_eq!(rig.rows(layer).await.checkpoints, pending);
	assert_eq!(catalogued(&rig, &digest).await, None);
	assert!(snapshot_reservations(&rig).await.is_empty());
	assert!(!stored(&rig, &digest).await);
	assert_eq!(files_under(&rig.blob_root().join("temporary")), 0);
	let deferred = due(&rig, layer).await;
	assert_eq!(deferred.len(), 1);
	assert!(deferred[0].next_attempt_at > Utc::now());

	// Once the marker clears, the same command publishes.
	sqlx::query(&marker(false))
		.execute(rig.store.pool.fixture_driver())
		.await
		.unwrap();
	make_due(&rig, layer).await;
	test_root(async |outside| outbox::run_layer_now(outside, &rig.store, layer).await)
		.await
		.unwrap();
	assert_eq!(rig.rows(layer).await.checkpoints[0].state, "saved");
	assert!(catalogued(&rig, &digest).await.is_some());
	assert!(snapshot_reservations(&rig).await.is_empty());
	assert_eq!(files_under(&rig.blob_root().join("temporary")), 0);
	assert_eq!(control.calls().len(), 2);
	assert!(due(&rig, layer).await.is_empty());
}

/// Another writer's live staging reservation of `payload`'s digest, so the
/// snapshot converges on its generation; with `upload`, its bytes are stored.
async fn rival_reservation(
	rig: &Rig,
	payload: &[u8],
	upload: bool,
) -> crate::apps::execution::repositories::blob_fencing::staging::Reservations {
	use crate::apps::execution::repositories::blob_fencing::staging;
	use aidash_application::ports::blob_store::{BlobReader, BlobSource};

	struct Payload(Vec<u8>);
	#[async_trait::async_trait]
	impl BlobSource for Payload {
		async fn open(
			&self,
			_digest: Digest,
			_size: u64,
		) -> aidash_application::Result<BlobReader> {
			Ok(Box::pin(std::io::Cursor::new(self.0.clone())))
		}
	}

	let runtime = rig.store.capabilities.clone();
	let pool = rig.store.control_pool.clone();
	let blobs = rig.store.capabilities.blob_store().await.unwrap();
	let digest: Digest = crate::apps::execution::repositories::capability_objects::digest(payload)
		.parse()
		.unwrap();
	let payload = payload.to_vec();
	crate::database::provider_io::blob_io(move |outside| {
		Box::pin(async move {
			let mut reservations = staging::reserve(
				&runtime,
				&pool,
				outside,
				"acme",
				staging::Purpose::Fold,
				Uuid::new_v4(),
				&[staging::Planned {
					digest,
					size: payload.len() as u64,
				}],
				&Default::default(),
			)
			.await
			.unwrap();
			if upload {
				staging::upload(
					&pool,
					blobs,
					outside,
					&mut reservations,
					Arc::new(Payload(payload)),
					std::num::NonZeroUsize::new(1).unwrap(),
				)
				.await
				.unwrap();
			}
			reservations
		})
	})
	.await
}

/// Live reservations the Layer's snapshot still holds.
async fn live_snapshot_reservations(rig: &Rig, layer: Uuid) -> usize {
	crate::database::native::query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("core_blob_uploads")
			.and_where(Expr::col("tenant").eq("acme"))
			.and_where(Expr::col("owner_id").eq(Expr::value(layer)))
			.and_where(Expr::cust("lease_until > clock_timestamp()"))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_all(rig.store.pool.in_scope(&rig.scope))
	.await
	.unwrap()
	.len()
}

#[rstest::rstest]
#[tokio::test]
async fn sweep_snapshot_verifies_an_already_present_generation_before_promoting(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let payload = tar(&[("notes.txt", b"published by another writer first")]);
	let digest = crate::apps::execution::repositories::capability_objects::digest(&payload);
	let (rig, _control, _server) = barrier_runner(&db, payload.clone(), false).await;
	let layer = pending_snapshots(&rig, 1, "claim-a").await;
	let rival = rival_reservation(&rig, &payload, true).await;
	let generation = rival.items()[0].generation;

	test_root(async |outside| outbox::run_layer_now(outside, &rig.store, layer).await)
		.await
		.unwrap();

	// The snapshot shared the rival's generation, found its object already
	// present, read it back and promoted it.
	assert_eq!(rig.rows(layer).await.checkpoints[0].state, "saved");
	assert_eq!(catalogued(&rig, &digest).await, Some(generation.get()));
	assert_eq!(live_snapshot_reservations(&rig, layer).await, 0);
	assert_eq!(files_under(&rig.blob_root().join("temporary")), 0);
}

/// A catalogue row whose object was lost does not prove a saved copy: the
/// snapshot stores its bytes again before the last volume may go (ADR 0180),
/// at a new generation, because a delete of the lost one may be under way.
#[rstest::rstest]
#[tokio::test]
async fn sweep_snapshot_stores_a_catalogued_digest_again_when_its_object_is_lost(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let payload = tar(&[("notes.txt", b"catalogued, then lost")]);
	let digest = crate::apps::execution::repositories::capability_objects::digest(&payload);
	let (rig, _control, _server) = barrier_runner(&db, payload.clone(), false).await;
	let layer = pending_snapshots(&rig, 1, "claim-a").await;
	let lost = 41_i64;
	sqlx::query(
		"INSERT INTO core_blobs (tenant, digest, size, storage_generation) \
		 VALUES ('acme', $1, $2, $3)",
	)
	.bind(&digest)
	.bind(payload.len() as i64)
	.bind(lost)
	.execute(rig.store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(!stored(&rig, &digest).await);
	let before = used_bytes(&rig).await;

	test_root(async |outside| outbox::run_layer_now(outside, &rig.store, layer).await)
		.await
		.unwrap();

	assert_eq!(rig.rows(layer).await.checkpoints[0].state, "saved");
	assert!(stored(&rig, &digest).await);
	// The row names the key that holds the bytes, and nothing is charged twice.
	let named = catalogued(&rig, &digest).await;
	assert!(
		named.is_some_and(|generation| generation != lost),
		"{named:?}"
	);
	assert_eq!(used_bytes(&rig).await, before);
	assert!(snapshot_reservations(&rig).await.is_empty());
	assert_eq!(files_under(&rig.blob_root().join("temporary")), 0);
}

#[rstest::rstest]
#[tokio::test]
async fn sweep_snapshot_refuses_a_corrupt_already_present_generation(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let payload = tar(&[("notes.txt", b"tampered before promotion")]);
	let (mut rig, _control, _server) = barrier_runner(&db, payload.clone(), false).await;
	let blobs = Arc::new(aidash_application::ports::blob_store::memory::MemoryBlobStore::default());
	rig.store.capabilities = rig
		.store
		.capabilities
		.clone()
		.with_blob_store(blobs.clone());
	let layer = pending_snapshots(&rig, 1, "claim-a").await;
	// A rival reserved the digest but its generation's object holds other
	// bytes: an unverified AlreadyPresent would catalogue them.
	let rival = rival_reservation(&rig, &payload, false).await;
	let generation = rival.items()[0].generation;
	let digest: Digest = crate::apps::execution::repositories::capability_objects::digest(&payload)
		.parse()
		.unwrap();
	blobs.corrupt_for_test("acme", digest, generation, b"tampered".to_vec());

	test_root(async |outside| outbox::run_layer_now(outside, &rig.store, layer).await)
		.await
		.unwrap();

	assert_ne!(rig.rows(layer).await.checkpoints[0].state, "saved");
	assert_eq!(catalogued(&rig, &digest.to_string()).await, None);
	assert_eq!(live_snapshot_reservations(&rig, layer).await, 0);
	assert_eq!(blobs.staged_count(), 0);
}
