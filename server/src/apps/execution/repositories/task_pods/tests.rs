use super::*;
use crate::apps::execution::repositories::operations::pods::capacity_wait_with_live;
use crate::apps::execution::repositories::task_pods::publication::fixtures;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use crate::database::fixture::PoolFixture as _;
use crate::database::test_root;
use aidash_application::scratch::space_base::SpaceBaseRepository;
use aidash_domain::scratch::lifecycle::{Observation, ObservationKind, PodEndReason};
use aidash_domain::{capabilities::Digest, nodes::DeploymentId};
use reinhardt::query::{
	Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};
use sha2::Digest as _;
use std::collections::BTreeMap;

#[rstest::rstest]
#[tokio::test]
async fn placement_serializes_capacity_and_fences_a_lost_writer(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	db.tenant("acme").await;
	let mut store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://pod-placement").unwrap(),
	)
	.await
	.unwrap();
	let root = tempfile::tempdir().unwrap();
	store.capabilities = store
		.capabilities
		.clone()
		.with_blob_store(std::sync::Arc::new(
			aidash_integrations::blob_store::LocalBlobStore::new(root.path()).unwrap(),
		));
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let space = crate::database::native::query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("scratch_spaces")
			.and_where(Expr::col("is_default").eq(true))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let settings = ExecutionPodSettings {
		fallback_images: Vec::new(),
		command_slots: 8,
		scratch_space_id: space.to_string(),
		image: format!("host/image@sha256:{}", "a".repeat(64)),
		cpu: 1,
		cpu_millis: None,
		task_capacity: None,
		// This first Task asks at its capacity, so a second Task cannot fit the
		// Space until capacity returns (#1503 D8).
		task_reservation: aidash_domain::scratch::execution_pod::TaskPodReservation {
			start_cpu_millis: 1000,
			floor_cpu_millis: 250,
			start_memory_bytes: 2 << 30,
			floor_memory_bytes: 512 << 20,
		},
		memory_bytes: 2 << 30,
		capacity_bytes: 40 << 30,
		docker_enabled: false,
		tenant_id: Some("acme".into()),
	};
	test_root(async |outside| ensure_base(outside, &store, "acme", space).await).await;
	{
		let mut tx = store.control_pool.begin(&scope).await.unwrap();
		let below_minimum = ExecutionPodSettings {
			capacity_bytes: 8 << 30,
			..settings.clone()
		};
		let result = place(
			&store,
			&mut tx,
			"acme",
			space,
			Uuid::new_v4(),
			&below_minimum,
		)
		.await;
		assert!(matches!(result, Err(Error::Invalid(ref message))
			if message.contains("cannot fit one Task Pod")
				&& message.contains(&(20_u64 << 30).to_string())
				&& message.contains(&(8_u64 << 30).to_string())));
		let task_capacity = PodCapacity {
			cpu_millis: 750,
			memory_bytes: 2 << 30,
			storage_bytes: 8 << 30,
		};
		let sized = ExecutionPodSettings {
			task_capacity: Some(task_capacity),
			task_reservation: Default::default(),
			..below_minimum
		};
		let placed = place(&store, &mut tx, "acme", space, Uuid::new_v4(), &sized)
			.await
			.unwrap()
			.expect("an eight GiB Space fits this configured Task Pod");
		assert_eq!(placed.capacity, task_capacity);
		tx.rollback().await.unwrap();
	}
	let thread = store
		.create_thread(&scope, "alice", "Pod placement")
		.await
		.unwrap();
	let task = final_completion::running(&store, &scope, thread.id, None).await;
	let first_task = task.id;
	let allocate = async |task| {
		let mut tx = store.control_pool.begin(&scope).await.unwrap();
		let allocation = place(&store, &mut tx, "acme", space, task, &settings)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		allocation
	};
	let (a, b) = tokio::join!(allocate(first_task), allocate(first_task));
	let a = a.unwrap();
	assert_eq!(Some(a.clone()), b);
	assert!(allocate(Uuid::new_v4()).await.is_none());
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	// The server never issued generation 7: the report is ignored.
	ingest(&mut tx, &a, &pod_report(&a, 7, started(true))).await;
	assert_eq!(pod_row(&mut tx, a.fence.pod_id).await.state, "provisioning");
	ingest(&mut tx, &a, &pod_report(&a, 1, started(true))).await;
	assert_eq!(pod_row(&mut tx, a.fence.pod_id).await.state, "running");
	ingest(&mut tx, &a, &pod_report(&a, 1, gone(PodEndReason::Stopped))).await;
	let stopped = pod_row(&mut tx, a.fence.pod_id).await;
	assert_eq!(stopped.state, "stopped");
	assert_eq!(stopped.generation, 2);
	tx.commit().await.unwrap();
	{
		let mut tx = store.control_pool.begin(&scope).await.unwrap();
		let mut policy = aidash_domain::scratch::execution_pod::PodCapacityPolicy::default();
		policy.defaults.start_cpu_millis = Some(500);
		crate::apps::identity::repositories::execution_settings::set(
			&mut *tx,
			"acme",
			serde_json::from_value(serde_json::json!({
				"expected_revision": 0, "lease_recovery_limit": 5,
				"task_pod": {"start_memory_bytes": 1073741824, "floor_memory_bytes": 805306368}
			}))
			.unwrap(),
			&policy,
			"alice",
		)
		.await
		.unwrap();
		let mut cleanup = ExecutionPodSettings {
			task_reservation: Default::default(),
			..settings.clone()
		};
		let retained = place_for_wipe(&store, &mut tx, "acme", &a, &mut cleanup, &policy)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(retained.layer_id, a.layer_id);
		let reservation = retained.reservation.unwrap();
		assert_eq!(reservation.start_memory_bytes, 1 << 30);
		assert_eq!(reservation.floor_memory_bytes, 768 << 20);
		assert_eq!(reservation.start_cpu_millis, 500);
		assert_eq!(
			existing(&mut *tx, space, first_task)
				.await
				.unwrap()
				.reservation,
			Some(reservation)
		);
		tx.rollback().await.unwrap();
	}
	let resumed = allocate(first_task).await.unwrap();
	assert_eq!(resumed.layer_id, a.layer_id);
	assert_eq!(resumed.fence.task_generation.get(), 2);
	assert_eq!(resumed.fence.pod_generation.get(), 2);
	assert_eq!(resumed.reservation, Some(settings.task_reservation));
	assert!(
		serde_json::to_value(&resumed)
			.unwrap()
			.get("reservation")
			.is_none()
	);
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	assert!(matches!(
		lock_generation(&mut *tx, "acme", a.fence).await,
		Err(Error::Conflict(_))
	));
	let wrong_pod = ExecutionFence {
		pod_generation: a.fence.pod_generation,
		..resumed.fence
	};
	assert!(matches!(
		lock_generation(&mut *tx, "acme", wrong_pod).await,
		Err(Error::Conflict(_))
	));
	assert!(matches!(
		lock_generation(&mut *tx, "another", resumed.fence).await,
		Err(Error::Conflict(_))
	));
	lock_generation(&mut *tx, "acme", resumed.fence)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	// Cancellation fences a pending placement without invoking the Runner.
	{
		let mut tx = store.control_pool.begin(&scope).await.unwrap();
		let mut cancelled = task.clone();
		cancelled.status = aidash_domain::TaskStatus::Cancelled;
		stint::park_pending(&mut *tx, &cancelled).await.unwrap();
		assert_eq!(
			pod_row(&mut tx, resumed.fence.pod_id).await.state,
			"draining"
		);
		let stale = pod_report(&resumed, 2, started(true));
		ingest(&mut tx, &resumed, &stale).await;
		assert_eq!(
			pod_row(&mut tx, resumed.fence.pod_id).await.state,
			"draining"
		);
		tx.rollback().await.unwrap();
	}
	// Base-update window survives republish/restart in observations::ingest,
	// drains at the original deadline, stays Draining on unproven stop, and
	// replaces only after confirmed termination (#1818 / ADR 0235).
	{
		use aidash_application::ports::capabilities::execution_pod::task::{
			BaseObservation, LiveProcess,
		};
		use aidash_domain::scratch::base_update::BaseUpdate;
		use aidash_domain::scratch::lifecycle::Command;
		let mut tx = store.control_pool.begin(&scope).await.unwrap();
		let now = Utc::now();
		let first = now.timestamp() - 3600;
		let pod_uid = Uuid::new_v4();
		let mut report = pod_report(
			&resumed,
			2,
			ObservationKind::PodStarted {
				uid: pod_uid.to_string(),
				node: "n1".into(),
				ready: true,
				claim_uid: "c1".into(),
			},
		);
		report.observation.observed_at = now;
		report.base = Some(BaseObservation {
			pod_uid,
			base_digest: format!("sha256:{}", "a".repeat(64)),
			compatible: true,
			update_pending: true,
			immediate_update_requested: false,
			first_update_detected_at: Some(first),
			compatibility_status: Some("compatible".into()),
			update_deadline: Some(first + 86400),
			live_processes: vec![LiveProcess {
				operation_id: Uuid::new_v4(),
				background: true,
				deadline: Some(now.timestamp() + 100),
			}],
		});
		ingest(&mut tx, &resumed, &report).await;
		let pod_row = TaskPod::objects()
			.filter(TaskPod::field_id().eq(resumed.fence.pod_id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		let persisted: BaseUpdate =
			serde_json::from_value(pod_row.base_update.clone().unwrap().0).unwrap();
		assert!(!persisted.replace);
		assert_eq!(persisted.update_deadline, first + 86400);
		assert_eq!(pod_row.state, "running");
		assert_eq!(
			pod_row.stop_at,
			DateTime::<Utc>::from_timestamp(first + 86400, 0)
		);

		// Simulate republish + Runner restart (no cached first_update_detected_at):
		// the server keeps the original 24-hour deadline.
		let base = report.base.as_mut().unwrap();
		base.base_digest = format!("sha256:{}", "b".repeat(64));
		base.first_update_detected_at = None;
		base.update_deadline = None;
		ingest(&mut tx, &resumed, &report).await;
		let replayed = TaskPod::objects()
			.filter(TaskPod::field_id().eq(resumed.fence.pod_id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		let replayed_update: BaseUpdate =
			serde_json::from_value(replayed.base_update.clone().unwrap().0).unwrap();
		assert_eq!(replayed_update.update_deadline, first + 86400);
		assert!(!replayed_update.replace);

		// Reaching the original deadline via Tick drains the Pod and saves its volume;
		// StopPod follows the final copy (ADR 0278). Without confirmed termination it
		// remains Draining and cannot be replaced.
		// The Runner has renewed the Pod's lease until then.
		let deadline_at = DateTime::<Utc>::from_timestamp(first + 86400, 0).unwrap();
		let mut renewed = replayed;
		renewed.lease_expires_at = Some(deadline_at + LEASE_DURATION);
		TaskPod::objects()
			.save_with_executor(&mut *tx, &renewed)
			.await
			.unwrap();
		let tick_applied = lifecycle::apply(&mut tx, resumed.layer_id, &Event::Tick, deadline_at)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(tick_applied.rows.pod.as_ref().unwrap().state, "draining");
		assert_eq!(tick_applied.step.slot.layer.state, LayerState::Saving);
		let stop = Command::StopPod {
			pod_generation: NonZeroU64::new(2).unwrap(),
		};
		assert!(!tick_applied.step.commands.contains(&stop));
		let checkpoint = tick_applied
			.step
			.commands
			.iter()
			.find_map(|command| match command {
				Command::TakeSnapshot { checkpoint, .. } => Some(*checkpoint),
				_ => None,
			})
			.expect("the due Pod is saved first");
		let copied = save_copy(
			&store,
			&mut tx,
			resumed.layer_id,
			checkpoint,
			&[("work/notes.txt", b"kept")],
			deadline_at,
		)
		.await;
		assert!(copied.commands.contains(&stop), "{:?}", copied.commands);
		// No Pod may take the Layer while the old one still holds its claim.
		let place_while_draining = lifecycle::apply(
			&mut tx,
			resumed.layer_id,
			&Event::Place {
				pod_id: resumed.fence.pod_id,
			},
			deadline_at,
		)
		.await;
		assert!(matches!(place_while_draining, Err(Error::Conflict(_))));

		// Confirmed termination completes the stop. The saved volume goes with its Pod
		// (ADR 0278), and then generation 3 may take the Layer.
		let stopped = pod_report(
			&resumed,
			2,
			ObservationKind::TerminationConfirmed {
				uid: pod_uid.to_string(),
			},
		);
		ingest(&mut tx, &resumed, &stopped).await;
		let released = lifecycle::load(&mut tx, resumed.layer_id)
			.await
			.unwrap()
			.unwrap()
			.layer;
		assert_eq!(released.state, LayerState::Releasing.as_str());
		let volume_gone = Event::Observed(Observation {
			pod_id: None,
			task_layer_id: Some(resumed.layer_id),
			pod_generation: None,
			// The end of the Pod ended its Task generation.
			task_generation: NonZeroU64::new(released.task_generation as u64),
			observed_at: deadline_at,
			kind: ObservationKind::VolumeGone {
				claim_uid: released.claim_uid,
			},
		});
		let stowed = lifecycle::apply(&mut tx, resumed.layer_id, &volume_gone, deadline_at)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(stowed.step.slot.layer.state, LayerState::Stowed);
		let replaced = lifecycle::apply(
			&mut tx,
			resumed.layer_id,
			&Event::Place {
				pod_id: resumed.fence.pod_id,
			},
			deadline_at,
		)
		.await
		.unwrap()
		.unwrap();
		let new_pod = replaced.rows.pod.as_ref().unwrap();
		assert_eq!(new_pod.generation, 3);
		assert_eq!(new_pod.state, "provisioning");
		assert_eq!(new_pod.stop_at, None);
		tx.rollback().await.unwrap();
	}
	let expected: Digest = a.base_manifest.parse().unwrap();
	let other = Digest::from_bytes([1; 32]);
	assert!(
		test_root(async |outside| store
			.publish(
				outside,
				"acme",
				space,
				Some(other),
				&SpaceBaseManifest::default()
			)
			.await)
		.await
		.is_err()
	);
	assert_eq!(
		test_root(async |outside| store
			.publish(
				outside,
				"acme",
				space,
				Some(expected),
				&SpaceBaseManifest::default()
			)
			.await)
		.await
		.unwrap(),
		expected
	);

	let hash = fixtures::store_blobs(&store, "acme", [b"pinned file".to_vec()]).await[0];
	let next = SpaceBaseManifest::new([("dir/file".to_string(), hash)].into()).unwrap();
	let next_digest = test_root(async |outside| {
		store
			.publish(outside, "acme", space, Some(expected), &next)
			.await
	})
	.await
	.unwrap();
	// A detached child result pins content without advancing the Space Base.
	let private = [("child/file".to_owned(), hash)].into();
	let detached = fixtures::store_version(&store, "acme", space, private, false).await;
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	assert!(!detached.is_current);
	let mut layer = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(resumed.layer_id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	layer.result_version_id = Some(detached.id);
	TaskLayer::objects()
		.save_with_executor(&mut *tx, &layer)
		.await
		.unwrap();
	bases::collect_versions(&mut *tx, space).await.unwrap();
	assert_eq!(
		bases::current_version(&mut *tx, space)
			.await
			.unwrap()
			.unwrap()
			.digest,
		next_digest.to_string()
	);
	assert_eq!(
		TaskLayer::objects()
			.filter(TaskLayer::field_id().eq(layer.id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()[0]
			.result_version_id,
		Some(detached.id)
	);
	layer.result_version_id = None;
	TaskLayer::objects()
		.save_with_executor(&mut *tx, &layer)
		.await
		.unwrap();
	bases::collect_versions(&mut *tx, space).await.unwrap();
	assert!(
		SpaceBaseVersion::objects()
			.filter(SpaceBaseVersion::field_id().eq(detached.id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.is_empty()
	);
	tx.commit().await.unwrap();
	let second_task = Uuid::new_v4();
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let bigger = ExecutionPodSettings {
		cpu: 2,
		cpu_millis: None,
		task_capacity: None,
		task_reservation: Default::default(),
		memory_bytes: 4 << 30,
		..settings.clone()
	};
	let second = place(&store, &mut tx, "acme", space, second_task, &bigger)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(second.base_manifest, next_digest.to_string());
	assert_ne!(resumed.layer_id, second.layer_id);
	assert_eq!(
		existing(&mut *tx, space, first_task)
			.await
			.unwrap()
			.base_manifest,
		expected.to_string()
	);
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	assert!(
		expand(&mut tx, "acme", space, second_task, 21 << 30, 40 << 30)
			.await
			.is_err()
	);
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	// Space capacity cannot override a Layer's own 20 GiB ceiling.
	assert!(matches!(
		expand(&mut tx, "acme", space, second_task, 21 << 30, 41 << 30).await,
		Err(Error::Invalid(_))
	));

	assert_eq!(
		existing(&mut *tx, space, second_task)
			.await
			.unwrap()
			.capacity
			.storage_bytes,
		20 << 30
	);
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let spare = Uuid::new_v4();
	let now = Utc::now();
	let pooled = TaskPod::build()
		.id(spare)
		.tenant("acme".to_string())
		.scratch_space_id(space)
		.task_id(None)
		.layer_id(None)
		.generation(1)
		.state("pooled".to_string())
		.image(settings.image.clone())
		.cpu_millis(1000)
		.memory_bytes(2 << 30)
		.storage_bytes(20 << 30)
		.start_cpu_millis(Some(250))
		.floor_cpu_millis(Some(100))
		.start_memory_bytes(Some(512 << 20))
		.floor_memory_bytes(Some(256 << 20))
		.reservation_cpu_millis(Some(250))
		.reservation_memory_bytes(Some(512 << 20))
		.ready_since(None)
		.base_update(None)
		.placement_backoff_ms(0)
		.next_placement_at(None)
		.uid(Some("warm-uid".into()))
		.node(Some("node-1".into()))
		.ready(true)
		.stop_at(None)
		.retiring(reinhardt::db::orm::Json(serde_json::json!([])))
		.ensured_at(None)
		.lease_expires_at(Some(now + LEASE_DURATION))
		.last_active_at(now)
		.finish();
	TaskPod::objects()
		.insert_with_executor(&mut *tx, &pooled)
		.await
		.unwrap();
	let third = Uuid::new_v4();
	let third_settings = ExecutionPodSettings {
		cpu: 3,
		cpu_millis: None,
		task_capacity: None,
		task_reservation: Default::default(),
		memory_bytes: 6 << 30,
		capacity_bytes: 61 << 30,
		..settings
	};
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let claimed = place(&store, &mut tx, "acme", space, third, &third_settings)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(claimed.fence.pod_id, spare);
	assert_eq!(claimed.layer_id, spare);
	assert_eq!(claimed.fence.task_id, third);

	// Simulate a stopped allocation made under a previous larger Pod policy.
	ingest(
		&mut tx,
		&claimed,
		&pod_report(
			&claimed,
			claimed.fence.pod_generation.get(),
			gone(PodEndReason::Stopped),
		),
	)
	.await;
	let mut retained = pod_row(&mut tx, spare).await;
	assert_eq!(retained.state, "stopped");
	retained.cpu_millis = 2000;
	retained.memory_bytes = 3 << 30;
	TaskPod::objects()
		.save_with_executor(&mut *tx, &retained)
		.await
		.unwrap();
	// The Task now asks to start larger than the Space's budget allows.
	let too_small = ExecutionPodSettings {
		cpu: 1,
		cpu_millis: None,
		task_capacity: None,
		task_reservation: aidash_domain::scratch::execution_pod::TaskPodReservation {
			start_cpu_millis: 2000,
			..Default::default()
		},
		memory_bytes: 2 << 30,
		..third_settings.clone()
	};
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	assert!(
		matches!(place(&store, &mut tx, "acme", space, third, &too_small).await,
		Err(Error::Invalid(ref message)) if message.contains("Required: 2000 mCPU"))
	);
	let sufficient = ExecutionPodSettings {
		cpu: 4,
		cpu_millis: None,
		task_capacity: None,
		task_reservation: Default::default(),
		memory_bytes: 8 << 30,
		..third_settings
	};
	tx.rollback().await.unwrap();
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let resumed = place(&store, &mut tx, "acme", space, third, &sufficient)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(resumed.fence.pod_id, spare);
	assert_eq!(
		resumed.capacity,
		PodCapacity {
			cpu_millis: 2000,
			memory_bytes: 3 << 30,
			storage_bytes: 20 << 30,
		}
	);
	tx.commit().await.unwrap();
	let other_scope = db.tenant("other").await;
	let mut tx = store.control_pool.begin(&other_scope).await.unwrap();
	assert!(existing(&mut *tx, space, first_task).await.is_err());
	tx.commit().await.unwrap();
}

/// A Task whose stopped Pod started again, in a Space with room for one Pod.
struct Resumed {
	rig: machines::Rig,
	task: Uuid,
	/// The placement of Pod generation 2.
	placed: TaskPlacement,
}

async fn resumed_pod(db: &DatabaseFixture) -> Resumed {
	let mut rig = machines::Rig::new(db, None).await;
	rig.settings.task_reservation = aidash_domain::scratch::execution_pod::TaskPodReservation {
		start_cpu_millis: 1000,
		floor_cpu_millis: 250,
		start_memory_bytes: 2 << 30,
		floor_memory_bytes: 512 << 20,
	};
	rig.settings.memory_bytes = 2 << 30;
	let task = rig.task().await;
	let (_, first) = rig.place(task).await;
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	ingest(&mut tx, &first, &pod_report(&first, 1, started(true))).await;
	let stopped = pod_report(&first, 1, gone(PodEndReason::Stopped));
	ingest(&mut tx, &first, &stopped).await;
	tx.commit().await.unwrap();
	let (_, placed) = rig.place(task).await;
	assert_eq!(placed.fence.pod_generation.get(), 2);
	Resumed { rig, task, placed }
}

/// What a Task waits for, once its wait is recorded.
fn wait_kind(task: Uuid) -> String {
	Query::select()
		.column("kind")
		.from("execution_task_capacity_waits")
		.and_where(Expr::col("task_id").eq(Expr::value(task)))
		.to_string(PostgresQueryBuilder)
}

/// A pending queue item gives its slot to the next Task after the deadline: its
/// Layer is stowed and its Pod drains. Each step commits, as in production.
#[rstest::rstest]
#[tokio::test]
async fn a_pending_queue_item_gives_its_slot_back_after_the_deadline(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let Resumed {
		rig,
		task: first_task,
		placed: resumed,
	} = resumed_pod(&db).await;
	let (store, scope, space, settings) = (&rig.store, &rig.scope, rig.space, &rig.settings);
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	let mut pending = pod_report(&resumed, 2, started(false));
	pending.capacity = Some(Some(PodCapacityReport::Unschedulable));
	ingest(&mut tx, &resumed, &pending).await;
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	crate::apps::execution::repositories::work_queue_signals::mark_work_queue_item(
		&mut tx, "acme", first_task,
	)
	.await
	.unwrap();
	crate::database::native::query(
		&Query::update()
			.table("execution_task_capacity_waits")
			.value("since", Utc::now() - chrono::Duration::minutes(11))
			.and_where(Expr::col("task_id").eq(Expr::value(first_task)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	let policy = crate::config::ScratchOperatorPolicy::default();
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	let refusal = capacity_wait_with_live(
		&mut tx,
		"acme",
		space,
		first_task,
		settings,
		&policy,
		PlacementWait::Budget,
		&Default::default(),
	)
	.await
	.unwrap();
	assert!(
		matches!(refusal, Error::Conflict(message) if message.contains("TASK_CAPACITY_EXHAUSTED"))
	);
	assert_eq!(
		pod_row(&mut tx, resumed.fence.pod_id).await.state,
		"draining"
	);
	tx.commit().await.unwrap();
	let fresh = rig.task().await;
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	assert!(
		place(store, &mut tx, "acme", space, fresh, settings)
			.await
			.unwrap()
			.is_none(),
		"a draining Pod still holds its room"
	);
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	ingest(
		&mut tx,
		&resumed,
		&pod_report(&resumed, 2, gone(PodEndReason::Lost)),
	)
	.await;
	assert!(waits::take_returned(&mut tx, first_task).await.unwrap());
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	assert!(
		place(store, &mut tx, "acme", space, fresh, settings)
			.await
			.unwrap()
			.is_some()
	);
	tx.commit().await.unwrap();
}

/// What the poll reports about capacity holds placement, and what it takes back
/// releases it.
#[rstest::rstest]
#[tokio::test]
async fn reported_capacity_holds_and_releases_placement(#[future] database: DatabaseFixture) {
	let db = database.await;
	let Resumed {
		rig,
		task: first_task,
		placed: resumed,
	} = resumed_pod(&db).await;
	let (store, scope, space, settings) = (&rig.store, &rig.scope, rig.space, &rig.settings);
	// Apply snapshot facts as the poll does.
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	let pod_id = resumed.fence.pod_id;
	let mut report = pod_report(&resumed, 2, started(false));
	report.reservation = Some(observations::Reservation {
		cpu_millis: 600,
		memory_bytes: 805306368,
	});
	report.capacity = Some(Some(PodCapacityReport::Unschedulable));
	ingest(&mut tx, &resumed, &report).await;
	assert!(
		waits::blocks_placement(&mut tx, first_task, true, PlacementMode::Maintenance)
			.await
			.unwrap()
	);
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	assert!(
		place(store, &mut tx, "acme", space, first_task, settings)
			.await
			.unwrap()
			.is_none()
	);
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	let pod = pod_row(&mut tx, pod_id).await;
	assert_eq!(pod.reservation_cpu_millis, Some(600));
	assert_eq!(pod.reservation_memory_bytes, Some(768 << 20));
	assert_eq!(pod.start_cpu_millis, Some(1000));
	assert_eq!(pod.start_memory_bytes, Some(2 << 30));

	report.observation = pod_report(&resumed, 2, started(true)).observation;
	report.capacity = Some(Some(PodCapacityReport::ResizeDeferred));
	ingest(&mut tx, &resumed, &report).await;
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	assert!(
		place(store, &mut tx, "acme", space, first_task, settings)
			.await
			.unwrap()
			.is_none()
	);
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	// A deferred resize holds new commands. Already started commands can
	// still observe their Pod.
	assert_eq!(
		crate::database::native::query_scalar::<String>(&wait_kind(first_task))
			.scalar_optional(&mut *tx)
			.await
			.unwrap()
			.as_deref(),
		Some("resize_deferred")
	);
	report.capacity = Some(None);
	ingest(&mut tx, &resumed, &report).await;
	assert_eq!(
		crate::database::native::query_scalar::<String>(&wait_kind(first_task))
			.scalar_optional(&mut *tx)
			.await
			.unwrap(),
		None
	);

	// The Pod is gone without a stop request: lost, with the first backoff.
	ingest(
		&mut tx,
		&resumed,
		&pod_report(&resumed, 2, gone(PodEndReason::Lost)),
	)
	.await;
	let mut pod = pod_row(&mut tx, pod_id).await;
	assert_eq!(pod.state, "lost");
	assert_eq!(pod.generation, 3);
	assert_eq!(pod.placement_backoff_ms, 10_000);
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	assert!(
		place(store, &mut tx, "acme", space, first_task, settings)
			.await
			.unwrap()
			.is_none()
	);
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	// Reports about the ended generation are stale and record nothing.
	let mut late = pod_report(&resumed, 2, started(false));
	late.capacity = Some(Some(PodCapacityReport::Evicted));
	ingest(&mut tx, &resumed, &late).await;
	assert!(
		!waits::blocks_placement(&mut tx, first_task, false, PlacementMode::Maintenance)
			.await
			.unwrap()
	);
	// The end was proved, so the room returns at once.
	assert!(!occupies(&pod));
	pod.next_placement_at = Some(Utc::now() - chrono::Duration::seconds(1));
	TaskPod::objects()
		.save_with_executor(&mut *tx, &pod)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	let replacement = place(store, &mut tx, "acme", space, first_task, settings)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(replacement.fence.pod_generation.get(), 3);
	assert_eq!(
		existing(&mut *tx, space, first_task).await.unwrap().fence,
		replacement.fence
	);
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	// An evicted Pod holds placement while the Runner still lists it
	// (#1503 decision 10); its end clears the hold and the backoff doubles.
	let mut evicted = pod_report(&replacement, 3, started(false));
	evicted.capacity = Some(Some(PodCapacityReport::Evicted));
	ingest(&mut tx, &replacement, &evicted).await;
	assert!(
		waits::blocks_placement(&mut tx, first_task, false, PlacementMode::Maintenance)
			.await
			.unwrap()
	);
	ingest(
		&mut tx,
		&replacement,
		&pod_report(&replacement, 3, gone(PodEndReason::Evicted)),
	)
	.await;
	let evicted = pod_row(&mut tx, pod_id).await;
	assert_eq!(evicted.state, "lost");
	assert_eq!(evicted.placement_backoff_ms, 20_000);
	assert!(
		!waits::blocks_placement(&mut tx, first_task, false, PlacementMode::Maintenance)
			.await
			.unwrap()
	);

	// Exercise the deadline through the operation repository with a real Task.
	let mut policy = crate::config::ScratchOperatorPolicy::default();
	policy.task_pods.capacity_wait_minutes = Some(1);
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	crate::apps::execution::repositories::work_queue_signals::mark_work_queue_item(
		&mut tx, "acme", first_task,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	let exhausted = async |tx: &mut crate::database::native::Transaction| {
		capacity_wait_with_live(
			tx,
			"acme",
			space,
			first_task,
			settings,
			&policy,
			PlacementWait::Budget,
			&Default::default(),
		)
		.await
		.unwrap()
	};
	assert!(matches!(
		exhausted(&mut tx).await,
		Error::TaskPodCapacityPending(_)
	));
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	crate::database::native::query(
		&Query::update()
			.table("execution_task_capacity_waits")
			.value("since", Utc::now() - chrono::Duration::minutes(2))
			.and_where(Expr::col("task_id").eq(Expr::value(first_task)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	assert!(matches!(exhausted(&mut tx).await, Error::Conflict(message)
		if message.contains("TASK_CAPACITY_EXHAUSTED") && message.contains("returns to its Work Queue")));
	assert!(
		waits::returned_reason(&mut tx, first_task)
			.await
			.unwrap()
			.is_some()
	);
	tx.commit().await.unwrap();
}

/// Another Task can fill the Space during the delay after a confirmed end.
#[rstest::rstest]
#[tokio::test]
async fn another_task_can_take_the_room_during_the_backoff(#[future] database: DatabaseFixture) {
	let db = database.await;
	let Resumed {
		rig,
		task: first_task,
		placed: resumed,
	} = resumed_pod(&db).await;
	let (store, scope, space, settings) = (&rig.store, &rig.scope, rig.space, &rig.settings);
	let competing = rig.task().await;
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	ingest(
		&mut tx,
		&resumed,
		&pod_report(&resumed, 2, gone(PodEndReason::Lost)),
	)
	.await;
	let record = async |tx: &mut crate::database::native::Transaction| {
		waits::record(
			tx,
			"acme",
			space,
			first_task,
			settings,
			None,
			waits::WaitKind::Budget,
		)
		.await
		.unwrap()
	};
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	assert!(
		place(store, &mut tx, "acme", space, first_task, settings)
			.await
			.unwrap()
			.is_none()
	);
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	let delay = record(&mut tx).await;
	assert!(delay.reason.contains("backoff"));
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	assert!(
		place(store, &mut tx, "acme", space, competing, settings)
			.await
			.unwrap()
			.is_some()
	);
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	let mut retired = TaskPod::objects()
		.filter(TaskPod::field_id().eq(resumed.fence.pod_id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	retired.next_placement_at = Some(Utc::now() - chrono::Duration::seconds(1));
	TaskPod::objects()
		.save_with_executor(&mut *tx, &retired)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	assert!(
		place(store, &mut tx, "acme", space, first_task, settings)
			.await
			.unwrap()
			.is_none()
	);
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(scope).await.unwrap();
	let full = record(&mut tx).await;
	assert_eq!(full.since, delay.since);
	assert!(full.reason.contains("does not fit"), "{}", full.reason);
	assert_eq!(
		crate::database::native::query_scalar::<String>(&wait_kind(first_task))
			.scalar_one(&mut *tx)
			.await
			.unwrap(),
		"budget"
	);
	tx.commit().await.unwrap();
}

/// A restart hands the stopped Task's Layer and Pod to its replacement. The
/// Pod names its Layer together with the Layer's Task, so the move must never
/// leave the two naming different Tasks (#1384).
#[rstest::rstest]
#[tokio::test]
async fn hand_over_moves_a_live_pod_and_its_layer_to_the_new_task(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let scope = db.tenant("acme").await;
	let mut store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://pod-placement").unwrap(),
	)
	.await
	.unwrap();
	let root = tempfile::tempdir().unwrap();
	store.capabilities = store
		.capabilities
		.clone()
		.with_blob_store(std::sync::Arc::new(
			aidash_integrations::blob_store::LocalBlobStore::new(root.path()).unwrap(),
		));
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let space = crate::database::native::query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("scratch_spaces")
			.and_where(Expr::col("is_default").eq(true))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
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
	let (old, new) = (Uuid::new_v4(), Uuid::new_v4());
	test_root(async |outside| ensure_base(outside, &store, "acme", space).await).await;
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let placed = place(&store, &mut tx, "acme", space, old, &settings)
		.await
		.unwrap()
		.expect("an empty Space fits one Task Pod");
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	assert!(hand_over(&mut tx, old, new).await.unwrap());
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let pod = TaskPod::objects()
		.filter(TaskPod::field_id().eq(placed.fence.pod_id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	let layer = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(placed.layer_id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert_eq!(pod.task_id, Some(new));
	assert_eq!(pod.layer_id, Some(placed.layer_id));
	// The old incarnation stops; the new Task starts its own.
	assert_eq!(pod.state, "stopped");
	assert!(pod.generation > i64::try_from(placed.fence.pod_generation.get()).unwrap());
	assert_eq!(layer.task_id, new);
	tx.rollback().await.unwrap();

	// A cleanup checkpoint can be the first request after handover.
	// Only the committed successor may attest ownership of this exact Layer.
	let mut successor = placed.clone();
	successor.fence.task_id = new;
	successor.fence.pod_generation = generation(pod.generation).unwrap();
	successor.fence.task_generation = generation(layer.task_generation).unwrap();
	assert!(successor.fence.pod_generation > placed.fence.pod_generation);
	assert!(successor.fence.task_generation > placed.fence.task_generation);
	test_root(async |outside| current_deadline(outside, &store, &successor, true).await)
		.await
		.unwrap();
	for invalid in [
		placed,
		TaskPlacement {
			layer_id: Uuid::new_v4(),
			..successor.clone()
		},
		TaskPlacement {
			scratch_space_id: Uuid::new_v4(),
			..successor.clone()
		},
		TaskPlacement {
			fence: ExecutionFence {
				task_id: old,
				..successor.fence
			},
			..successor.clone()
		},
	] {
		assert!(matches!(
			test_root(async |outside| current_deadline(outside, &store, &invalid, true).await).await,
			Err(Error::Conflict(reason)) if reason == "stale Task Pod generation"
		));
	}
}

#[rstest::rstest]
#[case::pending(false)]
#[case::parked(true)]
#[tokio::test]
async fn hand_over_clears_completed_participant_result_before_reopening(
	#[case] parked: bool,
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	db.tenant("acme").await;
	let mut store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://handover-reopen").unwrap(),
	)
	.await
	.unwrap();
	let blobs = tempfile::tempdir().unwrap();
	store.capabilities = store
		.capabilities
		.clone()
		.with_blob_store(std::sync::Arc::new(
			aidash_integrations::blob_store::LocalBlobStore::new(blobs.path()).unwrap(),
		));
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let thread = store
		.create_thread(&scope, "alice", "Reopen")
		.await
		.unwrap();
	let space = thread.scratch_space_id;
	let item = final_completion::running(&store, &scope, thread.id, None).await;
	let old = final_completion::running(&store, &scope, thread.id, Some(item.id)).await;
	let new = final_completion::running(&store, &scope, thread.id, Some(item.id)).await;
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
	test_root(async |outside| ensure_base(outside, &store, "acme", space).await).await;
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let placed = place(&store, &mut tx, "acme", space, old.id, &settings)
		.await
		.unwrap()
		.unwrap();
	tx.commit().await.unwrap();
	let digest = fixtures::store_blobs(&store, "acme", [b"first completion".to_vec()]).await[0];
	let result = [("out.txt".to_owned(), digest)].into();
	let result_version = fixtures::store_version(&store, "acme", space, result, false).await;
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let mut layer = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(placed.layer_id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	layer.result_version_id = Some(result_version.id);
	// A fresh completion is pending until park_pending marks it true.
	layer.result_parked = None;
	layer.completion_sequence = Some(42);
	layer.cleanup_receipt = Some(reinhardt::db::orm::Json(serde_json::json!({"out.txt": {}})));
	TaskLayer::objects()
		.save_with_executor(&mut *tx, &layer)
		.await
		.unwrap();
	assert_eq!(
		stint::pending(&mut tx, space, item.id).await.unwrap().len(),
		1
	);
	if parked {
		stint::park_pending(&mut *tx, &item).await.unwrap();
		assert!(
			stint::pending(&mut tx, space, item.id)
				.await
				.unwrap()
				.is_empty()
		);
	}
	assert!(hand_over(&mut tx, old.id, new.id).await.unwrap());
	tx.commit().await.unwrap();

	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let moved = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(placed.layer_id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert_eq!(moved.task_id, new.id);
	assert!(moved.result_version_id.is_none());
	assert!(moved.result_parked.is_none());
	assert!(moved.completion_sequence.is_none());
	assert!(moved.cleanup_receipt.is_none());
	let moved_pod = TaskPod::objects()
		.filter(TaskPod::field_id().eq(placed.fence.pod_id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert_eq!(moved_pod.task_id, Some(new.id));
	assert_eq!(moved_pod.placement_backoff_ms, 0);
	assert!(moved_pod.next_placement_at.is_none());
	assert!(
		stint::pending(&mut tx, space, item.id)
			.await
			.unwrap()
			.is_empty()
	);
	assert!(
		SpaceBaseVersion::objects()
			.filter(SpaceBaseVersion::field_id().eq(result_version.id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.is_empty()
	);
}

/// A snapshot fact about `placed`'s Pod at `generation`, as the poll makes it.
fn pod_report(
	placed: &TaskPlacement,
	generation: u64,
	kind: ObservationKind,
) -> observations::Report {
	observations::Report::of(Observation {
		pod_id: Some(placed.fence.pod_id),
		task_layer_id: Some(placed.layer_id),
		pod_generation: std::num::NonZeroU64::new(generation),
		task_generation: Some(placed.fence.task_generation),
		observed_at: Utc::now(),
		kind,
	})
}

/// Apply `report` to `placed`'s slot in `tx`, as the poll does.
async fn ingest(
	tx: &mut crate::database::native::Transaction,
	placed: &TaskPlacement,
	report: &observations::Report,
) {
	observations::ingest(tx, Some(placed.layer_id), Some(placed.fence.pod_id), report)
		.await
		.unwrap();
}

fn started(ready: bool) -> ObservationKind {
	ObservationKind::PodStarted {
		uid: "u1".into(),
		node: "n1".into(),
		ready,
		claim_uid: "c1".into(),
	}
}

fn gone(reason: PodEndReason) -> ObservationKind {
	ObservationKind::PodGone {
		uid: "u1".into(),
		reason,
	}
}

async fn pod_row(tx: &mut crate::database::native::Transaction, id: Uuid) -> TaskPod {
	TaskPod::objects()
		.filter(TaskPod::field_id().eq(id))
		.all_with_executor(&mut **tx)
		.await
		.unwrap()
		.pop()
		.unwrap()
}

/// A ustar archive of `files` (paths as the Runner names them, such as
/// `work/notes.txt`), as the Runner streams a Layer's upper.
fn tar(files: &[(&str, &[u8])]) -> Vec<u8> {
	let mut out = Vec::new();
	for (path, data) in files {
		let mut header = [0u8; 512];
		header[..path.len()].copy_from_slice(path.as_bytes());
		header[100..108].copy_from_slice(b"0000644\0");
		header[108..116].copy_from_slice(b"0000000\0");
		header[116..124].copy_from_slice(b"0000000\0");
		header[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
		header[136..148].copy_from_slice(b"00000000000\0");
		header[148..156].fill(b' ');
		header[156] = b'0';
		header[257..263].copy_from_slice(b"ustar\0");
		header[263..265].copy_from_slice(b"00");
		let sum: u32 = header.iter().map(|b| u32::from(*b)).sum();
		header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
		out.extend_from_slice(&header);
		out.extend_from_slice(data);
		out.resize(out.len().next_multiple_of(512), 0);
	}
	out.resize(out.len() + 1024, 0);
	out
}

/// Report `files` as the saved copy of the volume of `layer` for `checkpoint`.
async fn save_copy(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	layer: Uuid,
	checkpoint: aidash_domain::scratch::lifecycle::CheckpointKey,
	files: &[(&str, &[u8])],
	now: DateTime<Utc>,
) -> aidash_domain::scratch::lifecycle::Step {
	let rows = lifecycle::load(tx, layer).await.unwrap().unwrap();
	let task_generation = std::num::NonZeroU64::new(rows.layer.task_generation as u64).unwrap();
	let copy = store
		.capabilities
		.blob_store()
		.await
		.unwrap()
		.put_stream(
			&rows.layer.tenant,
			Box::pin(std::io::Cursor::new(tar(files))),
		)
		.await
		.unwrap();
	let capture = lifecycle::Capture::of(&rows.layer, task_generation);
	let uploaded = Event::Observed(Observation {
		pod_id: None,
		task_layer_id: Some(layer),
		pod_generation: None,
		task_generation: Some(task_generation),
		observed_at: now,
		kind: ObservationKind::SnapshotUploaded {
			checkpoint,
			digest: copy.digest.to_string(),
			bytes: copy.size,
		},
	});
	let mut applied = lifecycle::apply(tx, layer, &uploaded, now)
		.await
		.unwrap()
		.unwrap();
	lifecycle::record_capture(tx, &mut applied.rows, checkpoint, &capture, copy.size)
		.await
		.unwrap();
	applied.step
}

/// Stow `layer` as the outbox and the Runner would under ADR 0278: `Wait`
/// holds the live Pod in `Draining` while the final copy of its upper (`files`)
/// is saved in the blob store, then the Pod stops and its ephemeral volume goes.
async fn stow(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	layer: Uuid,
	files: &[(&str, &[u8])],
) {
	use aidash_domain::scratch::lifecycle::Command;
	let now = Utc::now();
	let mut rows = lifecycle::load(tx, layer).await.unwrap().unwrap();
	let mut checkpoint = None;
	if rows.layer.state == LayerState::Active.as_str() {
		let waited = lifecycle::apply(tx, layer, &Event::Wait, now)
			.await
			.unwrap()
			.unwrap();
		checkpoint = waited.step.commands.iter().find_map(|c| match c {
			Command::TakeSnapshot { checkpoint, .. } => Some(*checkpoint),
			_ => None,
		});
		rows = lifecycle::load(tx, layer).await.unwrap().unwrap();
	}
	let pod = rows.pod.clone().unwrap();
	let generation = |value: i64| std::num::NonZeroU64::new(value as u64);
	let observe = |task_generation, kind| {
		Event::Observed(Observation {
			pod_id: None,
			task_layer_id: Some(layer),
			pod_generation: None,
			task_generation,
			observed_at: now,
			kind,
		})
	};
	let task_generation = generation(rows.layer.task_generation).unwrap();
	let checkpoint = checkpoint.unwrap_or(aidash_domain::scratch::lifecycle::CheckpointKey::Final(
		task_generation,
	));
	let mut step = save_copy(store, tx, layer, checkpoint, files, now).await;
	if step.slot.pod.as_ref().is_some_and(|p| p.state.live()) {
		let gone = Event::Observed(Observation {
			pod_id: Some(pod.id),
			task_layer_id: Some(layer),
			pod_generation: generation(pod.generation),
			task_generation: Some(step.slot.layer.task_generation),
			observed_at: now,
			kind: ObservationKind::PodGone {
				uid: pod.uid.clone().unwrap_or_default(),
				reason: PodEndReason::Stopped,
			},
		});
		step = lifecycle::apply(tx, layer, &gone, now)
			.await
			.unwrap()
			.unwrap()
			.step;
	}
	if step.slot.layer.state != LayerState::Stowed {
		let claim_uid = step.slot.layer.claim_uid.clone();
		let deleted = observe(
			Some(step.slot.layer.task_generation),
			ObservationKind::VolumeGone { claim_uid },
		);
		step = lifecycle::apply(tx, layer, &deleted, now)
			.await
			.unwrap()
			.unwrap()
			.step;
	}
	assert_eq!(step.slot.layer.state, LayerState::Stowed);
}

mod adaptive_storage;
pub(super) mod counting;
mod final_completion;
pub(super) mod machines;
mod ported_lease_isolation;
mod ported_missing_volumes;
mod ported_unsaved_layers;
mod ported_wait_release;
mod retry;
mod runner_outside_locks;
mod save_again;
mod sweeps;

mod stint_rebase;
mod wait_release;
mod wipe;

/// One observation poll, on a root of its own.
async fn poll(store: &Store) -> Result<()> {
	test_root(async |outside| observations::poll(outside, store).await).await
}

/// Run the Materializer until no command is due, and the Folds its trees
/// unblock, as their workers would.
pub(super) async fn settle_trees(store: &Store) {
	let (_stop, stopping) = tokio::sync::watch::channel(false);
	let timing = materialize::Timing {
		busy_retry: std::time::Duration::ZERO,
		quota_retry: std::time::Duration::ZERO,
		..materialize::Timing::PRODUCTION
	};
	for _ in 0..16 {
		if !test_root(async |outside| materialize::once(outside, store, timing, &stopping).await)
			.await
			.unwrap()
		{
			return test_root(async |outside| events::folds(outside, store).await)
				.await
				.unwrap();
		}
	}
	panic!("the Materializer kept finding work");
}

/// Place the Stowed Layer of `task`: the first attempt asks for the tree of
/// its saved copy, and the next one starts from that tree.
async fn resume(
	store: &Store,
	scope: &aidash_application::tenancy::TenancyScope,
	space: Uuid,
	task: Uuid,
	settings: &ExecutionPodSettings,
) -> TaskPlacement {
	let waiting = place_inheriting(store, scope, space, task, settings)
		.await
		.unwrap();
	assert!(
		matches!(waiting, Err(PlacementWait::Checkpoint(Some(_)))),
		"{waiting:?}"
	);
	settle_trees(store).await;
	place_inheriting(store, scope, space, task, settings)
		.await
		.unwrap()
		.expect("the tree of the saved copy is ready")
}

/// What the Pod of `placed` writes over its volume before the first command: the
/// content of each file, or `None` where it deletes one.
pub(super) async fn patched(
	store: &Store,
	placed: &TaskPlacement,
) -> BTreeMap<String, Option<Vec<u8>>> {
	let Some(patch) = &placed.patch else {
		return BTreeMap::new();
	};
	let manifest = fold::load_base(store, "acme", &patch.digest, patch.manifest_bytes)
		.await
		.unwrap();
	let read = async |digest| fold::blob(store, "acme", digest, 1 << 20).await.unwrap();
	let paths: BTreeMap<String, Option<String>> =
		serde_json::from_slice(&read(manifest["paths.json"]).await).unwrap();
	let mut written = BTreeMap::new();
	for (path, digest) in paths {
		let content = match digest {
			Some(digest) => Some(read(digest.parse().unwrap()).await),
			None => None,
		};
		written.insert(path, content);
	}
	written
}

/// Place `task` as production placement does (ADR 0255 §4): each attempt
/// in a transaction of its own, rolled back when it asks for a tree to be
/// prepared, which runs between attempts with no transaction open.
pub(super) async fn place_inheriting(
	store: &Store,
	scope: &aidash_application::tenancy::TenancyScope,
	space: Uuid,
	task: Uuid,
	settings: &ExecutionPodSettings,
) -> Result<std::result::Result<TaskPlacement, PlacementWait>> {
	let mut attempts = inherit::Attempts::default();
	loop {
		let prepared = attempts.prepared();
		let may_prepare = attempts.may_prepare();
		let attempt = async {
			let mut tx = store.control_pool.begin(scope).await?;
			match try_place(store, &mut tx, "acme", space, task, settings, prepared).await? {
				Err(PlacementWait::Prepare(preparation)) if may_prepare => {
					tx.rollback().await?;
					Ok(inherit::Attempt::Prepare(preparation))
				}
				result => {
					tx.commit().await?;
					Ok(inherit::Attempt::Done(result))
				}
			}
		}
		.await;
		if let std::ops::ControlFlow::Break(outcome) = crate::database::test_root(async |outside| {
			attempts.settle(outside, store, attempt).await
		})
		.await
		{
			return outcome;
		}
	}
}

/// A Pod row with a reservation the budget and the backoff read (#1503).
fn reservation_pod(state: &str, start_cpu_millis: i32, start_memory_bytes: i64) -> TaskPod {
	TaskPod::build()
		.id(Uuid::new_v4())
		.tenant("acme".to_owned())
		.scratch_space_id(Uuid::nil())
		.layer_id(None)
		.task_id(Some(Uuid::new_v4()))
		.generation(1)
		.state(state.to_owned())
		.image("image".to_owned())
		.cpu_millis(1000)
		.memory_bytes(2 << 30)
		.storage_bytes(20 << 30)
		.start_cpu_millis(Some(start_cpu_millis))
		.floor_cpu_millis(None)
		.start_memory_bytes(Some(start_memory_bytes))
		.floor_memory_bytes(None)
		.reservation_cpu_millis(Some(start_cpu_millis))
		.reservation_memory_bytes(Some(start_memory_bytes))
		.ready_since(None)
		.base_update(None)
		.placement_backoff_ms(0)
		.next_placement_at(None)
		.uid(None)
		.node(None)
		.ready(false)
		.stop_at(None)
		.retiring(reinhardt::db::orm::Json(serde_json::json!([])))
		.ensured_at(None)
		.lease_expires_at(None)
		.last_active_at(Utc::now())
		.finish()
}

/// A Pod row holds its requests while an incarnation may still run: a live
/// one, or one that ended without proof that it stopped (ADR 0217).
#[test]
fn the_budget_counts_live_and_retiring_incarnations() {
	let live = reservation_pod("running", 250, 512 << 20);
	let stopped = reservation_pod("stopped", 1000, 2 << 30);
	// Lost with proof: the Runner saw the Pod object leave.
	let proved = reservation_pod("lost", 750, 3 << 30);
	// Lost without proof: a lapsed lease, so the old incarnation retires.
	let mut retiring = reservation_pod("lost", 500, 1 << 30);
	retiring.retiring =
		reinhardt::db::orm::Json(serde_json::json!([{"generation": 1, "uid": "u1", "node": "n1"}]));

	assert!(occupies(&live));
	assert!(!occupies(&stopped));
	assert!(!occupies(&proved));
	assert!(occupies(&retiring));
	let used = occupied(&[live, stopped, proved, retiring]);
	assert_eq!(used.cpu_millis, 250 + 500);
	assert_eq!(used.memory_bytes, (512 << 20) + (1 << 30));
	// Every row keeps its storage until the volume is gone.
	assert_eq!(used.storage_bytes, 4 * (20 << 30));
}

#[test]
fn a_smaller_replacement_and_competitor_must_wait_for_a_retiring_incarnation() {
	let mut lost = reservation_pod("lost", 500, 1 << 30);
	lost.retiring =
		reinhardt::db::orm::Json(serde_json::json!([{"generation": 1, "uid": null, "node": null}]));
	let budget = PodCapacity {
		cpu_millis: 1000,
		memory_bytes: 1 << 30,
		storage_bytes: 40 << 30,
	};
	let smaller = reservation(&reservation_pod("running", 250, 512 << 20));
	assert!(!budget.can_place(occupied(std::slice::from_ref(&lost)), smaller));
	// The proof that it stopped returns the room.
	lost.retiring = reinhardt::db::orm::Json(serde_json::json!([]));
	assert!(budget.can_place(occupied(&[lost]), smaller));
}

fn with_installed_patch(layer: &mut TaskLayer) {
	boot_patch::mark(layer, true).unwrap();
}

/// A copy is asked against what lies under the Task's writes at that time. Once
/// a Pod ran with something else there, the archive may hold what a command
/// wrote over that. A Pod that still starts ran no command.
#[rstest::rstest]
#[case::nothing_changed("running", |_: &mut TaskLayer| (), false)]
#[case::the_patch_was_installed("running", with_installed_patch, true)]
#[case::the_pod_stops_again("draining", with_installed_patch, true)]
#[case::no_command_ran_yet("provisioning", with_installed_patch, false)]
#[case::the_patch_was_dropped("running", |layer: &mut TaskLayer| layer.boot_patch = None, true)]
#[case::another_base(
	"running",
	|layer: &mut TaskLayer| layer.base_version_id = Uuid::from_u128(9),
	true
)]
#[case::another_inherited_layout(
	"running",
	|layer: &mut TaskLayer| layer.inherited_version_id = Some(Uuid::from_u128(9)),
	true
)]
#[case::only_the_ancestor_of_the_base_moved(
	"running",
	|layer: &mut TaskLayer| layer.space_ancestor_seq = Some(9),
	false
)]
fn a_pod_that_ran_with_other_inputs_overtakes_a_copy(
	#[case] pod: &str,
	#[case] change: fn(&mut TaskLayer),
	#[case] overtaken: bool,
) {
	let base = SpaceBaseVersion::build()
		.id(Uuid::from_u128(1))
		.tenant("acme".to_owned())
		.scratch_space(Uuid::nil())
		.digest(String::new())
		.manifest_bytes(0)
		.is_current(true)
		.created_at(Utc::now())
		.constructing_for(None)
		.finish();
	let ancestor = SpaceAncestor {
		id: base.id,
		seq: None,
	};
	let (id, task) = (Uuid::from_u128(2), Uuid::from_u128(3));
	let mut layer = new_layer(id, "acme", Uuid::nil(), task, ancestor, &base, None, 0);
	boot_patch::BootPatch::new(&base, 0, None)
		.save(&mut layer)
		.unwrap();
	let capture = lifecycle::Capture::of(&layer, NonZeroU64::MIN);

	change(&mut layer);
	let rows = lifecycle::Rows {
		layer,
		pod: Some(reservation_pod(pod, 0, 0)),
		checkpoints: Vec::new(),
		template: None,
	};

	assert_eq!(capture.overtaken(&rows), overtaken);
}

/// The Runner no longer counts an absent volume as wiped: a stored copy of
/// the Layer may still hold the Thread's files, and a restore would bring
/// them back. The server decides from the Layer's copies.
#[test]
fn an_absent_volume_counts_as_wiped_only_without_a_stored_copy() {
	use aidash_domain::scratch::lifecycle::{
		Checkpoint, CheckpointKey, CheckpointState, Layer, LayerState, Slot,
	};
	use aidash_integrations::runner::{ThreadWipeStatus, VolumePresence};
	let absent = ThreadWipeStatus {
		wiped: false,
		volume: VolumePresence::Absent,
	};
	let unwiped = ThreadWipeStatus {
		wiped: false,
		volume: VolumePresence::Present,
	};
	let receipt = ThreadWipeStatus {
		wiped: true,
		volume: VolumePresence::Present,
	};
	let bare = Slot::new(Layer::new(Uuid::new_v4(), Uuid::new_v4()));
	assert_eq!(
		wipe_need(absent, &bare),
		WipeNeed::Done,
		"nothing holds the files"
	);
	assert_eq!(wipe_need(unwiped, &bare), WipeNeed::Wipe);
	assert_eq!(wipe_need(receipt, &bare), WipeNeed::Done);

	let checkpoint = |state| {
		let mut checkpoint = Checkpoint::pending(CheckpointKey::Stint(Uuid::new_v4()));
		checkpoint.state = state;
		checkpoint.digest = (state == CheckpointState::Saved).then(|| "d1".to_owned());
		checkpoint
	};
	let mut saved = bare.clone();
	saved.checkpoints.push(checkpoint(CheckpointState::Saved));
	assert_eq!(wipe_need(absent, &saved), WipeNeed::StoredCopy);
	assert_eq!(wipe_need(receipt, &saved), WipeNeed::Done);
	// A snapshot that failed or vanished is no copy.
	let mut failed = bare.clone();
	failed.checkpoints.push(checkpoint(CheckpointState::Lost));
	failed
		.checkpoints
		.push(checkpoint(CheckpointState::Missing));
	assert_eq!(wipe_need(absent, &failed), WipeNeed::Done);
	// A Stowed Layer starts again from its copy.
	let mut stowed = bare;
	stowed.layer.state = LayerState::Stowed;
	stowed.layer.has_volume = false;
	stowed.layer.restore = Some("d1".into());
	assert_eq!(wipe_need(absent, &stowed), WipeNeed::StoredCopy);
}

/// Insert `layer` as the Layer machine leaves an ended Task's Layer whose
/// copy was saved before its volume was deleted.
async fn insert_released(
	tx: &mut crate::database::native::Transaction,
	layer: TaskLayer,
) -> TaskLayer {
	let mut layer = lifecycle::insert_without_volume(tx, layer).await.unwrap();
	layer.state = "released".into();
	layer.outcome = Some("saved".into());
	layer.task_ended = true;
	TaskLayer::objects()
		.save_with_executor(&mut **tx, &layer)
		.await
		.unwrap();
	layer
}

#[test]
fn backoff_starts_at_ten_seconds_doubles_and_caps_at_five_minutes() {
	assert_eq!(next_backoff(0), 10_000);
	assert_eq!(next_backoff(10_000), 20_000);
	assert_eq!(next_backoff(40_000), 80_000);
	assert_eq!(next_backoff(200_000), 300_000);
	assert_eq!(next_backoff(300_000), 300_000);
}

#[rstest::rstest]
#[tokio::test]
async fn released_layer_placement_uses_reservation_and_drains_spare_pool_pod(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	db.tenant("acme").await;
	let mut store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://released-layer-pool").unwrap(),
	)
	.await
	.unwrap();
	let blobs = tempfile::tempdir().unwrap();
	store.capabilities = store
		.capabilities
		.clone()
		.with_blob_store(std::sync::Arc::new(
			aidash_integrations::blob_store::LocalBlobStore::new(blobs.path()).unwrap(),
		));
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let thread = store
		.create_thread(&scope, "alice", "Released Layer Pool")
		.await
		.unwrap();
	let space = thread.scratch_space_id;
	let task = final_completion::running(&store, &scope, thread.id, None).await;
	let reservation = aidash_domain::scratch::execution_pod::TaskPodReservation {
		start_cpu_millis: 500,
		floor_cpu_millis: 250,
		start_memory_bytes: 1 << 30,
		floor_memory_bytes: 512 << 20,
	};
	let settings = ExecutionPodSettings {
		fallback_images: Vec::new(),
		command_slots: 8,
		scratch_space_id: space.to_string(),
		image: format!("host/image@sha256:{}", "a".repeat(64)),
		cpu: 1,
		cpu_millis: None,
		task_capacity: None,
		task_reservation: reservation,
		memory_bytes: 2 << 30,
		capacity_bytes: 20 << 30,
		docker_enabled: false,
		tenant_id: Some("acme".into()),
	};

	test_root(async |outside| ensure_base(outside, &store, "acme", space).await).await;
	let attempt = async || {
		place_inheriting(&store, &scope, space, task.id, &settings)
			.await
			.unwrap()
	};
	let first = attempt().await.unwrap();
	// wait_release stowed the Layer: its Pod and volume are gone, the copy
	// stays, and the Pod row stays for the next incarnation.
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	ingest(
		&mut tx,
		&first,
		&pod_report(&first, first.fence.pod_generation.get(), started(true)),
	)
	.await;
	stow(&store, &mut tx, first.layer_id, &[]).await;
	tx.commit().await.unwrap();

	let now = Utc::now();
	let spare = TaskPod::build()
		.id(Uuid::new_v4())
		.tenant("acme".to_owned())
		.scratch_space_id(space)
		.layer_id(None)
		.task_id(None)
		.generation(1)
		.state("pooled".to_owned())
		.image(settings.image.clone())
		.cpu_millis(1000)
		.memory_bytes(2 << 30)
		.storage_bytes(20 << 30)
		.start_cpu_millis(Some(500))
		.floor_cpu_millis(Some(250))
		.start_memory_bytes(Some(1 << 30))
		.floor_memory_bytes(Some(512 << 20))
		.reservation_cpu_millis(Some(500))
		.reservation_memory_bytes(Some(1 << 30))
		.ready_since(None)
		.base_update(None)
		.placement_backoff_ms(0)
		.next_placement_at(None)
		.uid(Some("warm-uid".into()))
		.node(Some("node-1".into()))
		.ready(true)
		.stop_at(None)
		.retiring(reinhardt::db::orm::Json(serde_json::json!([])))
		.ensured_at(None)
		.lease_expires_at(Some(now + LEASE_DURATION))
		.last_active_at(now)
		.finish();
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	TaskPod::objects()
		.insert_with_executor(&mut *tx, &spare)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	// Resuming a released Layer must not claim the pooled Pod; once the tree of
	// its copy is ready it drains the Pod instead.
	assert!(matches!(
		attempt().await,
		Err(PlacementWait::Checkpoint(Some(_)))
	));
	settle_trees(&store).await;
	assert!(matches!(attempt().await, Err(PlacementWait::Budget)));
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let drained = TaskPod::objects()
		.filter(TaskPod::field_id().eq(spare.id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert_eq!(drained.state, "draining");

	TaskPod::objects()
		.delete_with_executor(&mut *tx, spare.id)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let resumed = attempt().await.unwrap();
	assert_eq!(resumed.layer_id, first.layer_id);
	assert!(resumed.fence.pod_generation > first.fence.pod_generation);
	assert_eq!(resumed.reservation, Some(reservation));
}

#[rstest::rstest]
#[tokio::test]
async fn capacity_wait_with_live_preserves_evicted_and_retires_queue_item(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	db.tenant("acme").await;
	let mut store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://wait-live-kind").unwrap(),
	)
	.await
	.unwrap();
	let blobs = tempfile::tempdir().unwrap();
	store.capabilities = store
		.capabilities
		.clone()
		.with_blob_store(std::sync::Arc::new(
			aidash_integrations::blob_store::LocalBlobStore::new(blobs.path()).unwrap(),
		));
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let thread = store
		.create_thread(&scope, "alice", "Live Blocker WaitKind")
		.await
		.unwrap();
	let space = thread.scratch_space_id;
	let holder = final_completion::running(&store, &scope, thread.id, None).await;
	let waiter = final_completion::running(&store, &scope, thread.id, None).await;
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
		capacity_bytes: 20 << 30,
		docker_enabled: false,
		tenant_id: Some("acme".into()),
	};

	test_root(async |outside| ensure_base(outside, &store, "acme", space).await).await;
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let _holder_pod = place(&store, &mut tx, "acme", space, holder.id, &settings)
		.await
		.unwrap()
		.unwrap();
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	crate::apps::execution::repositories::work_queue_signals::mark_work_queue_item(
		&mut tx, "acme", waiter.id,
	)
	.await
	.unwrap();
	let mut policy = crate::config::ScratchOperatorPolicy::default();
	policy.task_pods.capacity_wait_minutes = Some(1);
	let live_blocked = std::collections::HashSet::from([holder.id]);

	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let pending = capacity_wait_with_live(
		&mut tx,
		"acme",
		space,
		waiter.id,
		&settings,
		&policy,
		PlacementWait::Budget,
		&live_blocked,
	)
	.await
	.unwrap();
	assert!(matches!(
		pending,
		Error::TaskPodCapacityPending(ref p) if p.reason.contains("live process prevents release")
	));

	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	// An Evicted reason holds against a later Budget wait check.
	waits::record_reported(
		&mut tx,
		"acme",
		waiter.id,
		waits::WaitKind::Evicted,
		"The Task's Pod was evicted or ended under memory pressure.",
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let held = capacity_wait_with_live(
		&mut tx,
		"acme",
		space,
		waiter.id,
		&settings,
		&policy,
		PlacementWait::Budget,
		&live_blocked,
	)
	.await
	.unwrap();
	assert!(matches!(
		held,
		Error::TaskPodCapacityPending(ref p) if p.reason.contains("evicted")
	));

	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	// Once the deadline expires, a queue item transitions to WaitKind::Returned.
	crate::database::native::query(
		&Query::update()
			.table("execution_task_capacity_waits")
			.value("since", Utc::now() - chrono::Duration::minutes(2))
			.and_where(Expr::col("task_id").eq(Expr::value(waiter.id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let exhausted = capacity_wait_with_live(
		&mut tx,
		"acme",
		space,
		waiter.id,
		&settings,
		&policy,
		PlacementWait::Budget,
		&live_blocked,
	)
	.await
	.unwrap();
	assert!(matches!(
		exhausted,
		Error::Conflict(ref message) if message.contains("TASK_CAPACITY_EXHAUSTED") && message.contains("returns to its Work Queue")
	));
	assert!(
		waits::returned_reason(&mut tx, waiter.id)
			.await
			.unwrap()
			.is_some()
	);
	tx.rollback().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn storage_wait_holds_work_queue_and_started_work_keeps_layer_past_deadline(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::execution::repositories::work_queue_signals;
	let db = database.await;
	db.tenant("acme").await;
	let mut store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://storage-wait").unwrap(),
	)
	.await
	.unwrap();
	let blobs = tempfile::tempdir().unwrap();
	store.capabilities = store
		.capabilities
		.clone()
		.with_blob_store(std::sync::Arc::new(
			aidash_integrations::blob_store::LocalBlobStore::new(blobs.path()).unwrap(),
		));
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let thread = store
		.create_thread(&scope, "alice", "Storage Hold Queue Test")
		.await
		.unwrap();
	let space = thread.scratch_space_id;
	let holder = final_completion::running(&store, &scope, thread.id, None).await;
	let worker = final_completion::running(&store, &scope, thread.id, None).await;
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

	test_root(async |outside| ensure_base(outside, &store, "acme", space).await).await;
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	work_queue_signals::mark_work_queue_item(&mut tx, "acme", worker.id)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let _holder_pod = place(&store, &mut tx, "acme", space, holder.id, &settings)
		.await
		.unwrap()
		.unwrap();
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	// Both volumes fill the Space. The worker has already used its Layer.
	let placed = place(&store, &mut tx, "acme", space, worker.id, &settings)
		.await
		.unwrap()
		.unwrap();
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let mut layer = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(placed.layer_id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	layer.last_stint_id = Some(Uuid::new_v4());
	TaskLayer::objects()
		.save_with_executor(&mut *tx, &layer)
		.await
		.unwrap();

	let mut policy = crate::config::ScratchOperatorPolicy::default();
	policy.task_pods.capacity_wait_minutes = Some(1);
	let wait = waits::record_storage(&mut tx, "acme", worker.id, "node storage pressure")
		.await
		.unwrap();
	assert_eq!(wait.reason, "node storage pressure");
	assert!(
		!waits::blocks_placement(&mut tx, worker.id, true, PlacementMode::Maintenance)
			.await
			.unwrap()
	);

	let now = Utc::now();
	let held = work_queue_signals::queue_signals(
		&mut tx,
		"acme",
		&[worker.id],
		now - chrono::Duration::minutes(1),
		now,
	)
	.await
	.unwrap();
	assert!(
		held.capacity_waiting,
		"storage wait must hold Work Queue dispatch"
	);

	// Even past the placement deadline, a Task that has begun work stays alive.
	crate::database::native::query(
		&Query::update()
			.table("execution_task_capacity_waits")
			.value("since", Utc::now() - chrono::Duration::minutes(2))
			.and_where(Expr::col("task_id").eq(Expr::value(worker.id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let still_waiting = capacity_wait_with_live(
		&mut tx,
		"acme",
		space,
		worker.id,
		&settings,
		&policy,
		PlacementWait::Budget,
		&Default::default(),
	)
	.await
	.unwrap();
	assert!(matches!(
		still_waiting,
		Error::TaskPodCapacityPending(ref pending) if pending.reason == "node storage pressure"
	));
	assert!(
		waits::returned_reason(&mut tx, worker.id)
			.await
			.unwrap()
			.is_none(),
		"started work must never return to the Work Queue"
	);

	let retained = existing(&mut *tx, space, worker.id).await.unwrap();
	assert_eq!(retained.layer_id, placed.layer_id);
	assert_eq!(retained.fence, placed.fence);
	waits::clear_storage(&mut tx, worker.id).await.unwrap();
	assert!(
		waits::storage_wait(&mut tx, worker.id)
			.await
			.unwrap()
			.is_none()
	);
	let resumed = work_queue_signals::queue_signals(
		&mut tx,
		"acme",
		&[worker.id],
		now - chrono::Duration::minutes(1),
		now,
	)
	.await
	.unwrap();
	assert!(
		!resumed.capacity_waiting,
		"clearing storage wait must resume Work Queue dispatch"
	);
	tx.rollback().await.unwrap();
}

/// A queue counts all responses of its External Agent seats, each Operation once
/// however many states it passes, and the longest back-off outlasts newer ones.
#[rstest::rstest]
#[tokio::test]
async fn acp_signals_count_each_operation_once_and_keep_the_longest_back_off(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::execution::repositories::work_queue_signals::{
		AcpSignalKind, mark_work_queue_item, queue_signals, record_acp_signal,
	};
	let db = database.await;
	let rig = machines::Rig::new(&db, None).await;
	let task = rig.task().await;
	let run = ported_wait_release::insert_waiting_run(&rig, task).await;
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	mark_work_queue_item(&mut tx, "acme", task).await.unwrap();
	let since = Utc::now() - chrono::Duration::minutes(1);
	for _ in 0..65 {
		let operation = Uuid::new_v4();
		for _ in 0..2 {
			record_acp_signal(
				&mut tx,
				"acme",
				run,
				operation,
				AcpSignalKind::Response,
				None,
			)
			.await
			.unwrap();
		}
	}
	let limited = Uuid::new_v4();
	for (operation, kind, retry_after) in [
		(limited, AcpSignalKind::Throttle, Some(600)),
		// History recovery reports the same Operation again.
		(limited, AcpSignalKind::Disconnect, Some(3_600)),
		(Uuid::new_v4(), AcpSignalKind::Throttle, Some(5)),
		(Uuid::new_v4(), AcpSignalKind::Disconnect, None),
	] {
		record_acp_signal(
			&mut tx,
			"acme",
			run,
			operation,
			kind,
			retry_after.map(std::time::Duration::from_secs),
		)
		.await
		.unwrap();
	}

	let now = Utc::now();
	let read = queue_signals(&mut tx, "acme", &[task], since, now)
		.await
		.unwrap();
	assert_eq!(read.responses, 65);
	let throttle = read.throttle.unwrap();
	assert_eq!(throttle.status, 429);
	let until = throttle.retry_after_until.unwrap();
	assert!(until > now + chrono::Duration::seconds(500), "{until}");
	assert!(until <= now + chrono::Duration::seconds(600), "{until}");

	let other = queue_signals(&mut tx, "acme", &[Uuid::new_v4()], since, now)
		.await
		.unwrap();
	assert_eq!((other.responses, other.throttle), (0, None));
	tx.rollback().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn staging_claim_rejects_a_competing_sender_and_a_late_release(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::scratch::space_base::{
		StagingAction::*, StagingClaim, TaskPodDirectory,
	};
	let db = database.await;
	let rig = machines::Rig::new(&db, None).await;
	let first = StagingClaim {
		tenant: "acme".into(),
		space: rig.space,
		endpoint: "https://runner".into(),
		digest: Digest::from_bytes([1; 32]),
		owner: Uuid::new_v4(),
	};
	let other = StagingClaim {
		owner: Uuid::new_v4(),
		..first.clone()
	};
	assert!(
		rig.store
			.staging_claim(&first, Take)
			.await
			.unwrap()
			.is_some()
	);
	assert!(
		rig.store
			.staging_claim(&other, Take)
			.await
			.unwrap()
			.is_none()
	);
	assert!(
		rig.store
			.staging_claim(&first, Renew)
			.await
			.unwrap()
			.is_some()
	);
	assert!(
		rig.store
			.staging_claim(&first, Release)
			.await
			.unwrap()
			.is_some()
	);
	assert!(
		rig.store
			.staging_claim(&other, Take)
			.await
			.unwrap()
			.is_some()
	);
	assert!(
		rig.store
			.staging_claim(&first, Release)
			.await
			.unwrap()
			.is_none()
	);
	assert!(
		rig.store
			.staging_claim(&first, Renew)
			.await
			.unwrap()
			.is_none()
	);
	assert!(
		rig.store
			.staging_claim(&other, Renew)
			.await
			.unwrap()
			.is_some()
	);
}

#[rstest::rstest]
#[tokio::test]
async fn staging_claim_renew_uses_post_lock_clock_and_rejects_expired_row_under_contention(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::scratch::space_base::{StagingAction::*, StagingClaim};
	let db = database.await;
	let rig = machines::Rig::new(&db, None).await;
	let first = StagingClaim {
		tenant: "acme".into(),
		space: rig.space,
		endpoint: "https://runner".into(),
		digest: Digest::from_bytes([2; 32]),
		owner: Uuid::new_v4(),
	};
	let other = StagingClaim {
		owner: Uuid::new_v4(),
		..first.clone()
	};
	let id = super::staging_claims::claim_id(&first).unwrap();
	let taken = super::staging_claims::apply_with(
		&rig.store,
		&first,
		Take,
		1,
		std::time::Duration::from_secs(2),
	)
	.await
	.unwrap();
	assert!(taken.is_some());

	// Lock the claim row on a separate PostgreSQL connection before expiry,
	// start A's Renew so its transaction begins BEFORE expiry, and hold the
	// lock past expiry so post-lock clock_timestamp() must reject A's Renew.
	use reinhardt::query::{Alias, Expr, ExprTrait as _, Query};
	let mut locker = rig
		.store
		.control_pool
		.begin(&aidash_application::tenancy::TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	// orm-query-exception: test locks a specific claim row via lock_order::scalar_one(LockMode::Update).
	let mut lock_query = Query::select();
	lock_query
		.column(Alias::new("id"))
		.from(Alias::new("execution_staging_claims"))
		.and_where(Expr::col("id").eq(Expr::value(id.clone())));
	let locked: String = crate::database::lock_order::scalar_one(
		&mut *locker,
		crate::database::lock_order::LockResource::ExecutionStagingClaims,
		vec![crate::database::lock_order::LockKey::Text(id.clone())],
		crate::database::lock_order::LockMode::Update,
		None,
		lock_query,
	)
	.await
	.unwrap();
	assert_eq!(locked, id);

	let store_a = rig.store.clone();
	let claim_a = first.clone();
	let renew_task = tokio::spawn(async move {
		super::staging_claims::apply_with(
			&store_a,
			&claim_a,
			Renew,
			60,
			std::time::Duration::from_secs(5),
		)
		.await
	});
	// Hold past the 1 s original expiry before releasing the row lock.
	tokio::time::sleep(std::time::Duration::from_millis(1300)).await;
	locker.commit().await.unwrap();

	let renewed = renew_task.await.unwrap().unwrap();
	assert!(
		renewed.is_none(),
		"post-lock clock_timestamp() must reject Renew after original expiry: {renewed:?}"
	);

	// Competing sender B now takes ownership with a fresh remaining lease.
	let taken_b = super::staging_claims::apply_with(
		&rig.store,
		&other,
		Take,
		60,
		std::time::Duration::from_secs(2),
	)
	.await
	.unwrap();
	assert!(
		taken_b.is_some_and(|rem| rem > std::time::Duration::from_secs(30)),
		"expected fresh >30s lease for B, got {taken_b:?}"
	);
	// Stale owner A cannot release or renew B's claim.
	assert!(
		super::staging_claims::apply_with(
			&rig.store,
			&first,
			Release,
			60,
			std::time::Duration::from_secs(2),
		)
		.await
		.unwrap()
		.is_none()
	);
	assert!(
		super::staging_claims::apply_with(
			&rig.store,
			&other,
			Renew,
			60,
			std::time::Duration::from_secs(2),
		)
		.await
		.unwrap()
		.is_some()
	);
}

#[rstest::rstest]
#[tokio::test]
async fn staging_claim_lock_timeout_bounds_contended_take_renew_and_release(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::scratch::space_base::{StagingAction::*, StagingClaim};
	let db = database.await;
	let rig = machines::Rig::new(&db, None).await;
	let first = StagingClaim {
		tenant: "acme".into(),
		space: rig.space,
		endpoint: "https://runner".into(),
		digest: Digest::from_bytes([3; 32]),
		owner: Uuid::new_v4(),
	};
	let id = super::staging_claims::claim_id(&first).unwrap();
	assert!(
		super::staging_claims::apply_with(
			&rig.store,
			&first,
			Take,
			60,
			std::time::Duration::from_secs(2),
		)
		.await
		.unwrap()
		.is_some()
	);

	use reinhardt::query::{Alias, Expr, ExprTrait as _, Query};
	let mut locker = rig
		.store
		.control_pool
		.begin(&aidash_application::tenancy::TenancyScope::tenant("acme").unwrap())
		.await
		.unwrap();
	// orm-query-exception: test locks a specific claim row via lock_order::scalar_one(LockMode::Update).
	let mut lock_query = Query::select();
	lock_query
		.column(Alias::new("id"))
		.from(Alias::new("execution_staging_claims"))
		.and_where(Expr::col("id").eq(Expr::value(id.clone())));
	let _: String = crate::database::lock_order::scalar_one(
		&mut *locker,
		crate::database::lock_order::LockResource::ExecutionStagingClaims,
		vec![crate::database::lock_order::LockKey::Text(id.clone())],
		crate::database::lock_order::LockMode::Update,
		None,
		lock_query,
	)
	.await
	.unwrap();

	for action in [Take, Renew, Release] {
		let started = std::time::Instant::now();
		let res = super::staging_claims::apply_with(
			&rig.store,
			&first,
			action,
			60,
			std::time::Duration::from_millis(120),
		)
		.await
		.unwrap();
		assert!(res.is_none());
		assert!(started.elapsed() < std::time::Duration::from_secs(2));
	}

	locker.commit().await.unwrap();
	assert!(
		super::staging_claims::apply_with(
			&rig.store,
			&first,
			Release,
			60,
			std::time::Duration::from_secs(2),
		)
		.await
		.unwrap()
		.is_some()
	);
}
