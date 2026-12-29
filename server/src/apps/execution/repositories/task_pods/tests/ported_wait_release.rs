//! Wait-release regressions ported onto the Task Layer machines (#1731):
//! checkpoint waits never count as capacity pressure, asynchronous Stow retries
//! transient DeleteVolume failures before unblocking waiters and folding
//! podlessly, Stowed Layers rebase cleanly and restore on resume, and running
//! Tasks with vanished volumes recover from a verified Stint copy.
use super::machines::{Rig, observed, started as machine_started};
use super::*;
use crate::apps::execution::models::task_pods::TaskLayerCommand;
use crate::apps::execution::repositories::task_pods::publication::fixtures;
use crate::apps::execution::repositories::{
	operations::pods::capacity_wait_with_live,
	work_queue_signals::{mark_work_queue_item, queue_signals},
};
use crate::authorization::access::Access;
use crate::config::ScratchOperatorPolicy;
use crate::database::fixture::AccessFixture as _;
use crate::database::test_root;
use aidash_application::{
	capabilities::files::ScratchQuery,
	ports::capabilities::files::{Limits, ScratchSource},
};
use aidash_domain::deliverable::Completion;
use aidash_domain::scratch::lifecycle::{CheckpointKey, CheckpointState, Command};
use reinhardt::query::Alias;
use serde_json::json;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

#[derive(Clone, Copy)]
enum ReleaseBehavior {
	FailOnceThenOk,
	AlwaysOk,
}

async fn stow_runner(
	release_behavior: Arc<Mutex<ReleaseBehavior>>,
	release_calls: Arc<Mutex<u32>>,
	payload: Vec<u8>,
) -> String {
	changing_runner(
		release_behavior,
		release_calls,
		Arc::new(Mutex::new(payload)),
	)
	.await
}

/// [`stow_runner`] over a volume whose archive is `payload` at the time it is
/// asked for.
async fn changing_runner(
	release_behavior: Arc<Mutex<ReleaseBehavior>>,
	release_calls: Arc<Mutex<u32>>,
	payload: Arc<Mutex<Vec<u8>>>,
) -> String {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	tokio::spawn(async move {
		loop {
			let Ok((mut stream, _)) = listener.accept().await else {
				break;
			};
			let release_behavior = release_behavior.clone();
			let release_calls = release_calls.clone();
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
				if path.contains("/pods/stop") {
					let body = json!({"stopped": true, "gone": true}).to_string();
					let response = format!(
						"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
						body.len()
					);
					let _ = stream.write_all(response.as_bytes()).await;
				} else if path.contains("/layer/checkpoint") {
					let payload = payload.lock().unwrap().clone();
					let header = format!(
						"HTTP/1.1 200 OK\r\ncontent-type: application/octet-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
						payload.len()
					);
					let _ = stream.write_all(header.as_bytes()).await;
					let _ = stream.write_all(&payload).await;
				} else if path.contains("/layer/release") {
					let call = {
						let mut count = release_calls.lock().unwrap();
						*count += 1;
						*count
					};
					let fail = matches!(
						*release_behavior.lock().unwrap(),
						ReleaseBehavior::FailOnceThenOk
					) && call == 1;
					if fail {
						let body = json!({
							"code": "release_failed",
							"message": "temporary volume busy"
						})
						.to_string();
						let response = format!(
							"HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
							body.len()
						);
						let _ = stream.write_all(response.as_bytes()).await;
					} else {
						let body = json!({"released": true}).to_string();
						let response = format!(
							"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
							body.len()
						);
						let _ = stream.write_all(response.as_bytes()).await;
					}
				} else {
					let body = json!({"code": "not_found"}).to_string();
					let response = format!(
						"HTTP/1.1 404 Not Found\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
						body.len()
					);
					let _ = stream.write_all(response.as_bytes()).await;
				}
			});
		}
	});
	url
}

