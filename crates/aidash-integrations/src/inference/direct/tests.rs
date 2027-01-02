use super::*;
use aidash_application::{OutsideTx, ports::NoProgress};
use aidash_domain::{
	context::summary::SummaryContent,
	projection::native::{Envelope, NativeContext, NativeMessage, Source as NativeSource, Trust},
	provider::{ModelContext, ToolCall, ToolSpec, progress::InferenceProgress, wire::WireSegment},
};
use axum::{
	Json, Router,
	http::{HeaderMap, StatusCode, Uri, header},
	response::{IntoResponse, Response},
	routing::post,
};
use std::{
	collections::VecDeque,
	sync::{Arc, Mutex},
};

const KEY: &str = "fixture-key";

#[derive(Default)]
struct Recorder(Mutex<Vec<InferenceProgress>>);
impl InferenceProgressSink for Recorder {
	fn offer(&self, progress: InferenceProgress) {
		self.0.lock().unwrap().push(progress);
	}
}

struct FakeAccess {
	url: String,
	/// The broker at `url` has the key.
	is_forwarded: bool,
}
#[async_trait]
impl ProviderAccess for FakeAccess {
	async fn resolve(
		&self,
		_: &mut OutsideTx,
		_: &Context,
		_: &str,
		source: &Source,
	) -> Result<Access> {
		assert!(matches!(source, Source::Tenant { .. }));
		Ok(Access {
			forwarded: self.is_forwarded,
			..Access::direct(self.url.clone(), KEY.into())
		})
	}
	async fn check(&self, _: &mut OutsideTx, _: &Context, _: &str, _: &Source) -> Result<()> {
		unreachable!("inference never preflights a credential")
	}
}

struct Seen {
	uri: Uri,
	headers: HeaderMap,
	body: Value,
}

struct Server {
	url: String,
	seen: Arc<Mutex<Vec<Seen>>>,
	task: tokio::task::JoinHandle<()>,
}
impl Drop for Server {
	fn drop(&mut self) {
		self.task.abort();
	}
}
impl Server {
	/// Answers one request with each of the replies, in their order.
	async fn start(replies: Vec<Response>) -> Self {
		let seen = Arc::new(Mutex::new(Vec::new()));
		let replies = Arc::new(Mutex::new(VecDeque::from(replies)));
		let app = Router::new().route(
			"/{*path}",
			post({
				let seen = seen.clone();
				move |uri: Uri, headers: HeaderMap, Json(body): Json<Value>| async move {
					seen.lock().unwrap().push(Seen { uri, headers, body });
					replies.lock().unwrap().pop_front().unwrap()
				}
			}),
		);
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let url = format!("http://{}/base", listener.local_addr().unwrap());
		let task = tokio::spawn(async move {
			axum::serve(listener, app).await.unwrap();
		});
		Self { url, seen, task }
	}
}

fn events(events: &[Value]) -> Response {
	let body: String = events
		.iter()
		.map(|event| format!("data: {event}\r\n\r\n"))
		.collect();
	([(header::CONTENT_TYPE, "text/event-stream")], body).into_response()
}

fn config(provider: Provider, model: &str) -> ModelConfig {
	serde_json::from_value(json!({
		"provider": provider.id(),
		"model_id": model,
		"endpoint": provider.base_url(),
		"provider_credential": provider.id(),
		"context_window": 1_000_000,
		"provider_max_output_tokens": 16_384,
		"modalities": ["text"],
		"cost": {},
		"reasoning_effort": "high",
	}))
	.unwrap()
}

fn adapter(provider: Provider, model: &str, url: &str) -> DirectProvider {
	let mut context = crate::inference::tests::run_context(uuid::Uuid::new_v4().into(), model);
	context.data_protection = Default::default();
	DirectProvider {
		clients: crate::keyless::Clients::new(
			reqwest::Client::new(),
			Duration::from_secs(30),
			Duration::from_secs(5),
		)
		.unwrap(),
		config: config(provider, model),
		provider,
		access: Arc::new(FakeAccess {
			url: url.to_owned(),
			is_forwarded: false,
		}),
		context,
		cache_salt: None,
	}
}

fn envelope(source: NativeSource, content: Value) -> Envelope {
	Envelope {
		source,
		provenance: json!({"journal":"context"}),
		revision: Some(7),
		trust: Trust::Data,
		content,
	}
}

