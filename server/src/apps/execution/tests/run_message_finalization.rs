#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;
use common::native_application as fixture;
use common::upstream_fixtures;
use reinhardt::ServerRouter as Router;
use reinhardt::query::{Alias, ExprTrait as _, Query};
use reinhardt::test::fixtures::server::TestServerGuard;
use upstream_fixtures::{reply, upstream};

use aidash_server::{domain::qualified_agent, federation::Home, harness::Harness};

use common::{bootstrap_subject, cleanup};
use serde_json::{Value, json};
use std::sync::{
	Arc,
	atomic::{AtomicUsize, Ordering},
};
use tokio::sync::{Mutex, Notify};
use uuid::Uuid;

/// Start a Root Task without a Conductor. A handoff already admits an input
/// and requires a ledger-aware worker, before the first message under test.
async fn root_run(
	f: &aidash_server::federation::Federation,
	app: &common::TestApplication,
	token: &str,
	title: &str,
	request: &str,
) -> aidash_server::domain::Run {
	let task =
		common::start_agent_on_node(app, token, "acme", title, request, None, "research").await;
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|run| run.task_id == task)
	.expect("claimed Root Task has a Run");
	assert!(
		test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
			.await
			.unwrap()
			.is_empty()
	);
	run
}

/// Starts the lease clock for the Run's current `lease_owner`, ending at the
/// SQL expression `until`. The clock lives in run_leases, apart from the Run
/// row (#1847).
async fn lease_clock(pool: &sqlx::PgPool, run: Uuid, until: &str) {
	sqlx::query(&format!(
		"INSERT INTO run_leases (run_id, tenant, owner, until) \
		 SELECT id, tenant, lease_owner, {until} FROM task_executions WHERE id = $1 \
		 ON CONFLICT (run_id) DO UPDATE SET owner = EXCLUDED.owner, until = EXCLUDED.until"
	))
	.bind(run)
	.execute(pool)
	.await
	.unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn old_worker_cannot_lease_after_input_ledger_admission(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let run = root_run(&f, &app, &token, "Legacy worker", "Reply").await;
	let old_worker = Uuid::new_v4();
	let old_lease = reinhardt::query::Query::update()
		.table(reinhardt::query::Alias::new("task_executions"))
		.value_expr(
			reinhardt::query::Alias::new("lease_owner"),
			reinhardt::query::Expr::cust("$2"),
		)
		.and_where(reinhardt::query::Expr::cust("id = $1"))
		.to_string(reinhardt::query::PostgresQueryBuilder);
	sqlx::query(&old_lease)
		.bind(run.id)
		.bind(old_worker)
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	lease_clock(
		f.store.pool.fixture_driver(),
		run.id,
		"CURRENT_TIMESTAMP + INTERVAL '30 seconds'",
	)
	.await;
	let key = format!("human:{}:{}", run.id, Uuid::new_v4());
	let limit = test_root(async |outside| f.run_message_limit(outside, &run).await)
		.await
		.unwrap();
	assert!(matches!(
		test_root(async |outside| f
			.store
			.accept_run_message(
				outside,
				&TEST_FIXTURE,
				run.id,
				"human",
				"correction",
				&key,
				limit
			)
			.await)
		.await,
		Err(aidash_server::error::Error::Conflict(_))
	));
	assert!(
		test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
			.await
			.unwrap()
			.is_empty()
	);
	f.store
		.release_lease(&TEST_FIXTURE, run.id, old_worker)
		.await
		.unwrap();
	test_root(async |outside| {
		f.store
			.accept_run_message(
				outside,
				&TEST_FIXTURE,
				run.id,
				"human",
				"correction",
				&key,
				limit,
			)
			.await
	})
	.await
	.unwrap();
	assert!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
		.await
		.unwrap()
		.ledger_worker_ready
	);
	assert_eq!(
		test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
			.await
			.unwrap()
			.len(),
		1
	);
	assert!(
		sqlx::query(&old_lease)
			.bind(run.id)
			.bind(Uuid::new_v4())
			.execute(f.store.pool.fixture_driver())
			.await
			.is_err()
	);
	let upgraded_worker = Uuid::new_v4();
	let leased = f
		.store
		.lease_run(upgraded_worker, 30)
		.await
		.unwrap()
		.unwrap();
	assert_eq!(leased.id, run.id);
	assert!(leased.ledger_worker_ready);
	// #1847 PR 4 dropped the legacy message triggers that fenced a stale
	// old-server response by its output key: deploys stop every process and
	// start together, so no old server writes messages any more.
	let output_key = format!("{}:{}:output", run.id, run.step);
	let seq = test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
		.await
		.unwrap()[0]
		.seq;
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		Home::new(f.clone(), leased.clone())
			.response_message(
				outside,
				upgraded_worker,
				seq,
				&output_key,
				"response after observing the correction",
			)
			.await
	}))
	.await
	.unwrap();
	assert!(
		f.store
			.renew_lease(&TEST_FIXTURE, run.id, upgraded_worker, 30)
			.await
			.unwrap()
	);
	// An old worker cannot extend an upgraded worker's lease either: its
	// renewal writes task_executions.lease_until, which #1847 removed.
	assert!(
		{
			let query_bind_1 = run.id;
			sqlx::query(
				&reinhardt::query::Query::update()
					.table(reinhardt::query::Alias::new("task_executions"))
					.value_expr(
						reinhardt::query::Alias::new("lease_until"),
						reinhardt::query::Expr::cust("CURRENT_TIMESTAMP + INTERVAL '60 seconds'"),
					)
					.and_where(SimpleExpr::CustomWithExpr(
						"(id = ?)".to_owned(),
						vec![Expr::value(query_bind_1.to_owned()).into()],
					))
					.to_string(reinhardt::query::PostgresQueryBuilder),
			)
			.execute(f.store.pool.fixture_driver())
			.await
		}
		.is_err()
	);
	f.store
		.release_lease(&TEST_FIXTURE, run.id, upgraded_worker)
		.await
		.unwrap();
	// Model an older lease that was already active when the fence migration
	// landed, with a correction admitted by the preceding schema.
	let stale_worker = Uuid::new_v4();
	{
		let query_bind_1 = run.id;
		let query_bind_2 = stale_worker;
		sqlx::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("task_executions"))
				.value_expr(
					reinhardt::query::Alias::new("ledger_worker_ready"),
					reinhardt::query::Expr::value(false),
				)
				.value_expr(
					reinhardt::query::Alias::new("lease_owner"),
					Expr::value(query_bind_2.to_owned()),
				)
				.and_where(SimpleExpr::CustomWithExpr(
					"(id = ? AND set_config('aidash.input_ledger_worker', 'true', true) = 'true')"
						.into(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	lease_clock(
		f.store.pool.fixture_driver(),
		run.id,
		"CURRENT_TIMESTAMP + INTERVAL '30 seconds'",
	)
	.await;
	let mut stale = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	stale.state = aidash_server::domain::RunState::Thinking(Default::default());
	let error = f
		.store
		.save_run(
			&TEST_FIXTURE,
			&stale,
			stale_worker,
			aidash_domain::run_state::RunEventKind::MessageReceived,
		)
		.await
		.unwrap_err();
	assert!(error.to_string().contains("requires an upgraded worker"));
	let task = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, run.task_id).await
	})
	.await
	.unwrap();
	let task = if task.status == aidash_server::domain::TaskStatus::Claimed {
		f.store
			.transition(
				&TEST_FIXTURE,
				task.id,
				task.revision,
				task.owner.as_deref().unwrap(),
				aidash_server::domain::TaskStatus::Running,
			)
			.await
			.unwrap()
	} else {
		task
	};
	let artifact = aidash_domain::deliverable::Completion::new(
		task.id,
		"legacy-completion",
		"stale response".into(),
		None,
	);
	let error = f
		.store
		.complete(
			&TEST_FIXTURE,
			task.id,
			task.owner.as_deref().unwrap(),
			"legacy-completion",
			&artifact,
		)
		.await
		.unwrap_err();
	assert!(
		error.to_string().contains("run messages await inference"),
		"legacy completion must be rejected by the unobserved input fence, got: {error}"
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.task(outside, &TEST_FIXTURE, task.id)
			.await)
		.await
		.unwrap()
		.status
		.as_str(),
		"RUNNING"
	);
	f.store
		.release_lease(&TEST_FIXTURE, run.id, stale_worker)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn upgraded_control_updates_remain_available_while_a_legacy_worker_is_fenced(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let run = root_run(&f, &app, &token, "Legacy worker", "Reply").await;
	let old_worker = Uuid::new_v4();
	{
		let query_bind_1 = run.id;
		let query_bind_2 = old_worker;
		sqlx::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("task_executions"))
				.value_expr(
					reinhardt::query::Alias::new("lease_owner"),
					SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(query_bind_2.to_owned()).into()],
					),
				)
				.and_where(SimpleExpr::CustomWithExpr(
					"(id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	lease_clock(
		f.store.pool.fixture_driver(),
		run.id,
		"CURRENT_TIMESTAMP + INTERVAL '30 seconds'",
	)
	.await;
	let mut tx = f.store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query_scalar::<_, String>(
		"SELECT set_config('aidash.input_ledger_worker', 'true', true)",
	)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO run_inputs (run_id, tenant, sender, content, idempotency_key) VALUES ($1, (SELECT tenant FROM task_executions WHERE id = $1), 'human', 'pause before continuing', $2)",
	)
	.bind(run.id)
	.bind(format!("human:{}:{}", run.id, Uuid::new_v4()))
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	let paused = f
		.store
		.control(
			&TEST_FIXTURE,
			run.id,
			aidash_server::domain::RunControlAction::Pause,
		)
		.await
		.unwrap();
	assert_eq!(paused.control.as_str(), "PAUSED");
	assert_eq!(paused.lease_owner, Some(old_worker));
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn old_worker_cannot_start_tool_invocation_after_input_backfill(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let run = root_run(&f, &app, &token, "Legacy worker", "Reply").await;
	let pending = common::tool_pending(json!({
		"included_input_seq":1,
		"response":{"text":"","tool_calls":[{"id":"stale-call","name":"unsafe","arguments":{"action":"write"}}],"input_tokens":0,"output_tokens":0},
		"cursor":0
	}));
	{
		let query_bind_1 = run.id;
		let query_bind_2 = &pending;
		sqlx::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("task_executions"))
				.value_expr(
					reinhardt::query::Alias::new("phase"),
					reinhardt::query::Expr::cust("'TOOL_CALL'"),
				)
				.value_expr(
					reinhardt::query::Alias::new("pending"),
					SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(query_bind_2.to_owned()).into()],
					),
				)
				.and_where(SimpleExpr::CustomWithExpr(
					"(id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	let old_worker = Uuid::new_v4();
	{
		let query_bind_1 = run.id;
		let query_bind_2 = old_worker;
		sqlx::query(
			&reinhardt::query::Query::update()
				.table(reinhardt::query::Alias::new("task_executions"))
				.value_expr(
					reinhardt::query::Alias::new("lease_owner"),
					SimpleExpr::CustomWithExpr(
						"(?)".to_owned(),
						vec![Expr::value(query_bind_2.to_owned()).into()],
					),
				)
				.and_where(SimpleExpr::CustomWithExpr(
					"(id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	lease_clock(
		f.store.pool.fixture_driver(),
		run.id,
		"CURRENT_TIMESTAMP + INTERVAL '30 seconds'",
	)
	.await;
	let input_key = format!("human:{}:{}", run.id, Uuid::new_v4());
	let mut backfill = f.store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query_scalar::<_, String>(
		&reinhardt::query::Query::select()
			.expr(reinhardt::query::Expr::cust(
				"set_config('aidash.input_ledger_worker', 'true', true)",
			))
			.to_string(reinhardt::query::PostgresQueryBuilder),
	)
	.fetch_one(&mut *backfill)
	.await
	.unwrap();
	{
		let query_bind_1 = run.id;
		let query_bind_2 = "human";
		let query_bind_3 = "recovered correction";
		let query_bind_4 = input_key;
		sqlx::query(
			&reinhardt::query::Query::insert()
				.into_table(reinhardt::query::Alias::new("run_inputs"))
				.columns([
					reinhardt::query::Alias::new("run_id"),
					reinhardt::query::Alias::new("sender"),
					reinhardt::query::Alias::new("content"),
					reinhardt::query::Alias::new("idempotency_key"),
					reinhardt::query::Alias::new("tenant"),
				])
				.from_subquery(
					reinhardt::query::Query::select()
						.expr(Expr::value(query_bind_1.to_owned()))
						.expr(Expr::value(query_bind_2.to_owned()))
						.expr(Expr::value(query_bind_3.to_owned()))
						.expr(Expr::value(query_bind_4.to_owned()))
						.expr(Expr::value("acme"))
						.to_owned(),
				)
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.execute(&mut *backfill)
		.await
	}
	.unwrap();
	backfill.commit().await.unwrap();
	let stale_run = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	let error = f
		.store
		.invocation_start(
			&TEST_FIXTURE,
			&stale_run,
			old_worker,
			"stale-tool-invocation",
			"unsafe",
			&json!({"action":"write"}),
			false,
		)
		.await
		.unwrap_err();
	assert!(error.to_string().contains("requires an upgraded worker"));
	let invocation_count: i64 = {
		let query_bind_1 = run.id;
		sqlx::query_scalar(
			&reinhardt::query::Query::select()
				.expr(reinhardt::query::Expr::cust("COUNT(*)"))
				.from(reinhardt::query::Alias::new("invocations"))
				.and_where(SimpleExpr::CustomWithExpr(
					"(run_id = ?)".to_owned(),
					vec![Expr::value(query_bind_1.to_owned()).into()],
				))
				.to_string(reinhardt::query::PostgresQueryBuilder),
		)
		.fetch_one(f.store.pool.fixture_driver())
		.await
	}
	.unwrap();
	assert_eq!(invocation_count, 0, "the stale tool effect must not start");
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn upgraded_worker_reclaims_an_expired_legacy_lease_after_input_backfill(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let run = root_run(&f, &app, &token, "Reclaim a legacy lease", "Reply").await;
	assert!(!run.ledger_worker_ready);
	let old_worker = Uuid::new_v4();
	let mut tx = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		&mut *tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update.value("lease_owner", old_worker).and_where(
				reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(run.id)),
			);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	lease_clock(
		f.store.pool.fixture_driver(),
		run.id,
		"CURRENT_TIMESTAMP + INTERVAL '30 seconds'",
	)
	.await;
	let mut tx = f.store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query_scalar::<_, String>(
		"SELECT set_config('aidash.input_ledger_worker', 'true', true)",
	)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	sqlx::query(
		"INSERT INTO run_inputs (run_id, tenant, sender, content, idempotency_key) VALUES ($1, (SELECT tenant FROM task_executions WHERE id = $1), 'human', 'backfilled correction', $2)",
	)
	.bind(run.id)
	.bind(format!("human:{}:{}", run.id, Uuid::new_v4()))
	.execute(&mut *tx)
	.await
	.unwrap();
	tx.commit().await.unwrap();
	sqlx::query(
		"UPDATE run_leases SET until = CURRENT_TIMESTAMP - INTERVAL '1 second' WHERE run_id = $1",
	)
	.bind(run.id)
	.execute(f.store.pool.fixture_driver())
	.await
	.unwrap();
	let upgraded_worker = Uuid::new_v4();
	let reclaimed = f
		.store
		.lease_run(upgraded_worker, 30)
		.await
		.expect("an upgraded worker can reclaim the expired legacy lease")
		.expect("the run remains available");
	assert_eq!(reclaimed.id, run.id);
	assert!(reclaimed.ledger_worker_ready);
	assert!(reclaimed.recovery.lease_recoveries > 0);
	f.store
		.release_lease(&TEST_FIXTURE, run.id, upgraded_worker)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn messages_accepted_during_and_after_inference_are_seen_before_completion(
	#[future(awt)] fixture: common::ApplicationFixture,
	#[from(notification)] entered: Arc<Notify>,
	#[from(notification)] release: Arc<Notify>,
	#[from(upstream_fixtures::hits)] _calls: Arc<AtomicUsize>,
	requests: Arc<Mutex<Vec<Value>>>,
	#[from(finalization_router)]
	#[with(entered.clone(), release.clone(), _calls.clone(), requests.clone())]
	_router: Arc<Router>,
	#[future(awt)]
	#[from(upstream)]
	#[with(_router.clone())]
	server: TestServerGuard,
) {
	let endpoint = server.url.clone();
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (policy, token) = bootstrap_subject(&f, &app, &endpoint).await;
	let run = root_run(&f, &app, &token, "Finalization race", "Give a short answer").await;
	let first_key = Uuid::new_v4();
	let path = format!("/api/executions/{}/message", run.id);
	let composer = format!("/api/threads/{}/channel-messages", run.thread_id);
	let message = json!({"content":"first correction","idempotency_key":first_key});
	let mut denied = policy.clone();
	denied["policies"].as_array_mut().unwrap().push(json!({
		"id":"deny-run-message","effect":"deny","subjects":{"any":true},
		"actions":["run.message"],"resources":{"kinds":["run"],"ids":[run.id]}
	}));
	let (status, body) = common::post(
		&app,
		&common::administrator_token(&f.store.pool).await,
		"/api/authorization/acme",
		json!({"expected_revision":1,"bundle":denied}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let (status, body) = common::post(&app, &token, &composer, message.clone()).await;
	assert_eq!(status, 403, "{body}");
	let (status, body) = common::post(
		&app,
		&common::administrator_token(&f.store.pool).await,
		"/api/authorization/acme",
		json!({"expected_revision":2,"bundle":policy}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let worker = Harness {
		federation: f.clone(),
	};
	assert!(worker.worker_once().await.unwrap());
	let first = tokio::spawn({
		let worker = worker.clone();
		async move { worker.worker_once().await }
	});
	tokio::time::timeout(std::time::Duration::from_secs(10), entered.notified())
		.await
		.expect("provider did not receive first inference");
	let ((status, body), replay) = tokio::join!(
		common::post(&app, &token, &composer, message.clone()),
		common::post(&app, &token, &composer, message),
	);
	assert_eq!(status, 200, "{body}");
	assert_eq!(replay.0, 200, "{}", replay.1);
	assert_eq!(body["message"]["id"], replay.1["message"]["id"]);
	let message_id: Uuid = serde_json::from_value(body["message"]["id"].clone()).unwrap();
	let inputs =
		test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
			.await
			.unwrap();
	assert_eq!(inputs.len(), 1);
	assert_eq!(inputs[0].message_id, Some(message_id));
	release.notify_one();
	assert!(first.await.unwrap().unwrap());
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
		.await
		.unwrap()
		.phase()
		.as_str(),
		"THINKING"
	);
	tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
	assert!(worker.worker_once().await.unwrap());
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
		.await
		.unwrap()
		.phase()
		.as_str(),
		"TOOL_CALL"
	);
	let second_key = Uuid::new_v4();
	let (status, body) = common::post(
		&app,
		&token,
		&path,
		json!({"content":"second correction","idempotency_key":second_key}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	assert!(worker.worker_once().await.unwrap());
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
		.await
		.unwrap()
		.phase()
		.as_str(),
		"THINKING"
	);
	assert!(worker.worker_once().await.unwrap());
	let lease_token = Uuid::new_v4();
	let mut leased = f.store.lease_run(lease_token, 30).await.unwrap().unwrap();
	leased.context.final_completion = Some(Box::new(aidash_domain::deliverable::Completion::new(
		run.task_id,
		&leased.completion_key(),
		leased.state.tool().unwrap().response.text.clone(),
		None,
	)));
	assert_eq!(leased.id, run.id);
	assert!(
		f.store
			.begin_final_completion(&TEST_FIXTURE, &leased, lease_token)
			.await
			.unwrap()
	);
	let (status, body) = common::post(
		&app,
		&token,
		&path,
		json!({"content":"during final commit","idempotency_key":Uuid::new_v4()}),
	)
	.await;
	assert_eq!(status, 409, "{body}");
	f.store
		.release_lease(&TEST_FIXTURE, run.id, lease_token)
		.await
		.unwrap();
	assert!(worker.worker_once().await.unwrap());
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
		.await
		.unwrap()
		.phase()
		.as_str(),
		"COMPLETED"
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.task(outside, &TEST_FIXTURE, run.task_id)
			.await)
		.await
		.unwrap()
		.status
		.as_str(),
		"COMPLETED"
	);
	let seen = requests.lock().await;
	assert_eq!(seen.len(), 3);
	assert!(!seen[0].to_string().contains("first correction"));
	assert!(seen[1].to_string().contains("first correction"));
	assert!(seen[2].to_string().contains("first correction"));
	assert!(seen[2].to_string().contains("second correction"));
	drop(seen);
	let snapshot = aidash_server::database::test_root(async |outside| {
		f.store
			.snapshot(outside, &TEST_FIXTURE, run.thread_id)
			.await
	})
	.await
	.unwrap();
	let correction = snapshot
		.messages
		.iter()
		.find(|message| message.content == "first correction")
		.unwrap();
	let tracked: bool = { let query_bind_1 = run.id; let query_bind_2 = correction.id; sqlx::query_scalar(&reinhardt::query::Query::select()
		.expr(SimpleExpr::CustomWithExpr("(EXISTS(SELECT 1 FROM authorization_run_reads WHERE run_id = ? AND resource_kind = 'message' AND resource_id = ?))".to_owned(), vec![Expr::value(query_bind_1.to_owned()).into(), Expr::value(query_bind_2.to_owned()).into()]))
		.to_string(reinhardt::query::PostgresQueryBuilder)).fetch_one(f.store.pool.fixture_driver()).await }.unwrap();
	assert!(
		tracked,
		"run-directed message must be tracked as an authorized source"
	);
	let completions = snapshot
		.messages
		.iter()
		.filter(|message| message.completion.is_some())
		.collect::<Vec<_>>();
	assert_eq!(completions.len(), 1);
	assert_eq!(completions[0].content, "answer with both corrections");
	assert!(
		snapshot
			.messages
			.iter()
			.any(|message| message.content == "answer with both corrections")
	);
	assert!(
		!snapshot
			.messages
			.iter()
			.any(|message| message.content.starts_with("stale"))
	);
	assert!(
		!snapshot
			.messages
			.iter()
			.any(|message| message.content == "during final commit")
	);
	let (status, body) = common::post(
		&app,
		&token,
		&path,
		json!({"content":"too late","idempotency_key":Uuid::new_v4()}),
	)
	.await;
	assert_eq!(status, 409, "{body}");
	assert!(body["error"].as_str().unwrap().contains("not accepted"));
	assert_eq!(
		common::post(
			&app,
			&token,
			&composer,
			json!({"content":"first correction","idempotency_key":first_key})
		)
		.await
		.0,
		200
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.runs(outside, &TEST_FIXTURE)
			.await)
		.await
		.unwrap()
		.len(),
		1
	);

	let follow_up = json!({"content":"Continue the conversation","idempotency_key":Uuid::new_v4()});
	let (first, replay) = tokio::join!(
		common::post(&app, &token, &composer, follow_up.clone()),
		common::post(&app, &token, &composer, follow_up),
	);
	assert_eq!(first.0, 200, "{}", first.1);
	assert_eq!(replay.0, 200, "{}", replay.1);
	assert_eq!(first.1["message"]["id"], replay.1["message"]["id"]);
	let runs = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap();
	assert_eq!(runs.len(), 2);
	let next = runs.iter().find(|next| next.id != run.id).unwrap();
	assert_eq!(next.thread_id, run.thread_id);
	assert_eq!(next.agent_id, run.agent_id);
	assert_eq!(next.agent_version, run.agent_version);
	assert_ne!(next.task_id, run.task_id);
	let task = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, next.task_id).await
	})
	.await
	.unwrap();
	assert_eq!(task.parent_id, None);
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.task(outside, &TEST_FIXTURE, run.task_id)
			.await)
		.await
		.unwrap()
		.status
		.as_str(),
		"COMPLETED"
	);
	for _ in 0..5 {
		if requests.lock().await.len() > 3 {
			break;
		}
		assert!(worker.worker_once().await.unwrap());
	}
	let next_request = requests.lock().await[3].to_string();
	assert!(
		next_request.contains("Continue the conversation"),
		"{next_request}"
	);
	assert!(
		next_request.contains("answer with both corrections"),
		"{next_request}"
	);
	drop(server);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn included_reference_can_reach_tool_calls_without_becoming_finalizable(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let run = root_run(&f, &app, &token, "Read reference", "Reply").await;
	assert!(
		Harness {
			federation: f.clone()
		}
		.worker_once()
		.await
		.unwrap()
	);
	let key = format!("human:{}:{}", run.id, Uuid::new_v4());
	let limit = test_root(async |outside| f.run_message_limit(outside, &run).await)
		.await
		.unwrap();
	test_root(async |outside| {
		f.store
			.accept_run_message(
				outside,
				&TEST_FIXTURE,
				run.id,
				"human",
				"reference to read",
				&key,
				limit,
			)
			.await
	})
	.await
	.unwrap();
	let input_seq =
		test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
			.await
			.unwrap()[0]
			.seq;
	let worker = Uuid::new_v4();
	let mut leased = f.store.lease_run(worker, 30).await.unwrap().unwrap();
	assert_eq!(leased.observed_input_seq, 0);

	leased.state = aidash_server::domain::RunState::ToolCall(Box::new(common::tool_call(json!({
		"included_input_seq":input_seq,
		"response":{"text":"","tool_calls":[],"input_tokens":1,"output_tokens":1,"usage_complete":true},
		"cursor":0
	}))));
	f.store
		.save_run(
			&TEST_FIXTURE,
			&leased,
			worker,
			aidash_domain::run_state::RunEventKind::ModelCompleted,
		)
		.await
		.expect("the provider request included the reference");
	let leased = f.store.lease_run(worker, 30).await.unwrap().unwrap();
	assert!(
		!f.store
			.begin_final_completion(&TEST_FIXTURE, &leased, worker)
			.await
			.unwrap(),
		"the reference has not been read yet"
	);
	f.store
		.release_lease(&TEST_FIXTURE, run.id, worker)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
}

/// The commit fence persists the Completion Gate's progress, so a Task
/// completed before the Run's own save still records its Completion Basis
/// (#112).
#[rstest::rstest]
#[case::ordinary(false)]
#[case::node_deletion(true)]
#[tokio::test]
async fn the_commit_fence_persists_the_completion_basis(
	#[future(awt)] fixture: common::ApplicationFixture,
	#[case] delete_node: bool,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let run = root_run(&f, &app, &token, "Verified answer", "Reply").await;
	assert!(
		Harness {
			federation: f.clone()
		}
		.worker_once()
		.await
		.unwrap()
	);
	let worker = Uuid::new_v4();
	let mut leased = f.store.lease_run(worker, 30).await.unwrap().unwrap();
	assert_eq!(leased.id, run.id);
	leased.state = aidash_server::domain::RunState::ToolCall(Box::new(common::tool_call(json!({
		"included_input_seq":0,
		"response":{"text":"Done.","tool_calls":[],"input_tokens":1,"output_tokens":1,"usage_complete":true},
		"cursor":0
	}))));
	f.store
		.save_run(
			&TEST_FIXTURE,
			&leased,
			worker,
			aidash_domain::run_state::RunEventKind::ModelCompleted,
		)
		.await
		.unwrap();
	let mut leased = f.store.lease_run(worker, 30).await.unwrap().unwrap();
	leased.context.final_completion = Some(Box::new(aidash_domain::deliverable::Completion::new(
		run.task_id,
		&leased.completion_key(),
		"Done.".into(),
		None,
	)));
	assert!(
		f.store
			.begin_final_completion(&TEST_FIXTURE, &leased, worker)
			.await
			.unwrap()
	);
	let stored = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	assert_eq!(
		stored.context.final_completion,
		leased.context.final_completion
	);
	assert_eq!(stored.context.history.len(), leased.context.history.len());
	if delete_node {
		use reinhardt::query::{
			Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
		};
		let node = common::default_node(&f.store, "acme").await;
		let sibling = common::second_node_in(f.store.pool.fixture_driver(), "acme").await;
		for (path, body) in [
			(
				format!("/api/tenants/acme/nodes/{sibling}/default"),
				Value::Null,
			),
			(
				format!("/api/tenants/acme/nodes/{}/deletion", node.node),
				json!({"confirmation":node.node}),
			),
			(
				format!("/api/tenants/acme/nodes/{}/restore", node.node),
				Value::Null,
			),
		] {
			let (status, body) = common::administer_node(&f, "acme", &path, body).await;
			assert_eq!(status, 200, "{body}");
		}
		// Exercise the Task job first, while its exact saved Run settlement
		// remains durably retryable. It must not replace finalization with Cancel.
		sqlx::query(
			&Query::update()
				.table(Alias::new("node_cancellation_jobs"))
				.value(
					Alias::new("retry_at"),
					chrono::Utc::now() + chrono::Duration::hours(1),
				)
				.and_where(Expr::col("kind").eq("run"))
				.and_where(Expr::col("work_id").eq(Expr::value(run.id)))
				.to_string(PostgresQueryBuilder),
		)
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
		test_root(async |outside| {
			aidash_server::generation::provision::reconcile(outside, &f).await
		})
		.await
		.unwrap();
		assert_eq!(
			aidash_server::database::test_root(async |outside| f
				.store
				.task(outside, &TEST_FIXTURE, run.task_id)
				.await)
			.await
			.unwrap()
			.status
			.as_str(),
			"RUNNING"
		);
		assert_eq!(
			aidash_server::database::test_root(async |outside| f
				.store
				.run(outside, &TEST_FIXTURE, run.id)
				.await)
			.await
			.unwrap()
			.phase()
			.as_str(),
			"TOOL_CALL"
		);
		sqlx::query(
			&Query::update()
				.table(Alias::new("node_cancellation_jobs"))
				.value_expr(Alias::new("retry_at"), Expr::current_timestamp())
				.and_where(Expr::col("node").eq(node.node.as_str()))
				.to_string(PostgresQueryBuilder),
		)
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
		for _ in 0..2 {
			test_root(async |outside| {
				aidash_server::generation::provision::reconcile(outside, &f).await
			})
			.await
			.unwrap();
		}
		let completed = aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, run.id).await
		})
		.await
		.unwrap();
		assert_eq!(completed.phase().as_str(), "COMPLETED");
		assert_eq!(
			completed.context.final_completion,
			leased.context.final_completion
		);
		assert_eq!(
			aidash_server::database::test_root(async |outside| f
				.store
				.task(outside, &TEST_FIXTURE, run.task_id)
				.await)
			.await
			.unwrap()
			.status
			.as_str(),
			"COMPLETED"
		);
		let snapshot = aidash_server::database::test_root(async |outside| {
			f.store
				.snapshot(outside, &TEST_FIXTURE, run.thread_id)
				.await
		})
		.await
		.unwrap();
		assert_eq!(
			snapshot
				.messages
				.into_iter()
				.filter(|message| message.completion.is_some())
				.collect::<Vec<_>>()
				.iter()
				.filter(|artifact| artifact.content == "Done.")
				.count(),
			1
		);
	} else {
		f.store
			.release_lease(&TEST_FIXTURE, run.id, worker)
			.await
			.unwrap();
	}
	cleanup(f, &url, &schema).await;
}

