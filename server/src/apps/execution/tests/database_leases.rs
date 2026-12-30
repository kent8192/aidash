use super::run_fixtures::{human_pending, pending as encode_pending, run};
use crate::native_database::{DatabaseFixture, database};
use aidash_server::{
	apps::execution::models::{
		HumanRequest, Run,
		states::{HumanRequestKind, RunControl, RunPhase},
	},
	store::Store,
};
use chrono::{Duration, Utc};
use reinhardt::db::orm::Model;
use reinhardt::query::ExprTrait as _;
use rstest::rstest;
use serde_json::json;
use uuid::Uuid;

/// Gives `owner` a lease on `run` that ends at `until`. The clock lives in
/// run_leases, apart from the Run row (#1847).
async fn expired_lease(store: &Store, run: &Run, owner: Uuid, until: chrono::DateTime<Utc>) {
	sqlx::query("INSERT INTO run_leases (run_id, tenant, owner, until) VALUES ($1, $2, $3, $4)")
		.bind(run.id)
		.bind(&run.tenant)
		.bind(owner)
		.bind(until)
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();
}

async fn lease_until(store: &Store, run: Uuid) -> Option<chrono::DateTime<Utc>> {
	sqlx::query_scalar("SELECT until FROM run_leases WHERE run_id = $1")
		.bind(run)
		.fetch_optional(store.pool.fixture_driver())
		.await
		.unwrap()
}

#[rstest]
#[tokio::test]
async fn concurrent_workers_skip_locked_rows_and_recover_expired_leases(
	#[future] database: DatabaseFixture,
	run: Run,
) {
	let database = database.await;
	database.tenant("acme").await;
	let store = Store::from_pool(
		database.connection.into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://lease-test").unwrap(),
	)
	.await
	.unwrap();
	let mut db = database.lease.handle();
	let now = Utc::now();
	let mut records = Vec::new();
	for index in 0..3 {
		let mut record = run.clone();
		record.id = Uuid::new_v4();
		record.task_id = Uuid::new_v4();
		record.updated_at = now + Duration::seconds(index);
		if index == 1 {
			record.lease_owner = Some(Uuid::new_v4());
		}
		records.push(super::run_fixtures::insert_run(&store.pool, &record).await);
		if let Some(owner) = record.lease_owner {
			expired_lease(&store, &record, owner, now - Duration::seconds(1)).await;
		}
	}
	let mut lock = database.begin_fixture().await;
	aidash_server::database::lock_order::scalar_one::<Uuid>(
		&mut *lock,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			records[0].id,
		)],
		aidash_server::database::lock_order::LockMode::Update,
		None,
		reinhardt::query::Query::select()
			.column(reinhardt::query::Alias::new("id"))
			.from(reinhardt::query::Alias::new("task_executions"))
			.and_where(
				reinhardt::query::Expr::col(reinhardt::query::Alias::new("id"))
					.eq(reinhardt::query::Expr::value(records[0].id)),
			)
			.to_owned(),
	)
	.await
	.unwrap();
	let a = Uuid::new_v4();
	let b = Uuid::new_v4();
	let (first, second) = tokio::join!(store.lease_run(a, 30), store.lease_run(b, 30));
	let first = first.unwrap().unwrap();
	let second = second.unwrap().unwrap();
	assert_ne!(first.id, second.id);
	assert_eq!(first.lease_owner, Some(a));
	assert_eq!(second.lease_owner, Some(b));
	for leased in [first, second] {
		assert_ne!(leased.id, records[0].id);
		assert_eq!(leased.revision, 1);
		assert!(lease_until(&store, leased.id).await.unwrap() > now);
		assert_eq!(
			leased.recovery.lease_recoveries,
			u32::from(leased.id == records[1].id)
		);
	}
	let events = aidash_server::apps::execution::models::Event::objects()
		.filter(
			aidash_server::apps::execution::models::Event::field_kind()
				.eq("execution.lease_recovery_claimed"),
		)
		.all_with_db(&mut db)
		.await
		.unwrap();
	assert!(
		events
			.iter()
			.any(|event| event.data.0["run_id"] == records[1].id.to_string()
				&& event.data.0["lease_recoveries"] == 1
				&& event.data.0["isolated"].as_bool() == Some(true))
	);
	assert!(store.lease_run(Uuid::new_v4(), 30).await.unwrap().is_none());
	lock.rollback().await.unwrap();
	let previously_locked = store.lease_run(a, 30).await.unwrap().unwrap();
	assert_eq!(previously_locked.id, records[0].id);
	assert_eq!(previously_locked.revision, 1);
	let saved = Run::objects()
		.filter(Run::field_id().eq(records[0].id))
		.get_with_db(&mut db)
		.await
		.unwrap();
	assert!(saved.ledger_worker_ready);
	assert_eq!(saved.lease_owner, Some(a));
}

