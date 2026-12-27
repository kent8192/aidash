use super::upstream_fixtures;
use super::*;
use aidash_server::database::test_root;
use reinhardt::ServerRouter as Router;
use reinhardt::query::{Alias, Expr, PostgresQueryBuilder, Query};
use reinhardt::test::fixtures::server::TestServerGuard;
use serde_json::Value;
use std::sync::atomic::Ordering;
use upstream_fixtures::{reply, upstream};
fn a(name: &str) -> Alias {
	Alias::new(name)
}
async fn damage(store: &Store, id: Uuid, phase: RunPhase, pending: Value, context: Value) {
	{
		let query_bind_1 = id;
		let query_bind_2 = pending;
		let query_bind_3 = context;
		sqlx::query(
			&Query::update()
				.table(a("task_executions"))
				.value(a("phase"), phase.as_str())
				.value_expr(
					a("pending"),
					SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(query_bind_2.to_owned()).into()],
					),
				)
				.value_expr(
					a("context"),
					SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(query_bind_3.to_owned()).into()],
					),
				)
				.and_where(Expr::col(a("id")).eq(SimpleExpr::CustomWithExpr(
					"(?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(store.pool.fixture_driver())
		.await
	}
	.unwrap();
}
async fn create(f: &Federation, agent: &Entry, thread: Uuid) -> Run {
	let task = running_task(f, agent, thread, None).await;
	common::local_run(&f.store, &ACME, &task, agent).await
}
/// A Run in a Thread of its own. One Agent's Runs in one Thread share its
/// Working Area and run one at a time (#1008), so independent Runs each get
/// a Thread.
async fn create_alone(f: &Federation, agent: &Entry, title: &str) -> Run {
	let thread = f.store.create_thread(&ACME, "alice", title).await.unwrap();
	create(f, agent, thread.id).await
}
#[rstest::rstest]
#[tokio::test]
async fn malformed_rows_fail_without_effect_replay_and_healthy_work_continues(
	#[from(super::store)] _store_fixture: StoreFuture,
	#[from(super::federation)]
	#[with(_store_fixture.clone())]
	_federation: common::RuntimeFuture,
	#[from(upstream_fixtures::hits)] calls: Arc<std::sync::atomic::AtomicUsize>,
	#[from(malformed_rows_fail_without_effect_replay_and_healthy_work_continues_router)]
	#[with(calls.clone())]
	_router: Arc<Router>,
	#[future(awt)]
	#[from(upstream)]
	#[with(_router.clone())]
	server: TestServerGuard,
) {
	let (store, url, schema) = _store_fixture.clone().await.parts();
	let f = _federation.await.federation;

	let endpoint = format!("{}/v1", server.url);
	// The model fixture is a Keyless endpoint on loopback (ADR 0036).
	f.store.keyless.permit_origin_of(&endpoint).unwrap();
	test_root(async |outside| f.registry.register(outside, &aidash_domain::tenancy::TenantName::new("acme").unwrap(), entry("model","model",json!({"provider":"openai_compatible","model_id":"fixture","endpoint":endpoint,"context_window":128000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}))).await).await.unwrap();
	let agent = test_root(async |outside| f
		.registry
		.register(outside, &aidash_domain::tenancy::TenantName::new("acme").unwrap(), entry(
			"agent",
			"research",
			json!({"model":{"id":"model","version":"1.0.0"},"instructions":"Finish","bindings":[],"remove_default":[]}),
		))
		.await).await
		.unwrap();
	let thread = store
		.create_thread(&ACME, "alice", "Isolation")
		.await
		.unwrap();
	let mut damaged = vec![];
	for (phase, pending, context) in [
		(RunPhase::Ready, json!({}), common::context(json!({}))),
		(
			RunPhase::Waiting,
			json!({"state_version":1,"data":{"reason":"timer","wake_at":"not-a-timestamp","resume":{"phase":"READY","data":{}}},"recovery":{"retry":null}}),
			common::context(json!({})),
		),
		(
			RunPhase::Ready,
			common::pending(RunState::default()),
			json!([]),
		),
		(
			RunPhase::Ready,
			common::pending(RunState::default()),
			common::context(
				json!({"history":[{"kind":"tool","result":{"sensitive":"must not appear in diagnostics"}}]}),
			),
		),
	] {
		let run = create(&f, &agent, thread.id).await;
		damage(&store, run.id, phase, pending, context).await;
		damaged.push(run);
	}
	// State a newer build wrote (a later state version, a wait reason this build lacks)
	// is intact: it waits for a capable worker instead of being repaired into failure.
	let mut newer = vec![];
	for (phase, pending) in [
		(
			RunPhase::Ready,
			json!({"state_version":2,"data":{},"recovery":{"retry":null}}),
		),
		(
			RunPhase::Waiting,
			json!({"state_version":1,"data":{"reason":"unknown"},"recovery":{"retry":null}}),
		),
	] {
		let run = create(&f, &agent, thread.id).await;
		damage(&store, run.id, phase, pending, common::context(json!({}))).await;
		newer.push((run, phase));
	}
	// An independent unsafe-effect journal is retained even when the Run state
	// cannot say which effect completed. No new effect may be inferred/replayed.
	let journal = Query::insert()
		.into_table(a("invocations"))
		.columns([
			a("run_id"),
			a("idempotency_key"),
			a("tool"),
			a("input"),
			a("status"),
			a("replay_safe"),
			Alias::new("tenant"),
		])
		.from_subquery(
			Query::select()
				.expr(Expr::value(damaged[0].id))
				.expr(Expr::value("uncertain-before-upgrade"))
				.expr(Expr::value("unsafe"))
				.expr(Expr::value(json!({"write":true})))
				.expr(Expr::value("UNCERTAIN"))
				.expr(Expr::value(false))
				.expr(Expr::value("acme"))
				.to_owned(),
		)
		.to_string(PostgresQueryBuilder);
	sqlx::query(&journal)
		.execute(store.pool.fixture_driver())
		.await
		.unwrap();
	let healthy_thread = store
		.create_thread(&ACME, "alice", "Healthy")
		.await
		.unwrap();
	let healthy = create(&f, &agent, healthy_thread.id).await;
	let worker = aidash_server::harness::Harness {
		federation: f.clone(),
	};
	for _ in 0..16 {
		worker.worker_once().await.unwrap();
	}
	let finished = aidash_server::database::test_root(async |outside| {
		store.run(outside, &ACME, healthy.id).await
	})
	.await
	.unwrap();
	assert_eq!(
		finished.phase(),
		RunPhase::Completed,
		"{finished:?}; calls={}",
		calls.load(Ordering::SeqCst)
	);
	assert_eq!(calls.load(Ordering::SeqCst), 1);
	for run in damaged {
		let inspected = test_root(async |outside| store.inspect_run(outside, &ACME, run.id).await)
			.await
			.unwrap();
		assert_eq!(inspected.phase, RunPhase::Failed);
		assert_eq!(
			aidash_server::database::test_root(async |outside| store
				.task(outside, &ACME, run.task_id)
				.await)
			.await
			.unwrap()
			.status,
			TaskStatus::Failed
		);
		assert!(!inspected.causes.end_detail().unwrap().contains("sensitive"));
	}
	for (run, phase) in newer {
		let inspected = test_root(async |outside| store.inspect_run(outside, &ACME, run.id).await)
			.await
			.unwrap();
		assert_eq!(inspected.phase, phase, "{inspected:?}");
		assert_ne!(
			aidash_server::database::test_root(async |outside| store
				.task(outside, &ACME, run.task_id)
				.await)
			.await
			.unwrap()
			.status,
			TaskStatus::Failed
		);
	}
	let retained: i64 = sqlx::query_scalar(
		&Query::select()
			.expr(Expr::cust("COUNT(*)"))
			.from(a("invocations"))
			.and_where(Expr::col(a("idempotency_key")).eq(Expr::value("uncertain-before-upgrade")))
			.and_where(Expr::col(a("status")).eq(Expr::value("UNCERTAIN")))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(retained, 1);
	drop(server);
	cleanup(store, &url, &schema).await;
}
#[rstest::rstest]
#[tokio::test]
async fn malformed_state_respects_pause_live_lease_terminal_and_stop_controls(
	#[from(super::store)] _store_fixture: StoreFuture,
	#[from(super::federation)]
	#[with(_store_fixture.clone())]
	_federation: common::RuntimeFuture,
) {
	let (store, url, schema) = _store_fixture.clone().await.parts();
	let f = _federation.await.federation;
	let agent = seed(&f.registry).await;
	let paused = create_alone(&f, &agent, "Controls").await;
	store
		.control(&ACME, paused.id, RunControlAction::Pause)
		.await
		.unwrap();
	damage(&store, paused.id, RunPhase::Ready, json!({}), json!([])).await;
	let live = create_alone(&f, &agent, "Controls").await;
	let token = Uuid::new_v4();
	let leased = store.lease_run(token, 30).await.unwrap().unwrap();
	assert_eq!(leased.id, live.id);
	damage(&store, live.id, RunPhase::Ready, json!({}), json!([])).await;
	let terminal = create_alone(&f, &agent, "Controls").await;
	damage(
		&store,
		terminal.id,
		RunPhase::Completed,
		json!({}),
		json!([]),
	)
	.await;
	assert!(store.lease_run(Uuid::new_v4(), 30).await.unwrap().is_none());
	assert_eq!(
		test_root(async |outside| store.inspect_runs(outside, &ACME).await)
			.await
			.unwrap()
			.len(),
		3
	);
	assert_eq!(
		test_root(async |outside| store.inspect_run(outside, &ACME, paused.id).await)
			.await
			.unwrap()
			.control,
		RunControl::Paused
	);
	assert_eq!(
		test_root(async |outside| store.inspect_run(outside, &ACME, live.id).await)
			.await
			.unwrap()
			.lease_owner,
		Some(token)
	);
	assert_eq!(
		test_root(async |outside| store.inspect_run(outside, &ACME, terminal.id).await)
			.await
			.unwrap()
			.phase,
		RunPhase::Completed
	);
	assert!(
		store
			.control(&ACME, paused.id, RunControlAction::Resume)
			.await
			.is_err()
	);
	store
		.control(&ACME, paused.id, RunControlAction::Cancel)
		.await
		.unwrap();
	let worker = aidash_server::harness::Harness {
		federation: f.clone(),
	};
	worker.worker_once().await.unwrap();
	worker.worker_once().await.unwrap();
	assert_eq!(
		test_root(async |outside| store.inspect_run(outside, &ACME, paused.id).await)
			.await
			.unwrap()
			.phase,
		RunPhase::Cancelled
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.task(outside, &ACME, paused.task_id)
			.await)
		.await
		.unwrap()
		.status,
		TaskStatus::Cancelled
	);
	cleanup(store, &url, &schema).await;
}
#[rstest::rstest]
#[tokio::test]
async fn bounded_recovery_advances_past_a_full_page_of_future_waits(
	#[from(super::store)] _store_fixture: StoreFuture,
	#[from(super::federation)]
	#[with(_store_fixture.clone())]
	_federation: common::RuntimeFuture,
) {
	let (store, url, schema) = _store_fixture.clone().await.parts();
	let f = _federation.await.federation;
	let agent = seed(&f.registry).await;
	let mut ids = Vec::new();
	for _ in 0..128 {
		let run = create_alone(&f, &agent, "Paging").await;
		ids.push(run.id);
		damage(
			&store,
			run.id,
			RunPhase::Waiting,
			common::pending(RunState::Waiting(Box::new(WaitingState::Timer {
				wake_at: chrono::Utc::now() + chrono::Duration::hours(1),
				resume: ResumeState::Ready(Default::default()),
			}))),
			common::context(json!({})),
		)
		.await;
	}
	let _holder = store.pool.fixture_driver().begin().await.unwrap();
	let mut holder = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let ids = aidash_server::database::lock_order::SortedIds::new(ids);
	let locked = aidash_server::database::lock_order::scalar_all::<Uuid>(
		&mut *holder,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		ids.iter()
			.copied()
			.map(aidash_server::database::lock_order::LockKey::Uuid)
			.collect(),
		aidash_server::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column(a("id"))
			.from(a("task_executions"))
			.and_where(Expr::col(a("id")).is_in(ids.iter().copied().map(Expr::value)))
			.order_by(a("id"), reinhardt::query::Order::Asc)
			.to_owned(),
	)
	.await
	.unwrap();
	assert_eq!(locked.len(), 128);
	let healthy = create_alone(&f, &agent, "Paging").await;
	assert_eq!(
		store
			.lease_run(Uuid::new_v4(), 30)
			.await
			.unwrap()
			.unwrap()
			.id,
		healthy.id
	);
	assert!(
		tokio::time::timeout(
			std::time::Duration::from_secs(3),
			store.lease_run(Uuid::new_v4(), 30)
		)
		.await
		.unwrap()
		.unwrap()
		.is_none()
	);
	holder.rollback().await.unwrap();
	cleanup(store, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn resume_clears_a_system_pause_even_when_the_pending_state_does_not_change(
	#[from(super::store)] _store_fixture: StoreFuture,
	#[from(super::federation)]
	#[with(_store_fixture.clone())]
	_federation: common::RuntimeFuture,
) {
	use aidash_application::{ports::ExecutionRecoveryStore, recovery::Pause};
	use aidash_server::apps::execution::repositories::RecoveryRepository;

	let (store, url, schema) = _store_fixture.clone().await.parts();
	let f = _federation.await.federation;
	let agent = seed(&f.registry).await;
	let run = create_alone(&f, &agent, "Resume").await;
	let token = Uuid::new_v4();
	let owned = store.lease_run(token, 60).await.unwrap().unwrap();
	assert_eq!(owned.id, run.id);
	RecoveryRepository {
		store: store.clone(),
	}
	.pause(&owned, token, "route unavailable", Pause::MediaRoute, None)
	.await
	.unwrap();
	let paused = store.run(&ACME, run.id).await.unwrap();
	assert_eq!(paused.control, RunControl::Paused);
	assert_eq!(paused.causes.wait_detail(), Some("route unavailable"));

	let resumed = store
		.control(&ACME, run.id, RunControlAction::Resume)
		.await
		.unwrap();
	assert_eq!(resumed.control, RunControl::Active);
	assert!(resumed.causes.current_wait.is_none());
	let stored = store.run(&ACME, run.id).await.unwrap();
	assert_eq!(stored.causes, resumed.causes);
	assert_eq!(
		stored.stored_pending().unwrap(),
		paused.stored_pending().unwrap()
	);
	cleanup(store, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn resume_after_a_second_pause_keeps_the_question_under_the_run_lock(
	#[from(super::store)] _store_fixture: StoreFuture,
	#[from(super::federation)]
	#[with(_store_fixture.clone())]
	_federation: common::RuntimeFuture,
) {
	let (store, url, schema) = _store_fixture.await.parts();
	let f = _federation.await.federation;
	let agent = seed(&f.registry).await;
	let run = create_alone(&f, &agent, "Question").await;
	let token = Uuid::new_v4();
	let mut owned = store.lease_run(token, 60).await.unwrap().unwrap();
	assert_eq!(owned.id, run.id);
	common::pause_leased_question(&f, &mut owned, token).await;
	let held = store
		.control(&ACME, run.id, RunControlAction::Pause)
		.await
		.unwrap();
	assert_eq!(held.causes.wait_detail(), Some("authority withdrawn"));
	let resumed = store
		.control(&ACME, run.id, RunControlAction::Resume)
		.await
		.unwrap();
	assert_eq!(resumed.control, RunControl::Active);
	assert_eq!(resumed.causes.wait_detail(), Some("Waiting for an answer"));
	let stored = store.run(&ACME, run.id).await.unwrap();
	assert_eq!(stored.causes, resumed.causes);
	assert_eq!(
		stored.stored_pending().unwrap(),
		owned.stored_pending().unwrap()
	);
	cleanup(store, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn resume_restores_failure_delivery_under_the_run_lock(
	#[from(super::store)] _store_fixture: StoreFuture,
	#[from(super::federation)]
	#[with(_store_fixture.clone())]
	_federation: common::RuntimeFuture,
) {
	use aidash_application::{ports::ExecutionRecoveryStore, recovery::Pause};
	use aidash_domain::run_state::{
		FailureTarget, RunEvent, RunSlot, StepObservation, TerminalCause, TerminalKind, WaitKind,
		next,
	};
	use aidash_server::apps::execution::repositories::RecoveryRepository;

	let (store, url, schema) = _store_fixture.await.parts();
	let f = _federation.await.federation;
	let agent = seed(&f.registry).await;
	let run = create_alone(&f, &agent, "Resume delivery").await;
	let token = Uuid::new_v4();
	let mut owned = store.lease_run(token, 60).await.unwrap().unwrap();
	assert_eq!(owned.id, run.id);
	let recovery = RecoveryRepository {
		store: store.clone(),
	};
	let transition = next(
		RunSlot::from_run(&owned),
		RunEvent::Observed(StepObservation::FailureDeliveryEntered {
			target: FailureTarget::Failed,
			wake_at: owned.updated_at,
			declared_cause: Some(TerminalCause::new(TerminalKind::CouldNot)),
			ending_cause: TerminalCause::new(TerminalKind::HarnessFailure),
			detail: "delivering failure".into(),
		}),
		owned.updated_at,
	)
	.unwrap();
	transition.slot.apply_to_run(&mut owned);
	recovery
		.save(&owned, token, transition.effects.event_kind)
		.await
		.unwrap();
	let token = Uuid::new_v4();
	let delivering = store.lease_run(token, 60).await.unwrap().unwrap();
	assert_eq!(delivering.id, run.id);
	recovery
		.pause(
			&delivering,
			token,
			"authority withdrawn",
			Pause::Authority,
			None,
		)
		.await
		.unwrap();
	let paused = store.run(&ACME, run.id).await.unwrap();
	assert_eq!(paused.causes.wait_detail(), Some("authority withdrawn"));
	let resumed = store
		.control(&ACME, run.id, RunControlAction::Resume)
		.await
		.unwrap();
	assert_eq!(resumed.control, RunControl::Active);
	assert_eq!(
		resumed.causes.current_wait.as_ref().unwrap().kind,
		WaitKind::Delivery
	);
	assert_eq!(resumed.causes.ended_by(), Some(TerminalKind::CouldNot));
	let stored = store.run(&ACME, run.id).await.unwrap();
	assert_eq!(stored.causes, resumed.causes);
	assert_eq!(
		stored.stored_pending().unwrap(),
		delivering.stored_pending().unwrap()
	);
	cleanup(store, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn invalid_context_failure_delivery_can_resume_without_effect_execution(
	#[from(super::store)] _store_fixture: StoreFuture,
	#[from(super::federation)]
	#[with(_store_fixture.clone())]
	_federation: common::RuntimeFuture,
) {
	let (store, url, schema) = _store_fixture.clone().await.parts();
	let f = _federation.await.federation;
	let agent = seed(&f.registry).await;
	let ordinary = create_alone(&f, &agent, "Delivery").await;
	store
		.control(&ACME, ordinary.id, RunControlAction::Pause)
		.await
		.unwrap();
	damage(
		&store,
		ordinary.id,
		RunPhase::Ready,
		common::pending(RunState::default()),
		json!([]),
	)
	.await;
	assert!(
		store
			.control(&ACME, ordinary.id, RunControlAction::Resume)
			.await
			.is_err(),
		"ordinary execution must still reject an invalid Context"
	);
	let run = create_alone(&f, &agent, "Delivery").await;
	damage(
		&store,
		run.id,
		RunPhase::Ready,
		common::pending(RunState::default()),
		json!([]),
	)
	.await;
	// Claiming repairs only the disposition; it never constructs a usable Context.
	assert!(store.lease_run(Uuid::new_v4(), 30).await.unwrap().is_none());
	let pending = test_root(async |outside| store.inspect_run(outside, &ACME, run.id).await)
		.await
		.unwrap();
	assert!(pending.state.as_ref().unwrap().failure_delivery());
	assert!(pending.context.is_none());
	assert!(pending.state_error.is_some());
	store
		.control(&ACME, run.id, RunControlAction::Pause)
		.await
		.unwrap();
	let worker = aidash_server::harness::Harness {
		federation: f.clone(),
	};
	worker.worker_once().await.unwrap();
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.task(outside, &ACME, run.task_id)
			.await)
		.await
		.unwrap()
		.status,
		TaskStatus::Running
	);
	let resumed = store
		.control(&ACME, run.id, RunControlAction::Resume)
		.await
		.unwrap();
	assert_eq!(resumed.control, RunControl::Active);
	assert!(resumed.state.as_ref().unwrap().failure_delivery());
	assert!(pending.causes.current_wait.is_some());
	assert_eq!(resumed.causes, pending.causes);
	worker.worker_once().await.unwrap();
	assert_eq!(
		test_root(async |outside| store.inspect_run(outside, &ACME, run.id).await)
			.await
			.unwrap()
			.phase,
		RunPhase::Failed
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| store
			.task(outside, &ACME, run.task_id)
			.await)
		.await
		.unwrap()
		.status,
		TaskStatus::Failed
	);
	let context: Value = sqlx::query_scalar(
		&Query::select()
			.column(a("context"))
			.from(a("task_executions"))
			.and_where(Expr::col(a("id")).eq(Expr::value(run.id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(context, json!([]), "diagnostic Context remains unmodified");
	let effects: i64 = sqlx::query_scalar(
		&Query::select()
			.expr(Expr::cust("COUNT(*)"))
			.from(a("invocations"))
			.and_where(Expr::col(a("run_id")).eq(Expr::value(run.id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(effects, 0);
	assert_eq!(
		test_root(async |outside| store.inspect_run(outside, &ACME, run.id).await)
			.await
			.unwrap()
			.step,
		0
	);
	// seed's provider endpoint is unavailable: any provider replay would fail
	// worker_once rather than delivering the task's Failed disposition.
	cleanup(store, &url, &schema).await;
}

/// The Agent declared `could_not`, then saving its completion failed, so
/// Aidash delivers the failure instead (#1848). The Task still ends with the
/// Agent's word and reason, not as Aidash's own failure.
#[rstest::rstest]
#[tokio::test]
async fn a_declared_could_not_keeps_its_reason_through_failure_delivery(
	#[from(super::store)] _store_fixture: StoreFuture,
	#[from(super::federation)]
	#[with(_store_fixture.clone())]
	_federation: common::RuntimeFuture,
) {
	const REASON: &str = "the source files are encrypted";
	let (store, url, schema) = _store_fixture.clone().await.parts();
	let f = _federation.await.federation;
	let agent = seed(&f.registry).await;
	let run = create_alone(&f, &agent, "Declared").await;
	damage(
		&store,
		run.id,
		RunPhase::Ready,
		common::pending(RunState::default()),
		json!([]),
	)
	.await;
	sqlx::query(
		&Query::update()
			.table(a("task_executions"))
			.value(
				a("causes"),
				json!({"terminal_cause": {"kind": "could_not", "detail": REASON}}),
			)
			.and_where(Expr::col(a("id")).eq(Expr::value(run.id)))
			.to_string(PostgresQueryBuilder),
	)
	.execute(store.pool.fixture_driver())
	.await
	.unwrap();
	assert!(store.lease_run(Uuid::new_v4(), 30).await.unwrap().is_none());
	let pending = test_root(async |outside| store.inspect_run(outside, &ACME, run.id).await)
		.await
		.unwrap();
	assert!(pending.state.as_ref().unwrap().failure_delivery());
	let causes = &pending.causes;
	assert_eq!(
		causes.ended_by(),
		Some(aidash_domain::run_state::TerminalKind::CouldNot),
		"the failure must not replace the declared end"
	);
	assert!(causes.current_wait.is_some(), "{causes:?}");
	aidash_server::harness::Harness {
		federation: f.clone(),
	}
	.worker_once()
	.await
	.unwrap();
	let ended = test_root(async |outside| store.inspect_run(outside, &ACME, run.id).await)
		.await
		.unwrap();
	assert_eq!(ended.phase, RunPhase::Failed);
	let causes = &ended.causes;
	assert_eq!(
		causes.ended_by(),
		Some(aidash_domain::run_state::TerminalKind::CouldNot)
	);
	assert_eq!(causes.end_detail(), Some(REASON));
	assert!(causes.current_wait.is_none(), "{causes:?}");
	let task = aidash_server::database::test_root(async |outside| {
		store.task(outside, &ACME, run.task_id).await
	})
	.await
	.unwrap();
	assert_eq!(task.status, TaskStatus::Failed);
	assert_eq!(
		task.outcome,
		Some(aidash_domain::goal::TaskOutcome::CouldNot)
	);
	assert_eq!(task.outcome_reason.as_deref(), Some(REASON));
	cleanup(store, &url, &schema).await;
}

use reinhardt::query::SimpleExpr;

#[rstest::fixture]
fn malformed_rows_fail_without_effect_replay_and_healthy_work_continues_router(
	#[from(upstream_fixtures::hits)] calls: Arc<std::sync::atomic::AtomicUsize>,
) -> Arc<Router> {
	Arc::new(reinhardt::test::stub::StubRouter::new()
.route("/v1/chat/completions", http::Method::POST, reply(move |_request: reinhardt::Request| {let calls=calls.clone(); async move {
			calls.fetch_add(1,Ordering::SeqCst);
			reinhardt::Response::ok().with_json(&json!({"choices":[{"finish_reason":"stop","message":{"role":"assistant","content":"Done"}}],"usage":{"prompt_tokens":100,"completion_tokens":1}})).unwrap()
		}})).into_server_router())
}