/// A completion that is already durable has chosen its outcome, including the
/// Unassigned Tasks it abandons. A node cancellation settles exactly that
/// (#772): without the saved list the completion would fail on the unresolved
/// child and the cancel would retry forever.
#[rstest::rstest]
#[case::before_task_commit(false, "COMPLETED", false)]
#[case::after_failed_task_commit(true, "FAILED", false)]
#[case::ordinary_cancel_before_ack(false, "COMPLETED", true)]
#[case::ordinary_cancel_lost_ack(true, "FAILED", true)]
#[tokio::test]
async fn a_cancelled_finalizing_run_settles_its_saved_abandonment(
	#[future(awt)] fixture: common::ApplicationFixture,
	#[case] task_already_failed: bool,
	#[case] terminal_status: &str,
	#[case] ordinary: bool,
) {
	use aidash_application::ports::execution::ExecutionStore;
	use aidash_domain::context::ContextEvent;

	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let run = root_run(&f, &app, &token, "Unassigned child", "Reply").await;
	assert!(
		Harness {
			federation: f.clone()
		}
		.worker_once()
		.await
		.unwrap()
	);
	// A subtask one of the parent's Runs created and nobody was given.
	let child = f
		.store
		.create_task(
			&TEST_FIXTURE,
			run.thread_id,
			&aidash_server::domain::NewTask {
				task_model: None,
				title: "Nobody's".into(),
				description: "Never delegated".into(),
				goal: None,
				requirements: json!({}),
				dependencies: vec![],
				parent_id: Some(run.task_id),
			},
			"alice",
			None,
		)
		.await
		.unwrap();
	sqlx::query("INSERT INTO authorization_task_origins (task_id, tenant, source_run_id, root_subject, subject_chain) VALUES ($1, 'acme', $2, 'alice', ARRAY['alice','fixture-agent'])")
		.bind(child.id)
		.bind(run.id)
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	sqlx::query("INSERT INTO authorization_run_outputs (run_id, tenant, thread_id, resource_kind, resource_id) VALUES ($1, 'acme', $2, 'delegated_task', $3)")
		.bind(run.id)
		.bind(run.thread_id)
		.bind(child.id)
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
	let abandoning = vec![aidash_domain::unassigned::UnassignedTask {
		id: child.id,
		title: child.title.clone(),
		abandonable: true,
		handed_over: false,
	}];
	let worker = Uuid::new_v4();
	let mut leased = f.store.lease_run(worker, 30).await.unwrap().unwrap();
	leased.state = aidash_server::domain::RunState::ToolCall(Box::new(common::tool_call(json!({
		"included_input_seq":0,
		"response":{"text":"Done.","tool_calls":[],"input_tokens":1,"output_tokens":1,"usage_complete":true},
		"cursor":0
	}))));
	f.store
		.save_run(
			&TEST_FIXTURE,
			&leased,
			worker,
			aidash_domain::run_state::RunEventKind::ModelCompleted,
		)
		.await
		.unwrap();
	let mut leased = f.store.lease_run(worker, 30).await.unwrap().unwrap();
	leased.state.tool_mut().unwrap().abandoning = abandoning.clone();
	let key = leased.completion_key();
	let mut completion =
		aidash_domain::deliverable::Completion::new(run.task_id, &key, "Done.".into(), None);
	if task_already_failed {
		let reason = "Report publication failed.";
		completion.harness_failure = Some(reason.into());
	}
	leased.context.final_completion = Some(Box::new(completion.clone()));
	assert!(
		f.store
			.begin_final_completion(&TEST_FIXTURE, &leased, worker)
			.await
			.unwrap()
	);
	let saved = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	assert_eq!(saved.state.tool().unwrap().abandoning, abandoning);
	let reply_seq = saved.context.journal.head + 1;
	let reply_epoch = saved.state.tool().unwrap().response_epoch;
	if task_already_failed {
		// Simulate the worker stopping after committing the Task's message.
		let result = aidash_server::database::run_owner(aidash_server::database::run_root(
			async |outside| {
				Home::new(f.clone(), leased)
					.complete(outside, &key, &completion, &[child.id])
					.await
			},
		))
		.await
		.unwrap();
		assert!(result.failed());
		assert_eq!(
			aidash_server::database::test_root(async |outside| f
				.store
				.task(outside, &TEST_FIXTURE, run.task_id)
				.await)
			.await
			.unwrap()
			.status
			.as_str(),
			"FAILED"
		);
	}

	if ordinary {
		// The durable fence is in place and the worker still owns the lease.
		// Inject the transient failure at the same recovery boundary used
		// after a lost publication acknowledgement.
		f.store
			.control(
				&TEST_FIXTURE,
				run.id,
				aidash_server::domain::RunControlAction::Cancel,
			)
			.await
			.unwrap();
		let recovery = aidash_server::bootstrap::recovery_store(&f.store);
		aidash_server::database::test_root(async |outside| {
			aidash_harness::recovery::recover(
				outside,
				&recovery,
				worker,
				aidash_application::recovery::ExecutionFailure::DatabaseUnavailable,
				chrono::Utc::now(),
			)
			.await
		})
		.await
		.unwrap();
		let pending = aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, run.id).await
		})
		.await
		.unwrap();
		assert!(pending.state.tool().unwrap().finalizing);
		assert_eq!(pending.state.tool().unwrap().response_epoch, reply_epoch);
		assert_eq!(
			pending.context.final_completion.as_deref(),
			Some(&completion)
		);
		let worker = Harness {
			federation: f.clone(),
		};
		let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
		while !aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, run.id).await
		})
		.await
		.unwrap()
		.phase()
		.is_terminal()
		{
			assert!(
				tokio::time::Instant::now() < deadline,
				"saved completion was not delivered"
			);
			worker.worker_once().await.unwrap();
			tokio::time::sleep(std::time::Duration::from_millis(50)).await;
		}
	} else {
		// The Node is deleted and restored: its Runs are cancelled and the saved
		// completion is settled.
		use reinhardt::query::{
			Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
		};
		let node = common::default_node(&f.store, "acme").await;
		let sibling = common::second_node_in(f.store.pool.fixture_driver(), "acme").await;
		for (path, body) in [
			(
				format!("/api/tenants/acme/nodes/{sibling}/default"),
				Value::Null,
			),
			(
				format!("/api/tenants/acme/nodes/{}/deletion", node.node),
				json!({"confirmation":node.node}),
			),
			(
				format!("/api/tenants/acme/nodes/{}/restore", node.node),
				Value::Null,
			),
		] {
			let (status, body) = common::administer_node(&f, "acme", &path, body).await;
			assert_eq!(status, 200, "{body}");
		}
		sqlx::query(
			&Query::update()
				.table(Alias::new("node_cancellation_jobs"))
				.value_expr(Alias::new("retry_at"), Expr::current_timestamp())
				.and_where(Expr::col("node").eq(node.node.as_str()))
				.to_string(PostgresQueryBuilder),
		)
		.execute(f.store.pool.fixture_driver())
		.await
		.unwrap();
		for _ in 0..3 {
			test_root(async |outside| {
				aidash_server::generation::provision::reconcile(outside, &f).await
			})
			.await
			.unwrap();
		}
	}
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
		.await
		.unwrap()
		.phase()
		.as_str(),
		terminal_status
	);
	let journal = aidash_server::database::test_root(async |outside| {
		ExecutionStore::context_journal(
			&f.store.for_run(TEST_FIXTURE),
			outside,
			run.id,
			reply_seq,
			reply_seq + 1,
		)
		.await
	})
	.await
	.unwrap();
	assert_eq!(journal.len(), 1);
	assert_eq!(journal[0].seq, reply_seq);
	assert!(matches!(
		&journal[0].event,
		ContextEvent::Assistant { epoch, text, calls, .. }
			if *epoch == reply_epoch && text == "Done." && calls.is_empty()
	));
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.task(outside, &TEST_FIXTURE, run.task_id)
			.await)
		.await
		.unwrap()
		.status
		.as_str(),
		terminal_status
	);
	assert_eq!(
		aidash_server::database::test_root(async |outside| f
			.store
			.task(outside, &TEST_FIXTURE, child.id)
			.await)
		.await
		.unwrap()
		.status
		.as_str(),
		"ABANDONED"
	);
	let snapshot = aidash_server::database::test_root(async |outside| {
		f.store
			.snapshot(outside, &TEST_FIXTURE, run.thread_id)
			.await
	})
	.await
	.unwrap();
	// The Home names the abandoned child once, in the report beside the saved answer.
	let abandoned: Vec<_> = aidash_domain::unassigned::abandoned_report(&abandoning)
		.into_iter()
		.collect();
	assert_eq!(abandoned.len(), 1);
	assert_eq!(
		snapshot
			.messages
			.iter()
			.filter(|message| {
				message.content == completion.text
					&& message
						.completion
						.as_ref()
						.is_some_and(|details| details.report.ends_with(&abandoned))
			})
			.count(),
		1
	);
	if task_already_failed {
		let mut retry = completion.clone();
		retry.harness_failure = None;
		let settled = aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, run.id).await
		})
		.await
		.unwrap();
		let replay = test_root(async |outside| {
			Home::new(f.clone(), settled)
				.complete(outside, &key, &retry, &[])
				.await
		})
		.await
		.unwrap();
		assert_eq!(replay.harness_failure, completion.harness_failure);
	}
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_new_input_discards_pending_tool_calls_without_advancing_the_step(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let run = root_run(&f, &app, &token, "Stale tool response", "Reply").await;
	let harness = Harness {
		federation: f.clone(),
	};
	assert!(harness.worker_once().await.unwrap());
	let worker = Uuid::new_v4();
	let mut leased = f.store.lease_run(worker, 30).await.unwrap().unwrap();
	let response_step = 3;
	leased.step = response_step;

	leased.state = aidash_server::domain::RunState::ToolCall(Box::new(common::tool_call(json!({
		"response_epoch":leased.revision + i64::from(leased.step) + 1,
		"included_input_seq":0,
		"response":{"text":"stale tool output","tool_calls":[{"id":"stale-call","name":"workspace_observe","arguments":{}}],"input_tokens":1,"output_tokens":1,"usage_complete":true},
		"cursor":0
	}))));
	f.store
		.save_run(
			&TEST_FIXTURE,
			&leased,
			worker,
			aidash_domain::run_state::RunEventKind::ModelCompleted,
		)
		.await
		.unwrap();
	let publish_worker = Uuid::new_v4();
	let published = f
		.store
		.lease_run(publish_worker, 30)
		.await
		.unwrap()
		.unwrap();
	let output_key = format!(
		"{}:{}:output",
		run.id,
		published.state.tool().unwrap().response_epoch
	);
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		Home::new(f.clone(), published.clone())
			.response_message(outside, publish_worker, 0, &output_key, "stale tool output")
			.await
	}))
	.await
	.unwrap();
	let (status, body) = common::post(
		&app,
		&token,
		&format!("/api/executions/{}/message", run.id),
		json!({"content":"new correction"}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	f.store
		.release_lease(&TEST_FIXTURE, run.id, publish_worker)
		.await
		.unwrap();
	assert!(harness.worker_once().await.unwrap());
	let current = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	assert_eq!(current.phase().as_str(), "THINKING");
	assert_eq!(current.step, response_step);
	assert!(json!(current.state)["data"].get("response").is_none());
	assert!(
		aidash_server::database::test_root(async |outside| f
			.store
			.snapshot(outside, &TEST_FIXTURE, run.thread_id)
			.await)
		.await
		.unwrap()
		.messages
		.iter()
		.any(|message| message.content == "stale tool output")
	);
	let corrected_output_epoch = current.revision + i64::from(current.step) + 1;
	let corrected_worker = Uuid::new_v4();
	let corrected = f
		.store
		.lease_run(corrected_worker, 30)
		.await
		.unwrap()
		.unwrap();
	let corrected_seq =
		test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
			.await
			.unwrap()
			.last()
			.unwrap()
			.seq;
	let corrected_output_key = format!("{}:{}:output", run.id, corrected_output_epoch);
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		Home::new(f.clone(), corrected.clone())
			.response_message(
				outside,
				corrected_worker,
				corrected_seq,
				&corrected_output_key,
				"corrected tool output",
			)
			.await
	}))
	.await
	.expect("the corrected inference uses a fresh deterministic output key");
	assert!(
		aidash_server::database::test_root(async |outside| f
			.store
			.snapshot(outside, &TEST_FIXTURE, run.thread_id)
			.await)
		.await
		.unwrap()
		.messages
		.iter()
		.any(|message| message.content == "corrected tool output")
	);
	f.store
		.release_lease(&TEST_FIXTURE, run.id, corrected_worker)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[case::empty("", false)]
