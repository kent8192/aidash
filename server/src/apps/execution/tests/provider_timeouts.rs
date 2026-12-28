use super::provider_fixtures::fixture_provider;
use super::provider_fixtures::{CompletionFixture, delayed_server};
use aidash_server::{
	Error, Result,
	provider::{ModelRequest, ModelResponse},
	registry::{Entry, ModelConfig, validate},
};
use rstest::fixture;
use serde_json::{Value, json};
use std::time::Duration;

/// The whole-response deadline is a property of the non-streamed path; a
/// streamed call would stall on the delayed headers first.
#[fixture]
fn model_config(#[default("https://openrouter.ai/api/v1")] endpoint: &str
) -> Value {
	json!({
		"provider":"openai_compatible", "model_id":"vendor/fixture-model",
		"endpoint":endpoint, "context_window":32768, "provider_max_output_tokens":4096,
		"modalities":["text"], "cost":{}, "streaming":false
	})
}

#[fixture]
fn shared_client() -> reqwest::Client {
	// Match the shared client's production deadlines. Inference must override
	// the total timeout, not require an increase for every outbound request.
	reqwest::Client::builder()
		.timeout(Duration::from_secs(120))
		.connect_timeout(Duration::from_secs(10))
		.redirect(reqwest::redirect::Policy::none())
		.no_proxy()
		.build()
		.unwrap()
}

async fn infer_after(
	mut server: CompletionFixture,
	timeout_secs: Option<u32>,
	delay_secs: u64,
	client: reqwest::Client,
) -> (Result<ModelResponse>, Duration) {
	let mut config = model_config(&server.server.url);
	if let Some(timeout) = timeout_secs {
		config["request_timeout_secs"] = json!(timeout);
	}
	let model = fixture_provider(client, serde_json::from_value(config).unwrap()).unwrap();
	let result = server
		.respond_after(
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					model
						.infer(
							outside,
							ModelRequest {
								provider_tools: vec![],
								instructions: "test".into(),
								context: json!({}).into(),
								tools: vec![],
								max_output_tokens: None,
								response_format: None,
								media_anchors: Default::default(),
								content_parts: vec![],
								cache_scope: None,
								cache_breakpoints: false,
								cache_ttl: None,
								tool_choice_none: false,
								in_history_exposure: false,
								routing_run: None,
								input_format: Default::default(),
							},
							&aidash_application::ports::NoProgress,
						)
						.await
				},
			)),
			delay_secs,
		)
		.await;
	assert!(
		server.received.try_recv().is_err(),
		"inference must not retry"
	);
	(result.0.map_err(Into::into), result.1)
}

#[rstest::rstest]
#[tokio::test]
async fn provider_timeout_is_not_capped_by_the_900_second_default(
	#[future] delayed_server: CompletionFixture,
	shared_client: reqwest::Client,
) {
	let (response, elapsed) =
		infer_after(delayed_server.await, Some(1200), 1000, shared_client).await;
	assert_eq!(response.unwrap().text, "Completed");
	assert_eq!(elapsed.as_secs(), 1000);
}

#[rstest::rstest]
#[tokio::test]
async fn shorter_provider_timeout_is_enforced(
	#[future] delayed_server: CompletionFixture,
	shared_client: reqwest::Client,
) {
	let (response, elapsed) = infer_after(delayed_server.await, Some(30), 60, shared_client).await;
	assert!(matches!(response, Err(Error::Upstream(_))));
	assert!(
		(29..=31).contains(&elapsed.as_secs()),
		"elapsed: {elapsed:?}"
	);
}

#[rstest::rstest]
#[tokio::test]
async fn omitted_provider_timeout_expires_at_900_seconds(
	#[future] delayed_server: CompletionFixture,
	shared_client: reqwest::Client,
) {
	let (response, elapsed) = infer_after(delayed_server.await, None, 1000, shared_client).await;
	assert!(matches!(response, Err(Error::Upstream(_))));
	assert!(
		(899..=901).contains(&elapsed.as_secs()),
		"elapsed: {elapsed:?}"
	);
}

#[rstest::rstest]
fn provider_rejects_zero_timeout_before_sending_a_request(shared_client: reqwest::Client) {
	let mut value = model_config("http://127.0.0.1:1");
	value["request_timeout_secs"] = json!(0);
	let config: ModelConfig = serde_json::from_value(value).unwrap();
	assert!(matches!(
		fixture_provider(shared_client, config),
		Err(Error::Invalid(_))
	));
}
