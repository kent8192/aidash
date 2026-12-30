//! A worker's streamed provider reply reaches the Run stream while the
//! provider is still sending, and is then accepted exactly once.
use super::{
	common, progress_service,
	stream::{Frame, Stream, until},
};
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::{domain::qualified_agent, federation::Federation, harness::Harness, sse};
use common::upstream_fixtures::{reply, upstream};
use common::{bootstrap, cleanup, request};
use futures_util::FutureExt;
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};
use reinhardt::test::fixtures::server::TestServerGuard;
use reinhardt::{Response, ServerRouter};
use rstest::fixture;
use serde_json::{Value, json};
use std::{
	sync::{Arc, Mutex},
	time::Duration,
};
use tokio::{sync::oneshot, task::JoinSet, time::timeout};
use uuid::Uuid;

const REPLY: &str = "Hello world";

/// One streamed `/v1/chat/completions` reply that holds its completion until
/// released: a role chunk and two text deltas, then (after the release) the
/// `stop` chunk with usage and `[DONE]`.
struct Provider {
	endpoint: String,
	/// The provider request body, sent once the worker reaches the provider.
	entered: oneshot::Receiver<Value>,
	release: Option<oneshot::Sender<()>>,
	_server: TestServerGuard,
}

type Gates = (oneshot::Sender<Value>, oneshot::Receiver<()>);

/// Provider-side gates and the test-side ends that observe and release them.
#[derive(Clone)]
struct ProviderSignals {
	gates: Arc<Mutex<Option<Gates>>>,
	entered: Arc<Mutex<Option<oneshot::Receiver<Value>>>>,
	release: Arc<Mutex<Option<oneshot::Sender<()>>>>,
}

#[fixture]
fn provider_signals() -> ProviderSignals {
	let (entered_tx, entered) = oneshot::channel();
	let (release, released) = oneshot::channel();
	ProviderSignals {
		gates: Arc::new(Mutex::new(Some((entered_tx, released)))),
		entered: Arc::new(Mutex::new(Some(entered))),
		release: Arc::new(Mutex::new(Some(release))),
	}
}

#[fixture]
fn provider_router(provider_signals: ProviderSignals) -> Arc<ServerRouter> {
	let gates = provider_signals.gates;
	Arc::new(
		reinhardt::test::stub::StubRouter::new()
			.route(
				"/v1/chat/completions",
				http::Method::POST,
				reply(move |request: reinhardt::Request| {
					let body = request.json::<Value>().unwrap();
					let gates = gates
						.lock()
						.unwrap()
						.take()
						.expect("exactly one provider call");
					async move { streamed_reply(body, gates) }
				}),
			)
			.into_server_router(),
	)
}

#[fixture]
async fn provider(
	provider_signals: ProviderSignals,
	#[from(provider_router)]
	#[with(provider_signals.clone())]
	_router: Arc<ServerRouter>,
	#[future(awt)]
	#[from(upstream)]
	#[with(_router.clone())]
	server: TestServerGuard,
) -> Provider {
	Provider {
		endpoint: server.url.clone(),
		entered: provider_signals.entered.lock().unwrap().take().unwrap(),
		release: provider_signals.release.lock().unwrap().take(),
		_server: server,
	}
}

#[fixture]
fn long_lease_runtime(
	#[from(common::runtime)] runtime: common::RuntimeFuture,
) -> common::RuntimeFuture {
	async move {
		let mut runtime = runtime.await;
		// Inference must not wait for or race a lease heartbeat.
		runtime.federation.config.lease_seconds = 300;
		runtime
	}
	.boxed()
	.shared()
}

type Chunk = Result<bytes::Bytes, Box<dyn std::error::Error + Send + Sync>>;

fn chunk(value: Value) -> Chunk {
	Ok(bytes::Bytes::from(format!("data: {value}\n\n")))
}

fn delta(delta: Value) -> Chunk {
	chunk(json!({"choices":[{"index":0,"delta":delta,"finish_reason":null}]}))
}

