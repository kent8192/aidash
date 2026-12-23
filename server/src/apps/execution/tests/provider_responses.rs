//! The ChatGPT plan Responses adapter against a fake OpenAI (ADR 0007). The
//! worker cannot reach a fake here: a Plan Connection resolves only to
//! OpenAI's fixed endpoint, so this suite gives the adapter an access port
//! that names the fake and records what the adapter reports back to the
//! Plan Connection.
use aidash_application::{
	Error,
	ports::{ModelProvider, NoProgress},
	provider_access::{Access, Context, ProviderAccess, Source},
};
use aidash_domain::plan_connections::{Disposition, Failure};
use aidash_server::{
	provider::{ModelRequest, ToolSpec},
	registry::ModelConfig,
};
use reinhardt_test::msw::{MockResponse, MockServiceWorker, rest};
use serde_json::{Value, json};
use std::{
	sync::{Arc, Mutex},
	time::Duration,
};

/// Hands out `plan-bearer-<n>`, one higher after each forced refresh.
#[derive(Default)]
struct PlanAccess {
	endpoint: String,
	refreshed: Mutex<usize>,
	reported: Mutex<Vec<Disposition>>,
	/// Whether a forced refresh yields a new token.
	refreshes: bool,
}

#[async_trait::async_trait]
impl ProviderAccess for PlanAccess {
	async fn resolve(
		&self,
		_outside: &mut aidash_application::OutsideTx,
		_: &Context,
		_: &str,
		source: &Source,
	) -> aidash_application::Result<Access> {
		assert!(matches!(source, Source::Plan { .. }), "{source:?}");
		Ok(Access {
			endpoint: self.endpoint.clone(),
			bearer: format!("plan-bearer-{}", *self.refreshed.lock().unwrap()).into(),
			keyless: None,
		})
	}
	async fn check(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: &Context,
		_: &str,
		_: &Source,
	) -> aidash_application::Result<()> {
		Ok(())
	}
	async fn plan_rejected(
		&self,
		_: &mut aidash_application::OutsideTx,
		_: &Context,
		disposition: Disposition,
	) -> aidash_application::Result<bool> {
		self.reported.lock().unwrap().push(disposition);
		if matches!(disposition, Disposition::RefreshThenReconnect) && self.refreshes {
			*self.refreshed.lock().unwrap() += 1;
			return Ok(true);
		}
		Ok(false)
	}
}

fn config() -> ModelConfig {
	serde_json::from_value(json!({
		"provider":"chatgpt","model_id":"gpt-fixture","endpoint":"https://api.openai.com/v1",
		"plan_connection":"chatgpt","context_window":32768,"provider_max_output_tokens":4096,
		"modalities":["text"],"cost":{},"reasoning_effort":"low"
	}))
	.unwrap()
}

fn plan(
	server: &MockServiceWorker,
	refreshes: bool,
) -> (
	aidash_integrations::inference::responses::ResponsesProvider,
	Arc<PlanAccess>,
) {
	let access = Arc::new(PlanAccess {
		endpoint: server.url(),
		refreshes,
		..Default::default()
	});
	let provider = aidash_integrations::inference::responses::ResponsesProvider {
		clients: aidash_integrations::keyless::Clients::new(
			reqwest::Client::builder().build().unwrap(),
			Duration::from_secs(30),
			Duration::from_secs(5),
		)
		.unwrap(),
		config: config(),
		access: access.clone(),
		context: Default::default(),
		cache_salt: None,
		media_opener: None,
	};
	(provider, access)
}

fn request() -> ModelRequest {
	ModelRequest {
		instructions: "Answer briefly".into(),
		context: json!({"task":"Say done"}).into(),
		tools: vec![ToolSpec {
			name: "read".into(),
			description: "Read notes".into(),
			parameters: json!({"type":"object","properties":{"path":{"type":"string"}}}),
		}],
		max_output_tokens: None,
		..Default::default()
	}
}

fn sse(events: &[Value]) -> MockResponse {
	let mut body = String::new();
	for event in events {
		body.push_str(&format!("data: {event}\n\n"));
	}
	MockResponse::text(body).with_header("content-type", "text/event-stream")
}

fn completed(output: Value) -> Value {
	json!({"type":"response.completed","response":{"status":"completed","output":output,
		"usage":{"input_tokens":7,"output_tokens":3}}})
}

/// A plan call streams and keeps nothing at OpenAI (`store: false`), asks for
/// encrypted reasoning so a later step can replay it, and returns the
/// reasoning items exactly as received with the text and tool calls.
#[tokio::test]
async fn plan_calls_stream_unstored_and_return_reasoning_for_passback() {
	let server = MockServiceWorker::new();
	server.start().await;
	server.handle(rest::post("/responses").respond(sse(&[
		json!({"type":"response.reasoning_summary_text.delta","delta":"weighing"}),
		json!({"type":"response.output_text.delta","delta":"Do"}),
		completed(json!([
			{"type":"reasoning","id":"rs_plan","summary":[{"type":"summary_text","text":"weighing"}],"encrypted_content":"plan-encrypted-reasoning"},
			{"type":"message","content":[{"type":"output_text","text":"Done"}]},
			{"type":"function_call","call_id":"call-plan","name":"read","arguments":"{\"path\":\"notes\"}"}
		])),
	])));
	let (provider, access) = plan(&server, false);
	let response =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| provider.infer(outside, request(), &NoProgress).await,
		))
		.await
		.unwrap();
	assert_eq!(response.text, "Done");
	assert_eq!(response.tool_calls.len(), 1);
	assert_eq!(response.tool_calls[0].arguments, json!({"path":"notes"}));
	let reasoning = serde_json::to_value(response.reasoning.unwrap()).unwrap();
	assert!(
		reasoning.to_string().contains("plan-encrypted-reasoning"),
		"{reasoning}"
	);
	let call = server.calls_to("/responses").first().unwrap();
	assert_eq!(call.headers["authorization"], "Bearer plan-bearer-0");
	let body: Value = call.body_json().unwrap();
	assert_eq!(body["store"], false);
	assert_eq!(body["stream"], true);
	assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
	assert_eq!(body["model"], "gpt-fixture");
	assert_eq!(body["reasoning"]["effort"], "low");
	assert!(body.get("previous_response_id").is_none());
	assert!(access.reported.lock().unwrap().is_empty());
}