#[rstest]
#[tokio::test]
async fn workers_filter_terminal_paused_retry_and_waiting_records(
	#[future] database: DatabaseFixture,
	run: Run,
) {
	let database = database.await;
	let store = Store::from_pool(
		database.connection.into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://lease-test").unwrap(),
	)
	.await
	.unwrap();
	let scope = crate::tenant_roots::tenant_scope(&store, "acme").await;
	let thread = store
		.create_thread(&scope, "alice", "Waiting lease fixture")
		.await
		.unwrap();
	let mut db = database.lease.handle();
	use aidash_server::domain::{
		ReadyState, RecoveryState, ResumeState, RetryState, RunState, TerminalState, WaitingState,
	};
	let now = Utc::now();
	let ready = RunState::Ready(ReadyState {});
	let retry = |at| RecoveryState {
		retry: Some(RetryState {
			count: 1,
			at,
			waits: 0,
		}),
		..Default::default()
	};
	let timer = |wake_at| {
		RunState::Waiting(Box::new(WaitingState::Timer {
			wake_at,
			resume: ResumeState::Ready(ReadyState {}),
		}))
	};
	let mut eligible = Vec::new();
	for (index, (state, control, recovery, expected)) in [
		(
			RunState::Completed(TerminalState {}),
			RunControl::Active,
			RecoveryState::default(),
			false,
		),
		(
			RunState::Failed(TerminalState {}),
			RunControl::Active,
			RecoveryState::default(),
			false,
		),
		(
			RunState::Cancelled(TerminalState {}),
			RunControl::Active,
			RecoveryState::default(),
			false,
		),
		(
			ready.clone(),
			RunControl::Paused,
			RecoveryState::default(),
			false,
		),
		(
			ready.clone(),
			RunControl::Active,
			retry(now + Duration::hours(1)),
			false,
		),
		(
			timer(now + Duration::hours(1)),
			RunControl::Active,
			RecoveryState::default(),
			false,
		),
		(
			ready,
			RunControl::Active,
			retry(now - Duration::hours(1)),
			true,
		),
		(
			timer(now - Duration::hours(1)),
			RunControl::Active,
			RecoveryState::default(),
			true,
		),
		(
			timer(now + Duration::hours(1)),
			RunControl::Cancelled,
			RecoveryState::default(),
			true,
		),
	]
	.into_iter()
	.enumerate()
	{
		let record = Run {
			id: Uuid::new_v4(),
			task_id: Uuid::new_v4(),
			thread_id: thread.id,
			phase: serde_json::from_value(json!(state.phase())).unwrap(),
			control,
			pending: encode_pending(state, recovery).into(),
			updated_at: Utc::now() + Duration::seconds(index as i64),
			..run.clone()
		};
		let saved = super::run_fixtures::insert_run(&store.pool, &record).await;
		if expected {
			eligible.push((saved.updated_at, saved.id));
		}
	}
	// A waiting request becomes runnable only after its persisted response exists.
	for (kind, control, answered, expected) in [
		(HumanRequestKind::Question, RunControl::Active, false, false),
		(HumanRequestKind::Question, RunControl::Active, true, true),
		(
			HumanRequestKind::McpConnection,
			RunControl::Paused,
			true,
			false,
		),
		(
			HumanRequestKind::McpConnection,
			RunControl::Cancelled,
			false,
			true,
		),
	] {
		let request_id = Uuid::new_v4();
		let record = Run {
			id: Uuid::new_v4(),
			task_id: Uuid::new_v4(),
			thread_id: thread.id,
			phase: RunPhase::Ready,
			updated_at: Utc::now() + Duration::seconds(20),
			..run.clone()
		};
		let mut saved = super::run_fixtures::insert_run(&store.pool, &record).await;
		let request = HumanRequest::build()
			.tenant("acme")
			.id(request_id)
			.thread_id(saved.thread_id)
			.run(saved.id)
			.kind(kind)
			.prompt("Continue?")
			.response(answered.then(|| json!({"answer":"yes"}).into()))
			.request_key(format!("worker-lease-fixture-{request_id}"))
			.answered_by(None)
			.participant_recipient(None)
			.finish();
		HumanRequest::objects()
			.create_with_conn(&mut db, &request)
			.await
			.unwrap();
		saved.phase = RunPhase::Waiting;
		// Every change of control names its revision (ADR 0226).
		saved.control_revision += i64::from(control != saved.control);
		saved.control = control;
		saved.pending = human_pending(request_id).into();
		let saved = super::run_fixtures::try_update_run(&store.pool, &saved)
			.await
			.unwrap();
		if expected {
			eligible.push((saved.updated_at, saved.id));
		}
	}
	// Within this Card, queue order uses the persisted timestamp and ID.
	let persisted = Run::objects().all().all_with_db(&mut db).await.unwrap();
	for (updated_at, id) in &mut eligible {
		*updated_at = persisted
			.iter()
			.find(|run| run.id == *id)
			.unwrap()
			.updated_at;
	}
	eligible.sort();
	for (_, id) in eligible {
		let leased = store.lease_run(Uuid::new_v4(), 30).await.unwrap().unwrap();
		assert_eq!(
			leased.id, id,
			"unexpected queue record: state={:?}, recovery={:?}",
			leased.state, leased.recovery
		);
	}
	assert!(store.lease_run(Uuid::new_v4(), 30).await.unwrap().is_none());
}