pub(super) async fn insert_waiting_run(rig: &Rig, task_id: Uuid) -> Uuid {
	use aidash_domain::run_state::{ReadyState, ResumeState, RunState, WaitingState, encode};
	let run_id = Uuid::new_v4();
	let node: String = sqlx::query_scalar("SELECT node FROM threads WHERE id = $1")
		.bind(rig.thread)
		.fetch_one(rig.store.pool.fixture_driver())
		.await
		.unwrap();
	let home_node = format!("{}/{}", rig.store.deployment, node);
	let pending = encode(
		&RunState::Waiting(Box::new(WaitingState::TaskWait {
			wake_at: Utc::now() + chrono::Duration::minutes(30),
			cursor: 0,
			resume: ResumeState::Ready(ReadyState::default()),
		})),
		&Default::default(),
	)
	.unwrap();
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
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
				])
				.values_panic([
					Expr::value(run_id),
					Expr::value("acme"),
					Expr::value(task_id),
					Expr::value(rig.thread),
					Expr::value(node),
					Expr::value(home_node),
					Expr::value("holder"),
					Expr::value("1"),
					Expr::value("WAITING"),
					Expr::value("ACTIVE"),
					Expr::value(pending),
				]);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	run_id
}

#[rstest::rstest]
#[tokio::test]
async fn pending_checkpoint_waits_without_capacity_pressure_and_resumes_once_stowed(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());

	rig.step(
		layer,
		observed(&placed, machine_started("claim-cp"), now),
		now,
	)
	.await;
	rig.step(layer, Event::Wait, now).await;
	assert_eq!(rig.slot(layer).await.layer.state, LayerState::Saving);

	// Attempting placement while Saving yields PlacementWait::Checkpoint without
	// signalling Work Queue capacity pressure.
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		mark_work_queue_item(&mut tx, "acme", task).await.unwrap();
		tx.commit().await.unwrap();
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let waited = try_place(
			&rig.store,
			&mut tx,
			"acme",
			rig.space,
			task,
			&rig.settings,
			None,
		)
		.await
		.unwrap();
		assert!(matches!(waited, Err(PlacementWait::Checkpoint(None))));

		tx.commit().await.unwrap();
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let err = capacity_wait_with_live(
			&mut tx,
			"acme",
			rig.space,
			task,
			&rig.settings,
			&ScratchOperatorPolicy::default(),
			PlacementWait::Checkpoint(None),
			&HashSet::new(),
		)
		.await
		.unwrap();
		assert!(matches!(err, Error::TaskPodCapacityPending(_)));

		let signals = queue_signals(
			&mut tx,
			"acme",
			&[task],
			Utc::now() - chrono::Duration::minutes(1),
			Utc::now(),
		)
		.await
		.unwrap();
		assert!(!signals.capacity_waiting);
		tx.commit().await.unwrap();
	}

	// wait_release::maintain skips checkpoint waits while Saving continues.
	test_root(async |outside| super::super::wait_release::maintain(outside, &rig.store).await)
		.await
		.unwrap();
	let kind: Option<String> =
		sqlx::query_scalar("SELECT kind FROM execution_task_capacity_waits WHERE task_id = $1")
			.bind(task)
			.fetch_optional(rig.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(kind.as_deref(), Some("checkpoint"));

	// Finish Stow and verify placement succeeds cleanly.
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	stow(&rig.store, &mut tx, layer, &[("work/resumed.txt", b"ok")]).await;
	tx.commit().await.unwrap();
	let resumed = resume(&rig.store, &rig.scope, rig.space, task, &rig.settings).await;
	assert!(resumed.fence.pod_generation > placed.fence.pod_generation);
	assert_eq!(
		patched(&rig.store, &resumed).await,
		BTreeMap::from([("resumed.txt".to_owned(), Some(b"ok".to_vec()))])
	);
}

