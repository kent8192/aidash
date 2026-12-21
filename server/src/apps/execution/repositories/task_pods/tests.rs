use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use aidash_application::scratch::space_base::SpaceBaseRepository;
use aidash_domain::scratch::lifecycle::{Observation, ObservationKind, PodEndReason};
use aidash_domain::{capabilities::Digest, nodes::DeploymentId};
use reinhardt::query::{
	Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};
use sha2::Digest as _;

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
	// A Pending queue item must give its slot to the next child after the
	// deadline: the Layer is stowed and its Pod drains.
	{
		let mut tx = store.control_pool.begin(&scope).await.unwrap();
		let mut pending = pod_report(&resumed, 2, started(false));
		pending.capacity = Some(Some(PodCapacityReport::Unschedulable));
		ingest(&mut tx, &resumed, &pending).await;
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
		let refusal = crate::apps::execution::repositories::operations::pods::capacity_wait(
			&mut tx, "acme", space, first_task, &settings, &policy, None,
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
		let fresh = Uuid::new_v4();
		assert!(
			place(&store, &mut tx, "acme", space, fresh, &settings)
				.await
				.unwrap()
				.is_none(),
			"a draining Pod still holds its room"
		);
		ingest(
			&mut tx,
			&resumed,
			&pod_report(&resumed, 2, gone(PodEndReason::Lost)),
		)
		.await;
		assert!(waits::take_returned(&mut tx, first_task).await.unwrap());
		assert!(
			place(&store, &mut tx, "acme", space, fresh, &settings)
				.await
				.unwrap()
				.is_some()
		);
		tx.rollback().await.unwrap();
	}
	// Apply snapshot facts as the poll does.
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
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
	assert!(
		place(&store, &mut tx, "acme", space, first_task, &settings)
			.await
			.unwrap()
			.is_none()
	);
	let pod = pod_row(&mut tx, pod_id).await;
	assert_eq!(pod.reservation_cpu_millis, Some(600));
	assert_eq!(pod.reservation_memory_bytes, Some(768 << 20));
	assert_eq!(pod.start_cpu_millis, Some(1000));
	assert_eq!(pod.start_memory_bytes, Some(2 << 30));

	report.observation = pod_report(&resumed, 2, started(true)).observation;
	report.capacity = Some(Some(PodCapacityReport::ResizeDeferred));
	ingest(&mut tx, &resumed, &report).await;
	assert!(
		place(&store, &mut tx, "acme", space, first_task, &settings)
			.await
			.unwrap()
			.is_none()
	);
	// A deferred resize holds new commands. Already started commands can
	// still observe their Pod.
	let wait_kind = |task: Uuid| {
		Query::select()
			.column("kind")
			.from("execution_task_capacity_waits")
			.and_where(Expr::col("task_id").eq(Expr::value(task)))
			.to_string(PostgresQueryBuilder)
	};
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
	assert!(
		place(&store, &mut tx, "acme", space, first_task, &settings)
			.await
			.unwrap()
			.is_none()
	);
	// Reports about the ended generation are stale and record nothing.
	let mut late = pod_report(&resumed, 2, started(false));
	late.capacity = Some(Some(PodCapacityReport::Evicted));
	ingest(&mut tx, &resumed, &late).await;
	assert!(
		!waits::blocks_placement(&mut tx, first_task, false, PlacementMode::Maintenance)
			.await
			.unwrap()
	);
	// The end was proved, so the room returns at once (a competitor fills
	// it below).
	let competing = Uuid::new_v4();
	assert!(!occupies(&pod));
	pod.next_placement_at = Some(Utc::now() - chrono::Duration::seconds(1));
	TaskPod::objects()
		.save_with_executor(&mut *tx, &pod)
		.await
		.unwrap();
	let replacement = place(&store, &mut tx, "acme", space, first_task, &settings)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(replacement.fence.pod_generation.get(), 3);
	assert_eq!(
		existing(&mut *tx, space, first_task).await.unwrap().fence,
		replacement.fence
	);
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
	crate::apps::execution::repositories::work_queue_signals::mark_work_queue_item(
		&mut tx, "acme", first_task,
	)
	.await
	.unwrap();
	let exhausted = async |tx: &mut crate::database::native::Transaction| {
		use crate::apps::execution::repositories::operations::pods::capacity_wait;
		capacity_wait(tx, "acme", space, first_task, &settings, &policy, None)
			.await
			.unwrap()
	};
	assert!(matches!(
		exhausted(&mut tx).await,
		Error::TaskPodCapacityPending(_)
	));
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
	assert!(matches!(exhausted(&mut tx).await, Error::Conflict(message)
		if message.contains("TASK_CAPACITY_EXHAUSTED") && message.contains("returns to its Work Queue")));
	assert!(
		waits::returned_reason(&mut tx, first_task)
			.await
			.unwrap()
			.is_some()
	);

	// The rest of this test uses the previous Stint.
	tx.rollback().await.unwrap();

	// Another Task can fill the Space during the delay after confirmed retirement.
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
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
			&settings,
			None,
			waits::WaitKind::Budget,
		)
		.await
		.unwrap()
	};
	assert!(
		place(&store, &mut tx, "acme", space, first_task, &settings)
			.await
			.unwrap()
			.is_none()
	);
	let delay = record(&mut tx).await;
	assert!(delay.reason.contains("backoff"));
	assert!(
		place(&store, &mut tx, "acme", space, competing, &settings)
			.await
			.unwrap()
			.is_some()
	);
	let mut retired = TaskPod::objects()
		.filter(TaskPod::field_id().eq(pod_id))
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
	assert!(
		place(&store, &mut tx, "acme", space, first_task, &settings)
			.await
			.unwrap()
			.is_none()
	);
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
	tx.rollback().await.unwrap();

	let expected: Digest = a.base_manifest.parse().unwrap();
	let other = Digest::from_bytes([1; 32]);
	assert!(
		store
			.publish("acme", space, Some(other), &SpaceBaseManifest::default())
			.await
			.is_err()
	);
	assert_eq!(
		store
			.publish("acme", space, Some(expected), &SpaceBaseManifest::default())
			.await
			.unwrap(),
		expected
	);

	let file = b"pinned file";
	let hash = Digest::from_bytes(sha2::Sha256::digest(file).into());
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	bases::store_content(
		&store,
		&mut tx,
		"acme",
		hash,
		file.len() as u64,
		Box::pin(std::io::Cursor::new(file)),
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let next = SpaceBaseManifest::new([("dir/file".to_string(), hash)].into()).unwrap();
	let next_digest = store
		.publish("acme", space, Some(expected), &next)
		.await
		.unwrap();
	// A detached child result pins content without advancing the Space Base.
	let private = SpaceBaseManifest::new([("child/file".to_owned(), hash)].into()).unwrap();
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let detached = bases::version(&store, &mut tx, "acme", space, &private, false)
		.await
		.unwrap();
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
		base(&store, &mut tx, "acme", space).await.unwrap().digest,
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
	assert!(
		expand(&mut tx, "acme", space, second_task, 21 << 30, 40 << 30)
			.await
			.is_err()
	);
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
	current_deadline(&store, &successor, true).await.unwrap();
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
			current_deadline(&store, &invalid, true).await,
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
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let placed = place(&store, &mut tx, "acme", space, old.id, &settings)
		.await
		.unwrap()
		.unwrap();
	let bytes = b"first completion";
	let digest = Digest::from_bytes(sha2::Sha256::digest(bytes).into());
	bases::store_content(
		&store,
		&mut tx,
		"acme",
		digest,
		bytes.len() as u64,
		Box::pin(std::io::Cursor::new(bytes)),
	)
	.await
	.unwrap();
	let result_version = bases::version(
		&store,
		&mut tx,
		"acme",
		space,
		&SpaceBaseManifest::new([("out.txt".into(), digest)].into()).unwrap(),
		false,
	)
	.await
	.unwrap();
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

/// Stow `layer` as the outbox and the Runner would: `Wait` drains an Active
/// Layer's Pod, the Pod stops, the copy of its upper (`files`) is saved in
/// the blob store and the volume goes. The Layer ends Stowed.
async fn stow(
	store: &Store,
	tx: &mut crate::database::native::Transaction,
	layer: Uuid,
	files: &[(&str, &[u8])],
) {
	use aidash_domain::scratch::lifecycle::Command;
	let now = Utc::now();
	let mut rows = lifecycle::load(tx, layer).await.unwrap().unwrap();
	if rows.layer.state == LayerState::Active.as_str() {
		lifecycle::apply(tx, layer, &Event::Wait, now)
			.await
			.unwrap()
			.unwrap();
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
	let gone = Event::Observed(Observation {
		pod_id: Some(pod.id),
		task_layer_id: Some(layer),
		pod_generation: generation(pod.generation),
		task_generation: generation(rows.layer.task_generation),
		observed_at: now,
		kind: ObservationKind::PodGone {
			uid: pod.uid.clone().unwrap_or_default(),
			reason: PodEndReason::Stopped,
		},
	});
	let gone = lifecycle::apply(tx, layer, &gone, now)
		.await
		.unwrap()
		.unwrap();
	let checkpoint = gone
		.step
		.commands
		.iter()
		.find_map(|c| match c {
			Command::TakeSnapshot { checkpoint, .. } => Some(*checkpoint),
			_ => None,
		})
		.expect("the Stow copy is taken once no sandbox writes");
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
	let uploaded = observe(
		Some(gone.step.slot.layer.task_generation),
		ObservationKind::SnapshotUploaded {
			checkpoint,
			digest: copy.digest.to_string(),
			bytes: copy.size,
		},
	);
	let mut step = lifecycle::apply(tx, layer, &uploaded, now)
		.await
		.unwrap()
		.unwrap()
		.step;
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
mod final_completion;
mod machines;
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

	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let first = place(&store, &mut tx, "acme", space, task.id, &settings)
		.await
		.unwrap()
		.unwrap();
	// wait_release stowed the Layer: its Pod and volume are gone, the copy
	// stays, and the Pod row stays for the next incarnation.
	ingest(
		&mut tx,
		&first,
		&pod_report(&first, first.fence.pod_generation.get(), started(true)),
	)
	.await;
	stow(&store, &mut tx, first.layer_id, &[]).await;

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
		.insert_with_executor(&mut *tx, &spare)
		.await
		.unwrap();

	// Resuming a released Layer must not claim the pooled Pod; it drains it instead.
	assert!(
		place(&store, &mut tx, "acme", space, task.id, &settings)
			.await
			.unwrap()
			.is_none()
	);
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
	let resumed = place(&store, &mut tx, "acme", space, task.id, &settings)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(resumed.layer_id, first.layer_id);
	assert!(resumed.fence.pod_generation > first.fence.pod_generation);
	assert_eq!(resumed.reservation, Some(reservation));
	tx.rollback().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn capacity_wait_with_live_preserves_evicted_and_retires_queue_item(
	#[future] database: DatabaseFixture,
) {
	use crate::apps::execution::repositories::operations::pods::capacity_wait_with_live;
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

	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let _holder_pod = place(&store, &mut tx, "acme", space, holder.id, &settings)
		.await
		.unwrap()
		.unwrap();
	crate::apps::execution::repositories::work_queue_signals::mark_work_queue_item(
		&mut tx, "acme", waiter.id,
	)
	.await
	.unwrap();
	let mut policy = crate::config::ScratchOperatorPolicy::default();
	policy.task_pods.capacity_wait_minutes = Some(1);
	let live_blocked = std::collections::HashSet::from([holder.id]);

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
	use crate::apps::execution::repositories::{
		operations::pods::capacity_wait, work_queue_signals,
	};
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

	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	work_queue_signals::mark_work_queue_item(&mut tx, "acme", worker.id)
		.await
		.unwrap();
	let _holder_pod = place(&store, &mut tx, "acme", space, holder.id, &settings)
		.await
		.unwrap()
		.unwrap();
	// Both volumes fill the Space. The worker has already used its Layer.
	let placed = place(&store, &mut tx, "acme", space, worker.id, &settings)
		.await
		.unwrap()
		.unwrap();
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
	let still_waiting = capacity_wait(&mut tx, "acme", space, worker.id, &settings, &policy, None)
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

#[rstest::rstest]
#[tokio::test]
async fn task_layer_file_stat_defers_checkpoint_pending_and_holds_unreadable_layers(
	#[future] database: DatabaseFixture,
) {
	use aidash_domain::capabilities::Digest;
	use sha2::{Digest as _, Sha256};

	let database = database.await;
	database.tenant("acme").await;
	let pool = database.connection.clone().into_postgres().unwrap();
	let mut store = Store::from_pool(
		pool,
		aidash_domain::nodes::DeploymentId::parse("aidash://journal").unwrap(),
	)
	.await
	.unwrap();
	let blobs = tempfile::tempdir().unwrap();
	let blob_store = std::sync::Arc::new(
		aidash_integrations::blob_store::LocalBlobStore::new(blobs.path()).unwrap(),
	);
	store.capabilities = store
		.capabilities
		.clone()
		.with_blob_store(blob_store.clone());
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let thread = store
		.create_thread(&scope, "alice", "Task layer stat regression")
		.await
		.unwrap();
	let space = thread.scratch_space_id;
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

	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let placed = place(&store, &mut tx, "acme", space, worker.id, &settings)
		.await
		.unwrap()
		.unwrap();
	let mut layer = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(placed.layer_id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();

	let body = b"transcribed page";
	let digest = Digest::from_bytes(Sha256::digest(body).into());
	bases::store_content_with(
		blob_store.as_ref(),
		&mut tx,
		"acme",
		digest,
		body.len() as u64,
		Box::pin(std::io::Cursor::new(body.to_vec())),
	)
	.await
	.unwrap();
	let mut files = std::collections::BTreeMap::new();
	files.insert("queues/pages/p1/part.md".to_owned(), digest);
	let manifest = aidash_domain::scratch::space_base::SpaceBaseManifest::new(files).unwrap();
	let version = bases::version_with(
		blob_store.as_ref(),
		&mut tx,
		"acme",
		space,
		&manifest,
		false,
	)
	.await
	.unwrap();

	// Fresh volume with no stint and no versions is genuinely Missing.
	layer.has_volume = true;
	layer.last_stint_id = None;
	layer.result_version_id = None;
	layer.retained_version_id = None;
	layer.patch_version_id = None;
	layer.inherited_version_id = None;
	layer.discarded = false;
	layer.discarded_at = None;
	layer.lost = false;
	layer.thread_deleted = false;
	layer.fold_pending = false;
	layer.state = LayerState::Active.as_str().to_owned();
	assert_eq!(
		view::task_layer_file_stat(&store, &mut tx, "acme", &layer, "queues/pages/p1/part.md")
			.await
			.unwrap(),
		view::TaskLayerFileLookup::Missing
	);

	// Broken stopped active layer: has volume and last_stint_id, but no
	// checkpoint row, command, or stint-end event -> Unavailable (never livelock Pending).
	let broken_stint_id = Uuid::new_v4();
	layer.last_stint_id = Some(broken_stint_id);
	assert_eq!(
		view::task_layer_file_stat(&store, &mut tx, "acme", &layer, "queues/pages/p1/part.md")
			.await
			.unwrap(),
		view::TaskLayerFileLookup::Unavailable
	);

	// Checkpoint pending: real pending checkpoint row defers in Active and Saving.
	let (stint_id, run_id, node): (Uuid, Uuid, String) = {
		use reinhardt::query::{
			Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
		};
		let node: String = crate::database::native::query_scalar(
			&Query::select()
				.column(Alias::new("node"))
				.from(Alias::new("threads"))
				.and_where(Expr::col("id").eq(Expr::value(thread.id)))
				.to_string(PostgresQueryBuilder),
		)
		.scalar_one(&mut *tx)
		.await
		.unwrap();
		let home = format!("aidash://test/{node}");
		let run_id = Uuid::new_v4();
		let (sql, values) = Query::insert()
			.into_table(Alias::new("task_executions"))
			.columns(
				[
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
				]
				.map(Alias::new),
			)
			.values_panic([
				Expr::value(run_id),
				Expr::value("acme"),
				Expr::value(worker.id),
				Expr::value(thread.id),
				Expr::value(node.clone()),
				Expr::value(home),
				Expr::value("agent"),
				Expr::value("1"),
				Expr::value("FAILED"),
				Expr::value("ACTIVE"),
				Expr::value(serde_json::json!({"data": {}, "state_version": 1})),
			])
			.build(PostgresQueryBuilder);
		tx.execute(&sql, reinhardt::db::orm::execution::convert_values(values))
			.await
			.unwrap();
		let stint_id = Uuid::new_v4();
		let now_stint = Utc::now();
		crate::database::native::query(
			&Query::insert()
				.into_table(Alias::new("stints"))
				.columns(
					[
						"id",
						"tenant",
						"run_id",
						"agent_id",
						"agent_version",
						"node",
						"started_at",
						"ended_at",
						"end_reason",
					]
					.map(Alias::new),
				)
				.values_panic::<_, reinhardt::query::Value>([
					stint_id.into(),
					"acme".into(),
					run_id.into(),
					"agent".into(),
					"1".into(),
					node.clone().into(),
					now_stint.into(),
					now_stint.into(),
					"stopped".into(),
				])
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		crate::database::native::query(
			&Query::delete()
				.from_table(Alias::new("execution_layer_stint_ends"))
				.and_where(Expr::col("layer_id").eq(Expr::value(layer.id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(&mut *tx)
		.await
		.unwrap();
		(stint_id, run_id, node)
	};
	let _ = (run_id, node);
	let pending_cp = crate::apps::execution::models::task_pods::LayerCheckpoint::build()
		.id(stint_id)
		.tenant("acme")
		.scratch_space_id(space)
		.layer(layer.id)
		.pod_id(None)
		.pod_generation(None)
		.task_generation(layer.task_generation)
		.ended_at(Utc::now())
		.retry_at(Some(Utc::now() + chrono::Duration::minutes(30)))
		.state(aidash_domain::scratch::lifecycle::CheckpointState::Pending.as_str())
		.digest(None)
		.kind("stint")
		.stint_id(Some(stint_id))
		.final_generation(None)
		.position(1)
		.requested(true)
		.attempts(0)
		.finish();
	crate::apps::execution::models::task_pods::LayerCheckpoint::objects()
		.insert_with_executor(&mut *tx, &pending_cp)
		.await
		.unwrap();
	layer.last_stint_id = Some(stint_id);
	for state in [LayerState::Active, LayerState::Saving] {
		layer.state = state.as_str().to_owned();
		let pending =
			view::task_layer_file_stat(&store, &mut tx, "acme", &layer, "queues/pages/p1/part.md")
				.await
				.unwrap();
		assert_eq!(
			pending,
			view::TaskLayerFileLookup::Pending,
			"checkpoint-pending layer in state {state:?} must return Pending"
		);
	}

	// Saved checkpoint with no pending transition: standalone task_layer_file_stat returns
	// Unavailable (never Pending / never reads tar inside TX), while classify_saved_copy +
	// read_saved_copy_files resolve tar members, uninstalled_patch, and inherited specials.
	let patch_body = b"from uninstalled patch";
	let patch_digest = Digest::from_bytes(Sha256::digest(patch_body).into());
	bases::store_content_with(
		blob_store.as_ref(),
		&mut tx,
		"acme",
		patch_digest,
		patch_body.len() as u64,
		Box::pin(std::io::Cursor::new(patch_body.to_vec())),
	)
	.await
	.unwrap();
	let patch_paths_bytes = serde_json::to_vec(&serde_json::json!({
		"queues/pages/p1/patched.md": patch_digest.to_string(),
	}))
	.unwrap();
	let patch_paths_digest = Digest::from_bytes(Sha256::digest(&patch_paths_bytes).into());
	bases::store_content_with(
		blob_store.as_ref(),
		&mut tx,
		"acme",
		patch_paths_digest,
		patch_paths_bytes.len() as u64,
		Box::pin(std::io::Cursor::new(patch_paths_bytes)),
	)
	.await
	.unwrap();
	let patch_manifest = aidash_domain::scratch::space_base::SpaceBaseManifest::new(
		std::collections::BTreeMap::from([("paths.json".to_owned(), patch_paths_digest)]),
	)
	.unwrap();
	let patch_version = bases::version_with(
		blob_store.as_ref(),
		&mut tx,
		"acme",
		space,
		&patch_manifest,
		false,
	)
	.await
	.unwrap();

	let inherited_layout_bytes = serde_json::to_vec(&serde_json::json!({
		"work/queues/pages/p1/inherited_link.md": {"kind": "symlink"},
	}))
	.unwrap();
	let inherited_layout_digest =
		Digest::from_bytes(Sha256::digest(&inherited_layout_bytes).into());
	bases::store_content_with(
		blob_store.as_ref(),
		&mut tx,
		"acme",
		inherited_layout_digest,
		inherited_layout_bytes.len() as u64,
		Box::pin(std::io::Cursor::new(inherited_layout_bytes)),
	)
	.await
	.unwrap();
	let inherited_manifest = aidash_domain::scratch::space_base::SpaceBaseManifest::new(
		std::collections::BTreeMap::from([("layout.json".to_owned(), inherited_layout_digest)]),
	)
	.unwrap();
	let inherited_version = bases::version_with(
		blob_store.as_ref(),
		&mut tx,
		"acme",
		space,
		&inherited_manifest,
		false,
	)
	.await
	.unwrap();

	let mut base_files = std::collections::BTreeMap::new();
	base_files.insert("queues/pages/p1/inherited_link.md".to_owned(), digest);
	base_files.insert("queues/pages/p1/base_only.md".to_owned(), digest);
	let base_manifest =
		aidash_domain::scratch::space_base::SpaceBaseManifest::new(base_files).unwrap();
	let base_version = bases::version_with(
		blob_store.as_ref(),
		&mut tx,
		"acme",
		space,
		&base_manifest,
		false,
	)
	.await
	.unwrap();

	let empty_tar = tar(&[]);
	let empty_tar_digest = Digest::from_bytes(Sha256::digest(&empty_tar).into());
	bases::store_content_with(
		blob_store.as_ref(),
		&mut tx,
		"acme",
		empty_tar_digest,
		empty_tar.len() as u64,
		Box::pin(std::io::Cursor::new(empty_tar)),
	)
	.await
	.unwrap();
	let mut saved_cp = pending_cp.clone();
	saved_cp.state = aidash_domain::scratch::lifecycle::CheckpointState::Saved
		.as_str()
		.to_owned();
	saved_cp.digest = Some(empty_tar_digest.to_string());
	saved_cp.requested = false;
	saved_cp.retry_at = None;
	crate::apps::execution::models::task_pods::LayerCheckpoint::objects()
		.save_with_executor(&mut *tx, &saved_cp)
		.await
		.unwrap();

	layer.state = LayerState::Active.as_str().to_owned();
	layer.base_version_id = base_version.id;
	layer.patch_version_id = Some(patch_version.id);
	layer.boot_patch = Some(reinhardt::db::orm::Json(serde_json::json!({
		"id": patch_version.id,
		"digest": patch_version.digest,
		"manifest_bytes": patch_version.manifest_bytes,
		"installed": false,
	})));
	layer.inherited_version_id = Some(inherited_version.id);
	layer.inherited_snapshot = Some(reinhardt::db::orm::Json(serde_json::json!({
		"id": inherited_version.id,
		"digest": inherited_version.digest,
		"manifest_bytes": inherited_version.manifest_bytes,
	})));
	assert_eq!(
		view::task_layer_file_stat(
			&store,
			&mut tx,
			"acme",
			&layer,
			"queues/pages/p1/patched.md"
		)
		.await
		.unwrap(),
		view::TaskLayerFileLookup::Unavailable
	);
	let plan = match view::classify_saved_copy(&mut tx, &layer).await.unwrap() {
		view::SavedCopyClassification::Ready(plan) => plan,
		other => panic!("expected Ready(plan), got {other:?}"),
	};
	let resolved = view::read_saved_copy_files(
		&store,
		&plan,
		&[
			"queues/pages/p1/patched.md".into(),
			"queues/pages/p1/inherited_link.md".into(),
			"queues/pages/p1/base_only.md".into(),
		],
	)
	.await
	.unwrap();
	assert_eq!(
		resolved["queues/pages/p1/patched.md"],
		view::TaskLayerFileLookup::Found {
			version: format!("{}:{patch_digest}", patch_version.id),
			sha256: patch_digest.to_string(),
			size: patch_body.len() as u64,
		}
	);
	assert_eq!(
		resolved["queues/pages/p1/inherited_link.md"],
		view::TaskLayerFileLookup::Missing
	);
	assert_eq!(
		resolved["queues/pages/p1/base_only.md"],
		view::TaskLayerFileLookup::Found {
			version: format!("{}:{digest}", base_version.id),
			sha256: digest.to_string(),
			size: body.len() as u64,
		}
	);

	// Corrupt checkpoint archive (bad tar header checksum) resolves to Unavailable
	// instead of crashing or looping Pending.
	let mut corrupt = vec![b'x'; 512];
	corrupt.resize(1536, 0);
	let corrupt_digest = Digest::from_bytes(Sha256::digest(&corrupt).into());
	bases::store_content_with(
		blob_store.as_ref(),
		&mut tx,
		"acme",
		corrupt_digest,
		corrupt.len() as u64,
		Box::pin(std::io::Cursor::new(corrupt)),
	)
	.await
	.unwrap();
	let mut corrupt_plan = plan;
	corrupt_plan.checkpoint_digest = corrupt_digest;
	assert_eq!(
		view::read_saved_copy_files(
			&store,
			&corrupt_plan,
			&["queues/pages/p1/patched.md".into()]
		)
		.await
		.unwrap()["queues/pages/p1/patched.md"],
		view::TaskLayerFileLookup::Unavailable
	);
	// Restore pending checkpoint for the remaining assertions below.
	crate::apps::execution::models::task_pods::LayerCheckpoint::objects()
		.save_with_executor(&mut *tx, &pending_cp)
		.await
		.unwrap();

	// Unreadable / discarded / unsaved / lost / deleted / released states stay Unavailable.
	layer.state = LayerState::Active.as_str().to_owned();
	let mut discarded = layer.clone();
	discarded.discarded = true;
	assert_eq!(
		view::task_layer_file_stat(
			&store,
			&mut tx,
			"acme",
			&discarded,
			"queues/pages/p1/part.md"
		)
		.await
		.unwrap(),
		view::TaskLayerFileLookup::Unavailable
	);
	let mut discarded_at = layer.clone();
	discarded_at.discarded_at = Some(Utc::now());
	assert_eq!(
		view::task_layer_file_stat(
			&store,
			&mut tx,
			"acme",
			&discarded_at,
			"queues/pages/p1/part.md"
		)
		.await
		.unwrap(),
		view::TaskLayerFileLookup::Unavailable
	);
	let mut unsaved = layer.clone();
	unsaved.state = LayerState::Unsaved.as_str().to_owned();
	assert_eq!(
		view::task_layer_file_stat(&store, &mut tx, "acme", &unsaved, "queues/pages/p1/part.md")
			.await
			.unwrap(),
		view::TaskLayerFileLookup::Unavailable
	);
	let mut lost = layer.clone();
	lost.lost = true;
	assert_eq!(
		view::task_layer_file_stat(&store, &mut tx, "acme", &lost, "queues/pages/p1/part.md")
			.await
			.unwrap(),
		view::TaskLayerFileLookup::Unavailable
	);
	let mut released = layer.clone();
	released.state = LayerState::Released.as_str().to_owned();
	assert_eq!(
		view::task_layer_file_stat(
			&store,
			&mut tx,
			"acme",
			&released,
			"queues/pages/p1/part.md"
		)
		.await
		.unwrap(),
		view::TaskLayerFileLookup::Unavailable
	);
	let mut deleted = layer.clone();
	deleted.thread_deleted = true;
	assert_eq!(
		view::task_layer_file_stat(&store, &mut tx, "acme", &deleted, "queues/pages/p1/part.md")
			.await
			.unwrap(),
		view::TaskLayerFileLookup::Unavailable
	);

	// Stale retained version while fold_pending must defer rather than serve old bytes.
	let mut fold_pending = layer.clone();
	fold_pending.fold_pending = true;
	fold_pending.retained_version_id = Some(version.id);
	let deferred = view::task_layer_file_stat(
		&store,
		&mut tx,
		"acme",
		&fold_pending,
		"queues/pages/p1/part.md",
	)
	.await
	.unwrap();
	assert_eq!(
		deferred,
		view::TaskLayerFileLookup::Pending,
		"fold_pending layer must return Pending instead of serving stale retained version"
	);

	// Once result_version_id commits, file metadata is Found.
	layer.result_version_id = Some(version.id);
	assert_eq!(
		view::task_layer_file_stat(&store, &mut tx, "acme", &layer, "queues/pages/p1/part.md")
			.await
			.unwrap(),
		view::TaskLayerFileLookup::Found {
			version: format!("{}:{digest}", version.id),
			sha256: digest.to_string(),
			size: body.len() as u64,
		}
	);
	tx.rollback().await.unwrap();
}