fn request(history: Vec<NativeMessage>) -> ModelRequest {
	ModelRequest {
		instructions: "Be precise.".into(),
		context: ModelContext::Native(NativeContext {
			revision: Default::default(),
			run_message_summary: None,
			standalone: false,
			attachments: vec![envelope(NativeSource::Task, json!("original task"))],
			history,
			volatile: json!({"step":1}).to_string(),
			harness: None,
		}),
		tools: vec![ToolSpec {
			name: "search".into(),
			description: "Search the thread".into(),
			parameters: json!({"type":"object","properties":{"q":{"type":"string"}}}),
		}],
		max_output_tokens: Some(4096),
		..Default::default()
	}
}

async fn infer(
	provider: Provider,
	model: &str,
	server: &Server,
	request: ModelRequest,
	progress: &dyn InferenceProgressSink,
) -> Result<ModelResponse> {
	let adapter = adapter(provider, model, &server.url);
	OutsideTx::test_root(async |outside| adapter.infer(outside, request, progress).await).await
}

/// The history after a turn whose every call was answered.
fn answered(turn: &ModelResponse) -> Vec<NativeMessage> {
	let mut history = vec![NativeMessage::Assistant {
		text: Some(turn.text.clone()),
		tool_calls: turn.tool_calls.clone(),
		reasoning: turn.reasoning.clone(),
	}];
	history.extend(turn.tool_calls.iter().map(|call| NativeMessage::Tool {
		media: Vec::new(),
		tool_call_id: call.id.clone(),
		envelope: envelope(NativeSource::Tool, json!({"found": call.arguments["q"]})),
	}));
	history
}

fn calls(turn: &ModelResponse) -> Vec<(&str, &Value)> {
	turn.tool_calls
		.iter()
		.map(|call| (call.name.as_str(), &call.arguments))
		.collect()
}

fn anthropic_turn() -> Response {
	events(&[
		json!({"type":"message_start","message":{"id":"msg_1","model":"claude-opus-5-6","usage":{
			"input_tokens":100,"cache_read_input_tokens":800,"cache_creation_input_tokens":50,"output_tokens":1}}}),
		json!({"type":"ping"}),
		json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
		json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig-"}}),
		json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"one"}}),
		json!({"type":"content_block_stop","index":0}),
		json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}),
		json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Looking "}}),
		json!({"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"it up."}}),
		json!({"type":"content_block_stop","index":1}),
		json!({"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_a","name":"search","input":{}}}),
		json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"q\":"}}),
		json!({"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"first\"}"}}),
		json!({"type":"content_block_stop","index":2}),
		json!({"type":"content_block_start","index":3,"content_block":{"type":"tool_use","id":"toolu_b","name":"search","input":{}}}),
		json!({"type":"content_block_delta","index":3,"delta":{"type":"input_json_delta","partial_json":"{\"q\":\"second\"}"}}),
		json!({"type":"content_block_stop","index":3}),
		json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":60}}),
		json!({"type":"message_stop"}),
	])
}

fn anthropic_end(text: &str, stop: &str) -> Response {
	events(&[
		json!({"type":"message_start","message":{"id":"msg_2","model":"claude-opus-5-6","usage":{"input_tokens":10,"output_tokens":1}}}),
		json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
		json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
		json!({"type":"content_block_stop","index":0}),
		json!({"type":"message_delta","delta":{"stop_reason":stop},"usage":{"output_tokens":7}}),
		json!({"type":"message_stop"}),
	])
}