#[rstest::rstest]
#[tokio::test]
async fn asynchronous_stow_retries_volume_delete_before_waiter_places_and_folds_podlessly(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let release_behavior = Arc::new(Mutex::new(ReleaseBehavior::FailOnceThenOk));
	let release_calls = Arc::new(Mutex::new(0_u32));
	let payload = tar(&[
		("work/shared/saved.txt", b"holder upper"),
		("tmp/tool.cache", b"scratch cache must not fold"),
	]);
	let endpoint = stow_runner(release_behavior, release_calls.clone(), payload).await;
	let mut rig = Rig::new(&db, Some(&endpoint)).await;
	// Fits exactly 1 default 20 GiB volume so storage remains full until DeleteVolume succeeds.
	rig.settings.capacity_bytes = 20 << 30;

	let holder = rig.task().await;
	let waiter = rig.task().await;
	insert_waiting_run(&rig, holder).await;
	let (holder_layer, holder_placed) = rig.place(holder).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(
		holder_layer,
		observed(&holder_placed, machine_started("claim-stow"), now),
		now,
	)
	.await;

	// Waiter cannot fit while holder occupies the 20 GiB budget.
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let blocked = try_place(
			&rig.store,
			&mut tx,
			"acme",
			rig.space,
			waiter,
			&rig.settings,
			None,
		)
		.await
		.unwrap();
		assert!(matches!(blocked, Err(PlacementWait::Budget)));
		tx.commit().await.unwrap();
	}

	let outcome = test_root(async |outside| {
		super::super::wait_release::release_for_capacity(
			outside,
			&rig.store,
			"acme",
			rig.space,
			waiter,
			false,
			Some(&rig.settings),
		)
		.await
	})
	.await
	.unwrap();
	assert!(outcome.released_any);
	assert_eq!(rig.slot(holder_layer).await.layer.state, LayerState::Saving);
	assert_eq!(
		rig.slot(holder_layer).await.pod.unwrap().state,
		PodState::Draining
	);

	// Outbox pass 1: TakeSnapshot streams tar from live Draining Pod -> Releasing + StopPod.
	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
	assert_eq!(
		rig.slot(holder_layer).await.layer.state,
		LayerState::Releasing
	);
	assert!(
		rig.commands(holder_layer)
			.await
			.iter()
			.any(|c| matches!(c, Command::StopPod { .. }))
	);
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let still_blocked = try_place(
			&rig.store,
			&mut tx,
			"acme",
			rig.space,
			waiter,
			&rig.settings,
			None,
		)
		.await
		.unwrap();
		assert!(matches!(still_blocked, Err(PlacementWait::Budget)));
		tx.commit().await.unwrap();
	}

	// Outbox pass 2: StopPod -> PodGone(Stopped) -> DeleteVolume queued.
	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
	assert_eq!(
		rig.slot(holder_layer).await.layer.state,
		LayerState::Releasing
	);
	assert_eq!(
		rig.slot(holder_layer).await.pod.unwrap().state,
		PodState::Stopped
	);
	assert!(
		rig.commands(holder_layer)
			.await
			.iter()
			.any(|c| matches!(c, Command::DeleteVolume { .. }))
	);

	// Outbox pass 3: first DeleteVolume returns 500 -> command retries with backoff,
	// layer stays Releasing with its volume, and waiter still cannot place.
	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
	assert_eq!(*release_calls.lock().unwrap(), 1);
	assert_eq!(
		rig.slot(holder_layer).await.layer.state,
		LayerState::Releasing
	);
	assert!(rig.slot(holder_layer).await.layer.has_volume);
	{
		let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
		let still_blocked = try_place(
			&rig.store,
			&mut tx,
			"acme",
			rig.space,
			waiter,
			&rig.settings,
			None,
		)
		.await
		.unwrap();
		assert!(matches!(still_blocked, Err(PlacementWait::Budget)));
		tx.commit().await.unwrap();
	}

	// Backdate outbox retry timer; second DeleteVolume succeeds -> Stowed, reservation freed.
	sqlx::query(
		"UPDATE execution_task_layer_commands SET next_attempt_at = $1 WHERE layer_id = $2",
	)
	.bind(Utc::now() - chrono::Duration::seconds(5))
	.bind(holder_layer)
	.execute(rig.store.pool.fixture_driver())
	.await
	.unwrap();
	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
	assert_eq!(*release_calls.lock().unwrap(), 2);
	let stowed = rig.slot(holder_layer).await;
	assert_eq!(stowed.layer.state, LayerState::Stowed);
	assert!(!stowed.layer.has_volume);
	assert!(stowed.layer.restore.is_some());
	assert!(rig.commands(holder_layer).await.is_empty());

	// Waiter places once holder's volume is gone.
	let (_, waiter_placed) = rig.place(waiter).await;
	assert_eq!(waiter_placed.fence.task_id, waiter);

	// Holder completes while Stowed without a Pod: work/ folds into Space Base,
	// while tmp/tool.cache does not.
	let key = format!("complete-{holder}");
	rig.store
		.complete_from_run(
			&rig.scope,
			holder,
			"alice",
			&key,
			&Completion::new(holder, &key, "done".into(), None),
			Default::default(),
			None,
			&[],
		)
		.await
		.unwrap();
	settle_trees(&rig.store).await;
	let base_row =
		test_root(async |outside| bases::ensure(outside, &rig.store, "acme", rig.space).await)
			.await
			.unwrap();
	let files = fold::load_base(
		&rig.store,
		"acme",
		&base_row.digest,
		base_row.manifest_bytes as u64,
	)
	.await
	.unwrap();
	let expected = Digest::from_bytes(sha2::Sha256::digest(b"holder upper").into());
	assert_eq!(files.get("shared/saved.txt"), Some(&expected));
	assert!(!files.contains_key("tool.cache"));
	assert!(!files.contains_key("tmp/tool.cache"));
}

