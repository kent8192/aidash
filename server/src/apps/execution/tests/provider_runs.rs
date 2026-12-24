//! Model provider failures as a Run meets them: the worker calls a fake
//! OpenRouter-compatible endpoint, and the Run's recovery is read back from
//! PostgreSQL. Provider unavailability and rate limits wait on a shared
//! retry; other transient failures keep the Run's bounded local retry.
use crate::common;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::database::fixture::PoolFixture as _;
use aidash_server::database::test_root;
use aidash_server::{
	domain::{Run, RunPhase, RunState, WaitingState},
	federation::Federation,
	harness::Harness,
};
use reinhardt::query::{
	Alias, Expr, ExprTrait, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
};
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// How the fake provider answers the next completion.
#[derive(Clone, Copy, Debug)]
enum Answer {
	Status(u16),
	/// 429 with a `Retry-After` longer than any backoff.
	Limited,
	/// The connection closes without an HTTP answer.
	Broken,
	Complete,
}

fn completion() -> MockResponse {
	MockResponse::json(json!({
		"choices":[{"finish_reason":"stop","message":{"content":"Recovered"}}],
		"usage":{"prompt_tokens":3,"completion_tokens":2}
	}))
}

/// One provider whose answer the test switches between steps.
async fn provider(answer: Arc<Mutex<Answer>>) -> MockServiceWorker {
	let server = MockServiceWorker::new();
	let broken = answer.clone();
	// A broken connection is its own handler: `respond_with` must answer.
	server.handle(
		rest::post("/v1/chat/completions")
			.matching(move |_| matches!(*broken.lock().unwrap(), Answer::Broken))
			.network_error(),
	);
	server.handle(rest::post("/v1/chat/completions").respond_with(move |_| {
		match *answer.lock().unwrap() {
			Answer::Status(status) => {
				MockResponse::json(json!({"error":{"message":"upstream trouble"}}))
					.with_status(status)
			}
			Answer::Limited => MockResponse::json(json!({"error":{"message":"rate limited"}}))
				.with_status(429)
				.with_header("retry-after", "600"),
			Answer::Broken | Answer::Complete => completion(),
		}
	}));
	server.start().await;
	server
}

struct Scenario {
	fixture: common::ApplicationFixture,
	token: String,
	f: Federation,
	url: String,
	schema: String,
	worker: Harness,
	provider: MockServiceWorker,
	answer: Arc<Mutex<Answer>>,
}

impl Scenario {
	async fn new(fixture: common::ApplicationFixture, first: Answer) -> Self {
		let answer = Arc::new(Mutex::new(first));
		let provider = provider(answer.clone()).await;
		let (f, url, schema) = fixture.runtime.parts();
		let app = fixture.application.clone();
		let (_, token, _) = common::bootstrap(&f, &app, &provider.url()).await;
		common::start_agent_on_node(
			&app,
			&token,
			"acme",
			"Provider failures",
			"Reply",
			None,
			"research",
		)
		.await;
		let worker = Harness {
			federation: f.for_workers().await.unwrap(),
		};
		Self {
			fixture,
			token,
			f,
			url,
			schema,
			worker,
			provider,
			answer,
		}
	}

	fn answer(&self, answer: Answer) {
		*self.answer.lock().unwrap() = answer;
	}