#[rstest]
#[tokio::test]
async fn fourth_lease_recovery_enters_failure_delivery_and_records_crash_loop(
	#[future] database: DatabaseFixture,
	mut run: Run,
) {
	use aidash_server::apps::execution::models::Event;
	let database = database.await;
	database.tenant("acme").await;
	let store = Store::from_pool(
		database.connection.into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://lease-test").unwrap(),
	)
	.await
	.unwrap();
	run.lease_owner = Some(Uuid::new_v4());
	// One claim-time recovery plus three Isolated Steps that each charged one.
	run.pending.0["recovery"]["lease_recoveries"] = json!(6);
	let mut db = database.lease.handle();
	super::run_fixtures::insert_run(&store.pool, &run).await;
	let owner = run.lease_owner.unwrap();
	expired_lease(&store, &run, owner, Utc::now() - Duration::seconds(1)).await;
	assert!(store.lease_run(Uuid::new_v4(), 30).await.unwrap().is_none());
	let saved = Run::objects()
		.filter(Run::field_id().eq(run.id))
		.get_with_db(&mut db)
		.await
		.unwrap();
	assert_eq!(saved.phase, RunPhase::Waiting);
	assert_eq!(saved.pending.0["data"]["reason"], "failure_delivery");
	assert_eq!(
		saved.run_causes().wait_detail(),
		Some(
			"This step was taken over from its worker 5 times in a row because the worker stopped, stalled or was cut off from the database, so Aidash stopped retrying it."
		)
	);
	assert!(saved.lease_owner.is_none());
	let events = Event::objects()
		.filter(Event::field_kind().eq("execution.crash_loop"))
		.all_with_db(&mut db)
		.await
		.unwrap();
	assert!(
		events
			.iter()
			.any(|event| event.data.0["run_id"] == run.id.to_string()
				&& event.data.0["lease_recoveries"] == 5)
	);
}

#[rstest]
#[tokio::test]
async fn isolated_step_charge_is_lease_fenced_and_keeps_the_revision(
	#[future] database: DatabaseFixture,
	mut run: Run,
) {
	use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
	let database = database.await;
	database.tenant("acme").await;
	let store = Store::from_pool(
		database.connection.into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://lease-test").unwrap(),
	)
	.await
	.unwrap();
	run.lease_owner = Some(Uuid::new_v4());
	run.pending.0["recovery"]["lease_recoveries"] = json!(2);
	let mut db = database.lease.handle();
	super::run_fixtures::insert_run(&store.pool, &run).await;
	let owner = run.lease_owner.unwrap();
	expired_lease(&store, &run, owner, Utc::now() - Duration::seconds(1)).await;
	let token = Uuid::new_v4();
	let leased = store.lease_run(token, 30).await.unwrap().unwrap();
	// A later claim leaves the count: the lost Isolated Step charged it.
	assert_eq!(leased.recovery.lease_recoveries, 2);
	let scope = TenancyScope::Deployment(DeploymentScopeReason::ActivationClaim);
	assert!(
		!store
			.charge_lease_recovery(&scope, run.id, Uuid::new_v4(), 3)
			.await
			.unwrap()
	);
	assert!(
		store
			.charge_lease_recovery(&scope, run.id, token, 3)
			.await
			.unwrap()
	);
	let saved = Run::objects()
		.filter(Run::field_id().eq(run.id))
		.get_with_db(&mut db)
		.await
		.unwrap();
	assert_eq!(saved.pending.0["recovery"]["lease_recoveries"], 3);
	assert_eq!(saved.revision, leased.revision);
	assert_eq!(saved.lease_owner, Some(token));
}