/// Read `task`'s system changes as the API does: plan in a transaction, then
/// read with none open.
async fn system_changes(rig: &Rig, task: Uuid) -> crate::Result<Vec<inspection::SystemChange>> {
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let plan = inspection::prepare_system_changes(&mut tx, rig.space, task).await?;
	tx.commit().await.unwrap();
	test_root(async |outside| inspection::finish_system_changes(outside, &rig.store, plan).await)
		.await
}

/// Read `layer`'s saved tree as a Tool call does: decide under the Run's
/// authority, draw with no transaction open, then answer under it again.
async fn read_saved(rig: &Rig, layer: &TaskLayer, path: &str) -> crate::Result<serde_json::Value> {
	let limits = Limits {
		read_bytes: 1024,
		search_bytes: 1024,
		search_seconds: 5,
	};
	let query = ScratchQuery::of("file_read", &json!({"path": path}), limits).unwrap();
	let mut drawn = None;
	loop {
		let mut access = Access::begin_subject(&rig.store, "acme", "alice", false)
			.await
			.unwrap();
		let asked = view::Asked {
			query: &query,
			wipe_generation: 0,
			drawn: drawn.as_ref(),
		};
		let result = view::saved_layer(&mut access, layer, asked)
			.await
			.map_err(crate::Error::from);
		match access.finish(result).await {
			Err(crate::Error::OutsideTransaction(work)) if drawn.is_none() => {
				let work = work.into_work();
				drawn = Some(
					crate::database::run_owner(crate::database::run_root(async |outside| {
						work.run(outside, &rig.store).await
					}))
					.await?,
				);
			}
			answered => {
				return answered.map(|source| match source {
					ScratchSource::Elsewhere { value, .. } => value,
					ScratchSource::Own => panic!("a Stowed Layer is read elsewhere"),
				});
			}
		}
	}
}