#[case::oversized("summary that is too long", true)]
#[tokio::test]
async fn rejected_catchup_summary_consumes_one_step(
	#[case] response_text: &str,
	#[case] oversized: bool,
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let run = root_run(&f, &app, &token, "Summary retry", "Reply").await;
	assert!(
		(Harness {
			federation: f.clone()
		})
		.worker_once()
		.await
		.unwrap()
	);
	let worker = Uuid::new_v4();
	let mut leased = f.store.lease_run(worker, 30).await.unwrap().unwrap();
	let selected = json!({"file_id":Uuid::new_v4(),"expected_digest":"digest"});
	let response_step = 3;
	leased.step = response_step;

	leased.context.media_inferred_seq = 7;
	leased.observed_input_seq = 7;
	leased.state = aidash_server::domain::RunState::ToolCall(Box::new(common::tool_call(json!({
		"included_input_seq":0,
		"media_inferred_seq_before_response":0,
		"observed_input_seq_before_response":0,
		"response":{"text":response_text,"tool_calls":[],"input_tokens":1,"output_tokens":1,"usage_complete":true},
		"cursor":0,
		"deferred_selected_media":[selected],
		"required_run_message_reads":[],
		"references_read_at_inference":true,
		"run_message_catchup":true,
		"run_message_summary_end_seq":7,
		"run_message_summary_limit":8
	}))));
	f.store
		.save_run(
			&TEST_FIXTURE,
			&leased,
			worker,
			aidash_domain::run_state::RunEventKind::ModelCompleted,
		)
		.await
		.unwrap();
	assert!(
		(Harness {
			federation: f.clone()
		})
		.worker_once()
		.await
		.unwrap()
	);
	let current = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	assert_eq!(current.phase().as_str(), "THINKING");
	assert_eq!(current.step, response_step + 1);
	assert_eq!(json!(current.context)["run_message_summary_seq"], 0);
	assert_eq!(json!(current.context)["run_message_summary"], "");
	assert_eq!(json!(current.context)["media_inferred_seq"], 0);
	assert_eq!(current.observed_input_seq, 0);
	assert_eq!(
		json!(current.state)["data"]["selected_media"],
		json!([selected])
	);
	assert!(
		json!(current.context)["history"]
			.as_array()
			.unwrap()
			.iter()
			.any(
				|entry| entry["event"]["kind"] == "run_message_summary_required"
					&& (!oversized || entry["event"]["max_bytes"] == 8)
			)
	);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn empty_media_observation_consumes_a_step(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let run = root_run(&f, &app, &token, "Media observation retry", "Inspect").await;
	assert!(
		Harness {
			federation: f.clone()
		}
		.worker_once()
		.await
		.unwrap()
	);
	let worker = Uuid::new_v4();
	let mut leased = f.store.lease_run(worker, 30).await.unwrap().unwrap();
	// Runs have no step limit any more (#1009); the observation still counts
	// as one step.
	leased.step = 3;

	leased.state = aidash_server::domain::RunState::ToolCall(Box::new(common::tool_call(json!({
		"included_input_seq":0,
		"response":{"text":"", "tool_calls":[], "input_tokens":1, "output_tokens":1, "usage_complete":true},
		"cursor":0,
		"deferred_human_media":true,
		"media_inferred_seq_before_response":0,
		"observed_input_seq_before_response":0
	}))));
	f.store
		.save_run(
			&TEST_FIXTURE,
			&leased,
			worker,
			aidash_domain::run_state::RunEventKind::ModelCompleted,
		)
		.await
		.unwrap();
	assert!(
		Harness {
			federation: f.clone()
		}
		.worker_once()
		.await
		.unwrap()
	);
	let retried = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	assert_eq!(retried.phase().as_str(), "THINKING");
	assert_eq!(retried.step, 4);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn reference_only_inputs_suppress_uninformed_tool_calls(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let run = root_run(&f, &app, &token, "Referenced correction", "Respond").await;
	let key = format!("human:{}:{}", run.id, Uuid::new_v4());
	let limit = test_root(async |outside| f.run_message_limit(outside, &run).await)
		.await
		.unwrap();
	test_root(async |outside| {
		f.store
			.accept_run_message(
				outside,
				&TEST_FIXTURE,
				run.id,
				"human",
				"large correction to inspect",
				&key,
				limit,
			)
			.await
	})
	.await
	.unwrap();
	let input = test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
		.await
		.unwrap()
		.remove(0);
	let mut tx = f.store.pool.fixture_driver().begin().await.unwrap();
	sqlx::query_scalar::<_, String>(
		"SELECT set_config('aidash.input_ledger_worker', 'true', true)",
	)
	.fetch_one(&mut *tx)
	.await
	.unwrap();
	sqlx::query("UPDATE run_inputs SET reference_only = TRUE WHERE run_id = $1")
		.bind(run.id)
		.execute(&mut *tx)
		.await
		.unwrap();
	tx.commit().await.unwrap();
	let worker = Uuid::new_v4();
	let mut leased = f.store.lease_run(worker, 30).await.unwrap().unwrap();

	leased.context.media_inferred_seq = input.seq;
	leased.state = aidash_server::domain::RunState::ToolCall(Box::new(common::tool_call(json!({
		"included_input_seq":input.seq,
		"media_inferred_seq_before_response":0,
		"observed_input_seq_before_response":0,
		"media_intake_through_seq":0,
		"required_run_message_reads":[input.message_id.unwrap()],
		"references_read_at_inference":false,
		"response":{"text":"uninformed text","tool_calls":[{"id":"mutating-call","name":"workspace_message","arguments":{"content":"uninformed side effect"}}],"input_tokens":1,"output_tokens":1,"usage_complete":true},
		"cursor":0
	}))));
	f.store
		.save_run(
			&TEST_FIXTURE,
			&leased,
			worker,
			aidash_domain::run_state::RunEventKind::ModelCompleted,
		)
		.await
		.unwrap();
	f.store
		.release_lease(&TEST_FIXTURE, run.id, worker)
		.await
		.unwrap();
	assert!(
		(Harness {
			federation: f.clone()
		})
		.worker_once()
		.await
		.unwrap()
	);
	let current = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	assert_eq!(current.phase().as_str(), "THINKING");
	assert!(json!(current.state)["data"].get("response").is_none());
	assert_eq!(json!(current.context)["media_inferred_seq"], 0);
	assert_eq!(
		json!(current.state)["data"]["deferred_run_message_reads"],
		json!([input.message_id.unwrap()])
	);
	assert_eq!(current.step, leased.step + 1);
	let snapshot = aidash_server::database::test_root(async |outside| {
		f.store
			.snapshot(outside, &TEST_FIXTURE, run.thread_id)
			.await
	})
	.await
	.unwrap();
	assert!(
		!snapshot
			.messages
			.iter()
			.any(|message| message.content == "uninformed side effect")
	);
	let invocations: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM invocations WHERE run_id = $1")
		.bind(run.id)
		.fetch_one(f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(invocations, 0);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn effects_recheck_input_sequence_under_the_run_lock(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let created =
		common::start_research_handoff(&f, &token, "Effect fence", "Respond", "Respond").await;
	let run = created.agent_run;
	let previously_observed =
		test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
			.await
			.unwrap()
			.last()
			.map_or(0, |input| input.seq);
	let key = format!("human:{}:{}", run.id, Uuid::new_v4());
	let limit = test_root(async |outside| f.run_message_limit(outside, &run).await)
		.await
		.unwrap();
	test_root(async |outside| {
		f.store
			.accept_run_message(
				outside,
				&TEST_FIXTURE,
				run.id,
				"human",
				"correction admitted after the provider response",
				&key,
				limit,
			)
			.await
	})
	.await
	.unwrap();
	let worker = Uuid::new_v4();
	let mut leased = f.store.lease_run(worker, 30).await.unwrap().unwrap();
	leased.state = aidash_server::domain::RunState::ToolCall(Box::new(common::tool_call(
		json!({"included_input_seq":previously_observed}),
	)));
	let lost_lease_key = format!("{}:lost-lease-output", run.id);
	assert!(matches!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::federation::Home::new(f.clone(), run.clone())
				.response_message(
					outside,
					Uuid::new_v4(),
					previously_observed,
					&lost_lease_key,
					"output after lease loss",
				)
				.await
		}),)
		.await,
		Err(aidash_server::error::Error::Conflict(_))
	));
	assert!(matches!(
		f.store
			.invocation_start(
				&TEST_FIXTURE,
				&leased,
				worker,
				"stale-invocation",
				"workspace_message",
				&json!({"content":"stale tool effect"}),
				false,
			)
			.await,
		Err(aidash_server::error::Error::StaleInference)
	));
	let stale_output_key = format!("{}:stale-output", run.id);
	assert!(matches!(
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			aidash_server::federation::Home::new(f.clone(), run.clone())
				.response_message(
					outside,
					worker,
					previously_observed,
					&stale_output_key,
					"stale model text",
				)
				.await
		}),)
		.await,
		Err(aidash_server::error::Error::StaleInference)
	));
	let stale_invocation_count: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM invocations WHERE idempotency_key = 'stale-invocation'",
	)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(stale_invocation_count, 0);
	let messages = aidash_server::database::test_root(async |outside| {
		f.store
			.snapshot(outside, &TEST_FIXTURE, run.thread_id)
			.await
	})
	.await
	.unwrap()
	.messages;
	assert!(
		!messages
			.iter()
			.any(|message| message.content == "stale model text")
	);
	let included_now =
		test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
			.await
			.unwrap()
			.last()
			.unwrap()
			.seq;
	let fresh_output_key = format!("{}:fresh-output", run.id);
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		aidash_server::federation::Home::new(f.clone(), run.clone())
			.response_message(
				outside,
				worker,
				included_now,
				&fresh_output_key,
				"fresh response text",
			)
			.await
	}))
	.await
	.unwrap();
	assert!(
		aidash_server::database::test_root(async |outside| f
			.store
			.snapshot(outside, &TEST_FIXTURE, run.thread_id)
			.await)
		.await
		.unwrap()
		.messages
		.iter()
		.any(|message| message.content == "fresh response text")
	);
	f.store
		.release_lease(&TEST_FIXTURE, run.id, worker)
		.await
		.unwrap();
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn channel_messages_a_local_run_publishes_record_that_run(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	// Arrange
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let created =
		common::start_research_handoff(&f, &token, "Channel provenance", "Publish", "Publish")
			.await;
	let run = created.agent_run;

	// Act: the agent publishes through the channel, not as its response.
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		Home::new(f.clone(), run.clone())
			.message(
				outside,
				&format!("{}:channel-message", run.id),
				"published through the channel",
			)
			.await
	}))
	.await
	.unwrap();

	// Assert: its citations can bind to the publishing Run.
	let messages = aidash_server::database::test_root(async |outside| {
		f.store
			.snapshot(outside, &TEST_FIXTURE, run.thread_id)
			.await
	})
	.await
	.unwrap()
	.messages;
	let published = messages
		.iter()
		.find(|message| message.content == "published through the channel")
		.unwrap();
	assert_eq!(published.run_id, Some(run.id));
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn a_message_key_replayed_for_another_run_is_rejected(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	// Arrange: a Run has published a message under a key.
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let created =
		common::start_research_handoff(&f, &token, "Replay provenance", "Publish", "Publish").await;
	let run = created.agent_run;
	let second =
		common::start_research_handoff(&f, &token, "Other Run", "Publish", "Publish").await;
	let other = second.agent_run;
	let key = format!("{}:channel-message", run.id);
	aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
		Home::new(f.clone(), run.clone())
			.message(outside, &key, "published once")
			.await
	}))
	.await
	.unwrap();

	// Act: the same Run replays it, then another Run reuses the key.
	let replayed =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			Home::new(f.clone(), run.clone())
				.message(outside, &key, "published once")
				.await
		}))
		.await;
	let reused =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			Home::new(f.clone(), other)
				.message(outside, &key, "published once")
				.await
		}))
		.await;

	// Assert: only the publishing Run's replay is the same message.
	replayed.unwrap();
	assert!(matches!(reused, Err(aidash_server::Error::Conflict(_))));
	let messages = aidash_server::database::test_root(async |outside| {
		f.store
			.snapshot(outside, &TEST_FIXTURE, run.thread_id)
			.await
	})
	.await
	.unwrap()
	.messages;
	let published: Vec<_> = messages
		.iter()
		.filter(|message| message.content == "published once")
		.collect();
	assert_eq!(published.len(), 1);
	assert_eq!(published[0].run_id, Some(run.id));
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn run_message_limit_rejects_oversized_input_before_recording_it(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let run = root_run(&f, &app, &token, "Run message budget", "Respond").await;
	let path = format!("/api/executions/{}/message", run.id);
	let large = "x".repeat(32_768);
	let (status, body) = common::post(
		&app,
		&token,
		&path,
		json!({"content":large,"idempotency_key":Uuid::new_v4()}),
	)
	.await;
	assert_eq!(status, 400, "{body}");
	assert!(
		test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
			.await
			.unwrap()
			.is_empty()
	);
	assert!(
		!aidash_server::database::test_root(async |outside| f
			.store
			.snapshot(outside, &TEST_FIXTURE, run.thread_id)
			.await)
		.await
		.unwrap()
		.messages
		.iter()
		.any(|message| message.content == large)
	);
	assert_eq!(
		common::post(&app, &token, &path, json!({"content":"short correction"}))
			.await
			.0,
		200
	);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn summarized_inputs_release_inline_budget_while_preserving_unsummarized_and_limits(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let created =
		common::start_research_handoff(&f, &token, "Summarized budget", "Respond", "Respond").await;
	let run = created.agent_run;
	let limit = test_root(async |outside| f.run_message_limit(outside, &run).await)
		.await
		.unwrap();
	let path = format!("/api/executions/{}/message", run.id);

	// The conducted handoff already admitted its request. Keep it in the
	// ledger and allow for its serialized size in the fixture's budget.
	let seed = test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
		.await
		.unwrap();
	let seed_bytes: usize = seed
		.iter()
		.filter(|row| !row.reference_only)
		.map(|row| {
			json!({"seq":i64::MAX,"sender": row.sender,"content": row.content})
				.to_string()
				.len()
		})
		.sum();
	// Fill the inline input budget with four valid inputs so
	// remaining inline headroom is smaller than a short follow-up.
	let filler_len = ((limit - seed_bytes) / 4).saturating_sub(80);
	for index in 0..4 {
		let key = Uuid::new_v4();
		let content = format!("{index}:{}", "a".repeat(filler_len));
		let (status, body) = common::post(
			&app,
			&token,
			&path,
			json!({"content":content,"idempotency_key":key}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
	}
	let initial_inputs =
		test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
			.await
			.unwrap();
	assert_eq!(initial_inputs.len(), seed.len() + 4);
	assert!(
		initial_inputs[seed.len()..]
			.iter()
			.all(|input| !input.reference_only)
	);
	let seq_2 = initial_inputs[seed.len() + 1].seq;
	let latest_seq = initial_inputs.last().unwrap().seq;

	// While unsummarized, a short follow-up exceeding the remaining budget is rejected.
	let (status, body) = common::post(
		&app,
		&token,
		&path,
		json!({"content":"x".repeat(128),"idempotency_key":Uuid::new_v4()}),
	)
	.await;
	assert_eq!(status, 400, "{body}");

	// An observed-but-unsummarized frontier must still keep prior inputs in budget.
	let worker = Uuid::new_v4();
	let mut leased = f.store.lease_run(worker, 30).await.unwrap().unwrap();
	assert_eq!(leased.id, run.id);
	leased.observed_input_seq = seq_2;
	f.store
		.save_run(
			&TEST_FIXTURE,
			&leased,
			worker,
			aidash_domain::run_state::RunEventKind::MessageSummarized,
		)
		.await
		.unwrap();
	let (status, body) = common::post(
		&app,
		&token,
		&path,
		json!({"content":"x".repeat(128),"idempotency_key":Uuid::new_v4()}),
	)
	.await;
	assert_eq!(
		status, 400,
		"observed unsummarized inputs stay budgeted: {body}"
	);

	// A committed summary ahead of observed_input_seq only frees inputs up to
	// the observed frontier; inputs 3..=4 remain in the pending budget.
	let mut leased = f.store.lease_run(worker, 30).await.unwrap().unwrap();
	assert_eq!(leased.id, run.id);
	leased.context.run_message_summary = "Committed summary through latest.".into();
	leased.context.run_message_summary_seq = latest_seq;
	leased.observed_input_seq = seq_2;
	f.store
		.save_run(
			&TEST_FIXTURE,
			&leased,
			worker,
			aidash_domain::run_state::RunEventKind::MessageSummarized,
		)
		.await
		.unwrap();
	let (status, body) = common::post(
		&app,
		&token,
		&path,
		json!({"content":"y".repeat(limit / 2 + 512),"idempotency_key":Uuid::new_v4()}),
	)
	.await;
	assert_eq!(
		status, 400,
		"unobserved inputs remain in pending budget: {body}"
	);

	// Once both committed summary and observed frontier cover latest_seq,
	// prior inline records are excluded from pending budget and follow-ups succeed.
	let mut leased = f.store.lease_run(worker, 30).await.unwrap().unwrap();
	assert_eq!(leased.id, run.id);
	leased.observed_input_seq = latest_seq;
	f.store
		.save_run(
			&TEST_FIXTURE,
			&leased,
			worker,
			aidash_domain::run_state::RunEventKind::MessageSummarized,
		)
		.await
		.unwrap();

	let followup_key = Uuid::new_v4();
	let followup_content = "Please inspect the updated constraints.";
	let (status, body) = common::post(
		&app,
		&token,
		&path,
		json!({"content":followup_content,"idempotency_key":followup_key}),
	)
	.await;
	assert_eq!(status, 200, "{body}");

	// Duplicate delivery with the same idempotency key succeeds without duplicating.
	let (status, body) = common::post(
		&app,
		&token,
		&path,
		json!({"content":followup_content,"idempotency_key":followup_key}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	test_root(async |outside| {
		f.store
			.accept_run_message(
				outside,
				&TEST_FIXTURE,
				run.id,
				&initial_inputs[seed.len()].sender,
				&initial_inputs[seed.len()].content,
				&initial_inputs[seed.len()].idempotency_key,
				limit,
			)
			.await
	})
	.await
	.expect("replaying an already-summarized input key remains idempotent");

	// Oversized new content is still rejected against the model input limit.
	let oversized = "z".repeat(limit + 256);
	let (status, body) = common::post(
		&app,
		&token,
		&path,
		json!({"content":oversized,"idempotency_key":Uuid::new_v4()}),
	)
	.await;
	assert_eq!(status, 400, "{body}");
	assert!(
		body.to_string()
			.contains("run messages exceed the selected model's input limit"),
		"{body}"
	);

	// All prior ledger records and message bindings remain intact.
	let final_inputs =
		test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
			.await
			.unwrap();
	assert_eq!(final_inputs.len(), initial_inputs.len() + 1);
	for (before, after) in initial_inputs.iter().zip(final_inputs.iter()) {
		assert_eq!(after.seq, before.seq);
		assert_eq!(after.idempotency_key, before.idempotency_key);
		assert_eq!(after.message_id, before.message_id);
		assert_eq!(after.reference_only, before.reference_only);
		assert_eq!(after.content, before.content);
	}
	assert_eq!(final_inputs.last().unwrap().content, followup_content);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn scoped_run_never_infers_from_an_unreadable_message(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (mut policy, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let run = root_run(&f, &app, &token, "Private correction", "Respond").await;
	let worker = Harness {
		federation: f.clone(),
	};
	assert!(worker.worker_once().await.unwrap());
	let path = format!("/api/executions/{}/message", run.id);
	assert_eq!(
		common::post(&app, &token, &path, json!({"content":"private correction"}))
			.await
			.0,
		200
	);
	let message = aidash_server::database::test_root(async |outside| {
		f.store
			.snapshot(outside, &TEST_FIXTURE, run.thread_id)
			.await
	})
	.await
	.unwrap()
	.messages
	.into_iter()
	.find(|message| message.content == "private correction")
	.unwrap();
	policy["policies"].as_array_mut().unwrap().push(json!({
		"id":"deny-run-correction-read", "effect":"deny",
		"subjects":{"ids":[qualified_agent(&aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "acme"),"research","1.0.0")]},
		"actions":["message.read"], "resources":{"kinds":["message"],"ids":[message.id]}
	}));
	assert_eq!(
		common::post(
			&app,
			&common::administrator_token(&f.store.pool).await,
			"/api/authorization/acme",
			json!({"expected_revision":1,"bundle":policy})
		)
		.await
		.0,
		200
	);
	assert!(worker.worker_once().await.unwrap());
	let paused = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	assert_eq!(paused.control.as_str(), "PAUSED");
	assert_eq!(paused.phase().as_str(), "THINKING");
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn queued_terminal_transitions_reject_new_run_messages(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	for (index, terminal) in ["cancel", "failure_pending"].iter().enumerate() {
		let run = root_run(&f, &app, &token, &format!("Terminal {index}"), "Reply").await;
		if *terminal == "cancel" {
			f.store
				.control(
					&TEST_FIXTURE,
					run.id,
					aidash_server::domain::RunControlAction::Cancel,
				)
				.await
				.unwrap();
		} else {
			{
				let query_bind_1 = run.id;
				sqlx::query(
					&reinhardt::query::Query::update()
						.table(reinhardt::query::Alias::new("task_executions"))
						.value(reinhardt::query::Alias::new("phase"), "WAITING")
						.value_expr(
							reinhardt::query::Alias::new("pending"),
							reinhardt::query::Expr::value(common::pending(
								aidash_server::domain::RunState::Waiting(Box::new(
									aidash_server::domain::WaitingState::FailureDelivery {
										target: aidash_server::domain::FailureTarget::Failed,
										wake_at: chrono::Utc::now(),
										last_delivery_error: None,
									},
								)),
							)),
						)
						.and_where(SimpleExpr::CustomWithExpr(
							"(id = ?)".to_owned(),
							vec![Expr::value(query_bind_1.to_owned()).into()],
						))
						.to_string(reinhardt::query::PostgresQueryBuilder),
				)
				.execute(f.store.pool.fixture_driver())
				.await
			}
			.unwrap();
		}
		let (status, body) = common::post(
			&app,
			&token,
			&format!("/api/executions/{}/message", run.id),
			json!({
				"content":format!("late {index}"),"idempotency_key":Uuid::new_v4()
			}),
		)
		.await;
		assert_eq!(status, 409, "{body}");
		assert!(
			test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
				.await
				.unwrap()
				.is_empty()
		);
		assert!(
			!aidash_server::database::test_root(async |outside| f
				.store
				.snapshot(outside, &TEST_FIXTURE, run.thread_id)
				.await)
			.await
			.unwrap()
			.messages
			.iter()
			.any(|message| message.content == format!("late {index}"))
		);
	}
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn composer_message_to_a_cancelled_unended_root_task_is_kept_undelivered(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	// Arrange: the Root Task's Run is cancelled but the Task has not ended yet.
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let run = root_run(&f, &app, &token, "Cancelling", "Reply").await;
	f.store
		.control(
			&TEST_FIXTURE,
			run.id,
			aidash_server::domain::RunControlAction::Cancel,
		)
		.await
		.unwrap();
	let task = aidash_server::database::test_root(async |outside| {
		f.store.task(outside, &TEST_FIXTURE, run.task_id).await
	})
	.await
	.unwrap();
	assert!(!task.status.is_terminal(), "{}", task.status.as_str());

	// Act
	let (status, body) = common::post(
		&app,
		&token,
		&format!("/api/threads/{}/channel-messages", run.thread_id),
		json!({"content":"while cancelling","idempotency_key":Uuid::new_v4()}),
	)
	.await;

	// Assert: the message is kept in the Thread, not delivered, and no
	// successor Root Task starts while the cancelled one settles.
	assert_eq!(status, 200, "{body}");
	assert!(
		aidash_server::database::test_root(async |outside| f
			.store
			.snapshot(outside, &TEST_FIXTURE, run.thread_id)
			.await)
		.await
		.unwrap()
		.messages
		.iter()
		.any(|message| message.content == "while cancelling")
	);
	assert!(
		test_root(async |outside| f.store.run_inputs(outside, &TEST_FIXTURE, run.id).await)
			.await
			.unwrap()
			.is_empty()
	);
	let runs = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap();
	assert_eq!(runs.len(), 1);
	assert_eq!(runs[0].id, run.id);
	assert_eq!(runs[0].task_id, task.id);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn expired_worker_lease_cannot_begin_final_completion(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let run = root_run(&f, &app, &token, "Expired lease", "Reply").await;
	let worker = Uuid::new_v4();
	{ let query_bind_1 = run.id; let query_bind_2 = worker; let query_bind_3 = common::tool_pending(json!({"response":{"text":"answer","tool_calls":[],"input_tokens":1,"output_tokens":1},"cursor":0})); sqlx::query(&reinhardt::query::Query::update()
			.table(reinhardt::query::Alias::new("task_executions"))
			.value_expr(
				reinhardt::query::Alias::new("phase"),
				reinhardt::query::Expr::cust("'TOOL_CALL'"),
			)
			.value_expr(
				reinhardt::query::Alias::new("pending"),
				SimpleExpr::CustomWithExpr("(?)".to_owned(), vec![Expr::value(query_bind_3.to_owned()).into()]),
			)
			.value_expr(
				reinhardt::query::Alias::new("lease_owner"),
				SimpleExpr::CustomWithExpr("(?)".to_owned(), vec![Expr::value(query_bind_2.to_owned()).into()]),
			)
			.and_where(SimpleExpr::CustomWithExpr("(id = ?)".to_owned(), vec![Expr::value(query_bind_1.to_owned()).into()]))
			.to_string(reinhardt::query::PostgresQueryBuilder))
	.execute(f.store.pool.fixture_driver())
	.await }
	.unwrap();
	lease_clock(
		f.store.pool.fixture_driver(),
		run.id,
		"CURRENT_TIMESTAMP - INTERVAL '1 second'",
	)
	.await;
	let stale = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	assert!(matches!(
		f.store
			.begin_final_completion(&TEST_FIXTURE, &stale, worker)
			.await,
		Err(aidash_server::Error::Conflict(_))
	));
	assert_ne!(
		json!(
			aidash_server::database::test_root(async |outside| f
				.store
				.run(outside, &TEST_FIXTURE, run.id)
				.await)
			.await
			.unwrap()
			.state
		)["data"]["finalizing"],
		true
	);
	cleanup(f, &url, &schema).await;
}

use reinhardt::query::QueryStatementBuilder as _;

use reinhardt::query::SimpleExpr;

use reinhardt::query::Expr;

#[rstest::fixture]
fn notification() -> Arc<Notify> {
	Arc::new(Notify::new())
}
#[rstest::fixture]
fn requests() -> Arc<Mutex<Vec<Value>>> {
	Arc::new(Mutex::new(Vec::new()))
}
#[rstest::fixture]
fn finalization_router(
	#[from(notification)] entered: Arc<Notify>,
	#[from(notification)] release: Arc<Notify>,
	#[from(upstream_fixtures::hits)] calls: Arc<AtomicUsize>,
	requests: Arc<Mutex<Vec<Value>>>,
) -> Arc<Router> {
	Arc::new(reinhardt::test::stub::StubRouter::new()
.route("/v1/chat/completions", http::Method::POST, reply({
			let entered = entered.clone();
			let release = release.clone();
			let calls = calls.clone();
			let requests = requests.clone();
			move |request: reinhardt::Request| {let body = request.json::<Value>().unwrap();
				let entered = entered.clone();
				let release = release.clone();
				let calls = calls.clone();
				let requests = requests.clone();
				async move {
					let call = calls.fetch_add(1, Ordering::SeqCst);
					requests.lock().await.push(body);
					if call == 0 {
						entered.notify_one();
						release.notified().await;
					}
					let text = match call {
						0 => "stale first answer",
						1 => "stale second answer",
						_ => "answer with both corrections",
					};
					reinhardt::Response::ok().with_json(&json!({"choices":[{"index":0,"finish_reason":"stop","message":{"role":"assistant","content":text}}],"usage":{"prompt_tokens":10,"completion_tokens":10}})).unwrap()
				}
			}
		})).into_server_router())
}

/// Ending a Task does not wait for a worker holding the Run row (#1847,
/// execution 0315). It waits for a sender holding the Run's inbox head, so an
/// input cannot slip past the unobserved-input check.
#[rstest::rstest]
#[tokio::test]
async fn ending_a_task_waits_for_its_runs_inbox_not_for_the_run_row(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	// Arrange
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application;
	let (_, token) = bootstrap_subject(&f, &app, "http://127.0.0.1:9").await;
	let run = root_run(&f, &app, &token, "Ending", "Reply").await;
	let _pool = f.store.pool.fixture_driver();
	let mut worker = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::query_one(
		&mut *worker,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		None,
		Query::select()
			.column("id")
			.from("task_executions")
			.and_where(Expr::col("id").eq(Expr::value(run.id)))
			.to_owned(),
	)
	.await
	.unwrap();
	// Act: end the Task while the worker holds the Run row.
	let mut ending = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::native::query("SET LOCAL lock_timeout = '2s'")
		.execute(&mut *ending)
		.await
		.unwrap();
	let past_worker = aidash_server::database::lock_order::execute_update_for_mode(
		&mut *ending,
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			run.task_id,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value("status", "FAILED")
				.value_expr(
					Alias::new("revision"),
					Expr::col("revision").add(Expr::value(1_i64)),
				)
				.and_where(Expr::col("id").eq(Expr::value(run.task_id)));
		},
	)
	.await;
	ending.rollback().await.unwrap();
	worker.rollback().await.unwrap();
	// Act: end it while a sender holds the inbox head.
	let mut sender = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let source = Query::select()
		.columns(["id", "tenant"])
		.from("task_executions")
		.and_where(Expr::col("id").eq(Expr::value(run.id)))
		.to_owned();
	aidash_server::database::lock_order::execute_insert_for_mode(
		&mut *sender,
		aidash_server::database::lock_order::LockResource::RunInboxHeads,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|insert| {
			insert
				.columns(["run_id", "tenant"])
				.from_subquery(source)
				.on_conflict(
					reinhardt::query::OnConflict::column("run_id")
						.update_columns(["tenant"])
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();
	let mut ending = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::native::query("SET LOCAL lock_timeout = '200ms'")
		.execute(&mut *ending)
		.await
		.unwrap();
	let past_sender = aidash_server::database::lock_order::execute_update_for_mode(
		&mut *ending,
		aidash_server::database::lock_order::LockResource::Tasks,
		vec![aidash_server::database::lock_order::LockKey::Uuid(
			run.task_id,
		)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			update
				.value("status", "FAILED")
				.value_expr(
					Alias::new("revision"),
					Expr::col("revision").add(Expr::value(1_i64)),
				)
				.and_where(Expr::col("id").eq(Expr::value(run.task_id)));
		},
	)
	.await;
	ending.rollback().await.unwrap();
	sender.rollback().await.unwrap();
	// Assert
	assert!(past_worker.is_ok(), "{past_worker:?}");
	let error = past_sender.expect_err("ending waits for the inbox sender");
	assert!(error.has_database_code("55P03"), "{error:?}");
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn worker_publishes_mixed_text_and_tools_under_active_step_lease(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};

	let provider = MockServiceWorker::new();
	let effect_calls = Arc::new(AtomicUsize::new(0));
	let model_turns = Arc::new(AtomicUsize::new(0));
	{
		let effect_calls = effect_calls.clone();
		provider.handle(rest::post("/effect").respond_with(move |_| {
			let n = effect_calls.fetch_add(1, Ordering::SeqCst) + 1;
			MockResponse::json(json!({"status": "ok", "invoked": n}))
		}));
	}
	{
		let model_turns = model_turns.clone();
		provider.handle(rest::post("/v1/chat/completions").respond_with(move |_| {
			let turn = model_turns.fetch_add(1, Ordering::SeqCst);
			let message = if turn == 0 {
				json!({
					"role": "assistant",
					"content": "Calling the approved tool while publishing interim text.",
					"tool_calls": [{
						"id": "call-mixed-1",
						"type": "function",
						"function": {
							"name": "plugin_0",
							"arguments": json!({"step": 1}).to_string()
						}
					}]
				})
			} else {
				json!({
						"role": "assistant",
						"content": "Final answer after tool adoption."
				})
			};
			let finish = if message.get("tool_calls").is_some() {
				"tool_calls"
			} else {
				"stop"
			};
			MockResponse::json(json!({
				"choices": [{"index": 0, "finish_reason": finish, "message": message}],
				"usage": {"prompt_tokens": 2, "completion_tokens": 2}
			}))
		}));
	}
	provider.start().await;

	let (mut f, url, schema) = fixture.runtime.parts();
	let mut profile = (*f.store.capabilities.0).clone();
	profile.admission = true;
	f.store.capabilities = aidash_server::capabilities::Runtime::new(profile).unwrap();
	let app = fixture.application;
	app.context.set_singleton(f.clone());
	let (_, token) = bootstrap_subject(&f, &app, &provider.url()).await;

	let leaf = root_run(
		&f,
		&app,
		&token,
		"Mixed text and tool",
		"Run tool and explain",
	)
	.await;
	let worker = Harness {
		federation: f.clone(),
	};
	let mut mixed_epoch = None;
	for _ in 0..8 {
		worker.worker_once().await.unwrap();
		let current = aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, leaf.id).await
		})
		.await
		.unwrap();
		if let Ok(call) = current.state.tool() {
			mixed_epoch.get_or_insert(call.response_epoch);
		}
		if current.phase().is_terminal() {
			break;
		}
	}
	let finished_leaf = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, leaf.id).await
	})
	.await
	.unwrap();
	assert_eq!(
		finished_leaf.phase(),
		aidash_server::domain::RunPhase::Completed,
		"{:?}",
		finished_leaf.causes
	);
	assert_eq!(
		effect_calls.load(Ordering::SeqCst),
		1,
		"tool call must be adopted under the same step lease after interim text publication"
	);
	let expected_key = format!(
		"{}:{}:output",
		leaf.id,
		mixed_epoch.expect("mixed response")
	);
	let leaf_messages: Vec<(Uuid, Option<String>, Option<Uuid>, String)> = sqlx::query_as(
		"SELECT id, idempotency_key, run_id, content FROM messages \
		 WHERE thread_id = $1 AND content = 'Calling the approved tool while publishing interim text.'",
	)
	.bind(leaf.thread_id)
	.fetch_all(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(leaf_messages.len(), 1, "{leaf_messages:?}");
	let (msg_id, msg_key, msg_run, _) = &leaf_messages[0];
	assert_eq!(msg_key.as_deref(), Some(expected_key.as_str()));
	assert_eq!(*msg_run, Some(leaf.id));
	let (pub_scope, pub_audience, pub_producer): (String, Uuid, Option<Uuid>) = sqlx::query_as(
		"SELECT audience_scope, audience_id, producer_run_id \
		 FROM authorization_publications WHERE resource_kind = 'message' AND resource_id = $1",
	)
	.bind(msg_id)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(pub_scope, "thread");
	assert_eq!(pub_audience, leaf.thread_id);
	assert_eq!(pub_producer, Some(leaf.id));
	let output_edges: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM authorization_run_outputs \
		 WHERE run_id = $1 AND resource_kind = 'message' AND resource_id = $2",
	)
	.bind(leaf.id)
	.bind(msg_id)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(output_edges, 1);
	let adopted_invocations: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM invocations WHERE run_id = $1 AND status = 'COMPLETED'",
	)
	.bind(leaf.id)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(adopted_invocations, 1);

	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn paused_step_publication_fences_newer_input_and_drains_disposal_before_lease_release(
	#[future(awt)] fixture: common::ApplicationFixture,
) {
	use reinhardt::query::Expr;
	use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};

	let provider = MockServiceWorker::new();
	let turn = Arc::new(AtomicUsize::new(0));
	let tool_invocations = Arc::new(AtomicUsize::new(0));
	{
		let tool_invocations = tool_invocations.clone();
		provider.handle(rest::post("/effect").respond_with(move |_| {
			let n = tool_invocations.fetch_add(1, Ordering::SeqCst) + 1;
			MockResponse::json(json!({"status": "ok", "n": n}))
		}));
	}
	{
		let turn = turn.clone();
		provider.handle(rest::post("/v1/chat/completions").respond_with(move |_| {
			let n = turn.fetch_add(1, Ordering::SeqCst);
			let message = if n == 0 {
				json!({
					"role": "assistant",
					"content": "cancelled while paused",
					"tool_calls": [{
						"id": "call-paused-1",
						"type": "function",
						"function": {
							"name": "plugin_0",
							"arguments": json!({"attempt": 1}).to_string()
						}
					}]
				})
			} else {
				json!({
					"role": "assistant",
					"content": "fresh answer incorporating newer input"
				})
			};
			let finish = if message.get("tool_calls").is_some() {
				"tool_calls"
			} else {
				"stop"
			};
			MockResponse::json(json!({
				"choices": [{"index": 0, "finish_reason": finish, "message": message}],
				"usage": {"prompt_tokens": 2, "completion_tokens": 2}
			}))
		}));
	}
	provider.start().await;

	let (mut f, url, schema) = fixture.runtime.parts();
	let mut profile = (*f.store.capabilities.0).clone();
	profile.admission = true;
	f.store.capabilities = aidash_server::capabilities::Runtime::new(profile).unwrap();
	let app = fixture.application;
	app.context.set_singleton(f.clone());
	let (_, token) = bootstrap_subject(&f, &app, &provider.url()).await;
	let run = root_run(
		&f,
		&app,
		&token,
		"Paused publication fence",
		"Initial prompt",
	)
	.await;
	let harness = Harness {
		federation: f.clone(),
	};

	// Advance from READY/THINKING until mixed text + tool call are saved in `RunState::ToolCall`.
	for _ in 0..3 {
		if matches!(
			aidash_server::database::test_root(async |outside| f
				.store
				.run(outside, &TEST_FIXTURE, run.id)
				.await)
			.await
			.unwrap()
			.state,
			aidash_server::domain::RunState::ToolCall(_)
		) {
			break;
		}
		assert!(harness.worker_once().await.unwrap());
	}
	assert!(matches!(
		aidash_server::database::test_root(async |outside| f
			.store
			.run(outside, &TEST_FIXTURE, run.id)
			.await)
		.await
		.unwrap()
		.state,
		aidash_server::domain::RunState::ToolCall(_)
	));

	// Hold `run_inbox_heads` on a separate connection: `lease_run` and `Guard::begin`
	// succeed, and `NativeHome::response_message` (`beside_step` child) blocks inside
	// PostgreSQL at `RunInbox::lock_ordered` while the step holds its authority lease.
	let mut blocker = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let blocker_pid: i32 = aidash_server::database::native::query_scalar("SELECT pg_backend_pid()")
		.scalar_one(&mut *blocker)
		.await
		.unwrap();
	let seed_inbox = Query::select()
		.columns(["id", "tenant"])
		.from("task_executions")
		.and_where(Expr::col("id").eq(Expr::value(run.id)))
		.to_owned();
	aidash_server::database::lock_order::execute_insert_for_mode(
		&mut *blocker,
		aidash_server::database::lock_order::LockResource::RunInboxHeads,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|insert| {
			insert
				.columns(["run_id", "tenant"])
				.from_subquery(seed_inbox)
				.on_conflict(
					reinhardt::query::OnConflict::column("run_id")
						.update_columns(["tenant"])
						.to_owned(),
				);
		},
	)
	.await
	.unwrap();

	let step_harness = harness.clone();
	let step_handle = tokio::spawn(async move { step_harness.worker_once().await });

	common::wait_for_blocked(&f.store.pool, blocker_pid, 1).await;
	let run_sup = f
		.store
		.run_drains
		.current_run_supervisor(run.id)
		.await
		.expect("worker_once registers the Run's DrainSupervisor");
	assert!(
		run_sup.active_count() >= 1,
		"beside_step publication child must be tracked under the Run's DrainSupervisor"
	);
	// Cancel the step while `beside_step` publication is blocked in PostgreSQL.
	step_handle.abort();
	let _ = step_handle.await;

	let drain_finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
	let drain_flag = drain_finished.clone();
	let drain_store = f.store.clone();
	let drain_task = tokio::spawn(async move {
		drain_store.run_drains.drain_all().await;
		drain_flag.store(true, Ordering::SeqCst);
	});
	// While `blocker` still holds `run_inbox_heads`, physical rollback/disposal is still draining.
	tokio::time::sleep(std::time::Duration::from_millis(40)).await;
	blocker.rollback().await.unwrap();
	tokio::time::timeout(std::time::Duration::from_secs(10), drain_task)
		.await
		.expect("RunDrains waits until child transaction disposal finishes")
		.unwrap();
	assert!(drain_finished.load(Ordering::SeqCst));
	assert_eq!(
		f.store
			.run_drains
			.current_run_supervisor(run.id)
			.await
			.unwrap()
			.active_count(),
		0
	);
	assert_eq!(
		tool_invocations.load(Ordering::SeqCst),
		0,
		"tool call must not execute when mixed-text publication was cancelled"
	);

	// Release the aborted worker's lease so newer input can be admitted before retry.
	let aborted_owner: Option<Uuid> =
		sqlx::query_scalar("SELECT owner FROM run_leases WHERE run_id = $1")
			.bind(run.id)
			.fetch_optional(f.store.pool.fixture_driver())
			.await
			.unwrap();
	if let Some(owner) = aborted_owner {
		f.store
			.release_lease(&TEST_FIXTURE, run.id, owner)
			.await
			.unwrap();
	}

	let cancelled_count: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM messages WHERE thread_id = $1 AND content = 'cancelled while paused'",
	)
	.bind(run.thread_id)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(cancelled_count, 0, "cancelled publication must not commit");

	// Admit newer human input; verify a revoked worker token cannot bypass the lease fence,
	// and the worker's next step fences out the stale ToolCall output & tool invocation.
	let newer_key = format!("human:{}:{}", run.id, Uuid::new_v4());
	let limit = aidash_server::database::test_root(async |outside| {
		f.run_message_limit(outside, &run).await
	})
	.await
	.unwrap();
	aidash_server::database::test_root(async |outside| {
		f.store
			.accept_run_message(
				outside,
				&TEST_FIXTURE,
				run.id,
				"human",
				"newer human correction",
				&newer_key,
				limit,
			)
			.await
	})
	.await
	.unwrap();

	let bypassed =
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			Home::new(f.clone(), run.clone())
				.response_message(
					outside,
					aborted_owner.unwrap_or_else(Uuid::new_v4),
					0,
					&format!("{}:1:output", run.id),
					"revoked fence bypass",
				)
				.await
		}))
		.await;
	assert!(bypassed.is_err(), "{bypassed:?}");

	for _ in 0..8 {
		let _ = harness.worker_once().await.unwrap();
		if aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, run.id).await
		})
		.await
		.unwrap()
		.phase()
		.is_terminal()
		{
			break;
		}
	}
	assert_eq!(
		tool_invocations.load(Ordering::SeqCst),
		0,
		"stale ToolCall epoch must be discarded without invoking plugin_0 after newer input"
	);
	let snapshot = aidash_server::database::test_root(async |outside| {
		f.store
			.snapshot(outside, &TEST_FIXTURE, run.thread_id)
			.await
	})
	.await
	.unwrap();
	assert!(
		!snapshot.messages.iter().any(|m| {
			m.content.contains("cancelled while paused")
				|| m.content.contains("revoked fence bypass")
		}),
		"{:?}",
		snapshot.messages
	);
	assert!(
		snapshot
			.messages
			.iter()
			.any(|m| m.content.contains("fresh answer incorporating newer input")),
		"{:?}",
		snapshot.messages
	);
	cleanup(f, &url, &schema).await;
}

