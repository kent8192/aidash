//! Inference Attempts: one outcome per attempt, lease fencing and the
//! replayable Run stream.
#![allow(clippy::disallowed_methods)] // Fixtures reach the database outside a tenancy scope.
#[allow(unused_imports)]
use aidash_server_test_support::fixtures as common;
#[path = "inference_progress/stream.rs"]
mod stream;
#[path = "inference_progress/worker.rs"]
mod worker;

use aidash_application::tenancy::TEST_FIXTURE;
use aidash_domain::provider::progress::{
	InferenceAttemptId, InferenceProgress, InterruptionReason, ProgressOutcome,
};
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use aidash_server::{
	domain::{Run, RunState, TerminalState},
	error::Error,
	federation::Federation,
	sse,
};
use common::{bootstrap_conducted, cleanup, request};
use reinhardt::query::{
	Alias, Expr, ExprTrait as _, PostgresQueryBuilder, Query, QueryStatementBuilder as _,
};
use serde_json::json;
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

struct Conversation {
	// Retain the disposable runtime and native transport for the scenario.
	_owner: common::ApplicationFixture,
	f: Federation,
	url: String,
	schema: String,
	app: common::TestApplication,
	token: String,
	run: Run,
}

/// Event delivery for Run streams; the backpressure window varies per scenario.
#[rstest::fixture]
fn progress_service(#[default(Duration::from_secs(30))] backpressure: Duration) -> sse::Service {
	sse::Service::new(sse::Settings {
		reconcile_interval: Duration::from_millis(250),
		backpressure_timeout: backpressure,
	})
}

/// A bootstrapped agent conversation whose single Run awaits a worker.
#[rstest::fixture]
async fn conversation(
	#[default(sse::Service::new(sse::Settings::default()))] _service: sse::Service,
	#[from(common::native_application)]
	#[with(aidash_server::http::Settings::default(), _service.clone(), Arc::new(|router| router))]
	application: common::ApplicationFuture,
) -> Conversation {
	let owner = application.await;
	let (f, url, schema) = owner.runtime.parts();
	let app = owner.application.clone();
	let (_, token, handoff) = bootstrap_conducted(&f, &app, "http://127.0.0.1:9", None, None).await;
	let run = handoff.agent_run;
	Conversation {
		_owner: owner,
		f,
		url,
		schema,
		app,
		token,
		run,
	}
}

impl Conversation {
	async fn lease(&self, worker: Uuid) -> Run {
		let leased = common::lease_entered_run(&self.f.store, worker).await;
		assert_eq!(leased.id, self.run.id);
		leased
	}

	// Capture what the request saw before any correction in the stale case.
	async fn handoff_seq(&self) -> i64 {
		test_root(async |outside| {
			self.f
				.store
				.run_inputs(outside, &TEST_FIXTURE, self.run.id)
				.await
		})
		.await
		.unwrap()
		.last()
		.expect("conducted handoff input")
		.seq
	}

	async fn start(&self, worker: Uuid) -> InferenceAttemptId {
		let attempt = InferenceAttemptId::new();
		self.f
			.store
			.start_inference(&TEST_FIXTURE, self.run.id, worker, attempt)
			.await
			.unwrap();
		attempt
	}

	async fn text(&self, worker: Uuid, attempt: InferenceAttemptId, text: &str) {
		self.f
			.store
			.append_inference_progress(
				&TEST_FIXTURE,
				self.run.id,
				worker,
				attempt,
				&[InferenceProgress::Text { text: text.into() }],
			)
			.await
			.unwrap();
	}