#[tokio::test]
async fn anthropic_gets_its_reasoning_back_in_the_place_where_it_stood() {
	let server = Server::start(vec![
		anthropic_turn(),
		anthropic_end("Both found.", "end_turn"),
	])
	.await;
	let recorder = Recorder::default();
	let turn = infer(
		Provider::Anthropic,
		"claude-opus-5-6",
		&server,
		request(vec![]),
		&recorder,
	)
	.await
	.unwrap();
	assert_eq!(turn.text, "Looking it up.");
	assert_eq!(
		calls(&turn),
		[
			("search", &json!({"q":"first"})),
			("search", &json!({"q":"second"}))
		]
	);
	// Anthropic counts cached input apart; Aidash's total includes it.
	assert_eq!((turn.input_tokens, turn.output_tokens), (950, 60));
	assert_eq!(turn.reported.cache_read_tokens, Some(800));
	assert_eq!(turn.reported.cache_write_tokens, Some(50));
	assert!(turn.usage_complete);
	assert!(!recorder.0.lock().unwrap().is_empty());
	let end = infer(
		Provider::Anthropic,
		"claude-opus-5-6",
		&server,
		request(answered(&turn)),
		&NoProgress,
	)
	.await
	.unwrap();
	assert_eq!(end.text, "Both found.");
	assert!(end.reasoning.is_none());

	let seen = server.seen.lock().unwrap();
	let first = &seen[0];
	assert_eq!(first.uri.path(), "/base/messages");
	assert_eq!(first.headers["x-api-key"], KEY);
	assert!(!first.headers.contains_key(header::AUTHORIZATION));
	assert_eq!(first.headers["anthropic-version"], anthropic::VERSION);
	assert_eq!(
		first.headers["anthropic-beta"],
		"thinking-binding-controls-2026-08-01"
	);
	let body = &first.body;
	assert_eq!(body["model"], "claude-opus-5-6");
	assert_eq!(body["max_tokens"], 4096);
	assert_eq!(body["stream"], true);
	assert_eq!(
		body["system"],
		json!([{"type":"text","text":"Be precise."}])
	);
	assert_eq!(
		body["thinking"],
		json!({"type":"adaptive","block_binding":{"prefix_mismatch_behavior":"drop_block"}})
	);
	assert_eq!(body["output_config"], json!({"effort":"high"}));
	assert_eq!(
		body["tools"],
		json!([{
			"name":"search","description":"Search the thread",
			"input_schema":{"type":"object","properties":{"q":{"type":"string"}}},
			"eager_input_streaming":true
		}])
	);
	for absent in ["temperature", "top_p", "tool_choice", "reasoning", "store"] {
		assert!(body.get(absent).is_none(), "{absent}");
	}
	let messages = seen[1].body["messages"].as_array().unwrap();
	let at = messages
		.iter()
		.position(|message| message["role"] == "assistant")
		.unwrap();
	assert_eq!(
		messages[at]["content"],
		json!([
			{"type":"thinking","thinking":"","signature":"sig-one"},
			{"type":"text","text":"Looking it up."},
			{"type":"tool_use","id":"toolu_a","name":"search","input":{"q":"first"}},
			{"type":"tool_use","id":"toolu_b","name":"search","input":{"q":"second"}}
		])
	);
	// Both results stand in the one message right after the calls.
	let results = messages[at + 1]["content"].as_array().unwrap();
	assert_eq!(messages[at + 1]["role"], "user");
	assert_eq!(
		results
			.iter()
			.map(|result| (&result["type"], &result["tool_use_id"]))
			.collect::<Vec<_>>(),
		[
			(&json!("tool_result"), &json!("toolu_a")),
			(&json!("tool_result"), &json!("toolu_b"))
		]
	);
	assert!(results[1]["content"].as_str().unwrap().contains("second"));
}

fn google_turn() -> Response {
	events(&[
		json!({"responseId":"r-1","modelVersion":"gemini-4-neon","candidates":[{"content":{"role":"model","parts":[
			{"text":"a summary","thought":true},{"text":"Looking "}]}}]}),
		json!({"candidates":[{"content":{"role":"model","parts":[{"text":"it up.","thoughtSignature":"sig-text"}]}}]}),
		json!({"candidates":[{"content":{"role":"model","parts":[
			{"functionCall":{"id":"g-1","name":"search","args":{"q":"first"}},"thoughtSignature":"sig-call"},
			{"functionCall":{"name":"search","args":{"q":"second"}}}]},"finishReason":"STOP"}],
			"usageMetadata":{"promptTokenCount":900,"cachedContentTokenCount":700,"candidatesTokenCount":20,"thoughtsTokenCount":40}}),
	])
}

fn google_end(text: &str, finish: &str) -> Response {
	events(&[
		json!({"candidates":[{"content":{"role":"model","parts":[{"text":text}]},"finishReason":finish}],
			"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":7}}),
	])
}

