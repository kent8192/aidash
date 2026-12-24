use super::*;
use crate::apps::execution::models::task_pods::TaskLayerCommand;
use crate::database::test_root;
use aidash_application::ports::capabilities::runner::RunnerTransport;
use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Runner {
	layers: Mutex<Vec<Value>>,
}

#[async_trait::async_trait]
impl RunnerTransport for Runner {
	async fn request(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		method: &str,
		path: &str,
		_body: Option<&Value>,
	) -> aidash_application::Result<Value> {
		match (method, path) {
			("GET", "/v2/storage-capacity") => Ok(json!({
				"adaptive":true,"unit_bytes":1_u64<<30,"minimum_bytes":1_u64<<30,
				"largest_free_bytes":4_u64<<30,"layers":self.layers.lock().unwrap().clone(),
			})),
			_ => panic!("unexpected Runner call {method} {path}"),
		}
	}
}

async fn setup(db: &DatabaseFixture) -> (Store, tempfile::TempDir) {
	let mut store = Store::from_pool(
		db.connection.clone().into_postgres().unwrap(),
		DeploymentId::parse("aidash://layer-storage").unwrap(),
	)
	.await
	.unwrap();
	let root = tempfile::tempdir().unwrap();
	store.capabilities = store.capabilities.clone().with_blob_store(Arc::new(
		aidash_integrations::blob_store::LocalBlobStore::new(root.path()).unwrap(),
	));
	Arc::make_mut(&mut store.capabilities.0).runner = Some(
		serde_json::from_value(json!({
			"image":format!("host/image@sha256:{}", "a".repeat(64)),
			"endpoint":"https://adaptive-storage.invalid","namespace":"sandbox","runtime_class":"gvisor"
		}))
		.unwrap(),
	);
	(store, root)
}

async fn start(
	db: &DatabaseFixture,
	store: &Store,
	tenant: &str,
	runner: &Runner,
) -> (Uuid, Uuid, TaskPlacement) {
	db.tenant(tenant).await;
	let scope = crate::tenant_roots::tenant_scope(store, tenant).await;
	let thread = store
		.create_thread(&scope, "alice", "Adaptive storage")
		.await
		.unwrap();
	let task = final_completion::running(store, &scope, thread.id, None).await;
	let space = thread.scratch_space_id;
	let image = store.capabilities.0.runner.as_ref().unwrap().image.clone();
	let settings = ExecutionPodSettings {
		fallback_images: Vec::new(),
		command_slots: 8,
		scratch_space_id: space.to_string(),
		image,
		cpu: 1,
		cpu_millis: None,
		task_capacity: None,
		task_reservation: Default::default(),
		memory_bytes: 2 << 30,
		capacity_bytes: 4 << 30,
		docker_enabled: false,
		tenant_id: Some(tenant.into()),
	};
	cluster::observe(
		store,
		std::time::Instant::now(),
		&crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| {
				runner
					.request(outside, "GET", "/v2/storage-capacity", None)
					.await
			},
		))
		.await
		.unwrap(),
	);
	test_root(async |outside| ensure_base(outside, store, tenant, space).await).await;
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let placed = place(store, &mut tx, tenant, space, task.id, &settings)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(placed.capacity.storage_bytes, 2 << 30);
	// Only a running Pod with a lease is reconciled.
	let generation = placed.fence.pod_generation.get();
	super::ingest(
		&mut tx,
		&placed,
		&super::pod_report(&placed, generation, super::started(true)),
	)
	.await;
	// The Runner's poll renews the 30-second lease while the Pod runs; hold
	// it for the length of the test instead.
	let mut pod = super::pod_row(&mut tx, placed.fence.pod_id).await;
	pod.lease_expires_at = Some(Utc::now() + chrono::Duration::hours(1));
	TaskPod::objects()
		.save_with_executor(&mut *tx, &pod)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	(space, task.id, placed)
}

/// The growth targets the outbox holds, oldest first, by Task Layer. The
/// outbox sends them to `/v3/task-pods/expand` after the reservation commits.
async fn expansions(store: &Store) -> Vec<(Uuid, u64)> {
	let mut tx = store
		.pool
		.begin(&TenancyScope::Deployment(
			DeploymentScopeReason::CapabilityMaintenance,
		))
		.await
		.unwrap();
	let mut rows = TaskLayerCommand::objects()
		.filter(TaskLayerCommand::field_id().is_not_null())
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	rows.sort_by_key(|row| row.created_at);
	rows.into_iter()
		.filter_map(|row| {
			let target = row.command.0["ExpandVolume"]["target"].as_u64()?;
			Some((row.layer_id?, target))
		})
		.collect()
}

