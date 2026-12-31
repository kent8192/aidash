//! OpenRouter's Responses route: answers in other spellings, broken answers and the reasoning
//! switch on the wire.
use super::*;

/// Runs one call against a route that gives `answer`, and returns the outcome with the body sent.
async fn call(
	answer: impl Fn() -> axum::response::Response + Clone + Send + Sync + 'static,
	config: ModelConfig,
) -> (Result<ModelResponse>, Value) {
	let sent = Arc::new(Mutex::new(Vec::new()));
	let seen = sent.clone();
	let app = Router::new().route(
		"/v1/responses",
		post(move |Json(body): Json<Value>| {
			seen.lock().unwrap().push(body);
			let response = answer();
			async move { response }
		}),
	);
	let (provider, _server) = openrouter_provider(app, config, Arc::new(AtomicUsize::new(0))).await;
	let recorder = Recorder::default();
	let result =
		OutsideTx::test_root(async |outside| provider.infer(outside, request(), &recorder).await)
			.await;
	let mut sent = sent.lock().unwrap();
	assert_eq!(sent.len(), 1, "one call sends one request");
	(result, sent.remove(0))
}

/// `response.done` ends the answer as `response.completed` does; usage it leaves out is unknown.
#[tokio::test]
async fn the_other_terminal_event_completes_without_inventing_usage() {
	let mut config = config("http://unused", true);
	config.reasoning_effort = serde_json::from_value(json!("none")).unwrap();
	let (result, body) = call(
		|| {
			stream_response(&[
				json!({"type":"response.done","response":{"status":"completed","output":[
					{"type":"message","content":[{"type":"output_text","text":"done"}]}
				]}}),
			])
		},
		config,
	)
	.await;
	let response = result.unwrap();
	assert_eq!(response.text, "done");
	assert!(!response.usage_complete);
	assert_eq!(response.reported.input_tokens, None);
	assert_eq!(response.reported.cost, None);
	assert_eq!(body["reasoning"], json!({"enabled": false}));
}

#[rstest::rstest]
#[case::streamed_html(
	true,
	"text/html",
	"<html></html>",
	"Responses API answered without an event stream"
)]
#[case::whole_answer_not_json(false, "application/json", "<html></html>", "invalid response JSON")]
#[tokio::test]
async fn an_unreadable_answer_is_a_provider_failure(
	#[case] streaming: bool,
	#[case] content_type: &'static str,
	#[case] body: &'static str,
	#[case] expected: &str,
) {
	let (result, _) = call(
		move || ([(header::CONTENT_TYPE, content_type)], body).into_response(),
		config("http://unused", streaming),
	)
	.await;
	let error = result.unwrap_err();
	assert!(matches!(error, Error::Upstream(_)), "{error:?}");
	assert!(error.to_string().contains(expected), "{error}");
}

/// A 200 answer may still hold a refusal: an `error` without a `status`, or a typed failure whose
/// `metadata` is not the object its type belongs in.
#[rstest::rstest]
#[case::error_without_status(
	false,
	json!({"error":{"code":400,"message":"This endpoint's maximum context length is 10 tokens"}})
)]
#[case::type_beside_odd_metadata(
	true,
	json!({"type":"response.failed","response":{"status":"failed",
		"error":{"code":"server_error","message":"Provider returned error","metadata":"text"},
		"error_type":"context_length_exceeded"}})
)]
#[tokio::test]
async fn an_overflow_inside_a_successful_answer_is_typed(
	#[case] streaming: bool,
	#[case] answer: Value,
) {
	let (result, _) = call(
		move || {
			if streaming {
				stream_response(std::slice::from_ref(&answer))
			} else {
				Json(answer.clone()).into_response()
			}
		},
		config("http://unused", streaming),
	)
	.await;
	assert!(matches!(result, Err(Error::ContextOverflow)), "{result:?}");
}