#[rstest::rstest]
#[tokio::test]
async fn stowed_layer_with_saved_copy_rebases_cleanly_and_restores_on_resume(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let release_behavior = Arc::new(Mutex::new(ReleaseBehavior::AlwaysOk));
	let release_calls = Arc::new(Mutex::new(0));
	let payload = tar(&[("work/holder.txt", b"holder data")]);
	let endpoint = stow_runner(release_behavior, release_calls, payload).await;
	let rig = Rig::new(&db, Some(&endpoint)).await;

	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(
		layer,
		observed(&placed, machine_started("claim-r1"), now),
		now,
	)
	.await;
	rig.step(layer, Event::Wait, now).await;
	// Drive TakeSnapshot -> StopPod -> DeleteVolume via outbox into Stowed.
	for _ in 0..3 {
		test_root(async |outside| outbox::run(outside, &rig.store).await)
			.await
			.unwrap();
	}
	let stowed = rig.slot(layer).await;
	assert_eq!(stowed.layer.state, LayerState::Stowed);
	let saved_digest = stowed.layer.restore.clone().expect("stow saved a copy");
	let before_rows = rig.rows(layer).await.layer;

	// Reading the Stowed Task before resume must include the archive's upper.
	// The first read asks for the saved copy's Checkpoint Tree and is retried.
	match read_saved(&rig, &before_rows, "holder.txt").await {
		Err(crate::Error::TaskPodCapacityPending(pending)) => {
			assert!(
				pending.reason.contains("CHECKPOINT_TREE_PENDING"),
				"{}",
				pending.reason
			);
		}
		Err(other) => panic!("expected a pending read, got {other:?}"),
		Ok(_) => panic!("expected a pending read, got an answer"),
	}
	settle_trees(&rig.store).await;
	let held = read_saved(&rig, &before_rows, "holder.txt")
		.await
		.expect("the saved file is readable before resume");
	assert_eq!(held["content"], "holder data");

	// Another Task advances the Space Base on a non-conflicting path.
	let other_digest =
		fixtures::store_blobs(&rig.store, "acme", [b"other change".to_vec()]).await[0];
	let next_base =
		SpaceBaseManifest::new([("other/file.txt".to_string(), other_digest)].into()).unwrap();
	test_root(async |outside| {
		rig.store
			.publish(
				outside,
				"acme",
				rig.space,
				Some(placed.base_manifest.parse().unwrap()),
				&next_base,
			)
			.await
	})
	.await
	.unwrap();

	// Clean rebase updates base_version_id and space_ancestor_id without conflict notices.
	let notices = test_root(async |outside| {
		stint::start_task(outside, &rig.store, task, "acme", Uuid::new_v4()).await
	})
	.await
	.unwrap();
	assert!(notices.is_empty(), "{notices:?}");
	let rebased = rig.rows(layer).await.layer;
	assert_ne!(rebased.base_version_id, before_rows.base_version_id);
	assert_ne!(rebased.space_ancestor_id, before_rows.space_ancestor_id);
	assert_eq!(rebased.state, LayerState::Stowed.as_str());
	assert_eq!(rebased.restore.as_deref(), Some(saved_digest.as_str()));

	// Before it resumes, the Layer reads as its next mount shows it: its own
	// saved upper over the base the Rebase gave it.
	for (path, content) in [
		("holder.txt", "holder data"),
		("other/file.txt", "other change"),
	] {
		let read = read_saved(&rig, &rebased, path).await.unwrap();
		assert_eq!(read["content"], content, "{path}");
	}

	// Resuming issues EnsurePod restoring from the saved copy (not fresh).
	let (_, resumed) = rig.place(task).await;
	assert!(resumed.fence.pod_generation > placed.fence.pod_generation);
	assert_eq!(
		patched(&rig.store, &resumed).await,
		BTreeMap::from([("holder.txt".to_owned(), Some(b"holder data".to_vec()))])
	);
	let commands = rig.commands(layer).await;
	assert!(commands.iter().any(|c| matches!(
		c,
		Command::EnsurePod {
			restore: Some(digest),
			fresh: false,
			..
		} if digest == &saved_digest
	)));
}

