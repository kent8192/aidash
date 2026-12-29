#[path = "run_fixtures.rs"]
pub(super) mod run_fixtures;
use super::Store;
use crate::apps::execution::models::{
	Run as Record, RunLease,
	states::{RunControl, RunPhase},
};
use crate::apps::execution::tests::native_database::{DatabaseFixture, database};
use crate::database::test_root;
use crate::domain::{ReadyState, RunState, TerminalState};
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::fixture::PoolFixture as _;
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
	use reinhardt::query::{Expr, ExprTrait as _, Query};
	let mut holder = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let locked = aidash_server::database::lock_order::scalar_all::<Uuid>(
		&mut *holder,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		aidash_server::database::lock_order::SortedIds::new(ids[..128].iter().copied())
			.iter()
			.copied()
			.map(aidash_server::database::lock_order::LockKey::Uuid)
			.collect(),
		aidash_server::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column("id")
			.from(Record::table_name())
			.and_where(Expr::col("id").is_in(ids[..128].iter().copied().map(Expr::value)))
			.order_by("id", reinhardt::query::Order::Asc)
			.to_owned(),
	)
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
async fn waiting_candidate_scan_does_not_block_nowait_queue_lock(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	use aidash_application::ports::activation::{Approval, RecoveryCursor, SchedulingScope};
	use aidash_domain::{
		ResumeState, Run, RunMetadata, WaitingState,
		run_state::{PersistedCapability, RawRun},
	};
	use async_trait::async_trait;
	use chrono::{DateTime, Utc};
	use reinhardt::query::{Expr, ExprTrait, Query};
	use std::sync::{
		Arc,
		atomic::{AtomicBool, Ordering},
	};

	struct ProbingScope<S> {
		inner: S,
		store: Store,
		tenant: String,
		target: Uuid,
		probed: Arc<AtomicBool>,
		probe_error: Arc<tokio::sync::Mutex<Option<String>>>,
	}

	#[async_trait]
	impl<S: SchedulingScope> SchedulingScope for ProbingScope<S> {
		fn capabilities(&self) -> &[PersistedCapability] {
			self.inner.capabilities()
		}
		fn holds_recoveries(&self) -> bool {
			self.inner.holds_recoveries()
		}
		async fn placement_turn(
			&mut self,
			run: Uuid,
			space: Uuid,
			now: DateTime<Utc>,
		) -> aidash_application::Result<bool> {
			self.inner.placement_turn(run, space, now).await
		}
		async fn now(&mut self) -> aidash_application::Result<DateTime<Utc>> {
			self.inner.now().await
		}
		async fn lease_recovery_limit(&mut self, run: Uuid) -> aidash_application::Result<u32> {
			self.inner.lease_recovery_limit(run).await
		}
		async fn lease_until(
			&mut self,
			run: Uuid,
		) -> aidash_application::Result<Option<DateTime<Utc>>> {
			self.inner.lease_until(run).await
		}
		async fn candidates(
			&mut self,
			target: Option<Uuid>,
			cursor: RecoveryCursor,
		) -> aidash_application::Result<Vec<RawRun>> {
			self.inner.candidates(target, cursor).await
		}
		async fn lock_candidate(
			&mut self,
			candidate: &RawRun,
		) -> aidash_application::Result<Option<RawRun>> {
			self.inner.lock_candidate(candidate).await
		}
		async fn completion_review_decided(
			&mut self,
			id: Uuid,
		) -> aidash_application::Result<bool> {
			self.inner.completion_review_decided(id).await
		}
		async fn human_answered(&mut self, id: Uuid) -> aidash_application::Result<bool> {
			self.inner.human_answered(id).await
		}
		async fn profile_hold_resolved(
			&mut self,
			run: Uuid,
			hold_id: Uuid,
			hold_generation: u64,
		) -> aidash_application::Result<bool> {
			self.inner
				.profile_hold_resolved(run, hold_id, hold_generation)
				.await
		}
		async fn external_agent_allowance_released(
			&mut self,
			run: Uuid,
			operation: Uuid,
		) -> aidash_application::Result<Option<bool>> {
			self.inner
				.external_agent_allowance_released(run, operation)
				.await
		}
		async fn input_after(
			&mut self,
			run: Uuid,
			seq: i64,
			filter: aidash_domain::run_input::InputWakeFilter,
		) -> aidash_application::Result<bool> {
			self.inner.input_after(run, seq, filter).await
		}
		async fn operation_finished(
			&mut self,
			run: Uuid,
			operation: Uuid,
		) -> aidash_application::Result<bool> {
			self.inner.operation_finished(run, operation).await
		}
		async fn next_wait_event(
			&mut self,
			run: Uuid,
			after: i64,
			filter: &aidash_domain::WaitFilter,
		) -> aidash_application::Result<Option<DateTime<Utc>>> {
			// Probe from a separate transaction while due() is inspecting this WAITING Run,
			// using the exact FOR NO KEY UPDATE NOWAIT lock shape of subnodes::lock_for_queue.
			if run == self.target && !self.probed.swap(true, Ordering::AcqRel) {
				let mut other = self
					.store
					.pool
					.begin(&TEST_FIXTURE)
					.await
					.unwrap()
					.into_executor()
					.await
					.unwrap();
				if let Err(error) = aidash_server::database::lock_order::query_optional(
					&mut *other,
					aidash_server::database::lock_order::LockResource::TaskExecutions,
					vec![aidash_server::database::lock_order::LockKey::Uuid(
						self.target,
					)],
					aidash_server::database::lock_order::LockMode::NoKeyUpdate,
					Some(aidash_server::database::lock_order::NonBlocking::Nowait),
					Query::select()
						.column("id")
						.from("task_executions")
						.and_where(Expr::col("tenant").eq(self.tenant.clone()))
						.and_where(Expr::col("id").eq(Expr::value(self.target)))
						.to_owned(),
					None,
				)
				.await
				{
					*self.probe_error.lock().await = Some(error.to_string());
				}
				let _ = other.rollback().await;
			}
			self.inner.next_wait_event(run, after, filter).await
		}
		async fn approval(&mut self, id: Uuid) -> aidash_application::Result<Option<Approval>> {
			self.inner.approval(id).await
		}
		async fn dependencies_ready(&mut self, task: Uuid) -> aidash_application::Result<bool> {
			self.inner.dependencies_ready(task).await
		}
		async fn lease(
			&mut self,
			run: &Run,
			token: Uuid,
			seconds: i32,
			node: &str,
		) -> aidash_application::Result<Option<Run>> {
			self.inner.lease(run, token, seconds, node).await
		}
		async fn repair_lease(
			&mut self,
			run: &RunMetadata,
			token: Uuid,
			seconds: i32,
		) -> aidash_application::Result<Option<RunMetadata>> {
			self.inner.repair_lease(run, token, seconds).await
		}
		async fn invalid_state(
			&mut self,
			owned: &RunMetadata,
			token: Uuid,
			state: &RunState,
			reason: &str,
			node: &str,
		) -> aidash_application::Result<()> {
			self.inner
				.invalid_state(owned, token, state, reason, node)
				.await
		}
		async fn crash_loop(
			&mut self,
			owned: &RunMetadata,
			token: Uuid,
			state: &RunState,
			reason: &str,
			node: &str,
			lease_recoveries: u32,
		) -> aidash_application::Result<()> {
			self.inner
				.crash_loop(owned, token, state, reason, node, lease_recoveries)
				.await
		}
		async fn cancel_unloadable(
			&mut self,
			owned: &RunMetadata,
			token: Uuid,
			state: &RunState,
		) -> aidash_application::Result<()> {
			self.inner.cancel_unloadable(owned, token, state).await
		}
	}

	// Arrange: an un-due WAITING Run whose wake_at is an hour away.
	let database = database.await;
	let store = Store::from_pool(
		database.connection.into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://waiting-lock-test").unwrap(),
	)
	.await
	.unwrap();
	database.tenant("acme").await;
	let mut db = database.lease.handle();
	let waiting = Record {
		home_node: format!("{}/{}", store.deployment.as_str(), run.node.as_str()),
		phase: RunPhase::Waiting,
		pending: aidash_domain::run_state::encode(
			&RunState::Waiting(Box::new(WaitingState::TaskWait {
				wake_at: Utc::now() + Duration::hours(1),
				cursor: 0,
				resume: ResumeState::ToolCall(Box::default()),
			})),
			&Default::default(),
		)
		.unwrap()
		.into(),
		..run
	};
	Record::objects()
		.create_with_conn(&mut db, &waiting)
		.await
		.unwrap();
	// The scan leaves a sleeping Run out until something asks for it.
	let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
	crate::apps::execution::activation::repositories::durable::request_native(
		tx.as_mut(),
		waiting.id,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	let probed = Arc::new(AtomicBool::new(false));
	let probe_error = Arc::new(tokio::sync::Mutex::new(None));
	let mut tx = store
		.pool
		.begin(&TEST_FIXTURE)
		.await
		.unwrap()
		.into_executor()
		.await
		.unwrap();
	let mut scope = ProbingScope {
		inner: crate::bootstrap::activation_scheduling_scope(tx.as_mut(), false),
		store: store.clone(),
		tenant: waiting.tenant.clone(),
		target: waiting.id,
		probed: probed.clone(),
		probe_error: probe_error.clone(),
	};

	// Act
	let claimed = aidash_application::activation::lease(
		&mut scope,
		Uuid::new_v4(),
		30,
		None,
		store.deployment.as_str(),
		&mut None,
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();

	// Assert
	assert!(claimed.is_none());
	assert!(
		probed.load(Ordering::Acquire),
		"due() must actually inspect the WAITING Run"
	);
	assert_eq!(
		probe_error.lock().await.as_deref(),
		None,
		concat!(
			"scanning an un-due WAITING Run must not block ",
			"FOR NO KEY ",
			"UPDATE NOWAIT"
		)
	);
}

#[rstest]
#[case::active(RunControl::Active)]
#[case::stopped(RunControl::Cancelled)]
#[tokio::test]
async fn failure_delivery_scan_leaves_future_waits_unlocked_and_claims_due_delivery(
	#[future] database: DatabaseFixture,
	run: Record,
	#[case] control: RunControl,
) {
	use aidash_domain::{FailureTarget, WaitingState};
	use reinhardt::query::QueryStatementBuilder;

	// Assert the candidate page SQL itself takes no row lock.
	let sql = crate::apps::execution::repositories::store::run_state::failure_delivery_page(None)
		.to_string(reinhardt::query::PostgresQueryBuilder);
	assert!(
		!sql.contains(concat!("FOR ", "UPDATE")),
		"failure delivery candidate scan must not lock rows in bulk: {sql}"
	);

	// Arrange: an un-due failure_delivery Run sorts ahead of a due one.
	let database = database.await;
	let store = Store::from_pool(
		database.connection.into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://failure-delivery-lock-test").unwrap(),
	)
	.await
	.unwrap();
	database.tenant("acme").await;
	let mut db = database.lease.handle();
	let future = Record {
		control: control.clone(),
		id: Uuid::new_v4(),
		task_id: Uuid::new_v4(),
		phase: RunPhase::Waiting,
		updated_at: Utc::now() - Duration::minutes(10),
		pending: aidash_domain::run_state::encode(
			&RunState::Waiting(Box::new(WaitingState::FailureDelivery {
				target: FailureTarget::Failed,
				wake_at: Utc::now() + Duration::hours(1),
				last_delivery_error: Some("Home unavailable".into()),
			})),
			&Default::default(),
		)
		.unwrap()
		.into(),
		..run.clone()
	};
	let due_wake = if control == RunControl::Cancelled {
		Utc::now() + Duration::hours(1)
	} else {
		Utc::now() - Duration::seconds(1)
	};
	let due = Record {
		control: control.clone(),
		id: Uuid::new_v4(),
		task_id: Uuid::new_v4(),
		phase: RunPhase::Waiting,
		updated_at: Utc::now() - Duration::minutes(1),
		pending: aidash_domain::run_state::encode(
			&RunState::Waiting(Box::new(WaitingState::FailureDelivery {
				target: FailureTarget::Failed,
				wake_at: due_wake,
				last_delivery_error: None,
			})),
			&Default::default(),
		)
		.unwrap()
		.into(),
		..run
	};
	Record::objects()
		.create_with_conn(&mut db, &future)
		.await
		.unwrap();
	Record::objects()
		.create_with_conn(&mut db, &due)
		.await
		.unwrap();

	// Act
	let claimed = store
		.claim_failure_delivery(Uuid::new_v4(), 30)
		.await
		.unwrap()
		.expect("the due failure delivery must be claimed past the future one");

	// Assert
	assert_eq!(claimed.metadata.id, due.id);
	let untouched = Record::objects()
		.filter(Record::field_id().eq(future.id))
		.get_with_db(&mut db)
		.await
		.unwrap();
	assert_eq!(untouched.lease_owner, None);
	assert_eq!(untouched.revision, 0);
}

#[rstest]
#[tokio::test]
async fn stopped_saved_failure_transport_error_persists_backoff_and_releases_lease_without_starving_ready_work(
	#[future] database: DatabaseFixture,
	run: Record,
) {
	use aidash_domain::{FailureTarget, WaitingState};

	let database = database.await;
	let store = Store::from_pool(
		database.connection.into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://failure-delivery-transport-test")
			.unwrap(),
	)
	.await
	.unwrap();
	database.tenant("acme").await;
	let mut db = database.lease.handle();
	let now = Utc::now();

	// 1. Stopped Run with saved Failed target and future initial wake_at is claimed immediately on first attempt.
	let stopped = Record {
		control: RunControl::Cancelled,
		id: Uuid::new_v4(),
		task_id: Uuid::new_v4(),
		phase: RunPhase::Waiting,
		updated_at: now - Duration::minutes(10),
		pending: aidash_domain::run_state::encode(
			&RunState::Waiting(Box::new(WaitingState::FailureDelivery {
				target: FailureTarget::Failed,
				wake_at: now + Duration::hours(1),
				last_delivery_error: None,
			})),
			&Default::default(),
		)
		.unwrap()
		.into(),
		..run.clone()
	};
	let ready = Record {
		control: RunControl::Active,
		id: Uuid::new_v4(),
		task_id: Uuid::new_v4(),
		phase: RunPhase::Ready,
		updated_at: now - Duration::minutes(1),
		pending: aidash_domain::run_state::encode(
			&RunState::Ready(ReadyState {}),
			&Default::default(),
		)
		.unwrap()
		.into(),
		..run
	};
	Record::objects()
		.create_with_conn(&mut db, &stopped)
		.await
		.unwrap();
	Record::objects()
		.create_with_conn(&mut db, &ready)
		.await
		.unwrap();

	let worker = Uuid::new_v4();
	let delivery = store
		.claim_failure_delivery(worker, 30)
		.await
		.unwrap()
		.expect("first cancelled FailureDelivery attempt must be claimed immediately");
	assert_eq!(delivery.metadata.id, stopped.id);

	// 2. Simulate a transport failure through Store::finish_failure_delivery.
	store
		.finish_failure_delivery(
			&TEST_FIXTURE,
			&delivery,
			worker,
			Err(crate::Error::Unavailable("home transport timeout".into())),
		)
		.await
		.unwrap();

	let persisted = Record::objects()
		.filter(Record::field_id().eq(stopped.id))
		.get_with_db(&mut db)
		.await
		.unwrap();
	assert_eq!(persisted.phase, RunPhase::Waiting);
	assert_eq!(persisted.control, RunControl::Cancelled);
	assert_eq!(persisted.lease_owner, None);
	assert_eq!(persisted.wake_kind, "timed");
	let (RunState::Waiting(wait), _) = aidash_domain::run_state::decode(
		aidash_domain::RunPhase::Waiting,
		persisted.pending.0.clone(),
	)
	.unwrap() else {
		panic!("expected Waiting FailureDelivery after transport error");
	};
	let WaitingState::FailureDelivery {
		target,
		wake_at,
		last_delivery_error,
	} = *wait
	else {
		panic!("expected FailureDelivery wait");
	};
	assert_eq!(target, FailureTarget::Failed);
	assert!(
		last_delivery_error
			.as_deref()
			.is_some_and(|e| e.contains("home transport timeout")),
		"expected persisted delivery error, got {last_delivery_error:?}"
	);
	assert!(wake_at > now);
	assert!(
		(persisted.next_wake_at.expect("persisted next_wake_at") - wake_at)
			.num_milliseconds()
			.abs() < 5
	);

	// 3. Immediately scanning must skip the backed-off delivery and claim the ordinary Ready Run.
	assert!(
		store
			.claim_failure_delivery(Uuid::new_v4(), 30)
			.await
			.unwrap()
			.is_none(),
		"backed-off stopped delivery must not spin before wake_at"
	);
	let leased = store
		.lease_run(Uuid::new_v4(), 30)
		.await
		.unwrap()
		.expect("ordinary Ready Run must be claimed instead of starved");
	assert_eq!(leased.id, ready.id);

	// 4. Advancing wake_at into the past makes the stopped retry claimable again.
	let mut due_row = persisted.clone();
	due_row.pending = aidash_domain::run_state::encode(
		&RunState::Waiting(Box::new(WaitingState::FailureDelivery {
			target: FailureTarget::Failed,
			wake_at: Utc::now() - Duration::seconds(1),
			last_delivery_error,
		})),
		&Default::default(),
	)
	.unwrap()
	.into();
	Record::objects()
		.update_with_conn(&mut db, &due_row)
		.await
		.unwrap();
	let retried = store
		.claim_failure_delivery(Uuid::new_v4(), 30)
		.await
		.unwrap()
		.expect("due stopped FailureDelivery retry must be claimed");
	assert_eq!(retried.metadata.id, stopped.id);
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

#[rstest]
#[tokio::test]
async fn failure_delivery_refusal_blocks_until_resume(
	#[future] database: DatabaseFixture,
	mut run: Record,
) {
	use aidash_domain::{
		FailureTarget, RunControlAction, WaitingState,
		run_state::{TerminalCause, TerminalKind},
	};
	let database = database.await;
	let store = Store::from_pool(
		database.connection.into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://failure-delivery-test").unwrap(),
	)
	.await
	.unwrap();
	database.tenant("acme").await;
	let mut db = database.lease.handle();
	let sibling = run.clone();
	Record::objects()
		.create_with_conn(&mut db, &sibling)
		.await
		.unwrap();
	run.id = Uuid::new_v4();
	run.task_id = Uuid::new_v4();
	run.phase = RunPhase::Waiting;
	run.pending = run_fixtures::pending(
		RunState::Waiting(Box::new(WaitingState::FailureDelivery {
			target: FailureTarget::Failed,
			wake_at: Utc::now() - Duration::seconds(1),
			last_delivery_error: None,
		})),
		Default::default(),
	)
	.into();
	run.causes = serde_json::json!({
		"terminal_cause": TerminalCause::failed(TerminalKind::HarnessFailure,"original"),
		"unrecorded_calls":[{"tool":"submit","moved_on":false}]
	})
	.into();
	Record::objects()
		.create_with_conn(&mut db, &run)
		.await
		.unwrap();
	for attempt in 1..=3 {
		let token = Uuid::new_v4();
		let claimed = store
			.claim_failure_delivery(token, 30)
			.await
			.unwrap()
			.unwrap();
		assert_eq!(claimed.metadata.id, run.id);
		store
			.finish_failure_delivery(
				&TEST_FIXTURE,
				&claimed,
				token,
				Err(crate::Error::Conflict(format!("refusal {attempt}"))),
			)
			.await
			.unwrap();
		let mut row = Record::objects()
			.filter(Record::field_id().eq(run.id))
			.get_with_db(&mut db)
			.await
			.unwrap();
		assert_eq!(row.lease_owner, None);
		assert_eq!(
			row.causes.0["terminal_cause"],
			run.causes.0["terminal_cause"]
		);
		assert_eq!(
			row.causes.0["unrecorded_calls"],
			run.causes.0["unrecorded_calls"]
		);
		assert_eq!(
			row.control,
			if attempt == 3 {
				RunControl::Paused
			} else {
				RunControl::Active
			}
		);
		if attempt < 3 {
			row.pending.0["data"]["wake_at"] = serde_json::json!(Utc::now() - Duration::seconds(1));
			Record::objects()
				.update_with_conn(&mut db, &row)
				.await
				.unwrap();
		}
	}
	assert!(
		store
			.claim_failure_delivery(Uuid::new_v4(), 30)
			.await
			.unwrap()
			.is_none()
	);
	assert_eq!(
		store
			.lease_run(Uuid::new_v4(), 30)
			.await
			.unwrap()
			.unwrap()
			.id,
		sibling.id
	);
	let blocked = test_root(async |outside| store.run(outside, &TEST_FIXTURE, run.id).await)
		.await
		.unwrap();
	assert!(blocked.causes.wait_detail().unwrap().contains("Resume"));
	assert_eq!(blocked.recovery.repeated_refusal.as_ref().unwrap().count, 3);
	store
		.control(&TEST_FIXTURE, run.id, RunControlAction::Resume)
		.await
		.unwrap();
	let resumed = test_root(async |outside| store.run(outside, &TEST_FIXTURE, run.id).await)
		.await
		.unwrap();
	assert!(resumed.recovery.repeated_refusal.is_none());
	assert!(resumed.state.failure_delivery());
	let token = Uuid::new_v4();
	let delivery = store
		.claim_failure_delivery(token, 30)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(delivery.target, FailureTarget::Failed);
	assert!(
		store
			.claim_failure_delivery(Uuid::new_v4(), 30)
			.await
			.unwrap()
			.is_none()
	);
	store
		.finish_failure_delivery(
			&TEST_FIXTURE,
			&delivery,
			token,
			Ok(aidash_domain::TaskStatus::Completed),
		)
		.await
		.unwrap();
	let ended = test_root(async |outside| store.run(outside, &TEST_FIXTURE, run.id).await)
		.await
		.unwrap();
	assert_eq!(ended.phase(), aidash_domain::RunPhase::Completed);
	assert_eq!(ended.causes.terminal_cause, None);
	assert_eq!(
		ended.causes.unrecorded_calls,
		blocked.causes.unrecorded_calls
	);
	assert!(
		store
			.claim_failure_delivery(Uuid::new_v4(), 30)
			.await
			.unwrap()
			.is_none()
	);
}