#[tokio::test]
async fn google_gets_each_signature_back_on_the_part_that_it_came_on() {
	let server = Server::start(vec![google_turn(), google_end("Both found.", "STOP")]).await;
	let recorder = Recorder::default();
	let turn = infer(
		Provider::Google,
		"gemini-4-neon",
		&server,
		request(vec![]),
		&recorder,
	)
	.await
	.unwrap();
	// The summary of the reasoning is no part of the answer.
	assert_eq!(turn.text, "Looking it up.");
	assert_eq!(
		calls(&turn),
		[
			("search", &json!({"q":"first"})),
			("search", &json!({"q":"second"}))
		]
	);
	assert_eq!((turn.input_tokens, turn.output_tokens), (900, 60));
	assert_eq!(turn.reported.reasoning_tokens, Some(40));
	assert_eq!(turn.reported.cache_read_tokens, Some(700));
	assert_ne!(turn.tool_calls[0].id, turn.tool_calls[1].id);
	let end = infer(
		Provider::Google,
		"gemini-4-neon",
		&server,
		request(answered(&turn)),
		&NoProgress,
	)
	.await
	.unwrap();
	assert_eq!(end.text, "Both found.");

	let seen = server.seen.lock().unwrap();
	let first = &seen[0];
	assert_eq!(
		first.uri.path_and_query().unwrap().as_str(),
		"/base/models/gemini-4-neon:streamGenerateContent?alt=sse"
	);
	assert_eq!(first.headers["x-goog-api-key"], KEY);
	assert!(!first.headers.contains_key(header::AUTHORIZATION));
	let body = &first.body;
	assert_eq!(
		body["systemInstruction"],
		json!({"parts":[{"text":"Be precise."}]})
	);
	assert_eq!(
		body["tools"],
		json!([{"functionDeclarations":[{
			"name":"search","description":"Search the thread",
			"parametersJsonSchema":{"type":"object","properties":{"q":{"type":"string"}}}
		}]}])
	);
	assert_eq!(
		body["generationConfig"],
		json!({"maxOutputTokens":4096,"thinkingConfig":{"thinkingLevel":"HIGH"}})
	);
	let contents = seen[1].body["contents"].as_array().unwrap();
	let at = contents
		.iter()
		.position(|content| content["role"] == "model")
		.unwrap();
	// Google gave the second call no id, so it gets none back.
	assert_eq!(
		contents[at]["parts"],
		json!([
			{"text":"Looking it up.","thoughtSignature":"sig-text"},
			{"functionCall":{"id":"g-1","name":"search","args":{"q":"first"}},"thoughtSignature":"sig-call"},
			{"functionCall":{"name":"search","args":{"q":"second"}}}
		])
	);
	assert_eq!(contents[at + 1]["role"], "user");
	let results = contents[at + 1]["parts"].as_array().unwrap();
	assert_eq!(results[0]["functionResponse"]["id"], "g-1");
	assert_eq!(results[0]["functionResponse"]["name"], "search");
	assert!(results[1]["functionResponse"].get("id").is_none());
	assert!(
		results[1]["functionResponse"]["response"]["result"]
			.as_str()
			.unwrap()
			.contains("second")
	);
}