#[rstest::rstest]
#[tokio::test]
async fn small_start_reserves_once_and_waits_for_the_mount_before_resuming(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (store, _root) = setup(&db).await;
	let runner = Runner::default();
	let policy = crate::config::ScratchOperatorPolicy::default();
	let poll = async || {
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| storage::reconcile::poll(outside, &store, &runner, &policy).await,
		))
		.await
		.unwrap()
	};
	let (space, task, placed) = start(&db, &store, "acme", &runner).await;
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let get = async || {
		let mut tx = store.control_pool.begin(&scope).await.unwrap();
		let layer = TaskLayer::objects()
			.filter(TaskLayer::field_id().eq(placed.layer_id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		let binding = existing(&mut *tx, space, task).await.unwrap();
		assert_eq!(binding.fence, placed.fence);
		assert_eq!(binding.capacity.storage_bytes, layer.storage_bytes as u64);
		tx.commit().await.unwrap();
		layer
	};
	// A reading counts only while it is at most 30 seconds old when the poll
	// reads it, so each one is `age` seconds old now, not at the test start.
	let report = |age: i64, requested: u64, provisioned: u64, capacity: u64| {
		let now = Utc::now().timestamp();
		*runner.layers.lock().unwrap() = vec![json!({
			"pod_id":placed.fence.pod_id,"generation":placed.fence.pod_generation,
			"layer_id":placed.layer_id,"claim_uid":"same-claim","pool_id":"same-pool",
			"free_bytes":4_u64<<30,"observed_at":now-age,"capacity_bytes":capacity<<20,
			"used_bytes":1500_u64<<20,"available_bytes":(capacity-1520)<<20,
			"requested_bytes":requested<<30,"provisioned_bytes":provisioned<<30,
		})]
	};
	assert_eq!(get().await.storage_ceiling_bytes, Some(20 << 30));
	report(20, 2, 2, 1950);
	poll().await;
	assert_eq!(get().await.pending_bytes, Some(1 << 30));
	assert!(
		test_root(async |outside| storage::write_hold(outside, &store, "acme", task).await)
			.await
			.unwrap()
			.is_some()
	);
	report(15, 3, 3, 1950);
	poll().await;
	assert_eq!(get().await.pending_bytes, Some(1 << 30));
	report(10, 3, 3, 2950);
	poll().await;
	assert!(get().await.pending_bytes.is_none());
	assert!(
		test_root(async |outside| storage::write_hold(outside, &store, "acme", task).await)
			.await
			.unwrap()
			.is_some()
	);
	poll().await; // A duplicate is not a second reading.
	assert!(
		test_root(async |outside| storage::write_hold(outside, &store, "acme", task).await)
			.await
			.unwrap()
			.is_some()
	);
	// A Pod without a live lease is never reconciled, so its hold cannot clear.
	// It must not block the writer that places the replacement Pod.
	let set_lease = async |at: Option<chrono::DateTime<Utc>>| {
		let mut tx = store.control_pool.begin(&scope).await.unwrap();
		let mut pod = TaskPod::objects()
			.filter(TaskPod::field_id().eq(placed.fence.pod_id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		let prior = pod.lease_expires_at;
		pod.lease_expires_at = at;
		TaskPod::objects()
			.save_with_executor(&mut *tx, &pod)
			.await
			.unwrap();
		tx.commit().await.unwrap();
		prior
	};
	let lease = set_lease(Some(Utc::now() - chrono::Duration::seconds(1))).await;
	assert!(
		test_root(async |outside| storage::write_hold(outside, &store, "acme", task).await)
			.await
			.unwrap()
			.is_none()
	);
	set_lease(lease).await;
	assert!(
		test_root(async |outside| storage::write_hold(outside, &store, "acme", task).await)
			.await
			.unwrap()
			.is_some()
	);
	// The hold lifts after ten recovered seconds on the server's clock: the
	// Layer machine times it from the first recovered sample it applied.
	tokio::time::sleep(std::time::Duration::from_secs(10)).await;
	report(0, 3, 3, 2950);
	poll().await;
	assert!(
		test_root(async |outside| storage::write_hold(outside, &store, "acme", task).await)
			.await
			.unwrap()
			.is_none()
	);
	assert_eq!(get().await.storage_bytes, 3 << 30);
	assert_eq!(expansions(&store).await, [(placed.layer_id, 3_u64 << 30)]);
}

#[rstest::rstest]
#[tokio::test]
async fn competing_spaces_share_pool_slots_and_charge_each_increment_once(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (store, _root) = setup(&db).await;
	let runner = Runner::default();
	// The first pool has spare bytes but only two slots. The second has
	// spare slots but only one GiB. Supply the least urgent requests first.
	let mut placements = Vec::new();
	for (tenant, pool, free, available) in [
		("acme", "north", 4_u64, 400_u64),
		("bravo", "south", 1, 350),
		("cedar", "north", 4, 300),
		("delta", "south", 1, 250),
		("elm", "north", 4, 200),
	] {
		let (_, _, p) = start(&db, &store, tenant, &runner).await;
		placements.push((p, pool, free, available));
	}
	let now = Utc::now().timestamp();
	*runner.layers.lock().unwrap() = placements
		.iter()
		.map(|(p, pool, free, available)| {
			json!({
				"pod_id":p.fence.pod_id,"generation":p.fence.pod_generation,
				"layer_id":p.layer_id,"claim_uid":p.layer_id.to_string(),"pool_id":pool,
				"free_bytes":(*free)<<30,"observed_at":now,"capacity_bytes":1950_u64<<20,
				"used_bytes":(1900_u64-*available)<<20,"available_bytes":(*available)<<20,
				"requested_bytes":2_u64<<30,"provisioned_bytes":2_u64<<30,
			})
		})
		.collect();
	let policy = crate::config::ScratchOperatorPolicy::default();
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| storage::reconcile::poll(outside, &store, &runner, &policy).await,
	))
	.await
	.unwrap();
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| storage::reconcile::poll(outside, &store, &runner, &policy).await,
	))
	.await
	.unwrap();
	let calls = expansions(&store).await;
	assert_eq!(
		calls,
		[4, 3, 2].map(|index| (placements[index].0.layer_id, 3_u64 << 30))
	);
}