	/// `(outcome, reason)` of one attempt.
	async fn outcome(&self, attempt: InferenceAttemptId) -> (Option<String>, Option<String>) {
		sqlx::query_as(
			&Query::select()
				.columns([Alias::new("outcome"), Alias::new("reason")])
				.from(Alias::new("inference_attempts"))
				.and_where(Expr::col(Alias::new("id")).eq(Expr::value(attempt.0)))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(self.f.store.pool.fixture_driver())
		.await
		.unwrap()
	}

	/// Stored outcome rows and journal outcome markers of one attempt.
	async fn closures(&self, attempt: InferenceAttemptId) -> (i64, i64) {
		let rows: i64 = sqlx::query_scalar(
			&Query::select()
				.expr(Expr::cust("count(*)"))
				.from(Alias::new("inference_progress"))
				.and_where(Expr::col(Alias::new("attempt_id")).eq(Expr::value(attempt.0)))
				.and_where(Expr::col(Alias::new("kind")).eq("outcome"))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(self.f.store.pool.fixture_driver())
		.await
		.unwrap();
		let markers: i64 = sqlx::query_scalar(
			&Query::select()
				.expr(Expr::cust("count(*)"))
				.from(Alias::new("events"))
				.and_where(Expr::cust_with_values(
					"data->>'attempt_id' = ?",
					[attempt.0.to_string()],
				))
				.and_where(Expr::col(Alias::new("kind")).is_in([
					"inference.accepted",
					"inference.discarded",
					"inference.interrupted",
				]))
				.to_string(PostgresQueryBuilder),
		)
		.fetch_one(self.f.store.pool.fixture_driver())
		.await
		.unwrap();
		(rows, markers)
	}

	async fn finish(self) {
		cleanup(self.f, &self.url, &self.schema).await;
	}
}

fn completed(mut run: Run, included: i64) -> Run {
	run.state = RunState::ToolCall(Box::new(common::tool_call(json!({
		"included_input_seq":included,
		"response":{"text":"accepted","tool_calls":[],"input_tokens":1,"output_tokens":1,"usage_complete":true},
		"cursor":0
	}))));
	run
}

#[derive(Debug, Clone, Copy)]
enum Closure {
	Accepted,
	StaleDiscard,
	OrphanOnNextStart,
	Terminal,
	PausedThenAccepted,
	PausedThenLeaseLapsed,
}

#[rstest::rstest]
#[case::accepted(Closure::Accepted, "accepted", None)]
#[case::stale_discard(Closure::StaleDiscard, "discarded", None)]
#[case::orphan_on_next_start(Closure::OrphanOnNextStart, "interrupted", Some("lease_lost"))]
#[case::terminal_closure(Closure::Terminal, "interrupted", Some("lease_lost"))]
#[case::paused_then_accepted(Closure::PausedThenAccepted, "accepted", None)]
#[case::paused_then_lease_lapsed(Closure::PausedThenLeaseLapsed, "interrupted", Some("lease_lost"))]
#[tokio::test]
async fn every_attempt_records_exactly_one_outcome(
	#[case] closure: Closure,
	#[case] outcome: &str,
	#[case] reason: Option<&str>,
	#[future(awt)]
	#[from(conversation)]
	c: Conversation,
) {
	// Arrange
	let worker = Uuid::new_v4();
	let leased = c.lease(worker).await;
	let included = c.handoff_seq().await;
	let attempt = c.start(worker).await;
	c.text(worker, attempt, "tentative").await;

	// Act
	match closure {
		Closure::Accepted => {
			c.f.store
				.save_run(
					&TEST_FIXTURE,
					&completed(leased, included),
					worker,
					aidash_domain::run_state::RunEventKind::ModelCompleted,
				)
				.await
				.unwrap();
		}
		Closure::StaleDiscard => {
			let key = format!("human:{}:{}", c.run.id, Uuid::new_v4());
			let limit = test_root(async |outside| c.f.run_message_limit(outside, &c.run).await)
				.await
				.unwrap();
			test_root(async |outside| {
				c.f.store
					.accept_run_message(
						outside,
						&TEST_FIXTURE,
						c.run.id,
						"human",
						"correction",
						&key,
						limit,
					)
					.await
			})
			.await
			.unwrap();
			assert!(matches!(
				c.f.store
					.save_run(
						&TEST_FIXTURE,
						&completed(leased, included),
						worker,
						aidash_domain::run_state::RunEventKind::ModelCompleted,
					)
					.await,
				Err(Error::StaleInference)
			));
		}
		Closure::OrphanOnNextStart => {
			c.f.store
				.release_lease(&TEST_FIXTURE, c.run.id, worker)
				.await
				.unwrap();
			let next = Uuid::new_v4();
			c.lease(next).await;
			let replacement = c.start(next).await;
			assert_eq!(c.outcome(replacement).await, (None, None));
		}
		Closure::Terminal => {
			let mut failed = leased;
			failed.state = RunState::Failed(TerminalState {});
			c.f.store
				.save_run(
					&TEST_FIXTURE,
					&failed,
					worker,
					aidash_domain::run_state::RunEventKind::Failed,
				)
				.await
				.unwrap();
		}
		Closure::PausedThenAccepted => {
			// A management pause lets the in-flight call finish under its lease.
			c.f.store
				.control(
					&TEST_FIXTURE,
					c.run.id,
					aidash_server::domain::RunControlAction::Pause,
				)
				.await
				.unwrap();
			let pool = c.f.store.pool.fixture_driver();
			sqlx::query(
				"UPDATE run_leases SET until = now() - interval '1 second' WHERE run_id=$1",
			)
			.bind(c.run.id)
			.execute(pool)
			.await
			.unwrap();
			let mut renewal = pool.begin().await.unwrap();
			sqlx::query(
				"UPDATE run_leases SET until = now() + interval '1 minute' WHERE run_id=$1",
			)
			.bind(c.run.id)
			.execute(&mut *renewal)
			.await
			.unwrap();
			assert_eq!(
				tokio::time::timeout(Duration::from_secs(5), c.f.store.close_orphaned_inference())
					.await
					.unwrap()
					.unwrap(),
				0
			);
			assert_eq!(c.outcome(attempt).await, (None, None));
			renewal.commit().await.unwrap();
			assert_eq!(c.f.store.close_orphaned_inference().await.unwrap(), 0);
			c.f.store
				.save_run(
					&TEST_FIXTURE,
					&completed(leased, included),
					worker,
					aidash_domain::run_state::RunEventKind::ModelCompleted,
				)
				.await
				.unwrap();
		}
		Closure::PausedThenLeaseLapsed => {
			// Activation never schedules the paused Run to close the attempt.
			c.f.store
				.control(
					&TEST_FIXTURE,
					c.run.id,
					aidash_server::domain::RunControlAction::Pause,
				)
				.await
				.unwrap();
			c.f.store
				.release_lease(&TEST_FIXTURE, c.run.id, worker)
				.await
				.unwrap();
			assert_eq!(c.f.store.close_orphaned_inference().await.unwrap(), 1);
			assert_eq!(c.f.store.close_orphaned_inference().await.unwrap(), 0);
		}
	}
	// A late harness closure never replaces the outcome already written.
	let late =
		c.f.store
			.finish_inference(
				&TEST_FIXTURE,
				c.run.id,
				worker,
				attempt,
				ProgressOutcome::Interrupted(InterruptionReason::StreamError),
			)
			.await;

	// Assert
	assert!(matches!(late, Ok(()) | Err(Error::Conflict(_))), "{late:?}");
	assert_eq!(
		c.outcome(attempt).await,
		(Some(outcome.to_owned()), reason.map(str::to_owned))
	);
	assert_eq!(c.closures(attempt).await, (1, 1));
	c.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn writes_after_the_lease_is_lost_are_rejected(
	#[future(awt)]
	#[from(conversation)]
	c: Conversation,
) {
	// Arrange
	let worker = Uuid::new_v4();
	let leased = c.lease(worker).await;
	let included = c.handoff_seq().await;
	let attempt = c.start(worker).await;
	c.f.store
		.release_lease(&TEST_FIXTURE, c.run.id, worker)
		.await
		.unwrap();

	// Act
	let append =
		c.f.store
			.append_inference_progress(
				&TEST_FIXTURE,
				c.run.id,
				worker,
				attempt,
				&[InferenceProgress::Text {
					text: "late".into(),
				}],
			)
			.await;
	let finish =
		c.f.store
			.finish_inference(
				&TEST_FIXTURE,
				c.run.id,
				worker,
				attempt,
				ProgressOutcome::Interrupted(InterruptionReason::Cancelled),
			)
			.await;
	let start =
		c.f.store
			.start_inference(&TEST_FIXTURE, c.run.id, worker, InferenceAttemptId::new())
			.await;

	// Assert
	let acceptance =
		c.f.store
			.save_run(
				&TEST_FIXTURE,
				&completed(leased, included),
				worker,
				aidash_domain::run_state::RunEventKind::ModelCompleted,
			)
			.await;
	assert!(matches!(acceptance, Err(Error::Conflict(_))));
	for result in [append, finish, start] {
		assert!(matches!(result, Err(Error::Conflict(_))), "{result:?}");
	}
	assert_eq!(c.outcome(attempt).await, (None, None));
	let stored: i64 = sqlx::query_scalar(
		&Query::select()
			.expr(Expr::cust("count(*)"))
			.from(Alias::new("inference_progress"))
			.and_where(Expr::col(Alias::new("run_id")).eq(Expr::value(c.run.id)))
			.to_string(PostgresQueryBuilder),
	)
	.fetch_one(c.f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(stored, 1, "only the started row was written");
	c.finish().await;
}

#[rstest::rstest]
#[tokio::test]
async fn dashboard_projections_omit_inference_markers(
	#[future(awt)]
	#[from(conversation)]
	c: Conversation,
) {
	// Arrange
	let worker = Uuid::new_v4();
	let leased = c.lease(worker).await;
	let included = c.handoff_seq().await;
	let attempt = c.start(worker).await;
	c.f.store
		.save_run(
			&TEST_FIXTURE,
			&completed(leased, included),
			worker,
			aidash_domain::run_state::RunEventKind::ModelCompleted,
		)
		.await
		.unwrap();
	assert_eq!(c.closures(attempt).await, (1, 1));
	let thread = format!("/api/threads/{}", c.run.thread_id);

	// Act: a Deployment Administrator reads no Tenant projection (#484), so
	// only the Tenant Subject's projections carry events.
	let mut projections = Vec::new();
	for path in ["/api/state", thread.as_str()] {
		let (status, body) = request(&c.app, &c.token, "GET", path, serde_json::Value::Null).await;
		assert_eq!(status, 200, "{path}: {body}");
		projections.push((path.to_owned(), body));
	}
	let (status, body) = request(
		&c.app,
		&common::administrator_token(&c.f.store.pool).await,
		"GET",
		thread.as_str(),
		serde_json::Value::Null,
	)
	.await;
	assert_eq!(status, 403, "{body}");

	// Assert
	for (path, body) in projections {
		let kinds: Vec<&str> = body["events"]
			.as_array()
			.unwrap_or_else(|| panic!("{path}: {body}"))
			.iter()
			.map(|event| event["kind"].as_str().unwrap())
			.collect();
		assert!(kinds.contains(&"model.completed"), "{path}: {kinds:?}");
		assert!(
			kinds.iter().all(|kind| !kind.starts_with("inference.")),
			"{path}: {kinds:?}"
		);
	}
	c.finish().await;
}

#[rstest::rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn authority_refusal_cancels_blocked_progress_append_at_db_boundary_and_waits_for_disposal(
	#[from(progress_service)] service: sse::Service,
	#[future(awt)]
	#[from(conversation)]
	#[with(service.clone())]
	c: Conversation,
) {
	use aidash_application::ports::{
		InferenceProgressSink as _, execution::InferenceProgressWriter,
	};
	use aidash_application::task_group::{CleanupOwner, DrainSupervisor, try_spawn_independent};
	use aidash_harness::agent::progress::ProgressBuffer;
	use tokio::time::{Instant, sleep, timeout};

	struct StoreWriter {
		store: aidash_server::store::Store,
		run_id: Uuid,
		worker: Uuid,
		attempt: InferenceAttemptId,
	}

	#[async_trait::async_trait]
	impl InferenceProgressWriter for StoreWriter {
		async fn append(&self, batch: &[InferenceProgress]) -> aidash_application::Result<()> {
			self.store
				.append_inference_progress(
					&TEST_FIXTURE,
					self.run_id,
					self.worker,
					self.attempt,
					batch,
				)
				.await
				.map_err(Into::into)
		}
	}

	let wait_blocked_on = |pool: sqlx::PgPool, barrier_pid: i32, want_blocked: bool| async move {
		timeout(Duration::from_secs(5), async {
			loop {
				let blocked: i64 = sqlx::query_scalar(
					"SELECT count(*) FROM pg_stat_activity \
					 WHERE datname = current_database() AND $1 = ANY(pg_blocking_pids(pid))",
				)
				.bind(barrier_pid)
				.fetch_one(&pool)
				.await
				.unwrap();
				if (blocked > 0) == want_blocked {
					return;
				}
				sleep(Duration::from_millis(15)).await;
			}
		})
		.await
		.unwrap_or_else(|_| panic!("pg_blocking_pids({barrier_pid}) did not reach {want_blocked}"));
	};

	let stored_texts = |pool: sqlx::PgPool, run_id: Uuid| async move {
		sqlx::query_scalar::<_, String>(
			"SELECT item->>'text' FROM inference_progress \
			 WHERE run_id = $1 AND kind = 'text' AND item ? 'text' ORDER BY seq ASC",
		)
		.bind(run_id)
		.fetch_all(&pool)
		.await
		.unwrap()
	};

	let lock_run_row = |store: aidash_server::store::Store, run_id: Uuid| async move {
		let mut tx = store.pool.begin(&TEST_FIXTURE).await.unwrap();
		let pid: i32 = aidash_server::database::native::query_scalar("SELECT pg_backend_pid()")
			.scalar_one(&mut *tx)
			.await
			.unwrap();
		let locked: Uuid = aidash_server::database::lock_order::scalar_one(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::Uuid(run_id)],
			aidash_server::database::lock_order::LockMode::Update,
			None,
			Query::select()
				.column(Alias::new("id"))
				.from(Alias::new("task_executions"))
				.and_where(Expr::col("id").eq(Expr::value(run_id)))
				.to_owned(),
		)
		.await
		.unwrap();
		assert_eq!(locked, run_id);
		(tx, pid)
	};

	let worker = Uuid::new_v4();
	c.lease(worker).await;
	let attempt1 = c.start(worker).await;
	let pool = c.f.store.pool.fixture_driver().clone();
	let mut live = stream::Stream::open(&c.app, &c.token, c.run.id, None, None).await;
	let started1 = live.frame().await;
	assert_eq!(started1.event, "inference.outcome");

	// 1. Start the real flusher under a DrainSupervisor and commit an initial delta
	// before refusal (linearization point: already-committed output stays durable).
	let sup1 = DrainSupervisor::new(1);
	let buf1 = Arc::new(ProgressBuffer::withholding_text(Instant::now(), false));
	let writer1 = Arc::new(StoreWriter {
		store: c.f.store.clone(),
		run_id: c.run.id,
		worker,
		attempt: attempt1,
	});
	let flusher1 = {
		let buf = Arc::clone(&buf1);
		let writer: Arc<dyn InferenceProgressWriter> = writer1.clone();
		let run_id = c.run.id;
		try_spawn_independent(CleanupOwner::AbortUnder(sup1.clone()), None, async move {
			aidash_server::database::run_owner(aidash_server::database::run_root(
				async move |outside| {
					buf.flush_with(outside, run_id, attempt1, writer, None)
						.await;
				},
			))
			.await;
		})
		.expect("spawn flusher1")
	};

	buf1.offer(InferenceProgress::Text {
		text: "committed-before-refusal".into(),
	});
	let first_delta = live.frame().await;
	assert_eq!(first_delta.event, "inference.delta");
	assert_eq!(
		first_delta.data["data"]["item"]["text"],
		"committed-before-refusal"
	);

	// 2. Hold a real PostgreSQL row lock on task_executions so the nested DB
	// append blocks inside Store::append_inference_progress -> fence(), close
	// on authority refusal while blocked, and require physical DB disposal to
	// complete on `flusher1.join()` while `sup1` remains OPEN (without calling
	// `sup1.abort_and_drain()`), BEFORE releasing the PG barrier.
	let (barrier1, barrier1_pid) = lock_run_row(c.f.store.clone(), c.run.id).await;
	buf1.offer(InferenceProgress::Text {
		text: "blocked-uncommitted-canary".into(),
	});
	wait_blocked_on(pool.clone(), barrier1_pid, true).await;

	buf1.close();
	timeout(Duration::from_secs(5), flusher1.join())
		.await
		.expect("flusher must exit and dispose nested DB append promptly on refusal close");
	assert!(
		!sup1.is_draining(),
		"normal authority refusal must not require draining the Run supervisor"
	);
	wait_blocked_on(pool.clone(), barrier1_pid, false).await;
	assert_eq!(
		sup1.active_count(),
		0,
		"no nested DB child or disposal hold may remain after flusher1 joins"
	);
	barrier1.rollback().await.unwrap();

	let texts_after_refusal = stored_texts(pool.clone(), c.run.id).await;
	assert_eq!(texts_after_refusal, vec!["committed-before-refusal"]);
	live.quiet(Duration::from_millis(400)).await;

	// 2b. Deterministic pre-append barrier: pause after the parent takes the
	// batch and before the append child polls the writer, close at the barrier,
	// and verify zero DB row / zero SSE delta while prior committed output stays.
	let sup_barrier = DrainSupervisor::new(11);
	let buf_barrier = Arc::new(ProgressBuffer::withholding_text(Instant::now(), false));
	let entered = Arc::new(tokio::sync::Notify::new());
	let release = Arc::new(tokio::sync::Notify::new());
	buf_barrier.pause_before_append_once(Arc::clone(&entered), Arc::clone(&release));
	let writer_barrier = Arc::new(StoreWriter {
		store: c.f.store.clone(),
		run_id: c.run.id,
		worker,
		attempt: attempt1,
	});
	let flusher_barrier = {
		let buf = Arc::clone(&buf_barrier);
		let writer: Arc<dyn InferenceProgressWriter> = writer_barrier.clone();
		let run_id = c.run.id;
		try_spawn_independent(
			CleanupOwner::AbortUnder(sup_barrier.clone()),
			None,
			async move {
				aidash_server::database::run_owner(aidash_server::database::run_root(
					async move |outside| {
						buf.flush_with(outside, run_id, attempt1, writer, None)
							.await;
					},
				))
				.await;
			},
		)
		.expect("spawn barrier flusher")
	};
	buf_barrier.offer(InferenceProgress::Text {
		text: "pre-append-barrier-canary".into(),
	});
	timeout(Duration::from_secs(2), entered.notified())
		.await
		.expect("append child must reach pre-append barrier");
	buf_barrier.close();
	release.notify_one();
	timeout(Duration::from_secs(2), flusher_barrier.join())
		.await
		.expect("flusher must exit promptly after pre-append refusal");
	assert!(!sup_barrier.is_draining());
	assert_eq!(sup_barrier.active_count(), 0);
	assert_eq!(
		stored_texts(pool.clone(), c.run.id).await,
		vec!["committed-before-refusal"]
	);
	live.quiet(Duration::from_millis(400)).await;

	// 3. Linearization point check: release the PG barrier BEFORE close() so the
	// blocked append commits; closing afterwards keeps the committed delta and drops
	// subsequent offers.
	let attempt2 = c.start(worker).await;
	loop {
		let frame = live.frame().await;
		if frame.event == "inference.outcome"
			&& frame.data["data"]["item"] == json!({"outcome": "pending"})
			&& frame.data["data"]["attempt_id"] == json!(attempt2.0)
		{
			break;
		}
	}

	let sup2 = DrainSupervisor::new(2);
	let buf2 = Arc::new(ProgressBuffer::withholding_text(Instant::now(), false));
	let writer2 = Arc::new(StoreWriter {
		store: c.f.store.clone(),
		run_id: c.run.id,
		worker,
		attempt: attempt2,
	});
	let flusher2 = {
		let buf = Arc::clone(&buf2);
		let writer: Arc<dyn InferenceProgressWriter> = writer2.clone();
		let run_id = c.run.id;
		try_spawn_independent(CleanupOwner::AbortUnder(sup2.clone()), None, async move {
			aidash_server::database::run_owner(aidash_server::database::run_root(
				async move |outside| {
					buf.flush_with(outside, run_id, attempt2, writer, None)
						.await;
				},
			))
			.await;
		})
		.expect("spawn flusher2")
	};

	let (barrier2, barrier2_pid) = lock_run_row(c.f.store.clone(), c.run.id).await;
	buf2.offer(InferenceProgress::Text {
		text: "committed-at-barrier".into(),
	});
	wait_blocked_on(pool.clone(), barrier2_pid, true).await;
	barrier2.rollback().await.unwrap();

	let second_delta = live.frame().await;
	assert_eq!(second_delta.event, "inference.delta");
	assert_eq!(
		second_delta.data["data"]["item"]["text"],
		"committed-at-barrier"
	);
	buf2.close();
	buf2.offer(InferenceProgress::Text {
		text: "dropped-after-close".into(),
	});
	timeout(Duration::from_secs(2), flusher2.join())
		.await
		.expect("flusher2 exits after close");
	timeout(Duration::from_secs(5), sup2.abort_and_drain())
		.await
		.expect("sup2 drains");
	assert_eq!(
		stored_texts(pool.clone(), c.run.id).await,
		vec!["committed-before-refusal", "committed-at-barrier"]
	);

	// 4a. Idle close: flusher with no pending batch exits promptly on close().
	let sup3 = DrainSupervisor::new(3);
	let buf3 = Arc::new(ProgressBuffer::withholding_text(Instant::now(), false));
	let writer3 = Arc::new(StoreWriter {
		store: c.f.store.clone(),
		run_id: c.run.id,
		worker,
		attempt: attempt2,
	});
	let flusher3 = {
		let buf = Arc::clone(&buf3);
		let writer: Arc<dyn InferenceProgressWriter> = writer3.clone();
		let run_id = c.run.id;
		try_spawn_independent(CleanupOwner::AbortUnder(sup3.clone()), None, async move {
			aidash_server::database::run_owner(aidash_server::database::run_root(
				async move |outside| {
					buf.flush_with(outside, run_id, attempt2, writer, None)
						.await;
				},
			))
			.await;
		})
		.expect("spawn idle flusher")
	};
	sleep(Duration::from_millis(50)).await;
	buf3.close();
	timeout(Duration::from_millis(500), flusher3.join())
		.await
		.expect("idle flusher must exit promptly on close");
	sup3.abort_and_drain().await;

	// 4b. Direct cancellation under DrainSupervisor while blocked on PG row lock:
	// abort_and_drain cancels and disposes the isolated child before barrier release.
	let sup4 = DrainSupervisor::new(4);
	let buf4 = Arc::new(ProgressBuffer::withholding_text(Instant::now(), false));
	let writer4 = Arc::new(StoreWriter {
		store: c.f.store.clone(),
		run_id: c.run.id,
		worker,
		attempt: attempt2,
	});
	let _flusher4 = {
		let buf = Arc::clone(&buf4);
		let writer: Arc<dyn InferenceProgressWriter> = writer4.clone();
		let run_id = c.run.id;
		try_spawn_independent(CleanupOwner::AbortUnder(sup4.clone()), None, async move {
			aidash_server::database::run_owner(aidash_server::database::run_root(
				async move |outside| {
					buf.flush_with(outside, run_id, attempt2, writer, None)
						.await;
				},
			))
			.await;
		})
		.expect("spawn cancelled flusher")
	};
	let (barrier4, barrier4_pid) = lock_run_row(c.f.store.clone(), c.run.id).await;
	buf4.offer(InferenceProgress::Text {
		text: "cancelled-under-supervisor-canary".into(),
	});
	wait_blocked_on(pool.clone(), barrier4_pid, true).await;
	timeout(Duration::from_secs(5), sup4.abort_and_drain())
		.await
		.expect("supervisor cancellation must dispose blocked child");
	wait_blocked_on(pool.clone(), barrier4_pid, false).await;
	barrier4.rollback().await.unwrap();

	assert_eq!(
		stored_texts(pool, c.run.id).await,
		vec!["committed-before-refusal", "committed-at-barrier"]
	);
	live.quiet(Duration::from_millis(400)).await;

	drop(live);
	service.shutdown();
	stream::until(|| service.snapshot().registered_scopes == 0).await;
	c.finish().await;
}