/// A worker gets its own expired lease back while nobody else took the Run,
/// and never once another worker took it (#786).
#[rstest]
#[tokio::test]
async fn a_worker_renews_its_own_expired_lease_until_another_takes_the_run(
	#[future] database: DatabaseFixture,
	run: Run,
) {
	use aidash_application::tenancy::{DeploymentScopeReason, TenancyScope};
	// Arrange: two leases expired during an outage, held by two workers.
	let database = database.await;
	database.tenant("acme").await;
	let store = Store::from_pool(
		database.connection.into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://lease-test").unwrap(),
	)
	.await
	.unwrap();
	let mut db = database.lease.handle();
	let mut leased = Vec::new();
	for _ in 0..2 {
		let mut record = run.clone();
		record.id = Uuid::new_v4();
		record.task_id = Uuid::new_v4();
		record.lease_owner = Some(Uuid::new_v4());
		leased.push(super::run_fixtures::insert_run(&store.pool, &record).await);
		let owner = record.lease_owner.unwrap();
		expired_lease(&store, &record, owner, Utc::now() - Duration::seconds(40)).await;
	}
	let (kept, lost) = (&leased[0], &leased[1]);
	let scope = TenancyScope::Deployment(DeploymentScopeReason::ActivationClaim);
	// Act: the first owner comes back before anyone claims; a stranger and a
	// claim try in between.
	let stranger = store
		.renew_lease(&scope, kept.id, Uuid::new_v4(), 30)
		.await
		.unwrap();
	let renewed = store
		.renew_lease(&scope, kept.id, kept.lease_owner.unwrap(), 30)
		.await
		.unwrap();
	let taken = store.lease_run(Uuid::new_v4(), 30).await.unwrap().unwrap();
	let late = store
		.renew_lease(&scope, lost.id, lost.lease_owner.unwrap(), 30)
		.await
		.unwrap();
	// Assert: only the owner renews, and the claim takes the other Run, whose
	// old owner no longer renews it.
	assert!(!stranger);
	assert!(renewed);
	let saved = Run::objects()
		.filter(Run::field_id().eq(kept.id))
		.get_with_db(&mut db)
		.await
		.unwrap();
	assert_eq!(saved.lease_owner, kept.lease_owner);
	assert!(lease_until(&store, kept.id).await.unwrap() > Utc::now());
	assert_eq!(taken.id, lost.id);
	assert_eq!(taken.recovery.lease_recoveries, 1);
	assert!(!late);
	assert!(store.lease_run(Uuid::new_v4(), 30).await.unwrap().is_none());
}

/// A recovery used to allocate a sequence outside the shared lock. A reader
/// resuming from that event could miss the lock holder's earlier insert. A busy
/// Run is passed over (ADR 0257), so the pass finds nothing and leaves no trace.
#[rstest]
#[tokio::test]
async fn a_busy_event_writer_rolls_back_the_entire_recovery_claim(
	#[future] database: DatabaseFixture,
	mut run: Run,
) {
	use aidash_server::apps::execution::models::Event;
	use reinhardt::query::Expr;

	let database = database.await;
	database.tenant("acme").await;
	let store = Store::from_pool(
		database.connection.clone().into_postgres().unwrap(),
		aidash_domain::nodes::DeploymentId::parse("aidash://recovery-order").unwrap(),
	)
	.await
	.unwrap();
	let mut db = database.lease.handle();
	run.lease_owner = Some(Uuid::new_v4());
	super::run_fixtures::insert_run(&store.pool, &run).await;
	let owner = run.lease_owner.unwrap();
	expired_lease(&store, &run, owner, Utc::now() - Duration::seconds(1)).await;
	let mut writer = database.begin_fixture().await;
	aidash_server::database::lock_order::advisory_xact(
		&mut *writer,
		aidash_server::database::lock_order::LockResource::AdvisoryEventPublicationSequence,
		aidash_server::database::lock_order::LockKey::Int(71_003_201),
		vec![Expr::value(71_003_201_i64).into()],
	)
	.await
	.unwrap();

	let token = Uuid::new_v4();
	let passed = tokio::time::timeout(
		std::time::Duration::from_secs(3),
		store.lease_run(token, 30),
	)
	.await
	.expect("the claimant must yield while the writer still holds the key")
	.unwrap();
	assert!(
		passed.is_none(),
		"an unordered recovery must not commit: {passed:?}"
	);
	let saved = Run::objects()
		.filter(Run::field_id().eq(run.id))
		.get_with_db(&mut db)
		.await
		.unwrap();
	assert_eq!(saved.lease_owner, run.lease_owner);
	assert_eq!(saved.revision, run.revision);
	assert_eq!(saved.pending, run.pending);
	let evidence =
		|| Event::objects().filter(Event::field_kind().eq("execution.lease_recovery_claimed"));
	assert!(evidence().all_with_db(&mut db).await.unwrap().is_empty());

	writer.commit().await.unwrap();
	let claimed = store.lease_run(token, 30).await.unwrap().unwrap();
	assert_eq!(claimed.id, run.id);
	assert_eq!(claimed.lease_owner, Some(token));
	assert_eq!(claimed.recovery.lease_recoveries, 1);
	let rows = evidence().all_with_db(&mut db).await.unwrap();
	assert_eq!(rows.len(), 1);
	assert_eq!(rows[0].data.0["run_id"], run.id.to_string());
}
