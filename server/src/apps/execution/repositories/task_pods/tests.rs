use super::*;
use crate::apps::execution::test_database::{DatabaseFixture, database};
use aidash_application::scratch::space_base::SpaceBaseRepository;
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
			..below_minimum
		};
		let placed = place(&store, &mut tx, "acme", space, Uuid::new_v4(), &sized)
			.await
			.unwrap()
			.expect("an eight GiB Space fits this configured Task Pod");
		assert_eq!(placed.capacity, task_capacity);
		tx.rollback().await.unwrap();
	}
	let first_task = Uuid::new_v4();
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
		!renew(&mut *tx, a.fence.pod_id, 7, Utc::now(), true, None)
			.await
			.unwrap()
	);
	assert!(
		renew(&mut *tx, a.fence.pod_id, 1, Utc::now(), true, None)
			.await
			.unwrap()
	);
	assert!(
		!renew(
			&mut *tx,
			a.fence.pod_id,
			1,
			Utc::now(),
			false,
			Some(PodEnd::Stopped)
		)
		.await
		.unwrap()
	);
	tx.commit().await.unwrap();
	let resumed = allocate(first_task).await.unwrap();
	assert_eq!(resumed.layer_id, a.layer_id);
	assert_eq!(resumed.fence.task_generation.get(), 2);
	assert_eq!(resumed.fence.pod_generation.get(), 2);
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
	expand(&mut *tx, "acme", space, second_task, 21 << 30, 41 << 30)
		.await
		.unwrap();
	assert_eq!(
		existing(&mut *tx, space, second_task)
			.await
			.unwrap()
			.capacity
			.storage_bytes,
		21 << 30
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
	let too_small = ExecutionPodSettings {
		cpu: 1,
		cpu_millis: None,
		task_capacity: None,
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
}

#[rstest::rstest]
#[tokio::test]
async fn hand_over_clears_completed_participant_result_before_reopening(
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
	layer.result_parked = Some(false);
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

mod final_completion;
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
	let store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://staging-lease").unwrap(),
	)
	.await
	.unwrap();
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

/// Lease renewal and expiry touch Pods by id. They must first wait for the Space
/// lock that placement holds, otherwise a Pod row held here and a Space-wide row
/// lock held there form a cycle (#1459).
#[rstest::rstest]
#[tokio::test]
async fn lease_paths_take_the_space_lock_before_pod_rows(#[future] database: DatabaseFixture) {
	let db = database.await;
	let scope = db.tenant("acme").await;
	let store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://pod-lock-order").unwrap(),
	)
	.await
	.unwrap();
	let mut seed = store.control_pool.begin(&scope).await.unwrap();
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
	{
		let waiting = lock_pod_spaces(&mut *lease, &pods);
		tokio::pin!(waiting);
		// The Space lock is held, so the lease path must still be waiting. A slow
		// machine can only make this check pass more easily, never fail it.
		assert!(
			tokio::time::timeout(std::time::Duration::from_millis(300), &mut waiting)
				.await
				.is_err()
		);
		placement.commit().await.unwrap();
		waiting.await.unwrap();
	}
	lease.commit().await.unwrap();
}
mod stint_rebase;
mod wait_release;