#[rstest::rstest]
#[tokio::test]
async fn outbound_remote_home_publication_requires_current_authority(
	#[future]
	#[from(common::native_peer)]
	home: common::PeerFixture,
	#[future]
	#[from(common::native_peer)]
	#[with("aidash://receiving-node")]
	receiver: common::PeerFixture,
) {
	use aidash_domain::nodes::NodeAddress;
	use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};

	let home = home.await;
	let receiver = receiver.await;
	let (mut a, au, aschema) = home.runtime.parts();
	let (mut b, bu, bschema) = receiver.runtime.parts();
	let aa = home.application;
	let ba = receiver.application;
	for (f, app) in [(&mut a, &aa), (&mut b, &ba)] {
		let mut profile = (*f.store.capabilities.0).clone();
		profile.admission = true;
		f.store.capabilities = aidash_server::capabilities::Runtime::new(profile).unwrap();
		app.context.set_singleton(f.clone());
	}
	let an = NodeAddress::derived(a.config.deployment.as_str(), "acme");
	let bn = NodeAddress::derived(b.config.deployment.as_str(), "acme");

	let provider = MockServiceWorker::new();
	let remote_turns = Arc::new(AtomicUsize::new(0));
	{
		let remote_turns = remote_turns.clone();
		provider.handle(rest::post("/v1/chat/completions").respond_with(move |_| {
			let n = remote_turns.fetch_add(1, Ordering::SeqCst);
			let message = if n == 0 {
				json!({
					"role": "assistant",
					"content": "Outbound remote mixed text before tool.",
					"tool_calls": [{
						"id": "remote-tool-1",
						"type": "function",
						"function": {
							"name": "thread_message",
							"arguments": json!({"content": "Outbound remote tool progress"}).to_string()
						}
					}]
				})
			} else {
				json!({
						"role": "assistant",
						"content": "Outbound remote final completion."
				})
			};
			let finish = if message.get("tool_calls").is_some() {
				"tool_calls"
			} else {
				"stop"
			};
			MockResponse::json(json!({
				"choices": [{"index": 0, "finish_reason": finish, "message": message}],
				"usage": {"prompt_tokens": 3, "completion_tokens": 3}
			}))
		}));
	}
	provider.start().await;
	let endpoint = provider.url();

	let (mut source_policy, token, task) =
		common::bootstrap_with_context(&a, &aa, &endpoint, false).await;
	let (receiver_policy, _bt, _) = common::bootstrap_with_context(&b, &ba, &endpoint, false).await;
	for f in [&a, &b] {
		f.store.keyless.declare_hosted_origin_of(&endpoint).unwrap();
	}
	source_policy["subjects"][aidash_domain::agent_subject(&bn.to_string(), "research", "1.0.0")] =
		json!({"kind": "agent", "node": an.node});
	common::replace_policy(&a.store, "acme", source_policy).await;
	let mut receiver_bundle = serde_json::from_value(receiver_policy).unwrap();
	aidash_application::registry::system::install_subjects(&mut receiver_bundle, &bn);
	common::replace_policy(&b.store, "acme", json!(receiver_bundle)).await;

	common::register_pair((&a, &aa, "acme"), (&b, &ba, "acme")).await;
	let credential = common::issued_credential(&b.store, "acme", "alice").await;
	assert_eq!(
		common::set_peer_mapping(
			&b,
			"acme",
			"alice",
			json!({
				"node": bn.node,
				"source_node": an,
				"source_subject": "alice",
				"credential_id": credential["credential"]["id"],
				"enabled": true,
				"expected_revision": 0
			}),
		)
		.await
		.0,
		200
	);
	for (f, local, other) in [(&a, &an, &bn), (&b, &bn, &an)] {
		let admin = common::BrowserMapping::new(f, "acme", "alice").await;
		let other_enc = other.to_string().replace(':', "%3A").replace('/', "%2F");
		let path = format!(
			"/api/tenants/acme/nodes/{}/registrations/{other_enc}/tool-lists",
			local.node
		);
		let (status, body) = admin
			.send(
				"PUT",
				&path,
				json!({
					"revision": 1,
					"request": {"tools": ["*"], "hosts": []},
					"allowance": ["*"],
					"block": []
				}),
			)
			.await;
		assert_eq!(status, 200, "{body}");
	}

	// Outbound remote Home: delegate Task on Home A to `research@1.0.0` on Node B.
	let grant = Uuid::new_v4();
	let (status, prepared) = common::request(
		&aa,
		&token,
		"POST",
		&format!("/api/tasks/{task}/remote-grants"),
		json!({
			"id": grant,
			"node_id": bn.to_string(),
			"agent": {"id": "research", "version": "1.0.0"},
			"ttl_seconds": 300,
			"semantic": {"mode": "disabled"}
		}),
	)
	.await;
	assert_eq!(status, 200, "{prepared}");
	let (status, activated) = common::request(
		&aa,
		&token,
		"POST",
		&format!("/api/tasks/{task}/remote-grants/{grant}/activate"),
		json!({}),
	)
	.await;
	assert_eq!(status, 200, "{activated}");
	let remote_run = aidash_server::database::test_root(async |outside| {
		b.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|r| r.task_id == task)
	.expect("admitted Run on Node B");

	let worker_b = Harness {
		federation: b.clone(),
	};
	// Advance READY -> THINKING -> TOOL_CALL on Node B so mixed text + tool call are staged.
	for _ in 0..3 {
		if matches!(
			aidash_server::database::test_root(async |outside| b
				.store
				.run(outside, &TEST_FIXTURE, remote_run.id)
				.await)
			.await
			.unwrap()
			.state,
			aidash_server::domain::RunState::ToolCall(_)
		) {
			break;
		}
		assert!(worker_b.worker_once().await.unwrap());
	}
	assert!(matches!(
		aidash_server::database::test_root(async |outside| b
			.store
			.run(outside, &TEST_FIXTURE, remote_run.id)
			.await)
		.await
		.unwrap()
		.state,
		aidash_server::domain::RunState::ToolCall(_)
	));
	let response_epoch = aidash_server::database::test_root(async |outside| {
		b.store.run(outside, &TEST_FIXTURE, remote_run.id).await
	})
	.await
	.unwrap()
	.state
	.tool()
	.unwrap()
	.response_epoch;
	let home_thread = aidash_server::database::test_root(async |outside| {
		a.store.task(outside, &TEST_FIXTURE, task).await
	})
	.await
	.unwrap()
	.thread_id;

	// Unauthorized lease check: disable the peer mapping on Node B before the ToolCall
	// step so worker authority is refused; assert zero messages reach Home A.
	assert_eq!(
		common::set_peer_mapping(
			&b,
			"acme",
			"alice",
			json!({
				"node": bn.node,
				"source_node": an,
				"source_subject": "alice",
				"credential_id": credential["credential"]["id"],
				"enabled": false,
				"expected_revision": 1
			}),
		)
		.await
		.0,
		200
	);
	let _ = worker_b.worker_once().await.unwrap();
	let unauthorized_home_msgs: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM messages WHERE thread_id = $1 AND content = 'Outbound remote mixed text before tool.'",
	)
	.bind(home_thread)
	.fetch_one(a.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(
		unauthorized_home_msgs, 0,
		"no external run_message_output may execute under an unauthorized receiver lease"
	);

	// Re-enable peer mapping, resume Run on Node B, and drive to completion.
	assert_eq!(
		common::set_peer_mapping(
			&b,
			"acme",
			"alice",
			json!({
				"node": bn.node,
				"source_node": an,
				"source_subject": "alice",
				"credential_id": credential["credential"]["id"],
				"enabled": true,
				"expected_revision": 2
			}),
		)
		.await
		.0,
		200
	);
	update_test_run(&b.store.pool, remote_run.id, |update| {
		update
			.value(Alias::new("control"), "ACTIVE")
			.value_expr(
				Alias::new("control_source"),
				reinhardt::query::Expr::cust("CASE WHEN control IS DISTINCT FROM 'ACTIVE' THEN 'system' ELSE control_source END"),
			)
			.value_expr(
				Alias::new("control_revision"),
				reinhardt::query::Expr::cust("CASE WHEN control IS DISTINCT FROM 'ACTIVE' THEN control_revision + 1 ELSE control_revision END"),
			);
	})
	.await;

	for _ in 0..10 {
		let _ = worker_b.worker_once().await.unwrap();
		if aidash_server::database::test_root(async |outside| {
			b.store.run(outside, &TEST_FIXTURE, remote_run.id).await
		})
		.await
		.unwrap()
		.phase()
		.is_terminal()
		{
			break;
		}
	}
	assert_eq!(
		aidash_server::database::test_root(async |outside| b
			.store
			.run(outside, &TEST_FIXTURE, remote_run.id)
			.await)
		.await
		.unwrap()
		.phase(),
		aidash_server::domain::RunPhase::Completed
	);
	let home_mixed: Vec<(Uuid, Option<String>)> = sqlx::query_as(
		"SELECT id, idempotency_key FROM messages \
		 WHERE thread_id = $1 AND content = 'Outbound remote mixed text before tool.'",
	)
	.bind(home_thread)
	.fetch_all(a.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(home_mixed.len(), 1, "{home_mixed:?}");
	assert_eq!(
		home_mixed[0].1.as_deref(),
		Some(
			format!(
				"scoped:{grant}:run_message_output:{}:{response_epoch}:output",
				remote_run.id
			)
			.as_str()
		)
	);
	let home_tool_msg: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM messages WHERE thread_id = $1 AND content = 'Outbound remote tool progress'",
	)
	.bind(home_thread)
	.fetch_one(a.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(home_tool_msg, 1);

	cleanup(a, &au, &aschema).await;
	cleanup(b, &bu, &bschema).await;
}

async fn update_test_run(
	pool: &aidash_server::database::native::Pool,
	run_id: Uuid,
	set: impl FnOnce(&mut reinhardt::query::UpdateStatement),
) {
	let mut tx = pool.begin(&TEST_FIXTURE).await.unwrap();
	aidash_server::database::lock_order::execute_update_for_mode(
		tx.as_mut(),
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run_id)],
		aidash_server::database::lock_order::LockMode::NoKeyUpdate,
		true,
		|update| {
			set(update);
			update.and_where(
				reinhardt::query::Expr::col("id").eq(reinhardt::query::Expr::value(run_id)),
			);
		},
	)
	.await
	.unwrap();
	tx.commit().await.unwrap();
}