fn streamed_reply(body: Value, (entered, released): Gates) -> Response {
	entered.send(body).unwrap();
	let stream = async_stream::stream! {
		yield delta(json!({"role":"assistant"}));
		yield delta(json!({"content":"Hello "}));
		yield delta(json!({"content":"world"}));
		released.await.unwrap();
		yield chunk(json!({
			"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
			"usage":{"prompt_tokens":12,"completion_tokens":2}
		}));
		yield Ok(bytes::Bytes::from_static(b"data: [DONE]\n\n"));
	};
	Response::ok()
		.with_stream(stream)
		.with_header("Content-Type", "text/event-stream")
}

/// Admit `research@1.0.1`, whose model `model@1.0.1` streams its replies, as
/// a subject of the bootstrap `policy`.
async fn admit_streaming_agent(
	f: &Federation,
	app: &common::TestApplication,
	token: &str,
	mut policy: Value,
) {
	let deployment_administrator = &common::administrator_token(&f.store.pool).await;
	let subject = qualified_agent(
		&aidash_domain::nodes::NodeAddress::derived(f.config.deployment.as_str(), "acme"),
		"research",
		"1.0.1",
	);
	policy["subjects"][subject] =
		json!({"kind":"agent", "node": aidash_domain::nodes::NodeName::derived("acme")});
	let (status, body) = request(
		app,
		deployment_administrator,
		"POST",
		"/api/authorization/acme",
		json!({"expected_revision":1,"bundle":policy}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let mut model = crate::common::registry_entry(
		&f.registry,
		&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
		"model",
		"1.0.0",
	)
	.await;
	model.version = "1.0.1".into();
	model.config["streaming"] = json!(true);
	let mut agent = crate::common::registry_entry(
		&f.registry,
		&aidash_domain::tenancy::TenantName::new("acme").unwrap(),
		"research",
		"1.0.0",
	)
	.await;
	agent.version = "1.0.1".into();
	agent.binding_normalization = None;
	agent.config["model"]["version"] = json!("1.0.1");
	for (id, entry) in [("model", json!(model)), ("research", json!(agent))] {
		let (status, body) = request(app, token, "POST", "/api/registry", entry).await;
		assert_eq!(status, 200, "{body}");
		let (status, body) = request(
			app,
			token,
			"POST",
			"/api/authorization/acme/catalog",
			json!({"node":aidash_domain::nodes::NodeName::derived("acme"),"entry":{"id":id,"version":"1.0.1"},"expected_revision":0,"enabled":true}),
		)
		.await;
		assert_eq!(status, 200, "{body}");
	}
}

fn text(frames: &[Frame]) -> String {
	frames
		.iter()
		.map(|frame| frame.data["data"]["item"]["text"].as_str().unwrap())
		.collect()
}

fn is_accepted(frame: &Frame) -> bool {
	frame.event == "inference.outcome"
		&& frame.data["data"]["item"] == json!({"outcome":"accepted"})
}

#[rstest::rstest]
#[case::normal(0)]
#[case::first_acceptance_refused(1)]
#[case::persistent_refusal(100)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_streamed_reply_is_shown_live_and_never_dispatched_twice(
	#[case] refusals: u32,
	#[from(progress_service)] service: sse::Service,
	#[from(long_lease_runtime)] _runtime: common::RuntimeFuture,
	#[future(awt)]
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings::from_env().unwrap_or_default(), service.clone(), Arc::new(|router| router), _runtime.clone())]
	fixture: common::ApplicationFixture,
	#[future(awt)] provider: Provider,
) {
	// Arrange
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();
	let mut provider = provider;
	let (policy, token, task_id) = bootstrap(&f, &app, &provider.endpoint).await;
	admit_streaming_agent(&f, &app, &token, policy).await;
	let (status, claimed) = request(
		&app,
		&token,
		"POST",
		&format!("/api/tasks/{task_id}/claim"),
		json!({"revision":0,"agent":{"id":"research","version":"1.0.1"}}),
	)
	.await;
	assert_eq!(status, 200, "{claimed}");
	let harness = Harness {
		federation: f.clone(),
	};
	assert!(harness.worker_once().await.unwrap());
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	assert_eq!(run.phase().as_str(), "THINKING");
	let owner = if refusals > 0 {
		let owner = common::owner_pool(f.store.pool.fixture_driver()).await;
		// Fixture-only trigger DDL injects a lock refusal after the Run update and
		// Journal append. The sequence counts even the transaction that rolls back.
		for ddl in [
			"CREATE SEQUENCE acceptance_writes",
			"CREATE FUNCTION refuse_first_acceptance() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$ BEGIN \
			 IF nextval('acceptance_writes') <= TG_ARGV[0]::bigint THEN \
			 RAISE EXCEPTION USING ERRCODE = '55P03', MESSAGE = 'busy during response save'; \
			 END IF; RETURN NEW; END $$",
			&format!(
				"CREATE TRIGGER refuse_first_acceptance BEFORE UPDATE OF outcome ON inference_attempts \
			 FOR EACH ROW WHEN (NEW.outcome = 'accepted') EXECUTE FUNCTION refuse_first_acceptance('{refusals}')"
			),
		] {
			sqlx::query(ddl).execute(&owner).await.unwrap();
		}
		Some(owner)
	} else {
		None
	};
	let mut workers = JoinSet::new();
	let worker = harness.clone();
	workers.spawn(async move { worker.worker_once().await });
	let sent = timeout(Duration::from_secs(10), &mut provider.entered)
		.await
		.expect("worker must reach the provider")
		.unwrap();
	assert_eq!(sent["stream"], true);

	// Act
	let mut live = Stream::open(&app, &token, run.id, None, None).await;
	let started = live.frame().await;
	// Text deltas may be coalesced into fewer rows; read until the reply is whole.
	let mut deltas = Vec::new();
	while text(&deltas) != REPLY {
		let frame = live.frame().await;
		assert_eq!(frame.event, "inference.delta", "{frame:?}");
		deltas.push(frame);
		assert!(REPLY.starts_with(&text(&deltas)), "{deltas:?}");
	}
	provider.release.take().unwrap().send(()).unwrap();
	let stepped = timeout(Duration::from_secs(10), workers.join_next())
		.await
		.expect("worker must finish once the provider completes")
		.unwrap()
		.unwrap()
		.unwrap();
	if refusals > 1 {
		let owner = owner.as_ref().unwrap();
		sqlx::query("DROP TRIGGER refuse_first_acceptance ON inference_attempts")
			.execute(owner)
			.await
			.unwrap();
		// Simulate another worker claiming the due retry and dying before it executes.
		let replacement = Uuid::new_v4();
		let reclaimed = timeout(Duration::from_secs(15), async {
			loop {
				if let Some(run) = f.store.lease_run(replacement, 300).await.unwrap() {
					break run;
				}
				tokio::time::sleep(Duration::from_millis(100)).await;
			}
		})
		.await
		.expect("the original worker yielded its exhausted save");
		assert_eq!(reclaimed.id, run.id);
		assert_eq!(reclaimed.phase().as_str(), "THINKING");
		assert!(reclaimed.recovery.main_inference.is_some());
		// orm-query-exception: expire the replacement lease under its exact owner.
		let expiry = Query::update()
			.table("run_leases")
			.value_expr(Alias::new("until"), Expr::current_timestamp())
			.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
			.and_where(Expr::col("owner").eq(Expr::value(replacement)))
			.to_string(PostgresQueryBuilder);
		let mut fixture = aidash_server::database::scope::begin_fixture_deployment(owner)
			.await
			.unwrap();
		assert_eq!(
			sqlx::query(&expiry)
				.execute(&mut *fixture)
				.await
				.unwrap()
				.rows_affected(),
			1
		);
		fixture.commit().await.unwrap();
		f.store.close_orphaned_inference().await.unwrap();
		let restarted = Harness {
			federation: f.clone(),
		};
		timeout(Duration::from_secs(15), async {
			while !restarted.worker_once().await.unwrap() {
				tokio::time::sleep(Duration::from_millis(100)).await;
			}
		})
		.await
		.expect("replacement worker must reach the recovery hold");
		let held = aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, run.id).await
		})
		.await
		.unwrap();
		assert_eq!(held.control, aidash_domain::RunControl::Paused);
		assert!(held.recovery.main_inference.is_none());
		assert!(!restarted.worker_once().await.unwrap());
	}
	// Assert
	let attempts: Vec<(Uuid, Option<String>)> = sqlx::query_as(
		&Query::select()
			.columns([Alias::new("id"), Alias::new("outcome")])
			.from(Alias::new("inference_attempts"))
			.and_where(Expr::col(Alias::new("run_id")).eq(Expr::value(run.id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(attempts.len(), 1, "{attempts:?}");
	let (attempt, accepted) = attempts[0].clone();
	assert_eq!(
		accepted.as_deref(),
		Some(if refusals > 1 {
			"interrupted"
		} else {
			"accepted"
		})
	);
	if let Some(owner) = owner {
		let writes: i64 = sqlx::query_scalar(
			&Query::select()
				.column("last_value")
				.from("acceptance_writes")
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(&owner)
		.await
		.unwrap();
		assert_eq!(writes, if refusals > 1 { 8 } else { 2 });
		owner.close().await;
	}
	// orm-query-exception: inspect the physical usage rows through the fixture driver.
	let usage: Vec<(Uuid, String, i64, i64)> = sqlx::query_as(
		&Query::select()
			.columns(["attempt_id", "outcome", "input_tokens", "output_tokens"])
			.from("inference_usage")
			.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
			.and_where(Expr::col("purpose").eq("main"))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(usage, [(attempt, "completed".to_owned(), 12, 2)]);
	assert_eq!(started.event, "inference.outcome");
	assert_eq!(started.data["data"]["kind"], "started");
	assert_eq!(started.data["data"]["attempt_id"], json!(attempt));
	assert!(started.id < deltas[0].id);
	assert!(
		deltas
			.iter()
			.all(|frame| frame.data["data"]["attempt_id"] == json!(attempt))
	);
	assert!(stepped);
	if refusals > 1 {
		drop(live);
		service.shutdown();
		until(|| service.snapshot().registered_scopes == 0).await;
		cleanup(f, &url, &schema).await;
		return;
	}
	let outcome = live.frame().await;
	let first_delta = deltas[0].id.unwrap();
	let mut resumed = Stream::open(&app, &token, run.id, None, Some(first_delta)).await;
	let mut replay = Vec::new();
	while replay.last().is_none_or(|frame| !is_accepted(frame)) {
		replay.push(resumed.frame().await);
	}
	resumed.quiet(Duration::from_millis(750)).await;

	let current = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	assert!(current.recovery.main_inference.is_none());
	assert_eq!(current.phase().as_str(), "TOOL_CALL");
	let response = &json!(current.state)["data"]["response"];
	assert_eq!(response["text"], REPLY);
	assert_eq!(response["tool_calls"], json!([]));
	assert_eq!(
		[&response["input_tokens"], &response["output_tokens"]],
		[&json!(12), &json!(2)]
	);
	assert!(is_accepted(&outcome), "{outcome:?}");
	assert_eq!(outcome.data["data"]["attempt_id"], json!(attempt));
	assert!(outcome.id > deltas.last().unwrap().id);
	let mut markers: Vec<String> = sqlx::query_scalar(
		&Query::select()
			.column(Alias::new("kind"))
			.from(Alias::new("events"))
			.and_where(Expr::cust_with_values(
				"data->>'attempt_id' = ?",
				[attempt.to_string()],
			))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_all(f.store.pool.fixture_driver())
	.await
	.unwrap();
	markers.sort();
	assert_eq!(markers, ["inference.accepted", "inference.started"]);
	assert!(
		replay.iter().all(|frame| frame.id > Some(first_delta)),
		"{replay:?}"
	);
	let replayed: Vec<Frame> = replay
		.into_iter()
		.filter(|frame| frame.event == "inference.delta")
		.collect();
	assert_eq!(text(&deltas[..1]) + &text(&replayed), REPLY);

	drop((live, resumed));
	service.shutdown();
	until(|| service.snapshot().registered_scopes == 0).await;
	cleanup(f, &url, &schema).await;
}

/// Real `advance_step` + `InferenceRecheck` authority-refusal path:
/// streams an initial delta (committed), holds a PostgreSQL row lock on
/// `task_executions` so a second streamed delta blocks at the real DB append
/// boundary, revokes the Run's credential while blocked, and proves that
/// `advance_step` orderly closes and disposes the blocked progress DB
/// transaction BEFORE releasing the PG barrier and while the Run's
/// `DrainSupervisor` stays open — leaving no late progress row or SSE frame.
#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn authority_revocation_during_streaming_disposes_blocked_progress_append_without_draining_run(
	#[from(progress_service)] service: sse::Service,
	#[from(long_lease_runtime)] _runtime: common::RuntimeFuture,
	#[future(awt)]
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings::from_env().unwrap_or_default(), service.clone(), Arc::new(|router| router), _runtime.clone())]
	fixture: common::ApplicationFixture,
) {
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();

	let (entered_tx, mut entered_rx) = oneshot::channel::<Value>();
	let (second_tx, second_rx) = oneshot::channel::<()>();
	let (finish_tx, finish_rx) = oneshot::channel::<()>();
	let gates = Arc::new(Mutex::new(Some((entered_tx, second_rx, finish_rx))));
	let router = Arc::new(
		reinhardt::test::stub::StubRouter::new()
			.route(
				"/v1/chat/completions",
				http::Method::POST,
				reply(move |request: reinhardt::Request| {
					let body = request.json::<Value>().unwrap();
					let (entered_tx, second_rx, finish_rx) = gates
						.lock()
						.unwrap()
						.take()
						.expect("exactly one provider call");
					async move {
						let _ = entered_tx.send(body);
						let stream = async_stream::stream! {
							yield delta(json!({"role":"assistant"}));
							yield delta(json!({"content":"Committed before revocation"}));
							if second_rx.await.is_ok() {
								yield delta(json!({"content":"blocked-revoked-canary"}));
							}
							let _ = finish_rx.await;
							yield chunk(json!({
								"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],
								"usage":{"prompt_tokens":12,"completion_tokens":2}
							}));
							yield Ok(bytes::Bytes::from_static(b"data: [DONE]\n\n"));
						};
						Response::ok()
							.with_stream(stream)
							.with_header("Content-Type", "text/event-stream")
					}
				}),
			)
			.into_server_router(),
	);
	let server = upstream(router).await;
	let (policy, token, task_id) = bootstrap(&f, &app, &server.url).await;
	admit_streaming_agent(&f, &app, &token, policy).await;
	let (status, claimed) = request(
		&app,
		&token,
		"POST",
		&format!("/api/tasks/{task_id}/claim"),
		json!({"revision":0,"agent":{"id":"research","version":"1.0.1"}}),
	)
	.await;
	assert_eq!(status, 200, "{claimed}");
	let harness = Harness {
		federation: f.clone(),
	};
	assert!(harness.worker_once().await.unwrap());
	let run = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.remove(0);
	assert_eq!(run.phase().as_str(), "THINKING");

	// Select the Run's actual persisted execution credential and issue a
	// distinct non-revoked observer credential so revoking the Run's credential
	// does not close `live`.
	let run_credential_id: Uuid =
		sqlx::query_scalar("SELECT credential_id FROM authorization_execution WHERE run_id = $1")
			.bind(run.id)
			.fetch_one(f.store.pool.fixture_driver())
			.await
			.unwrap();
	let observer = aidash_server::database::test_root(async |outside| {
		aidash_server::authorization::Authorization {
			pool: f.store.pool.clone(),
		}
		.issue_credential(outside, "acme", "alice", 3600, "fixture")
		.await
	})
	.await
	.unwrap();
	assert_ne!(
		observer.credential.id, run_credential_id,
		"observer credential must differ from the Run's persisted execution credential"
	);
	let administrator = common::BrowserMapping::new(&f, "acme", "alice").await;
	assert_ne!(
		administrator.credential,
		run_credential_id.to_string(),
		"administrator credential must differ from the Run's persisted execution credential"
	);
	let observer_token = observer.token;

	let mut workers = JoinSet::new();
	let worker = harness.clone();
	workers.spawn(async move { worker.worker_once().await });
	let sent = timeout(Duration::from_secs(10), &mut entered_rx)
		.await
		.expect("worker must reach the streaming provider")
		.unwrap();
	assert_eq!(sent["stream"], true);

	let mut live = Stream::open(&app, &observer_token, run.id, None, None).await;
	let started = live.frame().await;
	assert_eq!(started.event, "inference.outcome");
	let first_delta = live.frame().await;
	assert_eq!(first_delta.event, "inference.delta");
	assert_eq!(
		first_delta.data["data"]["item"]["text"],
		"Committed before revocation"
	);

	// Capture the exact live Run supervisor instance before revocation so we
	// prove the same instance remains open afterward.
	let run_sup = f
		.store
		.run_drains
		.current_run_supervisor(run.id)
		.await
		.expect("live Run must hold a registered DrainSupervisor during advance_step");
	assert!(
		!run_sup.is_draining(),
		"Run supervisor must be open before revocation"
	);

	// Hold a real PostgreSQL row lock on task_executions so the next streamed
	// progress batch blocks inside Store::append_inference_progress -> fence().
	let mut barrier_tx = f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
	let barrier_pid: i32 = aidash_server::database::native::query_scalar("SELECT pg_backend_pid()")
		.scalar_one(&mut *barrier_tx)
		.await
		.unwrap();
	let locked: Uuid = aidash_server::database::lock_order::scalar_one(
		&mut *barrier_tx,
		aidash_server::database::lock_order::LockResource::TaskExecutions,
		vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
		aidash_server::database::lock_order::LockMode::Update,
		None,
		Query::select()
			.column(Alias::new("id"))
			.from(Alias::new("task_executions"))
			.and_where(Expr::col("id").eq(Expr::value(run.id)))
			.to_owned(),
	)
	.await
	.unwrap();
	assert_eq!(locked, run.id);

	// Record monotonic start time before triggering the second streamed delta
	// so we prove physical transaction disposal is driven by authority refusal
	// strictly before `APPEND_TIMEOUT` (5s).
	let append_started = tokio::time::Instant::now();
	second_tx.send(()).unwrap();
	let pool = f.store.pool.fixture_driver().clone();
	let (blocked_pid, blocked_xact_start): (i32, chrono::DateTime<chrono::Utc>) =
		timeout(Duration::from_secs(3), async {
			loop {
				let row: Option<(i32, chrono::DateTime<chrono::Utc>)> = sqlx::query_as(
					"SELECT pid, xact_start FROM pg_stat_activity \
					 WHERE datname = current_database() \
					   AND xact_start IS NOT NULL \
					   AND $1 = ANY(pg_blocking_pids(pid)) \
					 LIMIT 1",
				)
				.bind(barrier_pid)
				.fetch_optional(&pool)
				.await
				.unwrap();
				if let Some(found) = row {
					return found;
				}
				tokio::time::sleep(Duration::from_millis(15)).await;
			}
		})
		.await
		.expect("streaming progress append must block on task_executions row lock");

	// Trigger real authority revocation while the progress append is blocked.
	let (status, revoked) = administrator
		.send(
			"POST",
			&format!("/api/authorization/acme/credentials/{run_credential_id}/revoke"),
			json!({}),
		)
		.await;
	assert_eq!(status, 200, "{revoked}");

	// While barrier_tx is still held and strictly before APPEND_TIMEOUT, prove
	// the exact `(blocked_pid, blocked_xact_start)` PostgreSQL transaction
	// itself is physically absent and holds zero locks (not merely unblocked
	// while still open/aborted).
	let append_timeout = aidash_harness::agent::progress::APPEND_TIMEOUT;
	let remaining = append_timeout
		.checked_sub(append_started.elapsed())
		.expect("revocation must start strictly before APPEND_TIMEOUT");
	timeout(remaining, async {
		loop {
			let (open_xacts, held_locks): (i64, i64) = sqlx::query_as(
				"SELECT \
				 (SELECT count(*) FROM pg_stat_activity \
				  WHERE datname = current_database() \
				    AND pid = $1 \
				    AND xact_start = $2), \
				 (SELECT count(*) FROM pg_locks l \
				  JOIN pg_stat_activity a ON a.pid = l.pid \
				  WHERE a.datname = current_database() \
				    AND a.pid = $1 \
				    AND a.xact_start = $2)",
			)
			.bind(blocked_pid)
			.bind(blocked_xact_start)
			.fetch_one(&pool)
			.await
			.unwrap();
			if open_xacts == 0 && held_locks == 0 {
				return;
			}
			tokio::time::sleep(Duration::from_millis(15)).await;
		}
	})
	.await
	.expect(
		"refusal must physically dispose blocked progress transaction strictly before APPEND_TIMEOUT",
	);
	let disposal_elapsed = append_started.elapsed();
	assert!(
		disposal_elapsed < append_timeout,
		"physical disposal took {disposal_elapsed:?}, must finish strictly before APPEND_TIMEOUT ({append_timeout:?})"
	);
	let run_sup_after = f
		.store
		.run_drains
		.current_run_supervisor(run.id)
		.await
		.expect("Run supervisor must remain registered while advance_step is active");
	assert!(
		run_sup.same_instance(&run_sup_after),
		"normal authority refusal must keep the exact same Run supervisor instance"
	);
	assert!(
		!run_sup.is_draining(),
		"Run supervisor must stay open during normal authority refusal"
	);

	// Release the PG barrier so advance_step records the revoked outcome and pauses the Run.
	barrier_tx.rollback().await.unwrap();
	let _ = finish_tx.send(());
	let stepped = timeout(Duration::from_secs(10), workers.join_next())
		.await
		.expect("worker must finish recording revoked outcome once barrier releases")
		.unwrap()
		.unwrap()
		.unwrap();
	assert!(stepped);

	let current = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run.id).await
	})
	.await
	.unwrap();
	assert_eq!(current.control.as_str(), "PAUSED");
	assert_eq!(current.phase().as_str(), "THINKING");
	assert!(json!(current.state)["data"].get("response").is_none());

	let stored_texts: Vec<String> = sqlx::query_scalar(
		"SELECT item->>'text' FROM inference_progress \
		 WHERE run_id = $1 AND kind = 'text' AND item ? 'text' ORDER BY seq ASC",
	)
	.bind(run.id)
	.fetch_all(&pool)
	.await
	.unwrap();
	assert_eq!(stored_texts, vec!["Committed before revocation"]);

	let outcome = live.frame().await;
	assert_eq!(outcome.event, "inference.outcome", "{outcome:?}");
	assert_eq!(
		outcome.data["data"]["item"],
		json!({"outcome": "interrupted", "reason": "revoked"})
	);
	live.quiet(Duration::from_millis(400)).await;

	drop(live);
	drop(server);
	service.shutdown();
	until(|| service.snapshot().registered_scopes == 0).await;
	cleanup(f, &url, &schema).await;
}