#[tokio::test]
async fn openai_gets_flat_tools_its_encrypted_reasoning_and_the_key_as_a_bearer() {
	let reasoning =
		json!({"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"opaque"});
	let completed = |output: Value| {
		events(&[json!({"type":"response.completed","response":{
			"status":"completed","output":output,
			"usage":{"input_tokens":120,"output_tokens":9}}})])
	};
	let server = Server::start(vec![
		completed(json!([
			reasoning,
			{"type":"message","content":[{"type":"output_text","text":"Searching."}]},
			{"type":"function_call","call_id":"call-1","name":"search","arguments":"{\"q\":\"first\"}"}
		])),
		completed(json!([{"type":"message","content":[{"type":"output_text","text":"Found."}]}])),
	])
	.await;
	let turn = infer(
		Provider::Openai,
		"gpt-6.3-astra",
		&server,
		request(vec![]),
		&NoProgress,
	)
	.await
	.unwrap();
	assert_eq!(calls(&turn), [("search", &json!({"q":"first"}))]);
	let end = infer(
		Provider::Openai,
		"gpt-6.3-astra",
		&server,
		request(answered(&turn)),
		&NoProgress,
	)
	.await
	.unwrap();
	assert_eq!(end.text, "Found.");
	let seen = server.seen.lock().unwrap();
	assert_eq!(seen[0].uri.path(), "/base/responses");
	assert_eq!(
		seen[0].headers[header::AUTHORIZATION],
		format!("Bearer {KEY}")
	);
	assert_eq!(seen[0].body["store"], false);
	assert_eq!(seen[0].body["stream"], true);
	// Only a plan demands its tools in a namespace.
	assert_eq!(seen[0].body["tools"][0]["type"], "function");
	assert_eq!(seen[0].body["tools"][0]["name"], "search");
	let input = seen[1].body["input"].as_array().unwrap();
	let assistant = input
		.iter()
		.find(|item| item["role"] == "assistant")
		.unwrap();
	assert_eq!(assistant["content"], "Searching.");
	assert!(
		input
			.iter()
			.any(|item| item["type"] == "reasoning" && item["encrypted_content"] == "opaque")
	);
}

#[rstest::rstest]
#[case::anthropic_limit(
	Provider::Anthropic,
	anthropic_end("Half", "max_tokens"),
	Failure::OutputTruncated
)]
#[case::anthropic_window(
	Provider::Anthropic,
	anthropic_end("Half", "model_context_window_exceeded"),
	Failure::ModelContextWindowExceeded
)]
#[case::anthropic_refusal(Provider::Anthropic, anthropic_end("No", "refusal"), Failure::Refused)]
#[case::google_limit(
	Provider::Google,
	google_end("Half", "MAX_TOKENS"),
	Failure::OutputTruncated
)]
#[case::google_refusal(Provider::Google, google_end("No", "SAFETY"), Failure::Refused)]
#[case::google_blocked_prompt(
	Provider::Google,
	events(&[json!({"promptFeedback":{"blockReason":"SAFETY"},"usageMetadata":{"promptTokenCount":10,"candidatesTokenCount":7}})]),
	Failure::Refused
)]
#[tokio::test]
async fn a_turn_that_ended_early_keeps_its_usage_and_none_of_its_calls(
	#[case] provider: Provider,
	#[case] reply: Response,
	#[case] expected: Failure,
) {
	let server = Server::start(vec![reply]).await;
	let error = infer(provider, "fixture", &server, request(vec![]), &NoProgress)
		.await
		.unwrap_err();
	let Error::TerminalResponse(failure, response) = error else {
		panic!("{error:?}")
	};
	assert_eq!(failure, expected);
	assert_eq!((response.input_tokens, response.output_tokens), (10, 7));
	assert!(response.tool_calls.is_empty());
	assert_eq!(response.text.is_empty(), expected == Failure::Refused);
}

#[rstest::rstest]
#[case::anthropic(
	Provider::Anthropic,
	events(&[json!({"type":"message_start","message":{"id":"msg_1","usage":{"input_tokens":1}}})])
)]
#[case::google(
	Provider::Google,
	events(&[json!({"candidates":[{"content":{"parts":[{"text":"Half"}]}}]})])
)]
#[case::no_stream(Provider::Google, Json(json!({"candidates":[]})).into_response())]
#[case::unknown_end(
	Provider::Anthropic,
	anthropic_end("Done", "schema_enforcement_failed")
)]
#[tokio::test]
async fn a_stream_that_breaks_the_api_of_its_provider_is_no_answer(
	#[case] provider: Provider,
	#[case] reply: Response,
) {
	let server = Server::start(vec![reply]).await;
	let error = infer(provider, "fixture", &server, request(vec![]), &NoProgress)
		.await
		.unwrap_err();
	assert!(matches!(error, Error::Upstream { .. }), "{error:?}");
}

#[rstest::rstest]
#[case::anthropic_key(
	Provider::Anthropic,
	(StatusCode::UNAUTHORIZED, Json(json!({"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"}}))).into_response(),
	401
)]
#[case::anthropic_model(
	Provider::Anthropic,
	(StatusCode::NOT_FOUND, Json(json!({"type":"error","error":{"type":"not_found_error","message":"model: fixture"}}))).into_response(),
	404
)]
#[case::anthropic_stream(
	Provider::Anthropic,
	events(&[json!({"type":"error","error":{"type":"permission_error","message":"not allowed"}})]),
	403
)]
// As the API answered on 2026-12-31: a wrong key has no status of its own there.
#[case::google_key(
	Provider::Google,
	(StatusCode::BAD_REQUEST, Json(json!({"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"API_KEY_INVALID","domain":"googleapis.com","metadata":{"service":"generativelanguage.googleapis.com"}}]}}))).into_response(),
	401
)]
#[case::google_request(
	Provider::Google,
	(StatusCode::BAD_REQUEST, Json(json!({"error":{"code":400,"message":"Unknown name","status":"INVALID_ARGUMENT","details":[]}}))).into_response(),
	400
)]
#[case::google_stream(
	Provider::Google,
	events(&[json!({"error":{"code":503,"message":"overloaded","status":"UNAVAILABLE"}})]),
	503
)]
#[tokio::test]
async fn a_refusal_of_the_provider_keeps_its_status(
	#[case] provider: Provider,
	#[case] reply: Response,
	#[case] expected: u16,
) {
	let server = Server::start(vec![reply]).await;
	let error = infer(provider, "fixture", &server, request(vec![]), &NoProgress)
		.await
		.unwrap_err();
	assert!(
		matches!(&error, Error::ProviderRejected { status, .. } if *status == expected),
		"{error:?}"
	);
	assert!(!format!("{error:?}").contains(KEY));
}