#[rstest::rstest]
#[tokio::test]
async fn adaptive_layer_storage_fields_roundtrip_through_the_orm(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (store, _root) = setup(&db).await;
	let (_, _, placed) = start(&db, &store, "acme", &Runner::default()).await;
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	let adaptive_id = placed.layer_id;
	let mut layer = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(adaptive_id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	let key = "[\"card\",\"subnode\",\"queue\",\"worker\"]".to_owned();
	let pool_name = "nvme-pool-a".to_owned();
	let state_json = json!({"generation": 1, "held": false, "peak": 536_870_912_i64});
	let history_json = json!({"samples": 3, "peak_bytes": 536_870_912_i64});

	layer.restore_bytes = Some(3_221_225_472);
	layer.storage_state = Some(reinhardt::db::orm::Json(state_json.clone()));
	layer.storage_pool = Some(pool_name.clone());
	layer.pending_bytes = Some(1_073_741_824);
	layer.storage_history = Some(reinhardt::db::orm::Json(history_json.clone()));
	layer.history_key = Some(key.clone());
	TaskLayer::objects()
		.save_with_executor(&mut *tx, &layer)
		.await
		.unwrap();
	let by_key = TaskLayer::objects()
		.filter(TaskLayer::field_history_key().eq(Some(key.clone())))
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	assert_eq!(by_key.len(), 1);
	assert_eq!(by_key[0].id, adaptive_id);
	assert_eq!(by_key[0].storage_ceiling_bytes, Some(21_474_836_480));
	assert_eq!(by_key[0].restore_bytes, Some(3_221_225_472));
	assert_eq!(
		by_key[0].storage_state.as_ref().map(|j| &j.0),
		Some(&state_json)
	);
	assert_eq!(by_key[0].storage_pool.as_deref(), Some(pool_name.as_str()));
	assert_eq!(by_key[0].pending_bytes, Some(1_073_741_824));
	assert_eq!(
		by_key[0].storage_history.as_ref().map(|j| &j.0),
		Some(&history_json)
	);
	assert_eq!(by_key[0].history_key.as_deref(), Some(key.as_str()));

	let mut settled = TaskLayer::objects()
		.filter(TaskLayer::field_storage_pool().eq(Some(pool_name.clone())))
		.all_with_executor(&mut *tx)
		.await
		.unwrap()
		.pop()
		.unwrap();
	settled.pending_bytes = None;
	TaskLayer::objects()
		.save_with_executor(&mut *tx, &settled)
		.await
		.unwrap();
	let reloaded = TaskLayer::objects()
		.filter(TaskLayer::field_id().eq(adaptive_id))
		.all_with_executor(&mut *tx)
		.await
		.unwrap();
	assert_eq!(reloaded[0].pending_bytes, None);
	tx.rollback().await.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn startup_pins_legacy_layers_once_without_shrinking_them(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (store, _root) = setup(&db).await;
	let runner = Runner::default();
	let policy = crate::config::ScratchOperatorPolicy::default();
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| storage::pin_existing(outside, &store, &policy.task_pods).await,
	))
	.await
	.unwrap();
	let (_, _, placed) = start(&db, &store, "acme", &runner).await;
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let fetch = async || {
		let mut tx = store.control_pool.begin(&scope).await.unwrap();
		let layer = TaskLayer::objects()
			.filter(TaskLayer::field_id().eq(placed.layer_id))
			.all_with_executor(&mut *tx)
			.await
			.unwrap()
			.pop()
			.unwrap();
		tx.commit().await.unwrap();
		layer
	};
	let mut old = fetch().await;
	old.storage_ceiling_bytes = None;
	old.storage_bytes = 24_i64 << 30;
	let mut tx = store.control_pool.begin(&scope).await.unwrap();
	TaskLayer::objects()
		.save_with_executor(&mut *tx, &old)
		.await
		.unwrap();
	tx.commit().await.unwrap();

	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| storage::pin_existing(outside, &store, &policy.task_pods).await,
	))
	.await
	.unwrap();
	let pinned = fetch().await;
	assert_eq!(pinned.storage_bytes, old.storage_bytes);
	assert_eq!(pinned.storage_ceiling_bytes, Some(old.storage_bytes));
	let mut changed = policy.task_pods;
	changed.defaults.storage_bytes = Some(32 << 30);
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| storage::pin_existing(outside, &store, &changed).await,
	))
	.await
	.unwrap();
	assert_eq!(
		fetch().await.storage_ceiling_bytes,
		pinned.storage_ceiling_bytes
	);
}

