//! Independent sweep attempts against the server-owned Task Layer machines.
use super::{
	machines::{Rig, observation_runner, observed, started},
	*,
};
use crate::database::test_root;
use crate::{
	apps::execution::models::task_pods::{LayerCheckpoint, LayerStintEnd},
	database::sweep,
};
use std::{
	sync::{Arc, Mutex},
	time::Duration,
};
use tokio::time::timeout;

#[rstest::rstest]
#[tokio::test]
async fn sweep_implicit_write_wait_is_bounded_and_does_not_change_foreground_transactions(
	#[future] database: DatabaseFixture,
) {
	use crate::database::native;
	use reinhardt::query::{IntoIden as _, SimpleExpr};

	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (layer, _) = rig.place(rig.task().await).await;
	let pod = rig.rows(layer).await.pod.unwrap();
	let mut holder = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let rows: Vec<TaskPod> = crate::database::lock_order::queries::query_all_models(
		&mut *holder,
		crate::database::lock_order::LockResource::ExecutionTaskPods,
		vec![crate::database::lock_order::LockKey::Uuid(pod.id)],
		crate::database::lock_order::LockMode::Update,
		None,
		reinhardt::query::Query::select()
			.column(reinhardt::query::ColumnRef::Asterisk)
			.from(reinhardt::query::Alias::new(TaskPod::table_name()))
			.and_where(reinhardt::query::Expr::col("id").eq(Expr::value(pod.id)))
			.order_by("id", reinhardt::query::Order::Asc)
			.to_owned(),
		Some("id"),
	)
	.await
	.unwrap();
	assert_eq!(rows.len(), 1);
	let setting = Query::select()
		.expr(SimpleExpr::FunctionCall(
			"current_setting".into_iden(),
			vec![Expr::value("lock_timeout").into()],
		))
		.to_string(PostgresQueryBuilder);
	let ordinary: String = native::query_scalar(&setting)
		.scalar_one(&mut *holder)
		.await
		.unwrap();

	let mut bounded = sweep::bounded(rig.store.control_pool.begin(&rig.scope))
		.await
		.unwrap();
	let budget: String = native::query_scalar(&setting)
		.scalar_one(&mut *bounded)
		.await
		.unwrap();
	assert_eq!(budget, "1ms");
	let update = Query::update()
		.table("execution_task_pods")
		.value("last_active_at", Utc::now())
		.and_where(Expr::col("id").eq(Expr::value(pod.id)))
		.to_string(PostgresQueryBuilder);
	let result = tokio::time::timeout(
		std::time::Duration::from_secs(3),
		native::query(&update).execute(&mut *bounded),
	)
	.await
	.expect("implicit UPDATE must yield");
	let Err(error) = result else {
		panic!("updated a locked Pod")
	};
	assert!(sweep::busy(&error), "{error}");
	assert!(error.is_transient_database());
	bounded.rollback().await.unwrap();
	holder.rollback().await.unwrap();
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	let restored: String = native::query_scalar(&setting)
		.scalar_one(&mut *tx)
		.await
		.unwrap();
	assert_eq!(restored, ordinary);
	tx.commit().await.unwrap();
	assert_eq!(rig.rows(layer).await.pod.unwrap(), pod);
}

async fn running_layer(rig: &Rig, claim: &str) -> (Uuid, Uuid) {
	let task = rig.task().await;
	let (layer, placed) = rig.place(task).await;
	let now = lifecycle::clock(Utc::now());
	rig.step(layer, observed(&placed, started(claim), now), now)
		.await;
	(task, layer)
}

enum Required {
	Task,
	Pod,
	LatestCheckpoint,
}