#[rstest::rstest]
#[case::anthropic_stream(
	Provider::Anthropic,
	events(&[json!({"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}})]),
	529
)]
#[case::google(
	Provider::Google,
	(StatusCode::TOO_MANY_REQUESTS, Json(json!({"error":{"code":429,"message":"quota","status":"RESOURCE_EXHAUSTED"}}))).into_response(),
	429
)]
#[tokio::test]
async fn a_provider_without_room_is_a_throttle(
	#[case] provider: Provider,
	#[case] reply: Response,
	#[case] expected: u16,
) {
	let server = Server::start(vec![reply]).await;
	let error = infer(provider, "fixture", &server, request(vec![]), &NoProgress)
		.await
		.unwrap_err();
	let Error::Port(error) = error else {
		panic!("{error:?}")
	};
	let throttle = error
		.downcast_ref::<aidash_application::recovery::ProviderThrottle>()
		.unwrap();
	assert_eq!(throttle.status, expected);
}

#[tokio::test]
async fn an_overlong_request_names_the_window() {
	for (provider, message) in [
		(
			Provider::Anthropic,
			"input length and `max_tokens` exceed context limit: 990000 + 20000 > 1000000",
		),
		(
			Provider::Google,
			"The input token count (1200000) exceeds the maximum number of tokens allowed (1048576).",
		),
	] {
		let server = Server::start(vec![
			(
				StatusCode::BAD_REQUEST,
				Json(
					json!({"error":{"code":400,"type":"invalid_request_error","message":message}}),
				),
			)
				.into_response(),
		])
		.await;
		let error = infer(provider, "fixture", &server, request(vec![]), &NoProgress)
			.await
			.unwrap_err();
		assert!(
			matches!(error, Error::ContextOverflow),
			"{provider:?}: {error:?}"
		);
	}
}

/// The body that the adapter would send, without a call.
fn body(provider: Provider, model: &str, request: &ModelRequest, salt: Option<&str>) -> Value {
	let body = adapter(provider, model, "http://127.0.0.1:1")
		.body(request, salt, None, &NoProgress)
		.unwrap();
	let [WireSegment::Bytes(bytes)] = body.segments.as_slice() else {
		panic!("a request without media is one piece");
	};
	serde_json::from_slice(bytes).unwrap()
}

#[test]
fn a_salt_leads_and_a_schema_binds_the_answer() {
	let mut request = request(vec![]);
	request.tools.clear();
	request.response_format = Some(SummaryContent::response_format());
	request.max_output_tokens = None;
	let anthropic = body(
		Provider::Anthropic,
		"claude-opus-5-6",
		&request,
		Some("salt\n"),
	);
	assert_eq!(anthropic["system"][0]["text"], "salt\nBe precise.");
	assert_eq!(anthropic["output_config"]["format"]["type"], "json_schema");
	assert!(anthropic["output_config"]["format"]["schema"].is_object());
	assert_eq!(anthropic["max_tokens"], 16_384);
	assert!(anthropic.get("tools").is_none());
	let google = body(Provider::Google, "gemini-4-neon", &request, Some("salt\n"));
	assert_eq!(
		google["systemInstruction"]["parts"][0]["text"],
		"salt\nBe precise."
	);
	assert_eq!(
		google["generationConfig"]["responseMimeType"],
		"application/json"
	);
	assert!(google["generationConfig"]["responseJsonSchema"].is_object());
}