/// How OpenAI's refusals reach the Run: a reached usage limit is its own
/// failure (the Run then waits, ADR 0129), a 401 refreshes once and retries
/// with the new token, a second 401 is unavailability rather than a demand
/// to reconnect, and overload or a broken connection is transient.
#[rstest::rstest]
#[case::usage_limit_before_the_stream(429, "subscription_sharing_usage_limit_exceeded", false)]
#[case::usage_limit_in_the_stream(200, "subscription_sharing_usage_limit_exceeded", false)]
#[case::not_eligible(403, "subscription_sharing_user_not_eligible", false)]
#[case::restricted(403, "", false)]
#[case::overloaded(503, "", false)]
#[case::rate_limited(429, "", false)]
#[case::rejected_twice(401, "", true)]
#[tokio::test]
async fn plan_refusals_are_classified_for_the_run(
	#[case] status: u16,
	#[case] code: &str,
	#[case] refreshes: bool,
) {
	let server = MockServiceWorker::new();
	server.start().await;
	let error = json!({"code": code, "message": "provider detail that must not leak"});
	let answer = if status == 200 {
		sse(&[json!({"type":"error","code":code,"message":"provider detail that must not leak"})])
	} else {
		MockResponse::json(json!({"error": error}))
			.with_status(status)
			.with_header("retry-after", "30")
	};
	server.handle(rest::post("/responses").respond(answer));
	let (provider, access) = plan(&server, refreshes);
	let result =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| provider.infer(outside, request(), &NoProgress).await,
		))
		.await;
	let reported = access.reported.lock().unwrap().clone();
	let sent = server.calls_to("/responses").all();
	match (status, code) {
		(_, "subscription_sharing_usage_limit_exceeded") => {
			assert!(
				matches!(result, Err(Error::Plan(Failure::UsageLimit))),
				"{result:?}"
			);
			assert_eq!(sent.len(), 1);
		}
		(403, "subscription_sharing_user_not_eligible") => {
			assert!(
				matches!(result, Err(Error::Plan(Failure::Ineligible))),
				"{result:?}"
			);
			assert_eq!(reported, [Disposition::MarkIneligible]);
		}
		(403, _) => {
			assert!(
				matches!(result, Err(Error::Plan(Failure::Restricted))),
				"{result:?}"
			);
			assert!(reported.is_empty());
		}
		(401, _) => {
			// One forced refresh, one retry with the refreshed token, then
			// unavailability: OpenAI did not ask for a new sign-in.
			assert!(matches!(result, Err(Error::Upstream(_))), "{result:?}");
			assert_eq!(reported, [Disposition::RefreshThenReconnect]);
			assert_eq!(sent.len(), 2);
			assert_eq!(sent[0].headers["authorization"], "Bearer plan-bearer-0");
			assert_eq!(sent[1].headers["authorization"], "Bearer plan-bearer-1");
		}
		_ => {
			assert!(matches!(result, Err(Error::Upstream(_))), "{result:?}");
			assert_eq!(sent.len(), 1, "the Run's recovery retries, not the adapter");
		}
	}
	let text = format!("{result:?}");
	assert!(!text.contains("must not leak"), "{text}");
}

/// A connection that breaks before OpenAI answers is transient, and a
/// rejected access token that refreshes into an accepted one completes.
#[tokio::test]
async fn a_refreshed_plan_token_completes_and_a_broken_connection_is_transient() {
	let server = MockServiceWorker::new();
	server.start().await;
	server.handle(
		rest::post("/responses")
			.header("authorization", "Bearer plan-bearer-0")
			.respond(MockResponse::json(json!({"detail":"expired"})).with_status(401)),
	);
	server.handle(rest::post("/responses").respond(sse(&[completed(
		json!([{"type":"message","content":[{"type":"output_text","text":"Refreshed"}]}]),
	)])));
	let (provider, access) = plan(&server, true);
	let response =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| provider.infer(outside, request(), &NoProgress).await,
		))
		.await
		.unwrap();
	assert_eq!(response.text, "Refreshed");
	assert_eq!(
		*access.reported.lock().unwrap(),
		[Disposition::RefreshThenReconnect]
	);

	let broken = MockServiceWorker::new();
	broken.start().await;
	broken.handle(rest::post("/responses").network_error());
	let (provider, access) = plan(&broken, false);
	let result =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| provider.infer(outside, request(), &NoProgress).await,
		))
		.await;
	assert!(matches!(result, Err(Error::Upstream(_))), "{result:?}");
	assert!(access.reported.lock().unwrap().is_empty());
}