#[rstest::rstest]
#[case::busy_task(Required::Task)]
#[case::busy_pod(Required::Pod)]
#[case::busy_newest_checkpoint(Required::LatestCheckpoint)]
#[tokio::test]
async fn sweep_release_passes_a_busy_layer_and_returns_after_unlock(
	#[future] database: DatabaseFixture,
	#[case] required: Required,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (a, first) = running_layer(&rig, "first").await;
	let (b, second) = running_layer(&rig, "second").await;
	for _ in 0..2 {
		let stint_id = rig.stint(a).await;
		rig.step(
			first,
			Event::StintEnded { stint_id },
			lifecycle::clock(Utc::now()),
		)
		.await;
	}
	rig.end_task(a).await;
	rig.end_task(b).await;
	let before = rig.rows(first).await;
	assert_eq!(before.checkpoints.len(), 2);
	let mut holder = rig
		.store
		.control_pool
		.begin_elsewhere(&rig.scope)
		.await
		.unwrap();
	match required {
		Required::Task => {
			inspection::task_info(&mut *holder, a, true)
				.await
				.unwrap()
				.unwrap();
		}
		Required::Pod => {
			let id = before.pod.as_ref().unwrap().id;
			assert_eq!(
				crate::database::lock_order::queries::query_all_models::<TaskPod>(
					&mut *holder,
					crate::database::lock_order::LockResource::ExecutionTaskPods,
					vec![crate::database::lock_order::LockKey::Uuid(id)],
					crate::database::lock_order::LockMode::Update,
					None,
					reinhardt::query::Query::select()
						.column(reinhardt::query::ColumnRef::Asterisk)
						.from(reinhardt::query::Alias::new(TaskPod::table_name()))
						.and_where(reinhardt::query::Expr::col("id").eq(Expr::value(id)))
						.order_by("id", reinhardt::query::Order::Asc)
						.to_owned(),
					Some("id"),
				)
				.await
				.unwrap()
				.len(),
				1
			);
		}
		Required::LatestCheckpoint => {
			let newest = before.checkpoints.last().unwrap();
			assert_eq!(
				crate::database::lock_order::queries::query_all_models::<LayerCheckpoint>(
					&mut *holder,
					crate::database::lock_order::LockResource::ExecutionLayerCheckpoints,
					vec![crate::database::lock_order::LockKey::Uuid(newest.id)],
					crate::database::lock_order::LockMode::Update,
					None,
					reinhardt::query::Query::select()
						.column(reinhardt::query::ColumnRef::Asterisk)
						.from(reinhardt::query::Alias::new(LayerCheckpoint::table_name()))
						.and_where(reinhardt::query::Expr::col("id").eq(Expr::value(newest.id)))
						.order_by("id", reinhardt::query::Order::Asc)
						.to_owned(),
					Some("id"),
				)
				.await
				.unwrap(),
				vec![newest.clone()]
			);
		}
	}
	timeout(
		Duration::from_secs(5),
		test_root(async |outside| events::deliver(outside, &rig.store).await),
	)
	.await
	.expect("one required row must not stall the feed")
	.unwrap();
	let peer = rig.slot(second).await;
	assert!(peer.layer.task_ended);
	assert_eq!(peer.pod.unwrap().state, PodState::Draining);
	holder.rollback().await.unwrap();
	let after = rig.rows(first).await;
	assert_eq!(after.layer, before.layer);
	assert_eq!(after.pod, before.pod);
	assert_eq!(
		after.checkpoints, before.checkpoints,
		"no false failures, rescheduling or fallback"
	);
	test_root(async |outside| events::deliver(outside, &rig.store).await)
		.await
		.unwrap();
	let retried = rig.slot(first).await;
	assert!(retried.layer.task_ended);
	assert_eq!(retried.pod.unwrap().state, PodState::Draining);
}