#[rstest::rstest]
#[tokio::test]
async fn sweep_pressure_requires_the_complete_physical_pool_and_visits_other_pools(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let (store, _root) = setup(&db).await;
	let runner = Runner::default();
	let policy = crate::config::ScratchOperatorPolicy::default();
	let (_, _, reserved) = start(&db, &store, "acme", &runner).await;
	let (_, _, peer) = start(&db, &store, "bravo", &runner).await;
	let (_, _, other) = start(&db, &store, "cedar", &runner).await;
	let reading = |p: &TaskPlacement, pool: &str| {
		json!({
			"pod_id":p.fence.pod_id,"generation":p.fence.pod_generation,"layer_id":p.layer_id,
			"claim_uid":p.layer_id.to_string(),"pool_id":pool,"free_bytes":4_u64<<30,
			"observed_at":Utc::now().timestamp(),"capacity_bytes":1950_u64<<20,
			"used_bytes":1700_u64<<20,"available_bytes":200_u64<<20,
			"requested_bytes":2_u64<<30,"provisioned_bytes":2_u64<<30
		})
	};
	*runner.layers.lock().unwrap() = vec![reading(&reserved, "north")];
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| storage::reconcile::poll(outside, &store, &runner, &policy).await,
	))
	.await
	.unwrap();
	let growth = 3_u64 << 30;
	assert_eq!(expansions(&store).await, [(reserved.layer_id, growth)]);
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let mut holder = store.control_pool.begin_elsewhere(&scope).await.unwrap();
	let held = crate::database::lock_order::queries::query_optional_model::<TaskLayer>(
		&mut *holder,
		crate::database::lock_order::LockResource::ExecutionTaskLayers,
		vec![crate::database::lock_order::LockKey::Uuid(
			reserved.layer_id,
		)],
		crate::database::lock_order::LockMode::Update,
		None,
		reinhardt::query::Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(reinhardt::query::Alias::new(TaskLayer::table_name()))
			.and_where(reinhardt::query::Expr::col("id").eq(Expr::value(reserved.layer_id)))
			.to_owned(),
	)
	.await
	.unwrap()
	.unwrap();
	assert_eq!(held.pending_bytes, Some(1 << 30));
	*runner.layers.lock().unwrap() = vec![reading(&peer, "north"), reading(&other, "south")];
	tokio::time::timeout(
		std::time::Duration::from_secs(5),
		crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
			async |outside| storage::reconcile::poll(outside, &store, &runner, &policy).await,
		)),
	)
	.await
	.unwrap()
	.unwrap();
	assert_eq!(
		expansions(&store).await,
		[(reserved.layer_id, growth), (other.layer_id, growth)]
	);
	holder.rollback().await.unwrap();
	crate::database::provider_io::run_owner(crate::database::provider_io::run_root(
		async |outside| storage::reconcile::poll(outside, &store, &runner, &policy).await,
	))
	.await
	.unwrap();
	assert_eq!(
		expansions(&store).await,
		[
			(reserved.layer_id, growth),
			(other.layer_id, growth),
			(peer.layer_id, growth)
		]
	);
}
