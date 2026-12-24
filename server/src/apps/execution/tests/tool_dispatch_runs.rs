//! What a Run does with each tool outcome (ADR 0106), driven by a real worker. One msw worker
//! serves the scripted model at `/v1/chat/completions` and the fixture Agent's idempotent HTTP
//! tool `plugin_0` at `/effect`.
#[allow(clippy::disallowed_methods)] // Preserve the shared fixture's existing unscoped database access.
#[path = "support/fixtures.rs"]
mod common;

use aidash_application::tenancy::TEST_FIXTURE;
use aidash_server::{domain::RunPhase, harness::Harness};
use common::{ApplicationFixture, native_application};
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use rstest::rstest;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

/// The model asks for `plugin_0` once, and answers once it has read a tool result.
fn model(server: &MockServiceWorker) {
	server.handle(
		rest::post("/v1/chat/completions").respond_with(|request| {
			let body = request.body.clone().unwrap_or_default();
			let message = if body.contains("\"role\":\"tool\"") {
				json!({"role":"assistant","content":"Done"})
			} else {
				json!({"role":"assistant","content":null,"tool_calls":[{"id":"call-1","type":"function","function":{"name":"plugin_0","arguments":"{\"order\":\"o-1\"}"}}]})
			};
			let finish = if message.get("tool_calls").is_some() {
				"tool_calls"
			} else {
				"stop"
			};
			MockResponse::json(json!({"choices":[{"index":0,"finish_reason":finish,"message":message}],"usage":{"prompt_tokens":1,"completion_tokens":1}}))
		}),
	);
}

/// Claims the fixture task for `research` and runs workers until the Run ends or `limit`
/// passes. A step may end in an error the worker reports; the Run decides what follows.
async fn run_to_end(fixture: &ApplicationFixture, endpoint: &str, limit: Duration) -> Value {
	let (f, _, _) = fixture.runtime.parts();
	let app = &fixture.application;
	let (_, token, task) = common::bootstrap(&f, app, endpoint).await;
	let (status, body) = common::post(
		app,
		&token,
		&format!("/api/tasks/{task}/claim"),
		json!({"revision":0,"agent":{"id":"research","version":"1.0.0"}}),
	)
	.await;
	assert_eq!(status, 200, "{body}");
	let harness = Harness {
		federation: f.clone(),
	};
	let started = Instant::now();
	loop {
		let run = aidash_server::database::test_root(async |outside| {
			f.store.runs(outside, &TEST_FIXTURE).await
		})
		.await
		.unwrap()
		.remove(0);
		if matches!(
			run.phase(),
			RunPhase::Completed | RunPhase::Failed | RunPhase::Cancelled
		) || started.elapsed() > limit
		{
			return json!({"phase":run.phase().as_str(),"error":run.causes,"context":run.context,"id":run.id});
		}
		if !matches!(harness.worker_once().await, Ok(true)) {
			tokio::time::sleep(Duration::from_millis(200)).await;
		}
	}
}

/// The results as the Run keeps them and the model reads them.
fn stored_results(run: &Value) -> Vec<Value> {
	run["context"]["history"]
		.as_array()
		.unwrap()
		.iter()
		.filter(|entry| entry["event"]["kind"] == "tool")
		.map(|entry| entry["event"]["result"].clone())
		.collect()
}

fn tool_results(run: &Value) -> Vec<Value> {
	stored_results(run)
		.iter()
		.map(common::tool_receipt)
		.collect()
}

#[rstest]
#[tokio::test]
async fn a_failed_call_goes_back_to_the_model_and_the_run_goes_on(
	#[future(awt)]
	#[from(native_application)]
	fixture: ApplicationFixture,
) {
	// Arrange
	let server = MockServiceWorker::new();
	model(&server);
	server.handle(rest::post("/effect").respond(
		MockResponse::json(json!({"message":"order o-1 does not exist"})).with_status(422),
	));
	server.start().await;
	// Act
	let run = run_to_end(&fixture, &server.url(), Duration::from_secs(60)).await;
	// Assert
	assert_eq!(run["phase"], "COMPLETED", "{}", run["error"]);
	let results = stored_results(&run);
	assert_eq!(results.len(), 1, "{results:?}");
	let result = &results[0];
	assert_eq!(result["status"], "failed", "{result}");
	assert_eq!(result["error"]["code"], "tool_http_status", "{result}");
	assert_eq!(
		result["error"]["message"], "The tool's service answered with HTTP status 422.",
		"{result}"
	);
	assert!(
		result["error"]["quotes"][0]["text"]
			.as_str()
			.unwrap()
			.contains("order o-1 does not exist"),
		"the service's words are a quote: {result}"
	);
	assert_eq!(
		server.calls_to("/effect").count(),
		1,
		"a Failed call is never sent again"
	);
	let inferences = server.calls_to("/v1/chat/completions").all();
	assert!(inferences.len() >= 2, "{}", inferences.len());
	assert!(
		inferences
			.last()
			.unwrap()
			.body
			.as_deref()
			.unwrap()
			.contains("order o-1 does not exist"),
		"the model reads the tool's refusal on its next request"
	);
	let (f, url, schema) = fixture.runtime.parts();
	common::cleanup(f, &url, &schema).await;
}

#[rstest]
#[case::lost_answer(false)]
#[case::rate_limited(true)]
#[tokio::test]
async fn a_replay_safe_call_without_an_answer_is_sent_again_under_the_same_key(
	#[case] rate_limited: bool,
	#[future(awt)]
	#[from(native_application)]
	fixture: ApplicationFixture,
) {
	// Arrange: the first send of the idempotent tool gets no answer, or a 429.
	let server = MockServiceWorker::new();
	model(&server);
	let first = rest::post("/effect").once();
	server.handle(if rate_limited {
		first.respond(
			MockResponse::empty()
				.with_status(429)
				.with_header("retry-after", "1"),
		)
	} else {
		first.network_error()
	});
	server.handle(rest::post("/effect").respond(MockResponse::json(json!({"booked":"o-1"}))));
	server.start().await;
	// Act
	let run = run_to_end(&fixture, &server.url(), Duration::from_secs(90)).await;
	// Assert
	assert_eq!(run["phase"], "COMPLETED", "{}", run["error"]);
	let sends = server.calls_to("/effect").all();
	assert_eq!(sends.len(), 2, "{sends:?}");
	assert_eq!(
		sends[0].headers["idempotency-key"], sends[1].headers["idempotency-key"],
		"the second send repeats the first call's key, so the tool can deduplicate it"
	);
	if rate_limited {
		assert!(
			sends[1].timestamp - sends[0].timestamp >= 1000.0,
			"the retry waits for the Retry-After the tool asked for"
		);
	}
	assert_eq!(tool_results(&run), [json!({"booked":"o-1"})]);
	let (f, url, schema) = fixture.runtime.parts();
	common::cleanup(f, &url, &schema).await;
}
