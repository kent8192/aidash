//! Model provider failures as a Run meets them: the worker calls a fake
//! OpenRouter-compatible endpoint, and the Run's recovery is read back from
//! PostgreSQL. Provider unavailability and rate limits wait on a shared
//! retry; other transient failures keep the Run's bounded local retry.
use crate::common;
use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::{
	domain::{Run, RunPhase, RunState, WaitingState},
	federation::Federation,
	harness::Harness,
};
use reinhardt::query::{
	Alias, Expr, PostgresQueryBuilder, Query, QueryStatementBuilder, SimpleExpr,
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
	_fixture: common::ApplicationFixture,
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
		let (status, created) = common::post(&app, &token, "/api/threads", json!({
			"title":"Provider failures","request":"Reply","target":{"id":"research","version":"1.0.0"},"target_kind":"agent"
		}))
		.await;
		assert_eq!(status, 200, "{created}");
		let worker = Harness {
			federation: f.for_workers().await.unwrap(),
		};
		Self {
			_fixture: fixture,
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
		self.f.store.runs(&TEST_FIXTURE).await.unwrap().remove(0)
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
		let query = Query::update()
			.table(Alias::new("task_executions"))
			.value_expr(
				Alias::new("pending"),
				Expr::cust(
					"JSONB_SET(pending, '{recovery,retry,at}', TO_JSONB(CLOCK_TIMESTAMP()))",
				),
			)
			.and_where(SimpleExpr::CustomWithExpr(
				"(id=? AND SET_CONFIG('aidash.input_ledger_worker','true',true)='true')".to_owned(),
				vec![Expr::value(run.id).into()],
			))
			.to_string(PostgresQueryBuilder);
		sqlx::query(&query)
			.execute(self.f.store.pool.fixture_driver())
			.await
			.unwrap();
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
		assert!(run.error.is_some(), "{run:?}");
		// Not due yet: a worker pass sends nothing.
		s.step().await;
		assert_eq!(s.sent(), attempt as usize);
		s.due(&run).await;
	}
	let run = s.settle().await;
	assert_eq!(s.sent(), 6);
	assert_eq!(run.phase(), RunPhase::Failed, "{run:?}");
	let error = run.error.clone().unwrap_or_default();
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
	f.registry
		.register(&tenant, serde_json::from_value(model).unwrap())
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
	if f.registry.get(&tenant, agent, "1.0.0").await.is_err() {
		f.registry.register(&tenant, entry.clone()).await.unwrap();
		common::approve_agent(f, "acme", &entry).await;
	}
	new_run(app, token, agent).await;
}

async fn new_run(app: &common::TestApplication, token: &str, agent: &str) {
	let (status, created) = common::post(app, token, "/api/threads", json!({
		"title":"Provider request shape","request":"Call the tool once","target":{"id":agent,"version":"1.0.0"},"target_kind":"agent"
	}))
	.await;
	assert_eq!(status, 200, "{created}");
}

/// Run the worker until every Run is terminal.
async fn finish(f: &Federation, worker: &Harness) -> Vec<Run> {
	for _ in 0..30 {
		let runs = f.store.runs(&TEST_FIXTURE).await.unwrap();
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
	f.store.runs(&TEST_FIXTURE).await.unwrap()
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
				"usage":{"input_tokens":5,"output_tokens":3}}}),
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
		"config":{"provider":"openrouter","model_id":"vendor/responses","endpoint":"https://openrouter.ai/api/v1",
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
			.error
			.as_deref()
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
	let run_a_id = f
		.store
		.runs(&TEST_FIXTURE)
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
	let mut run_a = f.store.run(&TEST_FIXTURE, run_a_id).await.unwrap();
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
	let run_b_id = f
		.store
		.runs(&TEST_FIXTURE)
		.await
		.unwrap()
		.into_iter()
		.find(|r| r.thread_id == thread_b)
		.unwrap()
		.id;

	for _ in 0..5 {
		let current = f.store.run(&TEST_FIXTURE, run_b_id).await.unwrap();
		if matches!(&current.state, RunState::Waiting(_)) {
			break;
		}
		Box::pin(worker.worker_once()).await.unwrap();
	}
	let run_b = f.store.run(&TEST_FIXTURE, run_b_id).await.unwrap();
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

	let events = f
		.store
		.events(&TEST_FIXTURE, 0, None, 10_000)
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
		let a = f.store.run(&TEST_FIXTURE, run_a_id).await.unwrap();
		let mut b = f.store.run(&TEST_FIXTURE, run_b_id).await.unwrap();
		if a.phase() == RunPhase::Completed && b.phase() == RunPhase::Completed {
			break;
		}
		if let RunState::Waiting(wait) = &mut b.state
			&& let WaitingState::Outage { wake_at, .. } = wait.as_mut()
		{
			*wake_at = chrono::Utc::now();
			let pending = b
				.worker_snapshot("execution.outage_waiting")
				.unwrap()
				.pending;
			sqlx::query(
				"UPDATE task_executions SET pending = $1 \
				 WHERE id = $2 AND set_config('aidash.input_ledger_worker','true',true)='true'",
			)
			.bind(pending)
			.bind(run_b_id)
			.execute(f.store.pool.fixture_driver())
			.await
			.unwrap();
		}
		Box::pin(worker.worker_once()).await.unwrap();
	}
	let run_a_done = f.store.run(&TEST_FIXTURE, run_a_id).await.unwrap();
	let run_b_done = f.store.run(&TEST_FIXTURE, run_b_id).await.unwrap();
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