#[rstest::rstest]
#[tokio::test]
async fn running_task_with_missing_volume_recovers_from_saved_stint_and_reads_system_changes(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let release_behavior = Arc::new(Mutex::new(ReleaseBehavior::AlwaysOk));
	let release_calls = Arc::new(Mutex::new(0));
	let payload = tar(&[
		(
			"etc/apt/sources.list",
			b"deb https://example.invalid stable main",
		),
		("work/app.txt", b"app"),
	]);
	let payload_len = payload.len() as i64;
	let endpoint = stow_runner(release_behavior, release_calls, payload).await;
	let rig = Rig::new(&db, Some(&endpoint)).await;

	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(
		layer,
		observed(&placed, machine_started("claim-sys"), now),
		now,
	)
	.await;
	let stint = rig.stint(task).await;
	let after_stint = rig
		.step(layer, Event::StintEnded { stint_id: stint }, now)
		.await;
	let gen_task = after_stint.step.slot.layer.task_generation;

	// Save the Stint copy via outbox (populates blob store + restore_bytes).
	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
	let cp = rig
		.slot(layer)
		.await
		.checkpoints
		.into_iter()
		.find(|c| c.key == CheckpointKey::Stint(stint))
		.unwrap();
	assert_eq!(cp.state, CheckpointState::Saved);
	let saved_digest = cp.digest.unwrap();

	// Running Task's volume disappears -> Recovering + VerifyCopy.
	rig.step(
		layer,
		Event::Observed(Observation {
			pod_id: None,
			task_layer_id: Some(layer),
			pod_generation: None,
			task_generation: Some(gen_task),
			observed_at: now,
			kind: ObservationKind::VolumeGone {
				claim_uid: Some("claim-sys".into()),
			},
		}),
		now,
	)
	.await;
	assert_eq!(rig.slot(layer).await.layer.state, LayerState::Recovering);

	// VerifyCopy proves the Stint copy exists -> running Task recovers to Stowed.
	// StopPod retires the Pod that lost its volume, so the Task can resume.
	rig.settle_outbox(layer).await;
	let recovered = rig.slot(layer).await;
	assert_eq!(recovered.layer.state, LayerState::Stowed);
	assert!(!recovered.layer.has_volume);
	assert!(recovered.layer.lost);
	assert_eq!(
		recovered.layer.restore.as_deref(),
		Some(saved_digest.as_str())
	);
	assert_eq!(rig.rows(layer).await.layer.restore_bytes, Some(payload_len));

	// system_changes reads the saved copy when no live volume exists. The
	// first read asks for its Checkpoint Tree and is retried.
	match system_changes(&rig, task).await {
		Err(crate::Error::TaskPodCapacityPending(pending)) => {
			assert!(
				pending.reason.contains("CHECKPOINT_TREE_PENDING"),
				"{}",
				pending.reason
			);
		}
		other => panic!("expected a pending read, got {other:?}"),
	}
	settle_trees(&rig.store).await;
	let changes = system_changes(&rig, task).await.unwrap();
	assert!(
		changes
			.iter()
			.any(|c| c.path == "/etc/apt/sources.list" && !c.removed),
		"{changes:?}"
	);
	assert!(!changes.iter().any(|c| c.path.contains("work/")));

	// Resuming restores from the verified Stint copy.
	let (_, resumed) = rig.place(task).await;
	assert!(resumed.fence.pod_generation > placed.fence.pod_generation);
	assert_eq!(
		patched(&rig.store, &resumed).await,
		BTreeMap::from([("app.txt".to_owned(), Some(b"app".to_vec()))])
	);
	assert!(rig.commands(layer).await.iter().any(|c| matches!(
		c,
		Command::EnsurePod {
			restore: Some(d),
			fresh: false,
			..
		} if d == &saved_digest
	)));
}

