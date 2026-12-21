#[path = "run_fixtures.rs"]
pub(super) mod run_fixtures;
use super::Store;
use crate::apps::execution::models::{
	Run as Record, RunLease,
	states::{RunControl, RunPhase},
};
use crate::apps::execution::tests::native_database::{DatabaseFixture, database};
use crate::domain::{ReadyState, RunState, TerminalState};
use aidash_application::tenancy::TEST_FIXTURE;
use chrono::{Duration, Utc};
use reinhardt::db::orm::Model;
use rstest::rstest;
use run_fixtures::run;
use uuid::Uuid;

#[rstest]
#[case::ready(RunState::Ready(ReadyState {}),RunControl::Active,false,true)]
#[case::paused(RunState::Ready(ReadyState {}),RunControl::Paused,false,false)]
#[case::completed(RunState::Completed(TerminalState {}),RunControl::Active,false,false)]
#[case::owned(RunState::Ready(ReadyState {}),RunControl::Active,true,false)]
#[tokio::test]
async fn targeted_claim_never_acquires_an_older_neighbor(
	#[future] database: DatabaseFixture,
	run: Record,
	#[case] state: RunState,
	#[case] control: RunControl,
	#[case] owned: bool,
	#[case] eligible: bool,
) {
	// Arrange: the other Run sorts first and has no existing lease.
	let database = database.await;
	let store = Store::from_pool(
		database.connection.into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://targeted-lease-test").unwrap(),
	)
	.await
	.unwrap();
	database.tenant("acme").await;
	let mut db = database.lease.handle();
	let neighbor = Record {
		updated_at: Utc::now() - Duration::minutes(1),
		..run.clone()
	};
	Record::objects()
		.create_with_conn(&mut db, &neighbor)
		.await
		.unwrap();
	let target = Record {
		id: Uuid::new_v4(),
		task_id: Uuid::new_v4(),
		phase: serde_json::from_value(serde_json::json!(state.phase())).unwrap(),
		control,
		pending: run_fixtures::pending(state, Default::default()).into(),
		lease_owner: owned.then(Uuid::new_v4),
		..run
	};
	Record::objects()
		.create_with_conn(&mut db, &target)
		.await
		.unwrap();
	if let Some(owner) = target.lease_owner {
		RunLease::objects()
			.create_with_conn(
				&mut db,
				&RunLease {
					run_id: target.id,
					tenant: target.tenant.clone(),
					owner,
					until: Utc::now() + Duration::minutes(1),
				},
			)
			.await
			.unwrap();
	}
	let worker = Uuid::new_v4();
	let mut tx = store
		.pool
		.begin(&TEST_FIXTURE)
		.await
		.unwrap()
		.into_executor()
		.await
		.unwrap();
	// Act: notification claims are scoped to exactly one committed Run.
	let claimed = Store::lease_run_in(
		tx.as_mut(),
		worker,
		30,
		Some(target.id),
		store.deployment.as_str(),
		&mut None,
		false,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	// Assert: both eligibility and the target predicate retain their scope.
	assert_eq!(claimed.is_some(), eligible);
	if let Some(claimed) = claimed {
		assert_eq!(claimed.id, target.id);
		assert_eq!(claimed.lease_owner, Some(worker));
		assert_eq!(claimed.revision, 1);
	}
	let neighbor = Record::objects()
		.filter(Record::field_id().eq(neighbor.id))
		.get_with_db(&mut db)
		.await
		.unwrap();
	assert_eq!(neighbor.phase, RunPhase::Ready);
	assert_eq!(neighbor.revision, 0);
	assert_eq!(neighbor.lease_owner, None);
	let target = Record::objects()
		.filter(Record::field_id().eq(target.id))
		.get_with_db(&mut db)
		.await
		.unwrap();
	assert_eq!(target.revision, i64::from(eligible));
}

#[rstest]
#[case::tool_batch("tool_batch_state")]
#[case::mcp_continuation("mcp_call_state")]
#[case::early_abandonment("early_unassigned_abandonment")]
#[tokio::test]
async fn leasing_skips_runs_whose_stored_requirement_exceeds_the_worker(
	#[future] database: DatabaseFixture,
	run: Record,
	#[case] requirement: &str,
) {
	use crate::domain::run_state::PersistedCapability;
	// Arrange: one Run in the legacy format and one reserved for tool_batch_state workers.
	let database = database.await;
	let store = Store::from_pool(
		database.connection.into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://capability-lease-test").unwrap(),
	)
	.await
	.unwrap();
	database.tenant("acme").await;
	let mut db = database.lease.handle();
	let legacy = Record {
		updated_at: Utc::now() - Duration::minutes(2),
		..run.clone()
	};
	let mut pending = run_fixtures::pending(RunState::Ready(ReadyState {}), Default::default());
	pending["requires"] = serde_json::json!([requirement]);
	let reserved = Record {
		id: Uuid::new_v4(),
		task_id: Uuid::new_v4(),
		updated_at: Utc::now() - Duration::minutes(1),
		pending: pending.into(),
		..run
	};
	for record in [&legacy, &reserved] {
		Record::objects()
			.create_with_conn(&mut db, record)
			.await
			.unwrap();
	}
	let old_worker: &'static [PersistedCapability] = &[];

	// Act: an old worker scans the queue and then tries to claim the reserved Run.
	let mut tx = store
		.pool
		.begin(&TEST_FIXTURE)
		.await
		.unwrap()
		.into_executor()
		.await
		.unwrap();
	let mut scope = crate::bootstrap::activation_scheduling_scope(tx.as_mut(), false);
	scope.capabilities = old_worker;
	let visible: Vec<Uuid> =
		aidash_application::ports::activation::SchedulingScope::candidates(&mut scope, None, None)
			.await
			.unwrap()
			.into_iter()
			.map(|raw| raw.id)
			.collect();
	let claimed = aidash_application::activation::lease(
		&mut scope,
		Uuid::new_v4(),
		30,
		Some(reserved.id),
		store.deployment.as_str(),
		&mut None,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	// Assert: it sees only the legacy Run and leaves the reserved one untouched.
	assert_eq!(visible, [legacy.id]);
	assert!(claimed.is_none());
	let untouched = Record::objects()
		.filter(Record::field_id().eq(reserved.id))
		.get_with_db(&mut db)
		.await
		.unwrap();
	assert_eq!(untouched.revision, 0);
	assert_eq!(untouched.lease_owner, None);
	assert_eq!(untouched.phase, RunPhase::Ready);

	// Act: a current worker (production capabilities) claims it right away.
	let mut tx = store
		.pool
		.begin(&TEST_FIXTURE)
		.await
		.unwrap()
		.into_executor()
		.await
		.unwrap();
	let resumed = Store::lease_run_in(
		tx.as_mut(),
		Uuid::new_v4(),
		30,
		Some(reserved.id),
		store.deployment.as_str(),
		&mut None,
		false,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	// Assert
	assert_eq!(resumed.unwrap().id, reserved.id);
}

#[rstest]
#[tokio::test]
async fn malformed_requirements_stay_visible_and_hidden_runs_are_counted(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	use crate::domain::run_state::PersistedCapability;
	// Arrange: Runs whose `requires` is malformed, and one a current worker cannot cover.
	let database = database.await;
	let store = Store::from_pool(
		database.connection.into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://capability-malformed-test").unwrap(),
	)
	.await
	.unwrap();
	database.tenant("acme").await;
	let mut db = database.lease.handle();
	let mut ids = vec![];
	for (offset, requires) in [
		serde_json::json!(null),
		serde_json::json!({"tool_batch_state": true}),
		serde_json::json!([1]),
		serde_json::json!(["future_capability"]),
	]
	.into_iter()
	.enumerate()
	{
		let mut pending = run_fixtures::pending(RunState::Ready(ReadyState {}), Default::default());
		pending["requires"] = requires;
		let record = Record {
			id: Uuid::new_v4(),
			task_id: Uuid::new_v4(),
			updated_at: Utc::now() - Duration::minutes(10 - offset as i64),
			pending: pending.into(),
			..run.clone()
		};
		Record::objects()
			.create_with_conn(&mut db, &record)
			.await
			.unwrap();
		ids.push(record.id);
	}
	let current: &'static [PersistedCapability] = PersistedCapability::supported();

	// Act
	let mut tx = store
		.pool
		.begin(&TEST_FIXTURE)
		.await
		.unwrap()
		.into_executor()
		.await
		.unwrap();
	let mut scope = crate::bootstrap::activation_scheduling_scope(tx.as_mut(), false);
	scope.capabilities = current;
	let waiting = scope.capability_waits().await.unwrap();
	let visible: Vec<Uuid> =
		aidash_application::ports::activation::SchedulingScope::candidates(&mut scope, None, None)
			.await
			.unwrap()
			.into_iter()
			.map(|raw| raw.id)
			.collect();
	tx.commit().await.unwrap();

	// Assert: malformed requirements reach decoding (and repair); only the real gap is
	// hidden, and it is counted.
	assert_eq!(visible, ids[..3]);
	assert_eq!(waiting, 1);
}

#[rstest]
#[tokio::test]
async fn a_cancelled_run_no_worker_can_load_is_handed_to_cancellation_delivery(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	use crate::domain::FailureTarget;
	// Arrange: the Deployment Administrator cancelled a Run whose state needs a capability no build has.
	let database = database.await;
	let store = Store::from_pool(
		database.connection.into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://capability-cancel-test").unwrap(),
	)
	.await
	.unwrap();
	database.tenant("acme").await;
	let mut db = database.lease.handle();
	let mut pending = run_fixtures::pending(RunState::Ready(ReadyState {}), Default::default());
	pending["requires"] = serde_json::json!(["future_capability"]);
	let cancelled = Record {
		control: RunControl::Cancelled,
		causes: serde_json::json!({
			"current_wait": {"kind": "person", "detail": "earlier step failure"}
		})
		.into(),
		pending: pending.into(),
		..run
	};
	Record::objects()
		.create_with_conn(&mut db, &cancelled)
		.await
		.unwrap();

	// Act: a current worker scans the queue and then claims the Run.
	let mut tx = store
		.pool
		.begin(&TEST_FIXTURE)
		.await
		.unwrap()
		.into_executor()
		.await
		.unwrap();
	let mut scope = crate::bootstrap::activation_scheduling_scope(tx.as_mut(), false);
	let waiting = scope.capability_waits().await.unwrap();
	let visible: Vec<Uuid> =
		aidash_application::ports::activation::SchedulingScope::candidates(&mut scope, None, None)
			.await
			.unwrap()
			.into_iter()
			.map(|raw| raw.id)
			.collect();
	let claimed = aidash_application::activation::lease(
		&mut scope,
		Uuid::new_v4(),
		30,
		Some(cancelled.id),
		store.deployment.as_str(),
		&mut None,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	// Assert: the Run is not hidden or leased; its unloadable state is replaced by
	// cancellation delivery, which no longer waits on the earlier step but ends
	// as cancelled, and the lease is released.
	assert_eq!(visible, [cancelled.id]);
	assert_eq!(waiting, 0);
	assert!(claimed.is_none());
	let stored = Record::objects()
		.filter(Record::field_id().eq(cancelled.id))
		.get_with_db(&mut db)
		.await
		.unwrap();
	assert_eq!(stored.phase, RunPhase::Waiting);
	assert_eq!(stored.pending.0["data"]["reason"], "failure_delivery");
	assert_eq!(stored.pending.0["data"]["target"], "CANCELLED");
	assert!(stored.pending.0.get("requires").is_none());
	assert_eq!(stored.run_causes().current_wait, None);
	assert_eq!(
		stored.run_causes().ended_by(),
		Some(aidash_domain::run_state::TerminalKind::Cancelled)
	);
	assert_eq!(stored.lease_owner, None);
	assert_eq!(stored.revision, 2);

	// Act: failure delivery, which reads only metadata, picks it up.
	let delivery = store
		.claim_failure_delivery(Uuid::new_v4(), 30)
		.await
		.unwrap()
		.unwrap();

	// Assert
	assert_eq!(delivery.metadata.id, cancelled.id);
	assert_eq!(delivery.target, FailureTarget::Cancelled);
}

#[rstest]
#[tokio::test]
async fn candidates_put_the_oldest_run_of_every_card_before_any_second_run(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	// Arrange: Card A has two old Runs, Card B one newer Run.
	let database = database.await;
	let store = Store::from_pool(
		database.connection.into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://fair-claim-test").unwrap(),
	)
	.await
	.unwrap();
	database.tenant("acme").await;
	let mut db = database.lease.handle();
	let (card_a, card_b) = (Uuid::new_v4(), Uuid::new_v4());
	let mut runs = Vec::new();
	for (card, age) in [(card_a, 10), (card_a, 9), (card_b, 1)] {
		let record = Record {
			id: Uuid::new_v4(),
			task_id: Uuid::new_v4(),
			thread_id: card,
			updated_at: Utc::now() - Duration::minutes(age),
			..run.clone()
		};
		Record::objects()
			.create_with_conn(&mut db, &record)
			.await
			.unwrap();
		runs.push(record);
	}
	let mut tx = store
		.pool
		.begin(&TEST_FIXTURE)
		.await
		.unwrap()
		.into_executor()
		.await
		.unwrap();
	let mut scope = crate::bootstrap::activation_scheduling_scope(tx.as_mut(), false);

	// Act: scan from the front, then continue after the oldest Run.
	let ids = |rows: Vec<aidash_domain::run_state::RawRun>| -> Vec<Uuid> {
		rows.into_iter().map(|raw| raw.id).collect()
	};
	let first = ids(
		aidash_application::ports::activation::SchedulingScope::candidates(&mut scope, None, None)
			.await
			.unwrap(),
	);
	let after = ids(
		aidash_application::ports::activation::SchedulingScope::candidates(
			&mut scope,
			None,
			Some((runs[0].updated_at, runs[0].id)),
		)
		.await
		.unwrap(),
	);
	tx.commit().await.unwrap();

	// Assert: Card B's only Run is claimed before Card A's second Run.
	assert_eq!(first, [runs[0].id, runs[2].id, runs[1].id]);
	assert_eq!(after, [runs[2].id, runs[1].id]);
}

#[rstest]
#[tokio::test]
async fn sweep_recovery_leases_beyond_a_locked_page_then_revisits_it(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	let database = database.await;
	let store = Store::from_pool(
		database.connection.into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://recovery-page").unwrap(),
	)
	.await
	.unwrap();
	database.tenant("acme").await;
	let mut db = database.lease.handle();
	let mut ids = Vec::new();
	for age in (1..=129).rev() {
		let record = Record {
			id: Uuid::new_v4(),
			task_id: Uuid::new_v4(),
			updated_at: Utc::now() - Duration::minutes(age),
			..run.clone()
		};
		Record::objects()
			.create_with_conn(&mut db, &record)
			.await
			.unwrap();
		ids.push(record.id);
	}
	let mut holder = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let locked = Record::objects()
		.filter(Record::field_id().is_in(ids[..128].to_vec()))
		.select_for_update()
		.all_with_executor(&mut *holder)
		.await
		.unwrap();
	assert_eq!(locked.len(), 128);
	let worker = Uuid::new_v4();
	let claimed = tokio::time::timeout(
		std::time::Duration::from_secs(5),
		store.lease_run(worker, 30),
	)
	.await
	.expect("a recovery scan must not wait for other claims")
	.unwrap()
	.expect("the first free Run is on the second page");
	assert_eq!(claimed.id, ids[128]);
	assert_eq!(claimed.lease_owner, Some(worker));
	holder.rollback().await.unwrap();
	let next = store.lease_run(worker, 30).await.unwrap().unwrap();
	assert_eq!(next.id, ids[0]);
	assert_eq!(next.revision, 1);
}

#[rstest]
#[tokio::test]
async fn atomic_completion_cannot_overtake_a_renewal(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	let database = database.await;
	let store = Store::from_pool(
		database.connection.into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://atomic-renewal").unwrap(),
	)
	.await
	.unwrap();
	database.tenant("acme").await;
	let mut db = database.lease.handle();
	let owner = Uuid::new_v4();
	let target = Record {
		lease_owner: Some(owner),
		..run
	};
	Record::objects()
		.create_with_conn(&mut db, &target)
		.await
		.unwrap();
	RunLease::objects()
		.create_with_conn(
			&mut db,
			&RunLease {
				run_id: target.id,
				tenant: target.tenant.clone(),
				owner,
				until: Utc::now() - Duration::minutes(1),
			},
		)
		.await
		.unwrap();
	let mut renewal = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	assert!(
		RunLease::renew(&mut *renewal, target.id, owner, 60)
			.await
			.unwrap()
	);
	let mut finish = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let (_, leased) = tokio::time::timeout(
		std::time::Duration::from_secs(5),
		Record::lock_with_lease(&mut *finish, target.id),
	)
	.await
	.unwrap()
	.unwrap();
	assert!(leased);
	finish.rollback().await.unwrap();
	renewal.commit().await.unwrap();
	let mut retry = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	assert!(
		Record::lock_with_lease(&mut *retry, target.id)
			.await
			.unwrap()
			.1
	);
	retry.rollback().await.unwrap();
}
