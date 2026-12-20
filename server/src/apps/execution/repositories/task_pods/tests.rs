use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use aidash_application::scratch::space_base::SpaceBaseRepository;
use aidash_domain::{capabilities::Digest, nodes::DeploymentId};
use reinhardt::query::{
	Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};
use sha2::Digest as _;

async fn renew(
	tx: &mut crate::database::native::Transaction,
	report: &Renewal,
	now: DateTime<Utc>,
) -> Result<bool> {
	Ok(renew_confirmation(tx, report, now).await?.is_some())
}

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
	let mut task = final_completion::running(&store, &scope, thread.id, None).await;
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
	assert!(
		!renew(
			&mut tx,
			&Renewal {
				pod_id: a.fence.pod_id,
				generation: 7,
				..Default::default()
			},
			Utc::now()
		)
		.await
		.unwrap()
	);
	assert!(
		renew(
			&mut tx,
			&Renewal {
				pod_id: a.fence.pod_id,
				generation: 1,
				ready: true,
				..Default::default()
			},
			Utc::now()
		)
		.await
		.unwrap()
	);
	assert!(
		!renew(
			&mut tx,
			&Renewal {
				pod_id: a.fence.pod_id,
				generation: 1,
				ready: false,
				ended: Some(PodEnd::Stopped),
				..Default::default()
			},
			Utc::now()
		)
		.await
		.unwrap()
	);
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
	// Cancellation before the capacity deadline also fences a Pending Pod.
	{
		let mut tx = store.control_pool.begin(&scope).await.unwrap();
		task.status = aidash_domain::TaskStatus::Cancelled;
		stint::park_pending(&mut tx, &task).await.unwrap();
		let stale = Renewal {
			pod_id: resumed.fence.pod_id,
			generation: 2,
			..Default::default()
		};
		assert!(!renew(&mut tx, &stale, Utc::now()).await.unwrap());
		tx.rollback().await.unwrap();
	}
	// A Pending queue item must give its slot to the next child after the
	// deadline, even if the Runner keeps sending its original renewal.
	{
		let mut tx = store.control_pool.begin(&scope).await.unwrap();
		let mut pending = Renewal {
			pod_id: resumed.fence.pod_id,
			generation: 2,
			capacity: Some(PodCapacityReport::Unschedulable),
			..Default::default()
		};
		assert!(renew(&mut tx, &pending, Utc::now()).await.unwrap());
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
		assert!(!renew(&mut tx, &pending, Utc::now()).await.unwrap());
		let fresh = Uuid::new_v4();
		assert!(
			place(&store, &mut tx, "acme", space, fresh, &settings)
				.await
				.unwrap()
				.is_none()
		);
		pending.ended = Some(PodEnd::Lost);
		pending.gone = true;
		pending.capacity = None;
		assert!(!renew(&mut tx, &pending, Utc::now()).await.unwrap());
		assert!(waits::take_returned(&mut tx, first_task).await.unwrap());
		assert!(
			place(&store, &mut tx, "acme", space, fresh, &settings)
				.await
				.unwrap()
				.is_some()
		);
		tx.rollback().await.unwrap();
	}
	// Lose the confirmation, then replay a later publish without the Runner cache.
	{
		let mut tx = store.control_pool.begin(&scope).await.unwrap();
		let now = Utc::now();
		let first = now.timestamp() - 3600;
		let mut report: Renewal = serde_json::from_value(serde_json::json!({
			"pod_id": resumed.fence.pod_id, "generation": 2, "ready": true,
			"base": {
				"pod_uid": Uuid::new_v4(), "base_digest": format!("sha256:{}", "a".repeat(64)),
				"compatible": true, "update_pending": true, "first_update_detected_at": first,
				"live_processes": [{"operation_id": Uuid::new_v4(), "background": true,
					"deadline": now.timestamp() + 100}]
			}
		}))
		.unwrap();
		let reply = renew_confirmation(&mut tx, &report, now)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(reply["base_update"]["replace"], false);
		report.base.as_mut().unwrap().first_update_detected_at = None;
		let replay = renew_confirmation(&mut tx, &report, now)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(replay["base_update"]["update_deadline"], first + 86400);
		report.base.as_mut().unwrap().compatible = false;
		let urgent = renew_confirmation(&mut tx, &report, now)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(urgent["base_update"]["replace"], true);
		tx.rollback().await.unwrap();
	}
	// Apply reports in the exact wire shape sent by the Runner.
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let pod_id = resumed.fence.pod_id;
	let mut report: Renewal = serde_json::from_value(serde_json::json!({
		"pod_id": pod_id, "generation": 2, "ready": false,
		"reservation": {"cpu_millis": 600, "memory_bytes": 805306368},
		"capacity": "unschedulable",
	}))
	.unwrap();
	assert!(renew(&mut tx, &report, Utc::now()).await.unwrap());
	assert!(
		waits::blocks_placement(&mut tx, first_task, true)
			.await
			.unwrap()
	);
	assert!(
		place(&store, &mut tx, "acme", space, first_task, &settings)
			.await
			.unwrap()
			.is_none()
	);
	let pod = TaskPod::objects()
		.filter(TaskPod::field_id().eq(pod_id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert_eq!(pod.reservation_cpu_millis, Some(600));
	assert_eq!(pod.reservation_memory_bytes, Some(768 << 20));
	assert_eq!(pod.start_cpu_millis, Some(1000));
	assert_eq!(pod.start_memory_bytes, Some(2 << 30));

	report.capacity = Some(PodCapacityReport::ResizeDeferred);
	report.ready = true;
	assert!(renew(&mut tx, &report, Utc::now()).await.unwrap());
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
	report.capacity = None;
	assert!(renew(&mut tx, &report, Utc::now()).await.unwrap());
	assert_eq!(
		crate::database::native::query_scalar::<String>(&wait_kind(first_task))
			.scalar_optional(&mut *tx)
			.await
			.unwrap(),
		None
	);

	report.ready = false;
	report.ended = Some(PodEnd::StartupFailed);
	assert!(!renew(&mut tx, &report, Utc::now()).await.unwrap());
	let mut pod = TaskPod::objects()
		.filter(TaskPod::field_id().eq(pod_id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert_eq!(pod.state, "lost");
	assert_eq!(pod.generation, 3);
	assert_eq!(pod.placement_backoff_ms, 10_000);
	assert!(
		place(&store, &mut tx, "acme", space, first_task, &settings)
			.await
			.unwrap()
			.is_none()
	);
	let smaller = ExecutionPodSettings {
		task_reservation: Default::default(),
		..settings.clone()
	};
	let competing = Uuid::new_v4();
	pod.next_placement_at = Some(Utc::now() - chrono::Duration::seconds(1));
	TaskPod::objects()
		.save_with_executor(&mut *tx, &pod)
		.await
		.unwrap();
	assert!(
		place(&store, &mut tx, "acme", space, first_task, &smaller)
			.await
			.unwrap()
			.is_none()
	);
	assert!(
		place(&store, &mut tx, "acme", space, competing, &smaller)
			.await
			.unwrap()
			.is_none()
	);
	// An eviction can arrive after the lease has already been fenced.
	report.ended = Some(PodEnd::Lost);
	report.capacity = Some(PodCapacityReport::Evicted);
	assert!(!renew(&mut tx, &report, Utc::now()).await.unwrap());
	assert!(
		place(&store, &mut tx, "acme", space, first_task, &settings)
			.await
			.unwrap()
			.is_none()
	);
	let mut gone: Renewal = serde_json::from_value(serde_json::json!({
		"pod_id": pod_id, "generation": 1, "ended": "lost", "gone": true,
	}))
	.unwrap();
	assert!(!renew(&mut tx, &gone, Utc::now()).await.unwrap());
	assert!(
		waits::blocks_placement(&mut tx, first_task, false)
			.await
			.unwrap()
	);
	gone.generation = 2;
	assert!(!renew(&mut tx, &gone, Utc::now()).await.unwrap());
	assert!(
		!waits::blocks_placement(&mut tx, first_task, false)
			.await
			.unwrap()
	);
	let gone_pod = TaskPod::objects()
		.filter(TaskPod::field_id().eq(pod_id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert!(gone_pod.gone_at.is_some());
	assert!(!occupies(&gone_pod, Utc::now()));
	let replacement = place(&store, &mut tx, "acme", space, first_task, &settings)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(replacement.fence.pod_generation.get(), 3);
	assert!(!renew(&mut tx, &gone, Utc::now()).await.unwrap());
	assert_eq!(
		existing(&mut *tx, space, first_task).await.unwrap().fence,
		replacement.fence
	);
	report.generation = 3;
	assert!(!renew(&mut tx, &report, Utc::now()).await.unwrap());
	let evicted = TaskPod::objects()
		.filter(TaskPod::field_id().eq(pod_id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	assert_eq!(evicted.state, "lost");
	assert_eq!(evicted.placement_backoff_ms, 20_000);
	assert!(
		waits::blocks_placement(&mut tx, first_task, false)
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
	renew(&mut tx, &gone, Utc::now()).await.unwrap();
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
		expand(&mut *tx, "acme", space, second_task, 21 << 30, 40 << 30)
			.await
			.is_err()
	);
	// Space capacity cannot override a Layer's own 20 GiB ceiling.
	assert!(matches!(
		expand(&mut *tx, "acme", space, second_task, 21 << 30, 41 << 30).await,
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
		.gone_at(None)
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
	let mut retained = TaskPod::objects()
		.filter(TaskPod::field_id().eq(spare))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	end_incarnation(&mut *tx, &mut retained, "stopped")
		.await
		.unwrap();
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
	assert_eq!(pod.state, "lost");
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
		stint::park_pending(&mut tx, &item).await.unwrap();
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

mod adaptive_storage;
mod final_completion;
mod lease_isolation;
mod retry;
mod unsaved_layers;

#[rstest::rstest]
#[tokio::test]
async fn staging_extends_a_live_provisioning_lease_and_never_revives_a_lapsed_one(
	#[future] database: DatabaseFixture,
) {
	use aidash_application::scratch::space_base::TaskPodDirectory as _;
	let db = database.await;
	let scope = db.tenant("acme").await;
	let mut store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://staging-lease").unwrap(),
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
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let placed = place(&store, &mut tx, "acme", space, Uuid::new_v4(), &settings)
		.await
		.unwrap()
		.expect("one Task Pod fits");
	tx.commit().await.unwrap();
	let set_lease = async |lease: Option<DateTime<Utc>>| {
		let mut tx = store.control_pool.begin(&scope).await.unwrap();
		let mut pod = TaskPod::objects()
			.filter(TaskPod::field_id().eq(placed.fence.pod_id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		pod.state = "provisioning".into();
		pod.lease_expires_at = lease;
		TaskPod::objects()
			.save_with_executor(&mut *tx, &pod)
			.await
			.unwrap();
		tx.commit().await.unwrap();
	};
	let lease = async || {
		let mut tx = store.control_pool.begin(&scope).await.unwrap();
		let pod = TaskPod::objects()
			.filter(TaskPod::field_id().eq(placed.fence.pod_id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		tx.commit().await.unwrap();
		pod.lease_expires_at
	};
	// Postgres keeps microseconds, so compare at that precision.
	let micros =
		|at: DateTime<Utc>| DateTime::from_timestamp_micros(at.timestamp_micros()).unwrap();
	let soon = micros(Utc::now() + chrono::Duration::seconds(3));
	set_lease(Some(soon)).await;
	store.extend_staging_leases(space).await.unwrap();
	assert!(lease().await.unwrap() > soon + chrono::Duration::seconds(20));
	let lapsed = micros(Utc::now() - chrono::Duration::seconds(5));
	set_lease(Some(lapsed)).await;
	store.extend_staging_leases(space).await.unwrap();
	assert_eq!(lease().await, Some(lapsed));
	// Another Space's Pods are not touched.
	set_lease(Some(soon)).await;
	store.extend_staging_leases(Uuid::new_v4()).await.unwrap();
	assert_eq!(lease().await, Some(soon));
}

/// A contended Space is excluded before expiry takes any row locks (#1459).
#[rstest::rstest]
#[tokio::test]
async fn expiry_pass_skips_busy_spaces_before_locking_pod_rows(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let scope = db.tenant("acme").await;
	let store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://pod-lock-order").unwrap(),
	)
	.await
	.unwrap();
	let mut seed = store.control_pool.begin(&scope).await.unwrap();
	// Pods reference a real Scratch Space; use the Tenant's default one.
	let space = crate::database::native::query_scalar::<Uuid>(
		&Query::select()
			.column("id")
			.from("scratch_spaces")
			.and_where(Expr::col("is_default").eq(true))
			.to_string(PostgresQueryBuilder),
	)
	.scalar_one(&mut *seed)
	.await
	.unwrap();
	let pod = TaskPod::build()
		.id(Uuid::new_v4())
		.tenant("acme".to_owned())
		.scratch_space_id(space)
		.layer_id(None)
		.task_id(None)
		.generation(1)
		.state("provisioning".to_owned())
		.image("host/image".to_owned())
		.cpu_millis(1000)
		.memory_bytes(1 << 30)
		.storage_bytes(20 << 30)
		.start_cpu_millis(Some(250))
		.floor_cpu_millis(None)
		.start_memory_bytes(Some(512 << 20))
		.floor_memory_bytes(None)
		.reservation_cpu_millis(Some(250))
		.reservation_memory_bytes(Some(512 << 20))
		.ready_since(None)
		.base_update(None)
		.placement_backoff_ms(0)
		.next_placement_at(None)
		.gone_at(None)
		.lease_expires_at(Some(Utc::now()))
		.last_active_at(Utc::now())
		.finish();
	TaskPod::objects()
		.insert_with_executor(&mut *seed, &pod)
		.await
		.unwrap();
	seed.commit().await.unwrap();

	let mut placement = store.control_pool.begin(&scope).await.unwrap();
	lock_space(&mut *placement, "acme", space).await.unwrap();
	let mut lease = store.control_pool.begin(&scope).await.unwrap();
	let pods = [pod];
	let skipped = tokio::time::timeout(
		std::time::Duration::from_secs(5),
		lock_pod_spaces(&mut *lease, &pods),
	)
	.await
	.unwrap()
	.unwrap();
	assert!(skipped.is_empty());
	placement.commit().await.unwrap();
	let locked = lock_pod_spaces(&mut *lease, &pods).await.unwrap();
	assert!(locked.contains(&pods[0].id));
	lease.commit().await.unwrap();
}
mod stint_rebase;
mod wait_release;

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
		.gone_at(None)
		.lease_expires_at(None)
		.last_active_at(Utc::now())
		.finish()
}

#[test]
fn the_budget_counts_the_start_reservation_and_a_lost_pod_for_six_minutes() {
	let now = Utc::now();
	let live = reservation_pod("running", 250, 512 << 20);
	let stopped = reservation_pod("stopped", 1000, 2 << 30);
	let mut lost = reservation_pod("lost", 500, 1 << 30);
	lost.last_active_at = now - chrono::Duration::minutes(1);
	let mut gone = reservation_pod("lost", 750, 3 << 30);
	gone.last_active_at = now - chrono::Duration::minutes(1);
	gone.gone_at = Some(now);
	let mut expired = reservation_pod("lost", 400, 2 << 30);
	expired.last_active_at = now - chrono::Duration::minutes(7);

	assert!(!occupies(&stopped, now));
	assert!(!occupies(&gone, now));
	assert!(!occupies(&expired, now));
	let used = occupied(&[live, stopped, lost, gone, expired], now);
	assert_eq!(used.cpu_millis, 250 + 500);
	assert_eq!(used.memory_bytes, (512 << 20) + (1 << 30));
	// Every row keeps its storage, stopped and lost included.
	assert_eq!(used.storage_bytes, 5 * (20 << 30));
}

#[test]
fn a_smaller_replacement_and_competitor_must_wait_for_lost_capacity() {
	let now = Utc::now();
	let mut lost = reservation_pod("lost", 500, 1 << 30);
	lost.last_active_at = now;
	let budget = PodCapacity {
		cpu_millis: 1000,
		memory_bytes: 1 << 30,
		storage_bytes: 40 << 30,
	};
	let smaller = reservation(&reservation_pod("running", 250, 512 << 20));
	let pods = [lost];
	assert!(!budget.can_place(occupied(&pods, now), smaller));
	assert!(budget.can_place(occupied(&pods, now + LOST_BUDGET_WINDOW), smaller));
}

#[test]
fn backoff_starts_at_ten_seconds_doubles_and_caps_at_five_minutes() {
	assert_eq!(next_backoff(0), 10_000);
	assert_eq!(next_backoff(10_000), 20_000);
	assert_eq!(next_backoff(40_000), 80_000);
	assert_eq!(next_backoff(200_000), 300_000);
	assert_eq!(next_backoff(300_000), 300_000);
}

#[test]
fn every_renewal_field_the_runner_sends_parses() {
	let pod = Uuid::new_v4();
	let batch: RenewalBatch = serde_json::from_value(serde_json::json!({
		"observed_at": 1,
		"warm_pool_size": 2,
		"pods": [
			{"pod_id": pod, "generation": 3, "ready": true,
			 "reservation": {"cpu_millis": 250, "memory_bytes": 536870912}},
			{"pod_id": pod, "generation": 3, "ready": false,
			 "capacity": "unschedulable"},
			{"pod_id": pod, "generation": 3, "ready": false,
			 "capacity": "resize_deferred"},
			{"pod_id": pod, "generation": 3, "ready": false,
			 "ended": "lost", "capacity": "evicted"},
			{"pod_id": pod, "generation": 3, "ready": false,
			 "ended": "startup_failed"},
			{"pod_id": pod, "generation": 3, "ready": false,
			 "ended": "stopped", "gone": true},
			{"pod_id": pod, "generation": 3}
		]
	}))
	.unwrap();
	let pods = batch.pods;
	assert_eq!(pods[0].reservation.unwrap().cpu_millis, 250);
	assert_eq!(pods[0].reservation.unwrap().memory_bytes, 512 << 20);
	assert_eq!(pods[1].capacity, Some(PodCapacityReport::Unschedulable));
	assert_eq!(pods[2].capacity, Some(PodCapacityReport::ResizeDeferred));
	assert_eq!(pods[3].ended, Some(PodEnd::Lost));
	assert_eq!(pods[3].capacity, Some(PodCapacityReport::Evicted));
	assert_eq!(pods[4].ended, Some(PodEnd::StartupFailed));
	assert!(pods[5].gone && pods[5].ended == Some(PodEnd::Stopped));
	assert!(pods[6].ended.is_none() && pods[6].capacity.is_none() && !pods[6].gone);
	// The lowercase spelling of the variant is not the wire value.
	assert!(serde_json::from_value::<PodEnd>(serde_json::json!("startupfailed")).is_err());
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
	// Simulate wait_release freeing the Pod/PVC while preserving the released TaskLayer.
	let mut layer = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(first.layer_id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	layer.released_at = Some(Utc::now());
	TaskLayer::objects()
		.save_with_executor(&mut *tx, &layer)
		.await
		.unwrap();
	TaskPod::objects()
		.delete_with_executor(&mut *tx, first.fence.pod_id)
		.await
		.unwrap();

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
		.gone_at(None)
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
	assert!(drained.lease_expires_at.is_none());

	TaskPod::objects()
		.delete_with_executor(&mut *tx, spare.id)
		.await
		.unwrap();
	let resumed = place(&store, &mut tx, "acme", space, task.id, &settings)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(resumed.layer_id, first.layer_id);
	assert_ne!(resumed.fence.pod_id, first.fence.pod_id);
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
		!waits::blocks_placement(&mut tx, worker.id, true)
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

#[test]
fn runner_response_fixture() {
	let cases: serde_json::Value = serde_json::from_str(include_str!(concat!(
		env!("CARGO_MANIFEST_DIR"),
		"/../runner/fixtures/runner-responses.json"
	)))
	.unwrap();
	let case = cases
		.as_array()
		.unwrap()
		.iter()
		.find(|v| v["path"] == "/v3/task-pods/leases")
		.unwrap();
	let reply: RenewalBatch = serde_json::from_str(case["wire"].as_str().unwrap()).unwrap();
	assert_eq!(reply.observed_at, 1800000000);
	assert!(reply.pods[0].ready);
	assert_eq!(reply.pods[0].generation, 1);
}