#[test]
fn only_anthropic_takes_cache_marks_and_the_old_models_no_thinking() {
	let mut marked = request(vec![]);
	marked.cache_breakpoints = true;
	let anthropic = body(Provider::Anthropic, "claude-haiku-4-5", &marked, None);
	assert!(
		anthropic
			.to_string()
			.contains(r#""cache_control":{"type":"ephemeral""#)
	);
	assert!(anthropic.get("thinking").is_none());
	assert!(
		adapter(Provider::Anthropic, "claude-opus-5-6", "")
			.check(&marked)
			.is_ok()
	);
	for (provider, model) in [
		(Provider::Google, "gemini-4-neon"),
		(Provider::Openai, "gpt-6.3-astra"),
	] {
		assert!(adapter(provider, model, "").check(&marked).is_err());
	}
	let mut picture = request(vec![]);
	picture.content_parts = vec![ContentPart::Image {
		media_type: "image/png".into(),
		bytes: vec![1],
	}];
	assert!(
		adapter(Provider::Anthropic, "claude-opus-5-6", "")
			.check(&picture)
			.is_err()
	);
}

fn message(text: &str, calls: &[(&str, &str)], reasoning: Option<&[Value]>) -> Value {
	let mut message = json!({
		"role": "assistant",
		"content": text,
		"tool_calls": calls.iter().map(|(id, arguments)| json!({
			"id": id, "type": "function", "function": {"name": "search", "arguments": arguments}
		})).collect::<Vec<_>>(),
	});
	if let Some(details) = reasoning {
		message["reasoning_details"] = json!(details);
	}
	message
}

/// What Aidash withheld from its history does not come back out of a record.
#[test]
fn a_record_holds_marks_and_never_the_words_or_arguments() {
	use turn::Part;
	let call = |id: &str| {
		ToolCall::from_provider_text(id.into(), "search".into(), r#"{"q":"private-argument"}"#)
	};
	let parts = vec![
		Part::Text("private ".into(), Some("sig-a".into())),
		Part::Call(call("one"), Some("sig-b".into())),
		Part::Text("words".into(), None),
		Part::Call(call("two"), None),
	];
	let Some(aidash_domain::provider::reasoning::Reasoning::ChatDetails { details }) =
		turn::record(&parts)
	else {
		panic!("a signed turn has a record")
	};
	let record = json!(details).to_string();
	for held in ["private", "words", "argument"] {
		assert!(!record.contains(held), "{record}");
	}
	let calls = [
		("one", r#"{"q":"private-argument"}"#),
		("two", r#"{"q":"private-argument"}"#),
	];
	assert_eq!(
		turn::parts(&message("private words", &calls, Some(&details))),
		parts
	);
	// Another text takes the place of the old one whole, and a call that is
	// gone stays gone.
	assert_eq!(
		turn::parts(&message("[withheld]", &calls[..1], Some(&details))),
		[
			Part::Text("[withheld]".into(), Some("sig-a".into())),
			Part::Call(call("one"), Some("sig-b".into())),
		]
	);
	// Without a record, the text comes before the calls.
	assert_eq!(
		turn::parts(&message("private words", &calls, None)),
		[
			Part::Text("private words".into(), None),
			Part::Call(call("one"), None),
			Part::Call(call("two"), None),
		]
	);
	// Nothing to give back needs no record.
	assert!(turn::record(&[Part::Text("plain".into(), None)]).is_none());
}

/// Google refuses the first call of a step that carries no signature at all.
#[test]
fn a_call_without_its_signature_says_so_to_google() {
	let history = vec![
		NativeMessage::Assistant {
			text: None,
			tool_calls: vec![ToolCall {
				id: "call-a".into(),
				name: "search".into(),
				arguments: json!({"q":"first"}),
			}],
			reasoning: None,
		},
		NativeMessage::Tool {
			media: Vec::new(),
			tool_call_id: "call-a".into(),
			envelope: envelope(NativeSource::Tool, json!({"found":"first"})),
		},
	];
	let body = body(Provider::Google, "gemini-4-neon", &request(history), None);
	let turn = body["contents"]
		.as_array()
		.unwrap()
		.iter()
		.find(|content| content["role"] == "model")
		.unwrap();
	assert_eq!(
		turn["parts"][0]["thoughtSignature"],
		"skip_thought_signature_validator"
	);
}

/// Events reach the reader in chunks that end anywhere.
#[test]
fn events_may_cross_the_chunks_of_their_stream() {
	let stream = concat!(
		"\u{feff}: a comment\r\n\r\n",
		"event: message_start\r\ndata: {\"type\":\"message_start\",\r\n",
		"data: \"message\":{\"usage\":{\"input_tokens\":3}}}\r\n\r\n",
		"data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
		"data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"héllo\"}}\n\n",
		"data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
		"data: {\"type\":\"message_stop\"}\n\n",
	);
	for size in [1, 2, 7, stream.len()] {
		let mut reply = anthropic::Reply::new(&NoProgress, MAX_RESPONSE_BYTES);
		let mut lines = events::Lines::new(MAX_RESPONSE_BYTES);
		for chunk in stream.as_bytes().chunks(size) {
			lines.push(chunk, &mut reply).unwrap();
		}
		let response = events::Assemble::finish(reply).unwrap();
		assert_eq!(response.text, "héllo", "{size}");
		assert_eq!((response.input_tokens, response.output_tokens), (3, 2));
	}
	let mut reply = anthropic::Reply::new(&NoProgress, 64);
	assert!(
		events::Lines::new(64)
			.push(&[b'x'; 65], &mut reply)
			.is_err()
	);
}

/// Behind a broker the key never comes here. The token of the call goes in its own header, and the
/// headers of the provider's key stay empty for the broker to fill.
#[rstest::rstest]
#[case(Provider::Anthropic, "claude-opus-5-6", "/base/messages")]
#[case(
	Provider::Google,
	"gemini-4-neon",
	"/base/models/gemini-4-neon:streamGenerateContent"
)]
#[case(Provider::Openai, "gpt-6.3-astra", "/base/responses")]
#[tokio::test]
async fn a_forwarded_call_carries_its_token_and_no_key(
	#[case] provider: Provider,
	#[case] model: &str,
	#[case] path: &str,
) {
	let refusal = |status: StatusCode, broker: Option<&'static str>| {
		let mut response = (status, Json(json!({"error": {"message": "no"}}))).into_response();
		if let Some(code) = broker {
			let code = header::HeaderValue::from_static(code);
			response.headers_mut().insert("x-aidash-broker-error", code);
		}
		response
	};
	let server = Server::start(vec![
		refusal(StatusCode::UNAUTHORIZED, None),
		refusal(StatusCode::UNAUTHORIZED, Some("broker_rejected")),
		refusal(StatusCode::NOT_FOUND, Some("secret_unavailable")),
		refusal(StatusCode::FORBIDDEN, Some("secret_destination_refused")),
		refusal(StatusCode::TOO_MANY_REQUESTS, Some("rate_limited")),
		refusal(StatusCode::BAD_GATEWAY, Some("upstream_unreachable")),
		refusal(StatusCode::SERVICE_UNAVAILABLE, Some("broker_unavailable")),
	])
	.await;
	let mut adapter = adapter(provider, model, &server.url);
	adapter.access = Arc::new(FakeAccess {
		url: server.url.clone(),
		is_forwarded: true,
	});
	let mut ends = Vec::new();
	for _ in 0..7 {
		let end = OutsideTx::test_root(async |outside| {
			adapter.infer(outside, request(vec![]), &NoProgress).await
		})
		.await;
		ends.push(end.unwrap_err());
	}
	// Only the provider's own answer says that it does not know the key.
	assert!(ends[0].refuses_the_key(), "{}", ends[0]);
	for end in &ends[1..] {
		assert!(!end.refuses_the_key(), "{end}");
	}
	assert!(matches!(ends[1], Error::BrokerRejected { .. }));
	assert!(
		matches!(&ends[2], Error::ProviderUnbound { provider: unbound } if unbound == provider.id())
	);
	assert!(matches!(ends[3], Error::Invalid(_)));
	for outage in &ends[4..] {
		assert!(outage.is_external(), "{outage}");
	}
	for seen in server.seen.lock().unwrap().iter() {
		assert_eq!(seen.uri.path(), path);
		assert_eq!(seen.headers[SECRET_CALL], KEY);
		for name in ["authorization", "x-api-key", "x-goog-api-key"] {
			assert!(!seen.headers.contains_key(name), "{name}");
		}
	}
}

/// A direct answer cannot pass for one of a broker.
#[tokio::test]
async fn a_provider_cannot_speak_for_a_broker_that_is_not_there() {
	let mut response = StatusCode::UNAUTHORIZED.into_response();
	response.headers_mut().insert(
		"x-aidash-broker-error",
		header::HeaderValue::from_static("rate_limited"),
	);
	let server = Server::start(vec![response]).await;
	let end = infer(
		Provider::Anthropic,
		"claude-opus-5-6",
		&server,
		request(vec![]),
		&NoProgress,
	)
	.await
	.unwrap_err();
	assert!(end.refuses_the_key(), "{end}");
}