/// A volume is inspected as it is now: what the Task wrote after its last
/// saved copy is seen, although that copy's tree is ready.
#[rstest::rstest]
#[tokio::test]
async fn a_live_volume_is_inspected_past_its_last_saved_tree(#[future] database: DatabaseFixture) {
	let db = database.await;
	let volume = Arc::new(Mutex::new(tar(&[("etc/saved.conf", b"saved")])));
	let endpoint = changing_runner(
		Arc::new(Mutex::new(ReleaseBehavior::AlwaysOk)),
		Arc::new(Mutex::new(0)),
		volume.clone(),
	)
	.await;
	let rig = Rig::new(&db, Some(&endpoint)).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(
		layer,
		observed(&placed, machine_started("claim-live"), now),
		now,
	)
	.await;
	let stint_id = rig.stint(task).await;
	rig.step(layer, Event::StintEnded { stint_id }, now).await;
	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
	let saved = rig.rows(layer).await.checkpoints.pop().unwrap();
	assert_eq!(saved.state, CheckpointState::Saved.as_str());
	rig.step(
		layer,
		Event::MaterializationRequested {
			checkpoint: saved.id,
		},
		now,
	)
	.await;
	settle_trees(&rig.store).await;
	let saved = rig.rows(layer).await.checkpoints.pop().unwrap();
	assert_eq!(saved.materialization_state, "ready");

	*volume.lock().unwrap() = tar(&[("etc/saved.conf", b"saved"), ("etc/recent.conf", b"recent")]);

	let changes = system_changes(&rig, task).await.unwrap();
	let paths: Vec<_> = changes.iter().map(|c| c.path.as_str()).collect();
	assert_eq!(paths, ["/etc/recent.conf", "/etc/saved.conf"]);
}

#[rstest::rstest]
#[tokio::test]
async fn a_late_unnamed_delete_cannot_substitute_the_successors_generation(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let calls = Arc::new(Mutex::new(0));
	let endpoint = stow_runner(
		Arc::new(Mutex::new(ReleaseBehavior::AlwaysOk)),
		calls.clone(),
		Vec::new(),
	)
	.await;
	let rig = Rig::new(&db, Some(&endpoint)).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(layer, Event::TaskEnded { stop_at: now }, now)
		.await;
	rig.step(
		layer,
		observed(
			&placed,
			ObservationKind::TerminationConfirmed { uid: "old".into() },
			now,
		),
		now,
	)
	.await;
	assert_eq!(rig.slot(layer).await.layer.state, LayerState::Releasing);
	let successor = rig.task().await;
	rig.step(layer, Event::HandedOver { task_id: successor }, now)
		.await;
	let (_, next) = rig.place(successor).await;
	// The successor also releases without ever obtaining a claim. Only its
	// command is due later. The old command must not reach the Runner now.
	let later = now + chrono::Duration::hours(1);
	rig.step(layer, Event::TaskEnded { stop_at: later }, later)
		.await;
	rig.step(
		layer,
		observed(
			&next,
			ObservationKind::TerminationConfirmed { uid: "new".into() },
			later,
		),
		later,
	)
	.await;
	assert_eq!(
		rig.commands(layer)
			.await
			.iter()
			.filter(|c| matches!(c, Command::DeleteVolume { claim_uid: None }))
			.count(),
		2
	);
	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
	assert_eq!(*calls.lock().unwrap(), 0);
	assert_eq!(rig.slot(layer).await.layer.state, LayerState::Releasing);
	assert_eq!(
		rig.commands(layer)
			.await
			.iter()
			.filter(|c| matches!(c, Command::DeleteVolume { claim_uid: None }))
			.count(),
		1
	);
}

/// The volume deletions queued for `layer`, as stored.
async fn deletions(rig: &Rig, layer: Uuid) -> Vec<TaskLayerCommand> {
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let rows = TaskLayerCommand::objects()
		.filter(TaskLayerCommand::field_layer_id().eq(Some(layer)))
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	rows.into_iter()
		.filter(|row| row.command.0.get("DeleteVolume").is_some())
		.collect()
}