#[rstest::rstest]
#[tokio::test]
async fn sweep_stint_feed_passes_a_full_page_but_never_overtakes_its_locked_head(
	#[future] database: DatabaseFixture,
) {
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (a, first) = running_layer(&rig, "first").await;
	let (b, second) = running_layer(&rig, "second").await;
	// Simulate a backlog recorded by the Stint close trigger. Tied times
	// must be delivered in stable id order, including across a page break.
	let mut ids = Vec::new();
	for _ in 0..33 {
		ids.push(rig.stint(a).await);
	}
	ids.sort();
	let other = rig.stint(b).await;
	let at = lifecycle::clock(Utc::now());
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	for id in ids.iter().copied().chain([other]) {
		let row = LayerStintEnd::build()
			.id(id)
			.tenant("acme".to_owned())
			.scratch_space_id(rig.space)
			.layer_id(if id == other { second } else { first })
			.ended_at(if id == other {
				at
			} else {
				at - chrono::Duration::seconds(1)
			})
			.finish();
		LayerStintEnd::objects()
			.insert_with_executor(&mut *tx, &row)
			.await
			.unwrap();
	}
	tx.commit().await.unwrap();
	let mut holder = rig
		.store
		.control_pool
		.begin_elsewhere(&rig.scope)
		.await
		.unwrap();
	assert_eq!(
		crate::database::lock_order::queries::query_all_models::<LayerStintEnd>(
			&mut *holder,
			crate::database::lock_order::LockResource::ExecutionLayerStintEnds,
			vec![crate::database::lock_order::LockKey::Uuid(ids[0])],
			crate::database::lock_order::LockMode::Update,
			None,
			reinhardt::query::Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(reinhardt::query::Alias::new(LayerStintEnd::table_name()))
				.and_where(reinhardt::query::Expr::col("id").eq(Expr::value(ids[0])))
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
		Duration::from_secs(5),
		test_root(async |outside| events::deliver(outside, &rig.store).await),
	)
	.await
	.expect("discovery must advance past a blocked page")
	.unwrap();
	assert!(rig.rows(first).await.checkpoints.is_empty());
	assert_eq!(rig.rows(second).await.checkpoints[0].stint_id, Some(other));
	holder.rollback().await.unwrap();
	test_root(async |outside| events::deliver(outside, &rig.store).await)
		.await
		.unwrap();
	test_root(async |outside| events::deliver(outside, &rig.store).await)
		.await
		.unwrap();
	let delivered: Vec<_> = rig
		.rows(first)
		.await
		.checkpoints
		.iter()
		.map(|c| c.stint_id.unwrap())
		.collect();
	assert_eq!(delivered, ids);
	assert_eq!(rig.rows(second).await.checkpoints.len(), 1);
}

#[rstest::rstest]
#[tokio::test]
async fn sweep_warm_retirement_keeps_a_busy_generation_charged_and_applies_other_receipts(
	#[future] database: DatabaseFixture,
) {
	use serde_json::json;
	let db = database.await;
	let reply = Arc::new(Mutex::new(json!({})));
	let url = observation_runner(reply.clone()).await;
	let rig = Rig::new(&db, Some(&url)).await;
	let now = lifecycle::clock(Utc::now());
	let busy = Uuid::new_v4();
	let free = Uuid::new_v4();
	let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
	// One transaction locks Pods in the order of their IDs (ADR 0256).
	let mut ids = [busy, free];
	ids.sort();
	for id in ids {
		let row = lifecycle::pod_template(
			id,
			"acme",
			rig.space,
			None,
			None,
			&rig.settings.image,
			PodCapacity::default(),
			rig.settings.task_reservation,
			now,
		);
		lifecycle::insert_warm(&mut tx, row, now).await.unwrap();
		let pooled = lifecycle::apply_warm(
			&mut tx,
			id,
			Some((Some(NonZeroU64::MIN), &started("claim"))),
			now,
		)
		.await
		.unwrap()
		.unwrap();
		assert_eq!(pooled.state, PodState::Pooled.as_str());
	}
	tx.commit().await.unwrap();
	let lock_busy = || async {
		let mut holder = rig
			.store
			.control_pool
			.begin_elsewhere(&rig.scope)
			.await
			.unwrap();
		assert_eq!(
			crate::database::lock_order::queries::query_all_models::<TaskPod>(
				&mut *holder,
				crate::database::lock_order::LockResource::ExecutionTaskPods,
				vec![crate::database::lock_order::LockKey::Uuid(busy)],
				crate::database::lock_order::LockMode::Update,
				None,
				reinhardt::query::Query::select()
					.column(reinhardt::query::ColumnRef::Asterisk)
					.from(reinhardt::query::Alias::new(TaskPod::table_name()))
					.and_where(reinhardt::query::Expr::col("id").eq(Expr::value(busy)))
					.order_by("id", reinhardt::query::Order::Asc)
					.to_owned(),
				Some("id"),
			)
			.await
			.unwrap()
			.len(),
			1
		);
		holder
	};
	let holder = lock_busy().await;
	let waiter = rig.task().await;
	let drain = || {
		test_root(async |outside| {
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
	};
	let blocked = timeout(Duration::from_secs(5), drain())
		.await
		.unwrap()
		.unwrap();
	assert!(blocked.contended);
	assert!(!blocked.released_any);
	assert!(blocked.live_blocked.is_empty());
	let before = rig.pods().await;
	assert_eq!(before.len(), 2);
	assert!(before.iter().all(|p| p.state == PodState::Pooled.as_str()));
	holder.rollback().await.unwrap();
	let started = drain().await.unwrap();
	assert!(started.released_any);
	assert!(!started.contended);
	assert_eq!(occupied(&rig.pods().await), occupied(&before));
	let holder = lock_busy().await;
	let receipt = |id, generation| Observation {
		pod_id: Some(id),
		task_layer_id: None,
		pod_generation: NonZeroU64::new(generation),
		task_generation: None,
		observed_at: now,
		kind: ObservationKind::TerminationConfirmed {
			uid: "uid-1".into(),
		},
	};
	let publish = |receipts: Vec<Observation>| {
		*reply.lock().unwrap() = json!({"boot":Uuid::new_v4(),"next":1,"observed_at":now.timestamp(),"settled_at":now.timestamp(),"complete":false,"observations":receipts});
	};
	publish(vec![receipt(busy, 1), receipt(free, 1)]);
	let error = timeout(Duration::from_secs(5), poll(&rig.store))
		.await
		.unwrap()
		.unwrap_err();
	assert!(sweep::busy(&error));
	let charged = rig.pods().await;
	assert_eq!(charged.len(), 1);
	assert_eq!(charged[0].id, busy);
	assert_eq!(charged[0].state, PodState::Draining.as_str());
	assert!(occupied(&charged).cpu_millis > 0);
	holder.rollback().await.unwrap();
	publish(vec![receipt(busy, 2)]);
	poll(&rig.store).await.unwrap();
	assert_eq!(
		rig.pods().await,
		charged,
		"a different generation cannot free the reservation"
	);
	publish(vec![receipt(busy, 1), receipt(free, 1)]);
	poll(&rig.store).await.unwrap();
	assert!(rig.pods().await.is_empty());
}

#[rstest::rstest]
#[tokio::test]
async fn sweep_node_loss_applies_to_free_pods_before_replaying_the_busy_one(
	#[future] database: DatabaseFixture,
) {
	use serde_json::json;
	let db = database.await;
	let reply = Arc::new(Mutex::new(json!({})));
	let url = observation_runner(reply.clone()).await;
	let rig = Rig::new(&db, Some(&url)).await;
	for claim in ["a", "b"] {
		let (layer, placed) = rig.place(rig.task().await).await;
		let now = lifecycle::clock(Utc::now());
		let mut start = started(claim);
		let ObservationKind::PodStarted { node, .. } = &mut start else {
			unreachable!()
		};
		*node = json!({"name":"node-1","uid":"worker-1","boot_id":"boot-1"}).to_string();
		rig.step(layer, observed(&placed, start, now), now).await;
	}
	let mut pods = rig.pods().await;
	pods.sort_by_key(|pod| pod.id);
	assert_eq!(pods.len(), 2);
	let now = lifecycle::clock(Utc::now());
	let lost = Observation {
		pod_id: None,
		task_layer_id: None,
		pod_generation: None,
		task_generation: None,
		observed_at: now,
		kind: ObservationKind::NodeGone {
			node: "node-1".into(),
			uid: Some("worker-1".into()),
			boot_id: None,
		},
	};
	*reply.lock().unwrap() = json!({"boot":Uuid::new_v4(),"next":9,"observed_at":now.timestamp(),"settled_at":now.timestamp(),"complete":false,"observations":[lost]});
	let mut holder = rig
		.store
		.control_pool
		.begin_elsewhere(&rig.scope)
		.await
		.unwrap();
	assert_eq!(
		crate::database::lock_order::queries::query_all_models::<TaskPod>(
			&mut *holder,
			crate::database::lock_order::LockResource::ExecutionTaskPods,
			vec![crate::database::lock_order::LockKey::Uuid(pods[0].id)],
			crate::database::lock_order::LockMode::Update,
			None,
			reinhardt::query::Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(reinhardt::query::Alias::new(TaskPod::table_name()))
				.and_where(reinhardt::query::Expr::col("id").eq(Expr::value(pods[0].id)))
				.order_by("id", reinhardt::query::Order::Asc)
				.to_owned(),
			Some("id"),
		)
		.await
		.unwrap()
		.len(),
		1
	);
	let error = timeout(Duration::from_secs(5), poll(&rig.store))
		.await
		.unwrap()
		.unwrap_err();
	assert!(sweep::busy(&error));
	let mut after = rig.pods().await;
	after.sort_by_key(|pod| pod.id);
	assert_eq!(after[0], pods[0]);
	assert_eq!(after[1].state, PodState::Lost.as_str());
	holder.rollback().await.unwrap();
	poll(&rig.store).await.unwrap();
	let mut replay = rig.pods().await;
	replay.sort_by_key(|pod| pod.id);
	assert_eq!(replay[0].state, PodState::Lost.as_str());
	assert_eq!(replay[1].generation, after[1].generation);
}

#[rstest::rstest]
#[tokio::test]
async fn sweep_retake_keeps_a_locked_newest_checkpoint_and_visits_the_next_layer(
	#[future] database: DatabaseFixture,
) {
	use aidash_domain::scratch::lifecycle::CheckpointKey;
	let db = database.await;
	let rig = Rig::new(&db, None).await;
	let (a, first) = running_layer(&rig, "first").await;
	let (b, second) = running_layer(&rig, "second").await;
	// Drive failures through the reducer. Only the most recent request of
	// each slot is due when the maintenance clock ticks.
	let now = lifecycle::clock(Utc::now());
	for (task, layer, due) in [(a, first, false), (a, first, true), (b, second, true)] {
		let stint_id = rig.stint(task).await;
		let requested = rig.step(layer, Event::StintEnded { stint_id }, now).await;
		rig.step(
			layer,
			Event::SaveFailed {
				checkpoint: CheckpointKey::Stint(stint_id),
				task_generation: requested.step.slot.layer.task_generation,
				counted: true,
			},
			now,
		)
		.await;
		if due {
			let mut checkpoint = rig.rows(layer).await.checkpoints.pop().unwrap();
			assert_eq!(checkpoint.state, "lost");
			assert_eq!(checkpoint.attempts, 1);
			checkpoint.retry_at = Some(now - chrono::Duration::seconds(5));
			let mut tx = rig.store.control_pool.begin(&rig.scope).await.unwrap();
			LayerCheckpoint::objects()
				.save_with_executor(&mut *tx, &checkpoint)
				.await
				.unwrap();
			tx.commit().await.unwrap();
		}
	}
	let before = rig.rows(first).await.checkpoints;
	let mut holder = rig
		.store
		.control_pool
		.begin_elsewhere(&rig.scope)
		.await
		.unwrap();
	assert_eq!(
		crate::database::lock_order::queries::query_all_models::<LayerCheckpoint>(
			&mut *holder,
			crate::database::lock_order::LockResource::ExecutionLayerCheckpoints,
			vec![crate::database::lock_order::LockKey::Uuid(before[1].id)],
			crate::database::lock_order::LockMode::Update,
			None,
			reinhardt::query::Query::select()
				.column(reinhardt::query::ColumnRef::Asterisk)
				.from(reinhardt::query::Alias::new(LayerCheckpoint::table_name()))
				.and_where(reinhardt::query::Expr::col("id").eq(Expr::value(before[1].id)))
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
		Duration::from_secs(5),
		test_root(async |outside| events::tick(outside, &rig.store).await),
	)
	.await
	.unwrap()
	.unwrap();
	let peer = rig.rows(second).await.checkpoints;
	assert_eq!(peer[0].state, "pending");
	assert!(peer[0].requested);
	holder.rollback().await.unwrap();
	assert_eq!(rig.rows(first).await.checkpoints, before);
	test_root(async |outside| events::tick(outside, &rig.store).await)
		.await
		.unwrap();
	let after = rig.rows(first).await.checkpoints;
	assert_eq!(after[0], before[0]);
	assert_eq!(after[1].state, "pending");
	assert!(after[1].requested);
	assert_eq!(after[1].attempts, 1);
	assert!(after[1].retry_at.unwrap() > now);
}
