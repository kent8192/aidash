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