/// Make `row` look like a deletion queued before deletions named their
/// issuing Task generation.
async fn unbind(rig: &Rig, mut row: TaskLayerCommand) {
	row.command.0["DeleteVolume"]
		.as_object_mut()
		.unwrap()
		.remove("task_generation");
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	TaskLayerCommand::objects()
		.save_with_executor(&mut *tx, &row)
		.await
		.unwrap();
	tx.commit().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn an_unbound_delete_from_before_a_hand_over_never_reaches_the_successor(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let calls = Arc::new(Mutex::new(0));
	let endpoint = stow_runner(
		Arc::new(Mutex::new(ReleaseBehavior::AlwaysOk)),
		calls.clone(),
		Vec::new(),
	)
	.await;
	let rig = Rig::new(&db, Some(&endpoint)).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(layer, Event::TaskEnded { stop_at: now }, now)
		.await;
	rig.step(
		layer,
		observed(
			&placed,
			ObservationKind::TerminationConfirmed { uid: "old".into() },
			now,
		),
		now,
	)
	.await;
	let mut queued = deletions(&rig, layer).await;
	assert_eq!(queued.len(), 1);
	let old = queued.pop().unwrap();
	unbind(&rig, old).await;
	let successor = rig.task().await;
	rig.step(layer, Event::HandedOver { task_id: successor }, now)
		.await;
	let (_, next) = rig.place(successor).await;
	// The successor releases its own unclaimed volume too, so the old row
	// matches its state and claim. Only the issuing generation tells them
	// apart, and the old row has lost it.
	let later = now + chrono::Duration::hours(1);
	rig.step(layer, Event::TaskEnded { stop_at: later }, later)
		.await;
	rig.step(
		layer,
		observed(
			&next,
			ObservationKind::TerminationConfirmed { uid: "new".into() },
			later,
		),
		later,
	)
	.await;
	assert_eq!(deletions(&rig, layer).await.len(), 2);
	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
	assert_eq!(*calls.lock().unwrap(), 0);
	assert_eq!(rig.slot(layer).await.layer.state, LayerState::Releasing);
	let generation = rig.slot(layer).await.layer.task_generation.get();
	let left = deletions(&rig, layer).await;
	assert_eq!(
		left.len(),
		1,
		"no second deletion is issued for the successor"
	);
	assert_eq!(lifecycle::deletion_generation(&left[0]), Some(generation));
}

#[rstest::rstest]
#[tokio::test]
async fn an_unbound_delete_is_reissued_for_the_owner_still_releasing(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let calls = Arc::new(Mutex::new(0));
	let endpoint = stow_runner(
		Arc::new(Mutex::new(ReleaseBehavior::AlwaysOk)),
		calls.clone(),
		Vec::new(),
	)
	.await;
	let rig = Rig::new(&db, Some(&endpoint)).await;
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(layer, Event::TaskEnded { stop_at: now }, now)
		.await;
	rig.step(
		layer,
		observed(
			&placed,
			ObservationKind::TerminationConfirmed { uid: "old".into() },
			now,
		),
		now,
	)
	.await;
	let mut queued = deletions(&rig, layer).await;
	assert_eq!(queued.len(), 1);
	let old = queued.pop().unwrap();
	let old_id = old.id;
	unbind(&rig, old).await;
	// The first pass retires the unbound row and queues a bound one; the
	// unbound row itself never reaches the Runner.
	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
	let generation = rig.slot(layer).await.layer.task_generation.get();
	let reissued = deletions(&rig, layer).await;
	assert!(reissued.iter().all(|row| row.id != old_id));
	if let [row] = reissued.as_slice() {
		assert_eq!(lifecycle::deletion_generation(row), Some(generation));
	}
	test_root(async |outside| outbox::run(outside, &rig.store).await)
		.await
		.unwrap();
	assert_eq!(*calls.lock().unwrap(), 1);
	assert_eq!(rig.slot(layer).await.layer.state, LayerState::Released);
	assert!(deletions(&rig, layer).await.is_empty());
}