	async fn run(&self) -> Run {
		aidash_server::database::test_root(async |outside| {
			self.f.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap()
		.remove(0)
	}

	fn sent(&self) -> usize {
		self.provider.calls_to("/v1/chat/completions").count()
	}

	/// Worker passes until the provider has received `count` requests.
	async fn step_to(&self, count: usize) -> Run {
		for _ in 0..5 {
			if self.sent() >= count {
				break;
			}
			self.worker.worker_once().await.unwrap();
		}
		self.run().await
	}

	/// One worker pass; returns the Run as it was saved.
	async fn step(&self) -> Run {
		self.worker.worker_once().await.unwrap();
		self.run().await
	}

	/// Make the saved retry due now, leaving its count as recovery saved it.
	async fn due(&self, run: &Run) {
		let mut tx = self.f.store.pool.begin(&TEST_FIXTURE).await.unwrap();
		aidash_server::database::lock_order::execute_update_for_mode(
			&mut *tx,
			aidash_server::database::lock_order::LockResource::TaskExecutions,
			vec![aidash_server::database::lock_order::LockKey::Uuid(run.id)],
			aidash_server::database::lock_order::LockMode::NoKeyUpdate,
			true,
			|update| {
				update
					.value_expr(
						Alias::new("pending"),
						Expr::cust(
							"JSONB_SET(pending, '{recovery,retry,at}', TO_JSONB(CLOCK_TIMESTAMP()))",
						),
					)
					.and_where(SimpleExpr::CustomWithExpr(
						"(id=? AND SET_CONFIG('aidash.input_ledger_worker','true',true)='true')"
							.to_owned(),
						vec![Expr::value(run.id).into()],
					));
			},
		)
		.await
		.unwrap();
		tx.commit().await.unwrap();
	}

	/// Run the worker until the Run leaves its failure delivery.
	async fn settle(&self) -> Run {
		for _ in 0..5 {
			let run = self.step().await;
			if !matches!(
				run.phase(),
				RunPhase::Waiting | RunPhase::Ready | RunPhase::Thinking
			) {
				return run;
			}
		}
		self.run().await
	}

	async fn cleanup(self) {
		common::cleanup(self.f, &self.url, &self.schema).await;
	}
}

#[rstest::rstest]
#[tokio::test]
async fn a_worker_without_the_pinned_salt_cannot_start_an_attempt(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	use aidash_domain::projection::rollout::{Features, Route};
	use aidash_integrations::inference::{CacheSaltKey, CacheSaltKeys};
	let mut s = Scenario::new(fixture, Answer::Complete).await;
	// Persist a real admission under v1, then let a worker with only v2
	// recover it. No request can bear the admitted Tenant salt on that Node.
	let store = &s.f.store;
	let owner = uuid::Uuid::new_v4();
	let mut admitted = store.lease_run(owner, 120).await.unwrap().unwrap();
	let model = admitted
		.context
		.binding_snapshot
		.as_ref()
		.unwrap()
		.inherited_model()
		.unwrap()
		.model
		.clone();
	admitted.context.pin_native_cache(
		&[Route {
			model,
			features: Features {
				rendering: true,
				model_calls: true,
				..Default::default()
			},
		}],
		1,
	);
	assert_eq!(admitted.context.cache_pin.unwrap().salt_version, 1);
	store
		.save_run(
			&TEST_FIXTURE,
			&admitted,
			owner,
			aidash_domain::run_state::RunEventKind::Thinking,
		)
		.await
		.unwrap();
	store
		.release_lease(&TEST_FIXTURE, admitted.id, owner)
		.await
		.unwrap();
	s.worker.federation.store.cache_salt = Some(
		CacheSaltKeys::new(
			&[CacheSaltKey {
				version: 2,
				secret: "replacement-key".into(),
			}],
			2,
		)
		.unwrap(),
	);
	let recovered = s.settle().await;
	assert_eq!(recovered.id, admitted.id);
	assert_eq!(recovered.context.cache_pin, admitted.context.cache_pin);
	assert_eq!(s.sent(), 0);
	let attempts = Query::select()
		.column("attempt_id")
		.from("inference_usage")
		.and_where(Expr::col("run_id").eq(Expr::value(admitted.id)))
		.to_string(PostgresQueryBuilder);
	let attempts = sqlx::query_scalar::<_, uuid::Uuid>(&attempts)
		.fetch_all(store.pool.fixture_driver())
		.await
		.unwrap();
	assert!(attempts.is_empty(), "recorded unsent attempts {attempts:?}");
	assert!(
		recovered
			.causes
			.explanation()
			.is_some_and(|reason| reason.contains("Cache Salt Key v1")),
		"{:?}",
		recovered.causes
	);
	s.cleanup().await;
}

/// Failures outside a shared Provider outage retry the same step five times,
/// then fail the Run with the provider's safe reason.
#[rstest::rstest]
#[case::server_error(Answer::Status(500))]
#[case::timeout(Answer::Status(408))]
#[case::broken_connection(Answer::Broken)]
#[tokio::test]
async fn retryable_provider_failures_back_off_five_times_then_fail_the_run(
	#[case] failure: Answer,
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let s = Scenario::new(fixture, failure).await;
	for attempt in 1..=5_u32 {
		let before = chrono::Utc::now();
		let run = s.step_to(attempt as usize).await;
		let after = chrono::Utc::now();
		assert_eq!(
			s.sent(),
			attempt as usize,
			"{failure:?} attempt {attempt}: {run:?}"
		);
		let retry = run
			.recovery
			.retry
			.clone()
			.unwrap_or_else(|| panic!("{failure:?} attempt {attempt}: {run:?}"));
		assert_eq!(retry.count, attempt, "{run:?}");
		// The failure happened somewhere inside the step, which can take
		// seconds on a loaded host, so bound the due time by both ends.
		let expected = chrono::Duration::seconds(2_i64.pow(attempt));
		let slack = chrono::Duration::seconds(1);
		assert!(
			retry.at >= before + expected - slack && retry.at <= after + expected + slack,
			"{failure:?} attempt {attempt} is due at {}, not {expected} after the failure \
			 (step ran {before}..{after})",
			retry.at
		);
		assert_eq!(run.control.as_str(), "ACTIVE");
		assert!(run.causes.current_wait.is_some(), "{run:?}");
		// Not due yet: a worker pass sends nothing.
		s.step().await;
		assert_eq!(s.sent(), attempt as usize);
		s.due(&run).await;
	}
	let run = s.settle().await;
	assert_eq!(s.sent(), 6);
	assert_eq!(run.phase(), RunPhase::Failed, "{run:?}");
	let error = run.causes.wait_detail().unwrap_or_default().to_owned();
	assert!(!error.is_empty(), "{run:?}");
	if matches!(failure, Answer::Status(_) | Answer::Limited) {
		assert!(
			error.contains(&format!(
				"{}",
				match failure {
					Answer::Status(status) => status,
					_ => 429,
				}
			)),
			"{error}"
		);
	}
	s.cleanup().await;
}

/// The elected Run retries a shared Provider outage with the published
/// backoff. Retry-After is a lower bound, and the outage pauses at 24 hours.
#[rstest::rstest]
#[case::overloaded(Answer::Status(503), "unavailable", 0)]
#[case::rate_limited(Answer::Limited, "rate_limit", 600)]
#[tokio::test]
async fn a_shared_provider_outage_retries_until_the_bound(
	#[case] failure: Answer,
	#[case] reason: &str,
	#[case] minimum_seconds: i64,
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let s = Scenario::new(fixture, failure).await;
	for attempt in 1..=6_u32 {
		let before = chrono::Utc::now();
		let mut run = s.step_to(attempt as usize).await;
		let after = chrono::Utc::now();
		assert_eq!(
			s.sent(),
			attempt as usize,
			"{failure:?} attempt {attempt}: {run:?}"
		);
		let RunState::Waiting(wait) = &run.state else {
			panic!("the provider retry must wait: {run:?}");
		};
		let WaitingState::Outage {
			service,
			wake_at,
			cause,
			..
		} = wait.as_ref()
		else {
			panic!("expected a Provider Outage Wait: {wait:?}");
		};
		assert_eq!(service, "Provider");
		assert_eq!(cause.as_deref(), Some(reason));
		assert_eq!(run.control.as_str(), "ACTIVE");
		assert!(run.lease_owner.is_none());
		assert!(run.recovery.retry.is_none());
		let seconds = if attempt <= 5 {
			2_i64.pow(attempt)
		} else {
			300
		};
		let minimum = chrono::Duration::seconds(minimum_seconds);
		let lower = minimum.max(chrono::Duration::milliseconds(seconds * 800));
		let upper = minimum.max(chrono::Duration::milliseconds(seconds * 1200));
		assert!(
			(before + lower..=after + upper).contains(wake_at),
			"{run:?}"
		);
		if minimum_seconds > 0 {
			s.step().await;
			assert_eq!(s.sent(), attempt as usize, "no probe before Retry-After");
		}
		common::advance_provider_retry(&s.f.store, &mut run, attempt == 6).await;
	}
	let run = s.step_to(7).await;
	assert_eq!(s.sent(), 7);
	assert_eq!(run.control.as_str(), "PAUSED", "{run:?}");
	assert!(run.lease_owner.is_none());
	s.cleanup().await;
}

/// The first Run reaches the provider. The second waits behind the same
/// Retry-After before a dispatch is recorded, so it leaves no Usage Record.
#[rstest::rstest]
#[tokio::test]
async fn a_local_provider_wait_does_not_count_as_a_dispatch(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let s = Scenario::new(fixture, Answer::Limited).await;
	let first = s.step_to(1).await;
	assert!(matches!(first.state, RunState::Waiting(_)));
	let task = common::start_agent_on_node(
		&s.fixture.application,
		&s.token,
		"acme",
		"Wait for the same provider",
		"Reply",
		None,
		"research",
	)
	.await;
	let mut parked = None;
	for _ in 0..5 {
		s.worker.worker_once().await.unwrap();
		let runs = aidash_server::database::test_root(async |outside| {
			s.f.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap();
		if let Some(run) = runs.iter().find(|run| run.task_id == task)
			&& let RunState::Waiting(wait) = &run.state
			&& matches!(wait.as_ref(), WaitingState::Outage { service, .. } if service == "Provider")
		{
			parked = Some(run.id);
			break;
		}
	}
	let second = parked.expect("a second Run waited behind the closed gate");
	assert_eq!(s.sent(), 1);
	let query = Query::select()
		.columns(
			[
				"run_id",
				"outcome",
				"rejection_class",
				"input_tokens",
				"cache_read_tokens",
			]
			.map(Alias::new),
		)
		.from("inference_usage")
		.and_where(Expr::col("purpose").eq(Expr::value("main")))
		.to_string(PostgresQueryBuilder);
	type Attempt = (uuid::Uuid, String, Option<String>, Option<i64>, Option<i64>);
	let attempts = sqlx::query_as::<_, Attempt>(&query)
		.fetch_all(s.f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert!(attempts.iter().all(|a| a.0 != second), "{attempts:?}");
	let [sent] = attempts.as_slice() else {
		panic!("only the first Run reached the provider: {attempts:?}");
	};
	assert_eq!(sent.0, first.id);
	assert_ne!(sent.2.as_deref(), Some("not_dispatched"));
	s.cleanup().await;
}

/// A provider that answers again within the retries lets the same step go on:
/// the Run completes and its retry state is cleared.
#[rstest::rstest]
#[tokio::test]
async fn a_provider_that_recovers_within_the_retries_completes_the_run(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let s = Scenario::new(fixture, Answer::Status(502)).await;
	for attempt in 1..=2 {
		let mut run = s.step_to(attempt).await;
		assert_eq!(s.sent(), attempt, "{run:?}");
		assert!(matches!(&run.state, RunState::Waiting(_)), "{run:?}");
		common::advance_provider_retry(&s.f.store, &mut run, false).await;
	}
	s.answer(Answer::Complete);
	let mut run = s.step().await;
	for _ in 0..5 {
		if run.phase() == RunPhase::Completed {
			break;
		}
		run = s.step().await;
	}
	assert_eq!(run.phase(), RunPhase::Completed, "{run:?}");
	assert!(run.recovery.retry.is_none(), "{run:?}");
	assert_eq!(s.sent(), 3);
	// The retried request is the same step: one request body shape throughout.
	let bodies: Vec<Value> = s
		.provider
		.calls_to("/v1/chat/completions")
		.all()
		.iter()
		.map(|call| call.body_json().unwrap())
		.collect();
	assert_eq!(bodies[0]["messages"], bodies[2]["messages"]);
	s.cleanup().await;
}

/// A rejection the provider will repeat (400, 401, 404) is not retried: the
/// Run fails after one request.
#[rstest::rstest]
#[case::bad_request(400)]
#[case::unauthorized(401)]
#[case::not_found(404)]
#[tokio::test]
async fn a_provider_rejection_fails_the_run_without_retrying(
	#[case] status: u16,
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let s = Scenario::new(fixture, Answer::Status(status)).await;
	let run = s.settle().await;
	assert_eq!(s.sent(), 1, "{run:?}");
	assert_eq!(run.phase(), RunPhase::Failed, "{run:?}");
	assert!(run.recovery.retry.is_none(), "{run:?}");
	s.cleanup().await;
}

/// A server-sent event body; msw answers with the whole body at once.
fn sse(events: &[Value]) -> MockResponse {
	let mut body = String::new();
	for event in events {
		body.push_str(&format!("data: {event}\n\n"));
	}
	MockResponse::text(body).with_header("content-type", "text/event-stream")
}

/// Register `model` and an Agent on it that binds the fixture's HTTP tool,
/// approve both, and start a Run of the Agent. Returns the Run's id.
async fn start_agent(
	f: &Federation,
	app: &common::TestApplication,
	token: &str,
	model: Value,
	agent: &str,
) {
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let model_id = model["id"].clone();
	test_root(async |outside| {
		f.registry
			.register(outside, &tenant, serde_json::from_value(model).unwrap())
			.await
	})
	.await
	.unwrap();
	let entry: aidash_server::registry::Entry = serde_json::from_value(json!({
		"id":agent,"version":"1.0.0","kind":"agent",
		"name":{"en":agent},"description":{"en":"provider fixture"},
		"config":{"model":{"id":model_id,"version":"1.0.0"},
			"projection_version":"native","instructions":"Use the tool, then answer",
			"bindings":[{"kind":"tool","target":{"registry_deployment":f.config.deployment,"id":"http","version":"1.0.0"},"alias":"plugin_0","narrow":{}}],
			"remove_default":["file_search","file_read"]}
	}))
	.unwrap();
	if aidash_server::database::test_root(async |outside| {
		f.registry.get(outside, &tenant, agent, "1.0.0").await
	})
	.await
	.is_err()
	{
		test_root(async |outside| f.registry.register(outside, &tenant, entry.clone()).await)
			.await
			.unwrap();
		common::approve_agent(f, "acme", &entry).await;
	}
	new_run(app, token, agent).await;
}

async fn new_run(app: &common::TestApplication, token: &str, agent: &str) {
	common::start_agent_on_node(
		app,
		token,
		"acme",
		"Provider request shape",
		"Call the tool once",
		None,
		agent,
	)
	.await;
}

/// Run the worker until every Run is terminal.
async fn finish(f: &Federation, worker: &Harness) -> Vec<Run> {
	for _ in 0..30 {
		let runs = aidash_server::database::test_root(async |outside| {
			f.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap();
		if runs.iter().all(|run| {
			matches!(
				run.phase(),
				RunPhase::Completed | RunPhase::Failed | RunPhase::Cancelled
			)
		}) {
			return runs;
		}
		worker.worker_once().await.unwrap();
	}
	aidash_server::database::test_root(async |outside| f.store.runs(outside, &TEST_FIXTURE).await)
		.await
		.unwrap()
}

/// A Responses route replays the provider's encrypted reasoning with the tool
/// result it led to (#942), and every step of one salted Run carries the same
/// opaque `session_id`, which names neither the Tenant nor the Run; another
/// Run gets another one (ADR 0115). Provider-owned results and citations are
/// visible in the Run with private provider traces removed.
#[rstest::rstest]
#[tokio::test]
async fn responses_runs_pass_reasoning_back_under_one_opaque_session_id(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let server = MockServiceWorker::new();
	server.start().await;
	let turns = Arc::new(Mutex::new(0_usize));
	let counter = turns.clone();
	server.handle(rest::post("/v1/responses").respond_with(move |request| {
		let body: Value = request.body_json().unwrap();
		let replayed = body["input"]
			.as_array()
			.is_some_and(|items| items.iter().any(|item| item["type"] == "function_call_output"));
		*counter.lock().unwrap() += 1;
		let output = if replayed {
			json!([
				{"type":"function_call","name":"openrouter:web_search","call_id":"provider-search",
					"arguments":"{}"},
				{"type":"function_call_output","call_id":"provider-search","output":json!({
					"results":[{"url":"https://example.com/source","reasoning_details":"private-tool-trace"}]
				}).to_string()},
				{"type":"message","content":[{"type":"output_text","text":"Done","annotations":[
					{"type":"url_citation","url":"https://example.com/source","title":"Source"}
				]}]}
			])
		} else {
			json!([
				{"type":"reasoning","id":"rs_fixture","summary":[],"encrypted_content":"encrypted-reasoning-fixture"},
				{"type":"function_call","call_id":"call-fixture","name":"plugin_0","arguments":"{}"}
			])
		};
		sse(&[
			json!({"type":"response.reasoning_summary_text.delta","delta":"thinking"}),
			json!({"type":"response.completed","response":{"status":"completed","output":output,
				"usage":{"input_tokens":if replayed { 8 } else { 5 }, "output_tokens":3,
					"input_tokens_details":{"cached_tokens": if replayed { 4 } else { 0 }}}}}),
		])
	}));
	server.handle(rest::post("/effect").respond(MockResponse::json(json!({"ok":true}))));
	let (mut f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();
	f.store.cache_salt = Some(
		aidash_integrations::inference::CacheSaltKeys::new(
			&[aidash_integrations::inference::CacheSaltKey {
				version: 1,
				secret: "provider-runs-cache-salt".into(),
			}],
			1,
		)
		.unwrap(),
	);
	// A Responses route is served by the Tenant's Provider Credential.
	let openrouter = crate::tenant_openrouter::install(&mut f);
	app.context.set_singleton(f.clone());
	let (_, token, _) = common::bootstrap(&f, &app, &server.url()).await;
	openrouter.connect("acme").await;
	*openrouter.endpoint.lock().unwrap() = format!("{}/v1", server.url());
	let model = json!({"id":"responses-model","version":"1.0.0","kind":"model",
		"name":{"en":"Responses model"},"description":{"en":"Responses route"},
		"config":{"provider":"openrouter","model_id":"anthropic/unprobed-fixture","endpoint":"https://openrouter.ai/api/v1",
			"provider_credential":"openrouter","wire_api":"responses","context_window":128000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}});
	start_agent(&f, &app, &token, model, "responses-agent").await;
	let worker = Harness {
		federation: f.for_workers().await.unwrap(),
	};
	let runs = finish(&f, &worker).await;
	assert_eq!(runs[0].phase(), RunPhase::Completed, "{:?}", runs[0]);
	let activity: Vec<_> = runs[0]
		.context
		.events()
		.filter_map(|event| match event {
			aidash_domain::context::ContextEvent::Assistant {
				provider_activity, ..
			} => Some(provider_activity.iter()),
			_ => None,
		})
		.flatten()
		.collect();
	assert!(
		activity
			.iter()
			.any(|item| item["type"] == "url_citation"
				&& item["url"] == "https://example.com/source"),
		"{activity:?}"
	);
	let result = activity
		.iter()
		.find(|item| item["type"] == "function_call_output" && item["call_id"] == "provider-search")
		.unwrap_or_else(|| panic!("provider search result missing: {activity:?}"));
	assert_eq!(
		result["output"],
		json!({"results":[{"url":"https://example.com/source"}]})
	);
	let requests: Vec<Value> = server
		.calls_to("/v1/responses")
		.all()
		.iter()
		.map(|call| call.body_json().unwrap())
		.collect();
	assert_eq!(requests.len(), 2, "{requests:?}");
	assert!(requests.iter().all(|body| body["stream"] == true));
	// The slug caches explicitly over Chat. Nobody checked it over Responses, so
	// its registration sent no breakpoints here (ADR 0251).
	assert!(
		requests
			.iter()
			.all(|body| !body.to_string().contains("prompt_cache_breakpoint")),
		"{requests:?}"
	);
	// The provider reports five input and three output tokens on turn one.
	// Turn two compares against the settled five, even after a tool result.
	let sql = Query::select()
		.columns(["attempt_id", "body"].map(Alias::new))
		.from(Alias::new("cache_diagnostics"))
		.and_where(Expr::col("run_id").eq(Expr::value(runs[0].id)))
		.to_string(PostgresQueryBuilder);
	let pairs: Vec<(uuid::Uuid, Value)> = sqlx::query_as(&sql)
		.fetch_all(f.store.pool.fixture_driver())
		.await
		.unwrap();
	assert_eq!(pairs.len(), 2);
	let (initial, _) = pairs
		.iter()
		.find(|(_, d)| d["evidence"]["cause"] == "initial")
		.unwrap();
	let (_, next) = pairs.iter().find(|(id, _)| id != initial).unwrap();
	assert_eq!(next["evidence"]["previous"], json!(initial));
	assert_eq!(next["evidence"]["previous_input_tokens"], 5);
	assert_eq!(next["evidence"]["uncertain_output_tokens"], 3);
	let input = requests[1]["input"].as_array().unwrap();
	let position = |kind: &str| {
		input
			.iter()
			.position(|item| item["type"] == kind)
			.unwrap_or_else(|| panic!("no {kind} in {input:?}"))
	};
	let reasoning = &input[position("reasoning")];
	assert_eq!(
		reasoning["encrypted_content"],
		"encrypted-reasoning-fixture"
	);
	assert!(position("reasoning") < position("function_call"));
	assert!(position("function_call") < position("function_call_output"));
	assert_eq!(
		input[position("function_call_output")]["call_id"],
		"call-fixture"
	);
	assert_eq!(server.calls_to("/effect").count(), 1);

	let session = requests[0]["session_id"].as_str().unwrap().to_owned();
	assert_eq!(
		requests[1]["session_id"],
		json!(session),
		"one Run, one session"
	);
	assert!(!session.contains("acme"), "{session}");
	assert!(!session.contains(&runs[0].id.to_string()), "{session}");
	// A second Run of the same Agent is routed under its own session.
	new_run(&app, &token, "responses-agent").await;
	finish(&f, &worker).await;
	let later: Vec<Value> = server
		.calls_to("/v1/responses")
		.all()
		.iter()
		.skip(2)
		.map(|call| call.body_json().unwrap())
		.collect();
	assert!(!later.is_empty());
	assert!(
		later
			.iter()
			.all(|body| body["session_id"] != json!(session))
	);
	assert_eq!(*turns.lock().unwrap(), 2 + later.len());
	common::cleanup(f, &url, &schema).await;
}

/// A person chooses the model of a Task whose Agent names none. The Run sends
/// cache breakpoints when that model takes them, runs plainly when it does not,
/// and records which it was (ADR 0115). Nothing is written into the definition.
#[rstest::rstest]
#[tokio::test]
async fn a_task_model_run_records_how_its_prompt_cache_was_resolved(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let server = MockServiceWorker::new();
	server.start().await;
	server.handle(rest::post("/v1/chat/completions").respond(completion()));
	let (mut f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();
	f.store.cache_salt = Some(
		aidash_integrations::inference::CacheSaltKeys::new(
			&[aidash_integrations::inference::CacheSaltKey {
				version: 1,
				secret: "provider-runs-cache-salt".into(),
			}],
			1,
		)
		.unwrap(),
	);
	let openrouter = crate::tenant_openrouter::install(&mut f);
	app.context.set_singleton(f.clone());
	let (_, token, _) = common::bootstrap(&f, &app, &server.url()).await;
	openrouter.connect("acme").await;
	*openrouter.endpoint.lock().unwrap() = format!("{}/v1", server.url());
	let tenant = aidash_domain::tenancy::TenantName::new("acme").unwrap();
	let entry = |id: &str, kind: &str, config: Value| -> aidash_server::registry::Entry {
		serde_json::from_value(json!({"id":id,"version":"1.0.0","kind":kind,
			"name":{"en":id},"description":{"en":"prompt cache fixture"},"config":config}))
		.unwrap()
	};
	let authorization = aidash_server::authorization::Authorization {
		pool: f.store.pool.clone(),
	};
	let node = common::default_node(&f.store, "acme").await;
	let keyless = json!({"provider":"openai_compatible","model_id":"local/model",
		"endpoint":format!("{}/v1", server.url())});
	// One API for every model, so that only the resolution differs.
	let granted = |model_id: &str| {
		json!({"provider":"openrouter","model_id":model_id,"wire_api":"chat",
			"endpoint":"https://openrouter.ai/api/v1","provider_credential":"openrouter"})
	};
	for (id, mut config) in [
		("claude-model", granted("anthropic/claude-haiku-5.5")),
		("gemini-model", granted("google/gemini-3.8-flash")),
		("keyless-model", keyless),
	] {
		config["context_window"] = json!(128000);
		config["provider_max_output_tokens"] = json!(4096);
		config["modalities"] = json!(["text"]);
		config["cost"] = json!({});
		let model = test_root(async |outside| {
			f.registry
				.register(outside, &tenant, entry(id, "model", config))
				.await
		})
		.await
		.unwrap();
		// An Agent without a model does not carry its approval to one.
		let reference = aidash_domain::registry::EntityRef {
			id: model.id,
			version: model.version,
		};
		aidash_server::database::run_owner(aidash_server::database::run_root(async |outside| {
			authorization
				.set_catalog(
					outside,
					"acme",
					&node.node,
					&reference,
					0,
					true,
					"deployment_administrator",
				)
				.await
		}))
		.await
		.unwrap();
	}
	let agent = |id: &str, prompt_cache: Option<&str>| {
		let mut config =
			json!({"model":null,"instructions":"Answer","bindings":[],"remove_default":[]});
		if let Some(value) = prompt_cache {
			config["prompt_cache"] = json!(value);
		}
		entry(id, "agent", config)
	};
	for (id, prompt_cache) in [("cached", None), ("opted-out", Some("off"))] {
		let stored = test_root(async |outside| {
			f.registry
				.register(outside, &tenant, agent(id, prompt_cache))
				.await
		})
		.await
		.unwrap();
		assert_eq!(
			stored.config.get("prompt_cache"),
			prompt_cache.map(|value| json!(value)).as_ref()
		);
		common::approve_agent(&f, "acme", &stored).await;
	}
	let refused = test_root(async |outside| {
		f.registry
			.register(outside, &tenant, agent("explicit", Some("explicit")))
			.await
	})
	.await
	.unwrap_err();
	assert!(
		refused.to_string().contains("omit prompt_cache"),
		"{refused}"
	);

	let worker = Harness {
		federation: f.for_workers().await.unwrap(),
	};
	for (agent, model, resolution, markers) in [
		("cached", "claude-model", "markers", true),
		("cached", "gemini-model", "provider_automatic", false),
		("cached", "keyless-model", "unsupported", false),
		("opted-out", "claude-model", "off", false),
	] {
		let context = format!("{agent} on {model}");
		let sent = server.calls_to("/v1/chat/completions").count();
		let (status, opened) = common::post(
			&app,
			&token,
			"/api/threads",
			json!({"title":context,"request":"Reply","target_kind":"node",
				"target":{"id":node.node,"version":"1"},
				"task_model":{"model":{"id":model,"version":"1.0.0"}}}),
		)
		.await;
		assert_eq!(status, 200, "{context}: {opened}");
		let task = &opened["task"];
		let (status, claimed) = common::post(
			&app,
			&token,
			&format!("/api/tasks/{}/claim", task["id"].as_str().unwrap()),
			json!({"revision":task["revision"],"agent":{"id":agent,"version":"1.0.0"}}),
		)
		.await;
		assert_eq!(status, 200, "{context}: {claimed}");
		let runs = finish(&f, &worker).await;
		let run = runs
			.iter()
			.find(|run| json!(run.task_id) == task["id"])
			.unwrap();
		assert_eq!(run.phase(), RunPhase::Completed, "{context}: {run:?}");

		let calls = server.calls_to("/v1/chat/completions").all();
		assert_eq!(calls.len(), sent + 1, "{context}");
		let body: Value = calls[sent].body_json().unwrap();
		assert_eq!(
			body.to_string().contains("cache_control"),
			markers,
			"{context}: {body}"
		);
		// The opt-out keeps the salt and the Sticky-routing id.
		assert!(body.to_string().contains("aidash-cache-scope:v1:"));
		assert_eq!(
			body.get("session_id").is_some(),
			model != "keyless-model",
			"{context}"
		);
		let sql = Query::select()
			.column(Alias::new("body"))
			.from(Alias::new("cache_diagnostics"))
			.and_where(Expr::col("run_id").eq(Expr::value(run.id)))
			.to_string(PostgresQueryBuilder);
		let diagnostics: Vec<Value> = sqlx::query_scalar(&sql)
			.fetch_all(f.store.pool.fixture_driver())
			.await
			.unwrap();
		assert_eq!(diagnostics.len(), 1, "{context}");
		assert_eq!(
			diagnostics[0]["evidence"]["prompt_cache"],
			json!({"resolution":resolution,"breakpoints":markers}),
			"{context}"
		);
	}
	common::cleanup(f, &url, &schema).await;
}

/// A Run calls the API its model's registration pinned (ADR 0251): a family at
/// parity goes to `/responses`, with its cache breakpoints, and any other to
/// `/chat/completions`. Naming the API of a probed family changes neither.
#[rstest::rstest]
#[case::promoted(
	"anthropic/claude-haiku-5.5",
	None,
	"/v1/responses",
	"prompt_cache_breakpoint"
)]
#[case::named(
	"anthropic/claude-haiku-5.5",
	Some("responses"),
	"/v1/responses",
	"prompt_cache_breakpoint"
)]
#[case::parity_not_established(
	"anthropic/claude-sonnet-5.6",
	None,
	"/v1/chat/completions",
	"cache_control"
)]
#[case::not_promoted("deepseek/deepseek-v4", None, "/v1/chat/completions", "messages")]
#[tokio::test]
async fn a_run_uses_the_wire_api_its_registration_pinned(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
	#[case] model_id: &str,
	#[case] wire_api: Option<&str>,
	#[case] path: &str,
	#[case] carries: &str,
) {
	// Arrange
	let server = MockServiceWorker::new();
	server.start().await;
	server.handle(rest::post("/v1/chat/completions").respond(completion()));
	server.handle(
		rest::post("/v1/responses").respond(sse(&[json!({"type":"response.completed",
			"response":{"status":"completed",
				"output":[{"type":"message","content":[{"type":"output_text","text":"Done"}]}],
				"usage":{"input_tokens":5,"output_tokens":3}}})])),
	);
	let (mut f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();
	f.store.cache_salt = Some(
		aidash_integrations::inference::CacheSaltKeys::new(
			&[aidash_integrations::inference::CacheSaltKey {
				version: 1,
				secret: "provider-runs-cache-salt".into(),
			}],
			1,
		)
		.unwrap(),
	);
	let openrouter = crate::tenant_openrouter::install(&mut f);
	app.context.set_singleton(f.clone());
	let (_, token, _) = common::bootstrap(&f, &app, &server.url()).await;
	openrouter.connect("acme").await;
	*openrouter.endpoint.lock().unwrap() = format!("{}/v1", server.url());
	let mut model = json!({"id":"family-model","version":"1.0.0","kind":"model",
		"name":{"en":"Family model"},"description":{"en":"A family with or without parity"},
		"config":{"provider":"openrouter","model_id":model_id,"endpoint":"https://openrouter.ai/api/v1",
			"provider_credential":"openrouter","context_window":128000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}});
	if let Some(wire_api) = wire_api {
		model["config"]["wire_api"] = json!(wire_api);
	}
	// Act
	start_agent(&f, &app, &token, model, "family-agent").await;
	let worker = Harness {
		federation: f.for_workers().await.unwrap(),
	};
	let runs = finish(&f, &worker).await;
	// Assert
	assert_eq!(runs[0].phase(), RunPhase::Completed, "{:?}", runs[0]);
	for candidate in ["/v1/responses", "/v1/chat/completions"] {
		assert_eq!(
			server.calls_to(candidate).count() > 0,
			candidate == path,
			"{candidate}"
		);
	}
	let body: Value = server.calls_to(path).all()[0].body_json().unwrap();
	assert_eq!(body["model"], model_id);
	assert!(body.to_string().contains(carries), "{body}");
	common::cleanup(f, &url, &schema).await;
}

/// A Tenant's Data Protection Level shapes each OpenRouter call made with its
/// Provider Credential (ADR 0137b). Each of the four levels sends the provider
/// fields and selects the catalog routes that meet that level. An unreadable
/// catalog prevents a strict ZDR send.
#[rstest::rstest]
#[tokio::test]
async fn provider_credential_calls_follow_the_tenants_data_protection_level(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let server = MockServiceWorker::new();
	server.start().await;
	server.handle(rest::post("/v1/chat/completions").respond(completion()));
	let catalog = Arc::new(Mutex::new(None::<Value>));
	let listed = catalog.clone();
	server.handle(rest::get("/v1/endpoints/zdr").respond_with(move |_| {
		match listed.lock().unwrap().clone() {
			Some(catalog) => MockResponse::json(catalog),
			None => MockResponse::json(json!({"error":{"message":"unavailable"}})).with_status(503),
		}
	}));
	let (mut f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();
	let openrouter = crate::tenant_openrouter::install(&mut f);
	app.context.set_singleton(f.clone());
	let (_, token, _) = common::bootstrap(&f, &app, &server.url()).await;
	openrouter.connect("acme").await;
	*openrouter.endpoint.lock().unwrap() = format!("{}/v1", server.url());
	let model = json!({"id":"byok-model","version":"1.0.0","kind":"model",
		"name":{"en":"BYOK model"},"description":{"en":"Provider Credential route"},
		"config":{"provider":"openrouter","model_id":"vendor/byok","endpoint":"https://openrouter.ai/api/v1",
			"provider_credential":"openrouter","context_window":128000,"provider_max_output_tokens":4096,"modalities":["text"],"cost":{}}});
	let worker = Harness {
		federation: f.for_workers().await.unwrap(),
	};
	let completions = |server: &MockServiceWorker| -> Vec<Value> {
		server
			.calls_to("/v1/chat/completions")
			.all()
			.iter()
			.map(|call| call.body_json().unwrap())
			.collect()
	};

	// A new Tenant starts at No Training.
	start_agent(&f, &app, &token, model, "byok-agent").await;
	let runs = finish(&f, &worker).await;
	assert!(
		runs.iter().all(|run| run.phase() == RunPhase::Completed),
		"{runs:?}"
	);
	let sent = completions(&server);
	assert!(!sent.is_empty());
	assert_eq!(
		sent[0]["provider"]["data_collection"], "deny",
		"{}",
		sent[0]
	);
	assert!(sent[0]["provider"].get("zdr").is_none());
	assert!(sent[0]["provider"].get("only").is_none());
	assert_eq!(server.calls_to("/v1/endpoints/zdr").count(), 0);

	let admin = common::BrowserMapping::new(&f, "acme", "alice").await;
	let set_level = async |level: &str| {
		let (status, updated) = admin
			.send(
				"PUT",
				"/api/tenants/acme/data-protection",
				json!({"level":level,"forbid_plan_connections":false,"forbid_keyless_endpoints":false}),
			)
			.await;
		assert_eq!(status, 200, "{updated}");
	};
	set_level("zero_data_retention").await;

	// The catalog cannot be read: nothing is sent and the Run does not complete.
	let before = completions(&server).len();
	new_run(&app, &token, "byok-agent").await;
	let runs = finish(&f, &worker).await;
	let refused = runs
		.iter()
		.find(|run| run.phase() != RunPhase::Completed)
		.unwrap_or_else(|| panic!("{runs:?}"));
	assert_eq!(
		completions(&server).len(),
		before,
		"no fallback without ZDR"
	);
	assert!(server.calls_to("/v1/endpoints/zdr").count() >= 1);
	assert!(
		refused
			.causes
			.explanation()
			.unwrap_or_default()
			.contains("Zero Data Retention"),
		"{refused:?}"
	);

	*catalog.lock().unwrap() = Some(json!({"data":[
		{"model_id":"vendor/byok","tag":"strict","safety_retention":false},
		{"model_id":"vendor/byok","tag":"unflagged"},
		{"model_id":"vendor/byok","tag":"retains","safety_retention":true},
		{"model_id":"vendor/byok","tag":"parent","safety_retention":false},
		{"model_id":"vendor/byok","tag":"parent/child","safety_retention":true},
		{"model_id":"other/model","tag":"elsewhere","safety_retention":false}
	]}));
	new_run(&app, &token, "byok-agent").await;
	let runs = finish(&f, &worker).await;
	assert_eq!(
		runs.iter()
			.filter(|run| run.phase() == RunPhase::Completed)
			.count(),
		2,
		"{runs:?}"
	);
	let sent = completions(&server);
	let pinned = sent.last().unwrap();
	assert_eq!(pinned["provider"]["zdr"], true, "{pinned}");
	assert_eq!(pinned["provider"]["only"], json!(["strict"]), "{pinned}");
	assert!(pinned["provider"].get("data_collection").is_none());

	// The same catalog entries have different eligibility at Safety Retention.
	set_level("safety_retention").await;
	new_run(&app, &token, "byok-agent").await;
	finish(&f, &worker).await;
	let sent = completions(&server);
	assert_eq!(sent.len(), before + 2);
	let safety = &sent.last().unwrap()["provider"];
	assert_eq!(safety["zdr"], true, "{safety}");
	assert_eq!(
		safety["only"],
		json!(["parent", "parent/child", "retains", "strict", "unflagged"]),
		"{safety}"
	);
	assert!(safety.get("data_collection").is_none());

	// No Restriction requires neither a catalog fetch nor privacy fields.
	set_level("no_restriction").await;
	let discoveries = server.calls_to("/v1/endpoints/zdr").count();
	new_run(&app, &token, "byok-agent").await;
	let runs = finish(&f, &worker).await;
	assert_eq!(
		runs.iter()
			.filter(|run| run.phase() == RunPhase::Completed)
			.count(),
		4,
		"{runs:?}"
	);
	let sent = completions(&server);
	assert_eq!(sent.len(), before + 3);
	let unrestricted = &sent.last().unwrap()["provider"];
	for field in ["data_collection", "zdr", "only"] {
		assert!(unrestricted.get(field).is_none(), "{unrestricted}");
	}
	assert_eq!(server.calls_to("/v1/endpoints/zdr").count(), discoveries);
	common::cleanup(f, &url, &schema).await;
}

/// When a shared Provider Outage is already open, another Run hitting that
/// outage during Main inference must enter Outage Wait locally without writing
/// `inference_usage`, `inference_attempts`, or `inference.started` /
/// `inference.interrupted` events. Once the outage recovers, both Runs complete
/// normally (#1707).
#[rstest::rstest]
#[tokio::test]
async fn open_provider_outage_skips_usage_and_attempts_during_main_inference(
	#[future(awt)]
	#[from(common::native_application)]
	fixture: common::ApplicationFixture,
) {
	let answer = Arc::new(Mutex::new(Answer::Limited));
	let provider = provider(answer.clone()).await;
	let (f, url, schema) = fixture.runtime.parts();
	let app = fixture.application.clone();
	let (_, token, _) = common::bootstrap(&f, &app, &provider.url()).await;
	let worker = Harness {
		federation: f.for_workers().await.unwrap(),
	};

	// Start Run A and let it open the shared Provider outage via a real probe.
	let (status, created_a) = common::post(
		&app,
		&token,
		"/api/threads",
		json!({
			"title":"Outage opener","request":"Reply","target":{"id":"research","version":"1.0.0"},"target_kind":"agent"
		}),
	)
	.await;
	assert_eq!(status, 200, "{created_a}");
	let thread_a = Uuid::parse_str(created_a["id"].as_str().unwrap()).unwrap();
	let run_a_id = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|r| r.thread_id == thread_a)
	.unwrap()
	.id;
	for _ in 0..5 {
		if provider.calls_to("/v1/chat/completions").count() >= 1 {
			break;
		}
		Box::pin(worker.worker_once()).await.unwrap();
	}
	assert_eq!(provider.calls_to("/v1/chat/completions").count(), 1);
	let mut run_a = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run_a_id).await
	})
	.await
	.unwrap();
	assert!(
		matches!(&run_a.state, RunState::Waiting(w) if matches!(w.as_ref(), WaitingState::Outage { service, .. } if service == "Provider")),
		"{run_a:?}"
	);

	// Start Run B while the shared Provider outage is already open.
	let (status, created_b) = common::post(
		&app,
		&token,
		"/api/threads",
		json!({
			"title":"Outage waiter","request":"Reply","target":{"id":"research","version":"1.0.0"},"target_kind":"agent"
		}),
	)
	.await;
	assert_eq!(status, 200, "{created_b}");
	let thread_b = Uuid::parse_str(created_b["id"].as_str().unwrap()).unwrap();
	let run_b_id = aidash_server::database::test_root(async |outside| {
		f.store.runs(outside, &TEST_FIXTURE).await
	})
	.await
	.unwrap()
	.into_iter()
	.find(|r| r.thread_id == thread_b)
	.unwrap()
	.id;

	for _ in 0..5 {
		let current = aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, run_b_id).await
		})
		.await
		.unwrap();
		if matches!(&current.state, RunState::Waiting(_)) {
			break;
		}
		Box::pin(worker.worker_once()).await.unwrap();
	}
	let run_b = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run_b_id).await
	})
	.await
	.unwrap();
	assert!(
		matches!(&run_b.state, RunState::Waiting(w) if matches!(w.as_ref(), WaitingState::Outage { service, .. } if service == "Provider")),
		"{run_b:?}"
	);
	assert_eq!(
		provider.calls_to("/v1/chat/completions").count(),
		1,
		"blocked Run B must not send any provider HTTP request"
	);

	// Assert: 0 inference_usage rows, 0 inference_attempts rows, 0 inference.* events for Run B.
	let usage_count: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM inference_usage WHERE run_id = $1")
			.bind(run_b_id)
			.fetch_one(f.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(
		usage_count, 0,
		"blocked Run B must record 0 inference_usage rows"
	);

	let attempt_count: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM inference_attempts WHERE run_id = $1")
			.bind(run_b_id)
			.fetch_one(f.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(
		attempt_count, 0,
		"blocked Run B must record 0 inference_attempts rows"
	);

	let events = test_root(async |outside| {
		f.store
			.events(outside, &TEST_FIXTURE, 0, None, 10_000)
			.await
	})
	.await
	.unwrap();
	let inference_events: Vec<_> = events
		.iter()
		.filter(|e| {
			e.data["run_id"] == json!(run_b_id.to_string())
				&& matches!(
					e.kind.as_str(),
					"inference.started" | "inference.interrupted"
				)
		})
		.map(|e| e.kind.clone())
		.collect();
	assert!(
		inference_events.is_empty(),
		"blocked Run B must record 0 inference.* events, got {inference_events:?}"
	);

	// Now recover the outage: provider answers 200, advance representative Run A.
	*answer.lock().unwrap() = Answer::Complete;
	common::advance_provider_retry(&f.store, &mut run_a, false).await;
	// Drive workers until both Runs complete (Run A confirms recovery, releasing Run B).
	for _ in 0..15 {
		let a = aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, run_a_id).await
		})
		.await
		.unwrap();
		let mut b = aidash_server::database::test_root(async |outside| {
			f.store.run(outside, &TEST_FIXTURE, run_b_id).await
		})
		.await
		.unwrap();
		if a.phase() == RunPhase::Completed && b.phase() == RunPhase::Completed {
			break;
		}
		if matches!(&b.state, RunState::Waiting(wait) if matches!(wait.as_ref(), WaitingState::Outage { .. }))
		{
			common::wake_outage_member(&f.store, &mut b).await;
		}
		Box::pin(worker.worker_once()).await.unwrap();
	}
	let run_a_done = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run_a_id).await
	})
	.await
	.unwrap();
	let run_b_done = aidash_server::database::test_root(async |outside| {
		f.store.run(outside, &TEST_FIXTURE, run_b_id).await
	})
	.await
	.unwrap();
	assert_eq!(run_a_done.phase(), RunPhase::Completed, "{run_a_done:?}");
	assert_eq!(run_b_done.phase(), RunPhase::Completed, "{run_b_done:?}");

	let usage_b_after: i64 = sqlx::query_scalar(
		"SELECT COUNT(*) FROM inference_usage WHERE run_id = $1 AND outcome = 'completed'",
	)
	.bind(run_b_id)
	.fetch_one(f.store.pool.fixture_driver())
	.await
	.unwrap();
	assert_eq!(usage_b_after, 1);

	let attempt_b_after: i64 =
		sqlx::query_scalar("SELECT COUNT(*) FROM inference_attempts WHERE run_id = $1")
			.bind(run_b_id)
			.fetch_one(f.store.pool.fixture_driver())
			.await
			.unwrap();
	assert_eq!(attempt_b_after, 1);

	common::cleanup(f, &url, &schema).await;
}
