use super::*;
use aidash_application::{OutsideTx, provider_access::Access};
use aidash_domain::{
	agent_plugin::interaction::SamplingMessage,
	projection::native::{Envelope, NativeContext, NativeMessage, Source as NativeSource, Trust},
	provider::{ModelContext, SamplingContext},
};
use axum::{
	Json, Router,
	http::{HeaderMap, StatusCode, header},
	response::IntoResponse,
	routing::post,
};
use std::sync::Mutex;

mod plan_streams;

#[derive(Default)]
struct Recorder(Mutex<Vec<InferenceProgress>>);
impl InferenceProgressSink for Recorder {
	fn offer(&self, progress: InferenceProgress) {
		self.0.lock().unwrap().push(progress);
	}
}

fn config() -> ModelConfig {
	serde_json::from_value(json!({
		"provider":"chatgpt","model_id":"gpt-6.3-astra","endpoint":"https://api.openai.com/v1",
		"plan_connection":"chatgpt","context_window":128000,"provider_max_output_tokens":16384,
		"modalities":["text","image"],"cost":{},"reasoning_effort":"high"
	}))
	.unwrap()
}
fn request() -> ModelRequest {
	ModelRequest {
		instructions: "Be precise.".into(),
		context: json!({"task":"summarize"}).into(),
		tools: vec![aidash_domain::provider::ToolSpec {
			name: "search".into(),
			description: "Search the thread".into(),
			parameters: json!({"type":"object","properties":{"q":{"type":"string"}}}),
		}],
		max_output_tokens: Some(4096),
		..Default::default()
	}
}

/// The plan body's history after the leading instructions message, which
/// replaces top-level `instructions` (#1188).
fn plan_history(body: &Value) -> &[Value] {
	let input = body["input"].as_array().unwrap();
	assert_eq!(input[0]["role"], "developer");
	assert_eq!(body["instructions"], "");
	&input[1..]
}

#[rstest::rstest]
#[case("none", json!({"enabled": false}))]
#[case("medium", json!({"effort": "medium"}))]
fn openrouter_responses_reasoning_request_shape(#[case] effort: &str, #[case] expected: Value) {
	let mut config = config();
	config.reasoning_effort = serde_json::from_value(json!(effort)).unwrap();
	let body = openrouter_request_body(&config, &request(), None, None, vec![], Default::default())
		.unwrap();
	assert_eq!(body["reasoning"], expected);
}
fn sse(events: &[Value]) -> String {
	events
		.iter()
		.map(|event| {
			format!(
				"event: {}\ndata: {event}\n\n",
				event["type"].as_str().unwrap()
			)
		})
		.collect()
}
fn assemble(stream: &str) -> (Result<ModelResponse>, Vec<InferenceProgress>) {
	let recorder = Recorder::default();
	let mut assembler = Assembler::new(&recorder, MAX_RESPONSE_BYTES, ResponsesRoute::Plan);
	// Deliver in small chunks to exercise line framing across chunk edges.
	for chunk in stream.as_bytes().chunks(7) {
		if assembler.done() {
			break;
		}
		if let Err(error) = assembler.push(chunk) {
			return (Err(error), recorder.0.into_inner().unwrap());
		}
	}
	let result = assembler.finish();
	(result, recorder.0.into_inner().unwrap())
}
fn completed_event(output: Value) -> Value {
	json!({"type":"response.completed","response":{
		"status":"completed","output":output,
		"usage":{"input_tokens":1200,"input_tokens_details":{"cached_tokens":800},"output_tokens":90,"output_tokens_details":{"reasoning_tokens":40}}
	}})
}

#[test]
fn plan_keeps_its_request_bytes_and_ignores_openrouter_only_events_and_usage() {
	let body = request_body(&config(), &request(), Some("salt-line\n"), None).unwrap();
	assert_eq!(
		body.to_string(),
		r#"{"include":["reasoning.encrypted_content"],"input":[{"content":[{"text":"salt-line\nBe precise.","type":"input_text"}],"role":"developer"},{"content":[{"text":"{\"task\":\"summarize\"}","type":"input_text"}],"role":"user"}],"instructions":"","max_output_tokens":4096,"model":"gpt-6.3-astra","reasoning":{"effort":"high"},"store":false,"stream":true,"tools":[{"description":"Tools of this Aidash agent.","name":"aidash","tools":[{"description":"Search the thread","name":"search","parameters":{"properties":{"q":{"type":"string"}},"type":"object"},"strict":false,"type":"function"}],"type":"namespace"}]}"#
	);
	let mut terminal = completed_event(
		json!([{"type":"message","content":[{"type":"output_text","text":"complete"}]}]),
	);
	terminal["response"]["usage"]["input_tokens_details"]["cache_write_tokens"] = json!(10);
	terminal["response"]["usage"]["cost"] = json!(0.1);
	let mut router_done = terminal.clone();
	router_done["type"] = json!("response.done");
	router_done["response"]["output"][0]["content"][0]["text"] = json!("early");
	let (result, progress) = assemble(&sse(&[
		json!({"type":"response.content_part.delta","delta":"early"}),
		router_done,
		terminal,
	]));
	let result = result.unwrap();
	assert_eq!(result.text, "complete");
	assert_eq!(result.reported.cache_write_tokens, None);
	assert_eq!(result.reported.cost, None);
	assert!(progress.is_empty());
}

/// With neither a salt nor instructions there is nothing to lead with: the
/// body adds no empty developer message and still sends `instructions` empty.
#[test]
fn plan_requests_without_instructions_add_no_developer_message() {
	let mut request = request();
	request.instructions.clear();
	let body = request_body(&config(), &request, None, None).unwrap();
	assert_eq!(body["instructions"], "");
	let input = body["input"].as_array().unwrap();
	assert_eq!(input.len(), 1);
	assert_eq!(input[0]["role"], "user");
}

#[test]
fn requests_carry_the_projected_context_without_server_state() {
	let mut request = request();
	request.content_parts = vec![ContentPart::Image {
		media_type: "image/png".into(),
		bytes: vec![1, 2, 3],
	}];
	request.response_format =
		Some(aidash_domain::context::summary::SummaryContent::response_format());
	let body = request_body(&config(), &request, Some("salt-line\n"), None).unwrap();
	assert_eq!(body["model"], "gpt-6.3-astra");
	// The salt line starts the first input item, not top-level `instructions`,
	// which GPT-6.2+ would place after the conversation (#1188).
	assert_eq!(body["instructions"], "");
	assert_eq!(
		body["input"][0],
		json!({"role":"developer","content":[{"type":"input_text","text":"salt-line\nBe precise."}]})
	);
	// Plan usage requires both, on every request.
	assert_eq!(body["store"], false);
	assert_eq!(body["stream"], true);
	let content = body["input"][1]["content"].as_array().unwrap();
	assert_eq!(body["input"][1]["role"], "user");
	assert_eq!(content[0]["type"], "input_text");
	assert_eq!(content[0]["text"], json!({"task":"summarize"}).to_string());
	assert_eq!(content[1]["type"], "input_image");
	assert!(
		content[1]["image_url"]
			.as_str()
			.unwrap()
			.starts_with("data:image/png;base64,")
	);
	// Plan usage accepts function tools only inside a namespace. A call may leave
	// `q` out, so the definition refuses strict mode (#2702).
	assert_eq!(
		body["tools"],
		json!([{"type":"namespace","name":"aidash","description":"Tools of this Aidash agent.","tools":[{"type":"function","name":"search","description":"Search the thread","parameters":{"type":"object","properties":{"q":{"type":"string"}}},"strict":false}]}])
	);
	assert_eq!(body["text"]["format"]["type"], "json_schema");
	assert_eq!(body["text"]["format"]["name"], "execution_summary");
	assert_eq!(body["text"]["format"]["strict"], true);
	assert!(body["text"]["format"]["schema"].is_object());
	assert_eq!(body["reasoning"], json!({"effort":"high"}));
	assert_eq!(body["max_output_tokens"], json!(request.max_output_tokens));
	for absent in [
		"temperature",
		"top_p",
		"previous_response_id",
		"provider",
		"messages",
	] {
		assert!(body.get(absent).is_none(), "{absent}");
	}
}

#[rstest::rstest]
#[case::sampling(
	ModelContext::Sampling(SamplingContext { sampling_messages: vec![
		SamplingMessage { role: "assistant".into(), text: "Earlier answer".into() },
		SamplingMessage { role: "user".into(), text: "Server follow-up".into() },
		SamplingMessage { role: "assistant".into(), text: "Server supplied draft".into() },
	] }),
	json!([{"role":"assistant","content":[{"type":"input_text","text":"Earlier answer"}]},{"role":"user","content":[{"type":"input_text","text":"Server follow-up"}]},{"role":"assistant","content":[{"type":"input_text","text":"Server supplied draft"}]}])
)]
fn request_contexts_preserve_all_content_and_message_roles(
	#[case] context: ModelContext,
	#[case] expected: Value,
) {
	let mut request = request();
	request.context = context;
	request.tools.clear();
	let body = request_body(&config(), &request, None, None).unwrap();
	assert_eq!(Value::Array(plan_history(&body).to_vec()), expected);
	assert_eq!(
		body["input"][0]["content"],
		json!([{"type":"input_text","text":"Be precise."}])
	);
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

fn native_request() -> ModelRequest {
	ModelRequest {
		context: ModelContext::Native(NativeContext {
			revision: Default::default(),
			run_message_summary: None,
			standalone: false,
			attachments: vec![envelope(NativeSource::Task, json!("original task"))],
			history: vec![],
			volatile: json!({"step":1}).to_string(),
			harness: None,
		}),
		..request()
	}
}

#[test]
fn native_requests_preserve_all_messages_calls_results_and_media_in_order() {
	let mut request = native_request();
	let ModelContext::Native(native) = &mut request.context else {
		unreachable!()
	};
	native.history = vec![
		NativeMessage::Assistant {
			text: Some("Looking up both sources.".into()),
			tool_calls: vec![
				ToolCall {
					id: "call-a".into(),
					name: "search".into(),
					arguments: json!({"q":"first"}),
				},
				ToolCall {
					id: "call-b".into(),
					name: "search".into(),
					arguments: json!({"q":"second"}),
				},
			],
			reasoning: None,
		},
		NativeMessage::Tool {
			media: Vec::new(),
			tool_call_id: "call-a".into(),
			envelope: envelope(NativeSource::Tool, json!({"found":"first"})),
		},
		NativeMessage::Tool {
			media: Vec::new(),
			tool_call_id: "call-b".into(),
			envelope: envelope(NativeSource::Tool, json!({"found":"second"})),
		},
		NativeMessage::Human {
			request: envelope(NativeSource::HumanRequest, json!("Proceed?")),
			response: json!("yes"),
		},
		NativeMessage::Assistant {
			text: Some("Continuing after approval.".into()),
			tool_calls: vec![],
			reasoning: None,
		},
		NativeMessage::Data {
			media: Vec::new(),
			envelope: envelope(NativeSource::ModelMediaObservation, json!("observed image")),
		},
	];
	request.content_parts = vec![ContentPart::Image {
		media_type: "image/png".into(),
		bytes: b"\x89PNG\r\n\x1a\n".to_vec(),
	}];
	request.validate().unwrap();
	let body = request_body(&config(), &request, Some("salt-line\n"), None).unwrap();
	assert_eq!(
		body["input"][0]["content"][0]["text"],
		"salt-line\nBe precise."
	);
	assert_eq!(body["store"], false);
	assert_eq!(body["stream"], true);
	let input = plan_history(&body);
	assert_eq!(input.len(), 10);
	let data = |index: usize| {
		serde_json::from_str::<Value>(input[index]["content"][0]["text"].as_str().unwrap()).unwrap()
	};
	assert_eq!(input[0]["role"], "user");
	assert_eq!(data(0)["content"], "original task");
	assert_eq!(data(0)["trust"], "data");
	assert_eq!(
		input[1],
		json!({"role":"assistant","content":[{"type":"input_text","text":"Looking up both sources."}]})
	);
	for (index, call_id, arguments) in [
		(2, "call-a", r#"{"q":"first"}"#),
		(3, "call-b", r#"{"q":"second"}"#),
	] {
		assert_eq!(
			input[index],
			json!({"type":"function_call","call_id":call_id,"namespace":"aidash","name":"search","arguments":arguments})
		);
	}
	for (index, call_id, found) in [(4, "call-a", "first"), (5, "call-b", "second")] {
		assert_eq!(input[index]["type"], "function_call_output");
		assert_eq!(input[index]["call_id"], call_id);
		let output: Value = serde_json::from_str(input[index]["output"].as_str().unwrap()).unwrap();
		assert_eq!(output["content"]["found"], found);
		assert_eq!(output["trust"], "data");
	}
	assert_eq!(input[6]["role"], "user");
	assert_eq!(data(6)["response"], "yes");
	assert_eq!(data(6)["in_reply_to"]["source"], "human_request");
	assert_eq!(
		input[7],
		json!({"role":"assistant","content":[{"type":"input_text","text":"Continuing after approval."}]})
	);
	assert_eq!(data(8)["source"], "model_media_observation");
	assert_eq!(data(9)["content"], json!({"step":1}));
	assert_eq!(
		input[9]["content"][1],
		json!({"type":"input_image","image_url":"data:image/png;base64,iVBORw0KGgo="})
	);
	assert!(body.get("previous_response_id").is_none());
	assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
	assert!(input.iter().all(|item| item["type"] != "reasoning"));
}

/// Under `store: false` a reasoning item without encrypted content names an
/// ID the provider never stored, so the plan body leaves it out and keeps the
/// encrypted one and the turn's output in order (#942).
#[test]
fn plan_requests_replay_only_reasoning_with_encrypted_content() {
	// Arrange
	let mut request = native_request();
	let ModelContext::Native(native) = &mut request.context else {
		unreachable!()
	};
	let encrypted =
		json!({"type":"reasoning","id":"rs_2","encrypted_content":"opaque","summary":[]});
	native.history = vec![
		NativeMessage::Assistant {
			text: Some("Looking it up.".into()),
			tool_calls: vec![ToolCall {
				id: "call-a".into(),
				name: "search".into(),
				arguments: json!({"q":"first"}),
			}],
			reasoning: Some(aidash_domain::provider::reasoning::Reasoning::Responses {
				items: vec![
					json!({"type":"reasoning","id":"rs_1","summary":[]}),
					encrypted.clone(),
					json!({"type":"reasoning","id":"rs_3","encrypted_content":"","summary":[]}),
				],
			}),
		},
		NativeMessage::Tool {
			media: Vec::new(),
			tool_call_id: "call-a".into(),
			envelope: envelope(NativeSource::Tool, json!({"found":"first"})),
		},
	];
	request.validate().unwrap();
	// Act
	let body = request_body(&config(), &request, None, None).unwrap();
	// Assert
	let input = plan_history(&body);
	let kinds = input
		.iter()
		.map(|item| item["type"].as_str().or(item["role"].as_str()).unwrap())
		.collect::<Vec<_>>();
	assert_eq!(
		kinds,
		[
			"user",
			"reasoning",
			"assistant",
			"function_call",
			"function_call_output",
			"user"
		]
	);
	assert_eq!(input[1], encrypted);
	// The OpenRouter body still resends what the route returned.
	let openrouter =
		openrouter_request_body(&config(), &request, None, None, vec![], Default::default())
			.unwrap();
	assert_eq!(
		openrouter["input"]
			.as_array()
			.unwrap()
			.iter()
			.filter(|item| item["type"] == "reasoning")
			.count(),
		3
	);
}

/// The plan body asks for encrypted reasoning whenever reasoning is passed
/// back, and not when the model turns passback off (#942).
#[test]
fn plan_requests_ask_for_encrypted_reasoning_only_with_passback() {
	let body = request_body(&config(), &request(), None, None).unwrap();
	assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
	let mut off = config();
	off.reasoning_passback = Some(false);
	let body = request_body(&off, &request(), None, None).unwrap();
	assert!(body.get("include").is_none());
	// OpenRouter is stateless and never sends it.
	let body = openrouter_request_body(
		&config(),
		&request(),
		None,
		None,
		vec![],
		Default::default(),
	)
	.unwrap();
	assert!(body.get("include").is_none());
}

/// Breakpoints are an OpenRouter control; the plan route never sends them.
#[tokio::test]
async fn a_plan_refuses_cache_breakpoints_before_resolving_access() {
	let (provider, access) = provider("http://127.0.0.1:9", false);
	let request = ModelRequest {
		cache_breakpoints: true,
		..native_request()
	};
	let error =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| provider.infer(outside, request, &Recorder::default()).await,
		))
		.await
		.unwrap_err();
	assert!(
		matches!(&error, Error::Invalid(message) if message.contains("does not accept cache breakpoints")),
		"{error:?}"
	);
	assert!(access.reports.lock().unwrap().is_empty());
}

#[test]
fn audio_input_is_refused_before_any_request() {
	for mut request in [request(), native_request()] {
		request.content_parts = vec![ContentPart::Audio {
			format: "wav".into(),
			bytes: vec![0; 4],
		}];
		assert!(matches!(
			request_body(&config(), &request, None, None),
			Err(Error::Plan(Failure::Unsupported(
				aidash_domain::plan_connections::Unsupported::Input
			)))
		));
	}
}

#[test]
fn completed_streams_yield_text_tool_calls_and_usage_without_cost() {
	let stream = sse(&[
		json!({"type":"response.created","response":{"status":"in_progress"}}),
		json!({"type":"response.output_item.added","output_index":0,"item":{"type":"reasoning","id":"rs_1"}}),
		json!({"type":"response.output_text.delta","output_index":1,"delta":"Look"}),
		json!({"type":"response.output_text.delta","output_index":1,"delta":"ing."}),
		json!({"type":"response.output_item.added","output_index":2,"item":{"type":"function_call","call_id":"call_1","name":"search","arguments":""}}),
		json!({"type":"response.function_call_arguments.delta","output_index":2,"delta":"{\"q\":"}),
		json!({"type":"response.function_call_arguments.delta","output_index":2,"delta":"\"Rust\"}"}),
		completed_event(json!([
			{"type":"reasoning","id":"rs_1","summary":[]},
			{"type":"message","content":[{"type":"output_text","text":"Looking."}]},
			{"type":"function_call","call_id":"call_1","name":"search","arguments":"{\"q\":\"Rust\"}"}
		])),
	]);
	let (result, progress) = assemble(&stream);
	let result = result.unwrap();
	assert_eq!(result.text, "Looking.");
	assert_eq!(result.tool_calls.len(), 1);
	assert_eq!(result.tool_calls[0].id, "call_1");
	assert_eq!(result.tool_calls[0].arguments, json!({"q":"Rust"}));
	assert_eq!((result.input_tokens, result.output_tokens), (1200, 90));
	assert!(result.usage_complete);
	assert_eq!(result.reported.cache_read_tokens, Some(800));
	assert_eq!(result.reported.reasoning_tokens, Some(40));
	assert!(result.reported.cost.is_none());
	assert!(result.reported.cache_write_tokens.is_none());
	// Progress carries text and call identity and size, never argument text.
	assert!(progress.contains(&InferenceProgress::Text {
		text: "Look".into()
	}));
	assert!(progress.contains(&InferenceProgress::ToolCall {
		index: 2,
		id: Some("call_1".into()),
		name: Some("search".into()),
		argument_bytes: 12,
	}));
	assert!(!format!("{progress:?}").contains("Rust"));
}

#[rstest::rstest]
#[case::response_failed(json!({"type":"response.failed","response":{"status":"failed","error":{"code":"subscription_sharing_usage_limit_exceeded","message":"limit canary"}}}))]
#[case::nested_error(json!({"type":"error","error":{"code":"subscription_sharing_usage_limit_exceeded","message":"The ChatGPT user has reached their Subscription Sharing usage limit…"},"sequence_number":3}))]
#[case::flat_error(json!({"type":"error","code":"subscription_sharing_usage_limit_exceeded","message":"limit canary"}))]
#[case::flat_error_with_non_object_error(json!({"type":"error","code":"subscription_sharing_usage_limit_exceeded","message":"limit canary","error":"detail"}))]
fn usage_limits_after_the_stream_opened_keep_the_plan_failure(#[case] event: Value) {
	let stream = sse(&[
		json!({"type":"response.output_text.delta","output_index":0,"delta":"partial"}),
		event,
	]);
	let (result, _) = assemble(&stream);
	let error = result.unwrap_err();
	assert!(
		matches!(error, Error::Plan(Failure::UsageLimit)),
		"{error:?}"
	);
	assert!(
		error
			.to_string()
			.contains("https://chatgpt.com/settings/usage")
	);
	assert!(!error.to_string().contains("canary"));
}

/// Calls into the Aidash namespace map back to the Aidash tool names.
#[test]
fn namespaced_tool_calls_keep_the_aidash_tool_name() {
	let stream = sse(&[
		json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","call_id":"call_1","namespace":"aidash","name":"search","arguments":""}}),
		completed_event(json!([
			{"type":"function_call","call_id":"call_1","namespace":"aidash","name":"search","arguments":"{}"},
			{"type":"function_call","call_id":"call_2","name":"aidash.search","arguments":"{}"}
		])),
	]);
	let (result, _) = assemble(&stream);
	let names = result
		.unwrap()
		.tool_calls
		.into_iter()
		.map(|call| call.name)
		.collect::<Vec<_>>();
	assert_eq!(names, ["search", "search"]);
}

/// An overflow reported after the stream opened enters compact-and-retry
/// rather than a transient retry of the same request.
#[rstest::rstest]
#[case::failed_event(json!({"type":"response.failed","response":{"status":"failed","error":{"code":"context_length_exceeded","message":"too long"}}}))]
#[case::error_event(json!({"type":"error","code":"invalid_request_error","message":"This model's maximum context length is 128000 tokens"}))]
fn streamed_context_overflow_keeps_its_classification(#[case] event: Value) {
	let (result, _) = assemble(&sse(&[event]));
	assert!(matches!(result, Err(Error::ContextOverflow)), "{result:?}");
}

/// OpenRouter puts its canonical `error_type` on the failed Responses object
/// and collapses the native code, so the type alone decides the class.
#[rstest::rstest]
#[case::context("context_length_exceeded", Some(true))]
#[case::payload("payload_too_large", Some(false))]
#[case::other("server", None)]
fn openrouter_typed_responses_failures_need_no_provider_prose(
	#[case] kind: &str,
	#[case] overflow: Option<bool>,
) {
	let failed = json!({"status":"failed","error":{"code":"server_error","message":"Provider returned error"},"error_type":kind});
	let stream = sse(&[json!({"type":"response.failed","response":failed})]);
	let recorder = Recorder::default();
	let mut assembler = Assembler::new(&recorder, MAX_RESPONSE_BYTES, ResponsesRoute::OpenRouter);
	let streamed = assembler
		.push(stream.as_bytes())
		.and_then(|_| assembler.finish());
	let whole = parse_response(failed.to_string().as_bytes());
	for result in [streamed, whole] {
		match overflow {
			Some(true) => assert!(matches!(result, Err(Error::ContextOverflow)), "{result:?}"),
			Some(false) => assert!(
				matches!(result, Err(Error::ProviderInputTooLarge { .. })),
				"{result:?}"
			),
			None => assert!(
				!matches!(
					result,
					Err(Error::ContextOverflow | Error::ProviderInputTooLarge { .. })
				),
				"{result:?}"
			),
		}
	}
}

#[test]
fn unavailable_plan_usage_after_the_stream_opened_is_transient() {
	let stream = sse(&[
		json!({"type":"error","code":"subscription_sharing_usage_unavailable","message":"later"}),
	]);
	let (result, _) = assemble(&stream);
	assert!(matches!(result, Err(Error::Upstream(_))));
}

#[test]
fn truncated_and_filtered_responses_keep_their_usage() {
	for (reason, expected) in [
		("max_output_tokens", ContextFailure::OutputTruncated),
		("max_messages", ContextFailure::OutputTruncated),
		(
			"model_context_window_exceeded",
			ContextFailure::ModelContextWindowExceeded,
		),
		("content_filter", ContextFailure::Refused),
	] {
		let stream = sse(&[json!({"type":"response.incomplete","response":{
			"status":"incomplete","incomplete_details":{"reason":reason},
			"output":[{"type":"message","content":[{"type":"output_text","text":"Partial answer"}]},{"type":"function_call","call_id":"unfinished","name":"write","arguments":"{"}],
			"usage":{"input_tokens":10,"output_tokens":5}
		}})]);
		let (result, _) = assemble(&stream);
		match result {
			Err(Error::TerminalResponse(failure, usage)) => {
				assert_eq!(failure, expected);
				assert_eq!((usage.input_tokens, usage.output_tokens), (10, 5));
				assert_eq!(
					usage.text,
					if expected != ContextFailure::Refused {
						"Partial answer"
					} else {
						""
					}
				);
				assert!(usage.tool_calls.is_empty());
			}
			other => panic!("{reason}: {other:?}"),
		}
	}
}

#[test]
fn refusals_are_typed_and_never_yield_tool_calls() {
	let result = completed(
		&completed_event(json!([
			{"type":"message","content":[{"type":"refusal","refusal":"no"}]},
			{"type":"function_call","call_id":"call_1","name":"search","arguments":"{}"}
		]))["response"],
	);
	assert!(matches!(
		result,
		Err(Error::TerminalResponse(ContextFailure::Refused, _))
	));
}

#[test]
fn invalid_outputs_are_rejected_like_chat_completions() {
	for output in [
		json!([]),
		json!([{"type":"message","content":[{"type":"output_text","text":"  \n"}]}]),
		json!([
			{"type":"function_call","call_id":"a","name":"x","arguments":"{}"},
			{"type":"function_call","call_id":"a","name":"y","arguments":"{}"}
		]),
		json!([{"type":"function_call","name":"x","arguments":"{}"}]),
	] {
		assert!(
			completed(&completed_event(output.clone())["response"]).is_err(),
			"{output}"
		);
	}
}

/// Argument text that is not a JSON object is a Rejected Call, never a failed
/// model call; blank text is a call without arguments (#1193).
#[rstest::rstest]
#[case::not_an_object("[1]", Some("invalid arguments: expected a JSON object, got array"))]
#[case::not_json("{", Some("invalid arguments: not valid JSON ("))]
#[case::blank("", None)]
fn broken_arguments_are_rejected_calls(#[case] arguments: &str, #[case] error: Option<&str>) {
	let output = json!([{"type":"function_call","call_id":"a","name":"x","arguments":arguments}]);

	let completed = completed(&completed_event(output.clone())["response"]).unwrap();
	let (streamed, _) = assemble(&sse(&[completed_event(output)]));

	for response in [completed, streamed.unwrap()] {
		let call = &response.tool_calls[0];
		match error {
			Some(error) => {
				assert!(call.unparsed_arguments().unwrap().starts_with(error));
				assert_eq!(*call.model_arguments(), json!({}));
			}
			None => assert_eq!(call.arguments, json!({})),
		}
	}
}

#[test]
fn an_incomplete_response_with_broken_arguments_still_fails() {
	let mut event = completed_event(json!([
		{"type":"function_call","call_id":"a","name":"x","arguments":"{\"path\":"}
	]));
	event["response"]["status"] = json!("incomplete");
	assert!(completed(&event["response"]).is_err());
}

#[test]
fn streams_without_a_terminal_event_are_incomplete() {
	let stream = sse(&[json!({"type":"response.output_text.delta","output_index":0,"delta":"x"})]);
	let (result, _) = assemble(&stream);
	assert!(matches!(result, Err(Error::Upstream(_))));
}

#[test]
fn oversized_streams_are_refused() {
	let recorder = Recorder::default();
	let mut assembler = Assembler::new(&recorder, 64, ResponsesRoute::Plan);
	let event = json!({"type":"response.output_text.delta","delta":"x".repeat(80)});
	assert!(
		assembler
			.push(format!("data: {event}\n\n").as_bytes())
			.is_err()
	);
}

/// Function calls without an identity still cost their structure, so distinct
/// output indices cannot grow the call table without reaching the cap.
#[test]
fn anonymous_function_calls_count_against_the_output_limit() {
	let recorder = Recorder::default();
	let mut assembler = Assembler::new(&recorder, 1024, ResponsesRoute::Plan);
	let refused = (0..64).any(|index| {
		let event = json!({"type":"response.output_item.added","output_index":index,
			"item":{"type":"function_call"}});
		assembler
			.push(format!("data: {event}\n\n").as_bytes())
			.is_err()
	});
	assert!(refused);
}

/// Bytes of a data line still arriving keep the stream alive; comments do so
/// before output, while other fields do not.
#[test]
fn partial_data_lines_are_liveness() {
	let recorder = Recorder::default();
	let mut assembler = Assembler::new(&recorder, MAX_RESPONSE_BYTES, ResponsesRoute::Plan);
	assert!(assembler.push(b": keep-alive\n").unwrap());
	assert!(!assembler.push(b"event: response.completed\n").unwrap());
	assert!(assembler.push(b"data: {\"type\":\"response.").unwrap());
	assert!(assembler.push(b"completed\"").unwrap());
	let mut empty = Assembler::new(&recorder, MAX_RESPONSE_BYTES, ResponsesRoute::Plan);
	assert!(!empty.push(b"data:\n").unwrap());
}

#[test]
fn rejections_follow_the_plan_error_table() {
	let cases = [
		(
			429,
			json!({"error":{"code":"subscription_sharing_usage_limit_exceeded","message":"x"}}),
			"usage",
		),
		(401, json!({"detail":"not accepted"}), "refresh"),
		(
			403,
			json!({"error":{"code":"subscription_sharing_user_not_eligible"}}),
			"ineligible",
		),
		(
			503,
			json!({"detail":"direct routing unavailable"}),
			"transient",
		),
		(
			400,
			json!({"error":{"code":"context_length_exceeded","message":"too long"}}),
			"overflow",
		),
		(
			400,
			json!({"error":{"code":"subscription_sharing_unsupported_capability","param":"tools[0]"}}),
			"unsupported",
		),
	];
	for (status, body, expected) in cases {
		let rejection = plan_rejection(status, Some(&body));
		let matched = match expected {
			"usage" => matches!(rejection.error, Error::Plan(Failure::UsageLimit)),
			"refresh" => {
				rejection.disposition == Some(Disposition::RefreshThenReconnect)
					&& matches!(rejection.error, Error::Plan(Failure::NeedsReconnection))
			}
			"ineligible" => rejection.disposition == Some(Disposition::MarkIneligible),
			"transient" => matches!(rejection.error, Error::Upstream(_)),
			"overflow" => matches!(rejection.error, Error::ContextOverflow),
			"unsupported" => matches!(
				rejection.error,
				Error::Plan(Failure::Unsupported(
					aidash_domain::plan_connections::Unsupported::Tools
				))
			),
			_ => unreachable!(),
		};
		assert!(matched, "{status} {body}: {:?}", rejection.error);
	}
}

/// Hands out a bearer that changes after each forced refresh.
struct FakeAccess {
	endpoint: String,
	generation: Mutex<u32>,
	reports: Mutex<Vec<Disposition>>,
	refresh_succeeds: bool,
}
#[async_trait]
impl ProviderAccess for FakeAccess {
	async fn resolve(
		&self,
		_: &mut OutsideTx,
		context: &Context,
		endpoint: &str,
		source: &Source,
	) -> Result<Access> {
		assert_eq!(endpoint, "https://api.openai.com/v1");
		assert!(matches!(source, Source::Plan { provider } if provider == "chatgpt"));
		let inference = context.inference.as_ref().unwrap();
		assert_eq!(inference.model, "gpt-6.3-astra");
		let token = format!("access-{}", self.generation.lock().unwrap());
		Ok(Access::direct(self.endpoint.clone(), token.into()))
	}
	async fn check(&self, _: &mut OutsideTx, _: &Context, _: &str, _: &Source) -> Result<()> {
		unreachable!("inference never preflights a credential")
	}
	async fn plan_rejected(
		&self,
		_: &mut OutsideTx,
		_: &Context,
		disposition: Disposition,
	) -> Result<bool> {
		self.reports.lock().unwrap().push(disposition);
		if disposition == Disposition::RefreshThenReconnect && self.refresh_succeeds {
			*self.generation.lock().unwrap() += 1;
			return Ok(true);
		}
		Ok(false)
	}
}
struct Server(tokio::task::JoinHandle<()>);
impl Drop for Server {
	fn drop(&mut self) {
		self.0.abort();
	}
}
async fn serve(app: Router) -> (String, Server) {
	let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
	let url = format!("http://{}", listener.local_addr().unwrap());
	(
		url,
		Server(tokio::spawn(async move {
			axum::serve(listener, app).await.unwrap();
		})),
	)
}
fn provider(url: &str, refresh_succeeds: bool) -> (ResponsesProvider, Arc<FakeAccess>) {
	let access = Arc::new(FakeAccess {
		endpoint: url.to_owned(),
		generation: Mutex::new(0),
		reports: Mutex::new(Vec::new()),
		refresh_succeeds,
	});
	(
		ResponsesProvider {
			clients: crate::keyless::Clients::new(
				reqwest::Client::new(),
				std::time::Duration::from_secs(30),
				std::time::Duration::from_secs(5),
			)
			.unwrap(),
			config: config(),
			access: access.clone(),
			context: crate::inference::tests::run_context(
				uuid::Uuid::from_u128(1).into(),
				"gpt-6.3-astra",
			),
			cache_salt: None,
			media_opener: None,
		},
		access,
	)
}
fn stream_response(events: &[Value]) -> axum::response::Response {
	([(header::CONTENT_TYPE, "text/event-stream")], sse(events)).into_response()
}

fn personal_scope(tenant_id: aidash_domain::TenantId) -> aidash_domain::plan_connections::Scope {
	let owner = uuid::Uuid::new_v4().into();
	let tenant = aidash_application::test_support::tenant(
		tenant_id,
		aidash_domain::TenantKind::Personal,
		owner,
		chrono::Utc::now(),
	);
	aidash_domain::plan_connections::Scope::of(&tenant, owner).unwrap()
}

#[tokio::test]
async fn a_plan_requires_the_personal_owners_scope_and_this_runs_cache_authority() {
	let (mut plan, access) = provider("http://127.0.0.1:9", true);
	assert!(matches!(
		crate::inference::provider(
			plan.clients.clone(),
			plan.config.clone(),
			access.clone(),
			plan.context.clone()
		),
		Err(Error::Plan(Failure::PersonalTenantOnly))
	));
	assert!(matches!(
		crate::inference::plan_provider(
			plan.clients.clone(),
			plan.config.clone(),
			access.clone(),
			personal_scope(uuid::Uuid::new_v4().into()),
			plan.context.clone(),
			None,
			None
		),
		Err(Error::Plan(Failure::PersonalTenantOnly))
	));
	let mut other_workspace = plan.context.clone();
	other_workspace.workspace_id = Some(uuid::Uuid::new_v4().into());
	assert!(matches!(
		crate::inference::plan_provider(
			plan.clients.clone(),
			plan.config.clone(),
			access.clone(),
			personal_scope(other_workspace.tenant_id),
			other_workspace,
			None,
			None
		),
		Err(Error::Plan(Failure::PersonalTenantOnly))
	));
	let recorder = Recorder::default();
	let mut cross_run = request();
	cross_run.routing_run = Some(uuid::Uuid::new_v4());
	let mut cross_workspace = request();
	plan.cache_salt = Some(
		CacheSaltKeys::new(
			&[crate::inference::CacheSaltKey {
				version: 1,
				secret: "fixture".into(),
			}],
			1,
		)
		.unwrap(),
	);
	cross_workspace.cache_scope = Some(aidash_domain::projection::CacheScope {
		workspace_id: uuid::Uuid::new_v4().into(),
		key_version: 1,
	});
	for invalid in [cross_run, cross_workspace] {
		assert!(matches!(
			OutsideTx::test_root(async |outside| plan.infer(outside, invalid, &recorder).await)
				.await,
			Err(Error::ForbiddenBecause(
				aidash_domain::ForbiddenReason::WrongScope
			))
		));
	}
	plan.context.data_protection.forbid_plan_connections = true;
	assert!(matches!(
		OutsideTx::test_root(async |outside| plan.infer(outside, request(), &recorder).await).await,
		Err(Error::Domain(aidash_domain::Error::Invalid(_)))
	));
	plan.context.data_protection.forbid_plan_connections = false;
	plan.context.provider_credential_id = Some(uuid::Uuid::new_v4());
	assert!(matches!(
		OutsideTx::test_root(async |outside| plan.infer(outside, request(), &recorder).await).await,
		Err(Error::Plan(Failure::PersonalTenantOnly))
	));
	assert!(access.reports.lock().unwrap().is_empty());
}

#[rstest::rstest]
#[case::typed(true, false)]
#[case::untyped(false, false)]
#[case::configurator_in_no_workspace(true, true)]
#[tokio::test]
async fn plan_calls_stream_from_the_responses_endpoint_with_the_plan_bearer(
	#[case] with_content_type: bool,
	#[case] configurator: bool,
) {
	let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
	let history = seen.clone();
	let app = Router::new().route(
		"/responses",
		post(move |headers: HeaderMap, Json(body): Json<Value>| {
			let history = history.clone();
			async move {
				let bearer = headers[header::AUTHORIZATION].to_str().unwrap().to_owned();
				history.lock().unwrap().push((bearer, body));
				let mut response = stream_response(&[completed_event(json!([
					{"type":"message","content":[{"type":"output_text","text":"done"}]}
				]))]);
				if !with_content_type {
					response.headers_mut().remove(header::CONTENT_TYPE);
				}
				response
			}
		}),
	);
	let (url, _server) = serve(app).await;
	let (mut plan, access) = provider(&url, true);
	if configurator {
		plan.context.run = None;
		plan.context.workspace_id = None;
	}
	let recorder = Recorder::default();
	let plan = crate::inference::plan_provider(
		plan.clients,
		plan.config,
		plan.access,
		personal_scope(plan.context.tenant_id),
		plan.context,
		None,
		None,
	)
	.unwrap();
	let result =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| plan.infer(outside, request(), &recorder).await,
		))
		.await
		.unwrap();
	assert_eq!(result.text, "done");
	let seen = seen.lock().unwrap();
	assert_eq!(seen[0].0, "Bearer access-0");
	assert_eq!(seen[0].1["model"], "gpt-6.3-astra");
	assert_eq!(seen[0].1["store"], false);
	assert_eq!(seen[0].1["stream"], true);
	assert!(access.reports.lock().unwrap().is_empty());
}

/// Plan usage keeps a Run on the machine holding its cache only when each
/// request names the Run in a `session-id` header (#1188). The header and the
/// body `prompt_cache_key` carry the opaque Sticky-routing id; a request
/// outside a Run sends neither.
#[rstest::rstest]
#[case::run_step(Some(uuid::Uuid::from_u128(7)))]
#[case::outside_a_run(None)]
#[tokio::test]
async fn plan_steps_of_a_run_name_it_in_the_session_id_header(#[case] run: Option<uuid::Uuid>) {
	// Arrange
	let seen = Arc::new(Mutex::new(Vec::<(Option<String>, Value)>::new()));
	let history = seen.clone();
	let app = Router::new().route(
		"/responses",
		post(move |headers: HeaderMap, Json(body): Json<Value>| {
			let history = history.clone();
			async move {
				let session = headers
					.get("session-id")
					.map(|value| value.to_str().unwrap().to_owned());
				history.lock().unwrap().push((session, body));
				stream_response(&[completed_event(json!([
					{"type":"message","content":[{"type":"output_text","text":"done"}]}
				]))])
			}
		}),
	);
	let (url, _server) = serve(app).await;
	let (mut plan, _access) = provider(&url, true);
	let keys = CacheSaltKeys::new(
		&[crate::inference::CacheSaltKey {
			version: 1,
			secret: "fixture-key".into(),
		}],
		1,
	)
	.unwrap();
	plan.cache_salt = Some(keys.clone());
	if let Some(id) = run {
		plan.context.run.as_mut().unwrap().run_id = id.into();
	}
	let scope = aidash_domain::projection::CacheScope {
		workspace_id: uuid::Uuid::from_u128(1).into(),
		key_version: 1,
	};
	let mut request = request();
	request.cache_scope = Some(scope.clone());
	request.routing_run = run;
	// Act
	aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
		|_| {},
		async |outside| plan.infer(outside, request, &Recorder::default()).await,
	))
	.await
	.unwrap();
	// Assert
	let seen = seen.lock().unwrap();
	let (header, body) = &seen[0];
	match run {
		Some(run) => {
			let id = keys.session_id(&scope, run).unwrap();
			assert_eq!(header.as_deref(), Some(id.as_str()));
			assert_eq!(body["prompt_cache_key"], id);
			assert!(
				!id.contains(&uuid::Uuid::from_u128(1).simple().to_string())
					&& !id.contains(&run.simple().to_string())
			);
		}
		None => {
			assert_eq!(header, &None);
			assert!(body.get("prompt_cache_key").is_none());
		}
	}
	// The salt still starts the leading instructions message.
	assert!(
		body["input"][0]["content"][0]["text"]
			.as_str()
			.unwrap()
			.starts_with("aidash-cache-scope:v1:")
	);
}

/// Each call of a Run, or of a session of the Tenant Configurator, goes to the machine that has its
/// cache, and starts with everything that the call before it sent.
#[rstest::rstest]
#[case::a_run(false)]
#[case::a_configurator_session(true)]
#[tokio::test]
async fn every_plan_call_names_its_session_and_starts_with_the_last_one(#[case] in_session: bool) {
	let seen = Arc::new(Mutex::new(Vec::<(Option<String>, Value)>::new()));
	let history = seen.clone();
	let app = Router::new().route(
		"/responses",
		post(move |headers: HeaderMap, Json(body): Json<Value>| {
			let history = history.clone();
			async move {
				let session = headers
					.get("session-id")
					.map(|value| value.to_str().unwrap().to_owned());
				history.lock().unwrap().push((session, body));
				stream_response(&[completed_event(json!([
					{"type":"message","content":[{"type":"output_text","text":"done"}]}
				]))])
			}
		}),
	);
	let (url, _server) = serve(app).await;
	let (mut plan, _access) = provider(&url, true);
	// As a deployment has them that sets nothing but its secret key.
	let keys = crate::inference::CacheSaltSettings::default()
		.keys("fixture-deployment-secret")
		.unwrap()
		.unwrap();
	plan.cache_salt = Some(keys.clone());
	let session = uuid::Uuid::from_u128(7);
	let home = if in_session {
		plan.context.run = None;
		plan.context.workspace_id = None;
		plan.context.turn = Some(aidash_application::provider_access::ConfiguratorTurn {
			session,
			message: uuid::Uuid::from_u128(8),
		});
		plan.context.tenant_id.get().into()
	} else {
		plan.context.run.as_mut().unwrap().run_id = session.into();
		plan.context.workspace_id.unwrap()
	};
	let scope = keys.scope(home, None).unwrap();

	for turns in 0..3 {
		let mut request = request();
		request.cache_scope = Some(scope.clone());
		request.routing_run = Some(session);
		request.context = ModelContext::Native(NativeContext {
			revision: Default::default(),
			run_message_summary: None,
			standalone: false,
			attachments: vec![Envelope {
				source: NativeSource::Task,
				provenance: json!("aidash"),
				revision: None,
				trust: Trust::Data,
				content: json!({"goal":"summarize"}),
			}],
			history: (0..turns)
				.map(|turn| NativeMessage::Assistant {
					text: Some(format!("step {turn}")),
					tool_calls: vec![],
					reasoning: None,
				})
				.collect(),
			volatile: "{}".into(),
			harness: None,
		});
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| plan.infer(outside, request, &Recorder::default()).await,
		))
		.await
		.unwrap();
	}

	let seen = seen.lock().unwrap();
	let id = keys.session_id(&scope, session).unwrap();
	let salt = keys.line(&scope).unwrap();
	for (header, body) in seen.iter() {
		assert_eq!(header.as_deref(), Some(id.as_str()));
		assert_eq!(body["prompt_cache_key"], id);
		let start = body["input"][0]["content"][0]["text"].as_str().unwrap();
		assert!(start.starts_with(&salt));
	}
	let inputs: Vec<_> = seen
		.iter()
		.map(|(_, body)| body["input"].as_array().unwrap())
		.collect();
	assert_eq!(inputs.len(), 3);
	for pair in inputs.windows(2) {
		assert!(pair[1].len() > pair[0].len());
		assert_eq!(pair[1][..pair[0].len()], pair[0][..]);
	}
}

/// The provider's streamed calls survive a complete tool step and a persisted
/// request reload, including an assistant turn containing calls without text.
/// Reasoning items are captured from the completed response and replayed
/// unchanged before their turn's output on every later request (#942), but
/// never enter progress.
#[tokio::test]
async fn native_streamed_tool_steps_resume_with_the_complete_observable_history() {
	let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
	let history = seen.clone();
	let app = Router::new().route(
		"/responses",
		post(move |Json(body): Json<Value>| {
			let history = history.clone();
			async move {
				let mut seen = history.lock().unwrap();
				seen.push(body);
				let output = match seen.len() {
					1 => json!([
						{"type":"reasoning","id":"rs_1","encrypted_content":"opaque-reasoning-replayed","summary":[{"type":"summary_text","text":"hidden-summary"}]},
						{"type":"message","content":[{"type":"output_text","text":"Checking two sources."}]},
						{"type":"function_call","namespace":"aidash","call_id":"step-1-a","name":"search","arguments":"{\"q\":\"one\"}"},
						{"type":"function_call","namespace":"aidash","call_id":"step-1-b","name":"search","arguments":"{\"q\":\"two\"}"}
					]),
					2 => json!([
						{"type":"function_call","namespace":"aidash","call_id":"step-2-a","name":"search","arguments":"{\"q\":\"three\"}"}
					]),
					_ => json!([
						{"type":"message","content":[{"type":"output_text","text":"Finished all three."}]}
					]),
				};
				let mut events = vec![json!({"type":"response.reasoning_summary_text.delta","delta":"hidden-summary"})];
				for (index, item) in output.as_array().unwrap().iter().enumerate() {
					match item["type"].as_str() {
						Some("message") => events.push(json!({"type":"response.output_text.delta","output_index":index,"delta":item["content"][0]["text"]})),
						Some("function_call") => {
							let mut added = item.clone();
							added["arguments"] = json!("");
							events.push(json!({"type":"response.output_item.added","output_index":index,"item":added}));
							events.push(json!({"type":"response.function_call_arguments.delta","output_index":index,"delta":item["arguments"]}));
						}
						_ => {},
					}
				}
				events.push(completed_event(output));
				stream_response(&events)
			}
		}),
	);
	let (url, _server) = serve(app).await;
	let (plan, _) = provider(&url, true);

	let recorder = Recorder::default();
	let mut request = native_request();
	for (step, expected_ids) in [(1, vec!["step-1-a", "step-1-b"]), (2, vec!["step-2-a"])] {
		let result =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| plan.infer(outside, request.clone(), &recorder).await,
			))
			.await
			.unwrap();
		assert_eq!(
			result
				.tool_calls
				.iter()
				.map(|call| call.id.as_str())
				.collect::<Vec<_>>(),
			expected_ids
		);
		assert!(result.tool_calls.iter().all(|call| call.name == "search"));
		assert_eq!(result.reported.reasoning_tokens, Some(40));
		let ModelContext::Native(native) = &mut request.context else {
			unreachable!()
		};
		assert_eq!(result.reasoning.is_some(), step == 1);
		native.history.push(NativeMessage::Assistant {
			text: (!result.text.is_empty()).then_some(result.text),
			tool_calls: result.tool_calls.clone(),
			reasoning: result.reasoning,
		});
		for call in result.tool_calls {
			native.history.push(NativeMessage::Tool {
				media: Vec::new(),
				tool_call_id: call.id,
				envelope: envelope(NativeSource::Tool, json!({"result":call.arguments})),
			});
		}
		native.volatile = json!({"step":step+1}).to_string();
		// A resumed Run rehydrates the projected messages and the recorded
		// reasoning items, never a provider response ID.
		request = serde_json::from_value(serde_json::to_value(&request).unwrap()).unwrap();
	}
	let result =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| plan.infer(outside, request, &recorder).await,
		))
		.await
		.unwrap();
	assert_eq!(result.text, "Finished all three.");
	assert!(result.tool_calls.is_empty());
	let seen = seen.lock().unwrap();
	assert_eq!(seen.len(), 3);
	let first = plan_history(&seen[0]);
	let second = plan_history(&seen[1]);
	let third = plan_history(&seen[2]);
	// The leading instructions message is the same on every step, so the
	// whole input of each request starts the next one (#1188).
	assert_eq!(seen[0]["input"][0], seen[2]["input"][0]);
	assert_eq!(first.len(), 2);
	assert_eq!(second.len(), 8);
	assert_eq!(third.len(), 10);
	assert_eq!(first[0], second[0]);
	// Everything before the volatile step message is resent byte for byte.
	assert_eq!(
		serde_json::to_string(&second[..7]).unwrap(),
		serde_json::to_string(&third[..7]).unwrap()
	);
	assert_eq!(
		second[1],
		json!({"type":"reasoning","id":"rs_1","encrypted_content":"opaque-reasoning-replayed","summary":[{"type":"summary_text","text":"hidden-summary"}]})
	);
	assert_eq!(second[2]["role"], "assistant");
	for (index, kind, id) in [
		(3, "function_call", "step-1-a"),
		(4, "function_call", "step-1-b"),
		(5, "function_call_output", "step-1-a"),
		(6, "function_call_output", "step-1-b"),
		(7, "function_call", "step-2-a"),
		(8, "function_call_output", "step-2-a"),
	] {
		assert_eq!(third[index]["type"], kind);
		assert_eq!(third[index]["call_id"], id);
	}
	for (step, body) in seen.iter().enumerate() {
		assert_eq!(body["store"], false);
		assert_eq!(body["stream"], true);
		assert!(body.get("previous_response_id").is_none());
		// The provider stores nothing, so every step asks for the encrypted
		// reasoning a later step replays (#942).
		assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
		assert_eq!(
			body.to_string().contains("opaque-reasoning-replayed"),
			step > 0
		);
	}
	let progress = recorder.0.lock().unwrap();
	assert!(progress.iter().any(
		|item| matches!(item, InferenceProgress::Text { text } if text == "Checking two sources.")
	));
	assert!(progress.iter().any(|item| matches!(item, InferenceProgress::ToolCall { id:Some(id), argument_bytes, .. } if id == "step-1-b" && *argument_bytes > 0)));
	assert!(!format!("{progress:?}").contains("hidden-summary"));
	assert!(!format!("{progress:?}").contains("opaque-reasoning-replayed"));
}

#[rstest::rstest]
#[tokio::test]
async fn rejected_access_tokens_are_refreshed_once_and_retried(
	#[values(false, true)] metered: bool,
) {
	let calls = Arc::new(Mutex::new(Vec::<String>::new()));
	let history = calls.clone();
	let app = Router::new().route(
		"/responses",
		post(move |headers: HeaderMap| {
			let history = history.clone();
			async move {
				let bearer = headers[header::AUTHORIZATION].to_str().unwrap().to_owned();
				history.lock().unwrap().push(bearer.clone());
				if bearer == "Bearer access-0" {
					return (StatusCode::UNAUTHORIZED, Json(json!({"detail":"expired"})))
						.into_response();
				}
				stream_response(&[completed_event(json!([
					{"type":"message","content":[{"type":"output_text","text":"ok"}]}
				]))])
			}
		}),
	);
	let (url, _server) = serve(app).await;
	let (refreshed, access) = provider(&url, true);
	let progress = Recorder::default();
	let result = if metered {
		let mut retry = aidash_application::model_calls::PlanRetry::default();
		assert!(matches!(
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| refreshed
					.infer_attempt(outside, request(), &progress, &mut retry)
					.await
			))
			.await,
			Err(Error::ProviderRejected { status: 401, .. })
		));
		assert_eq!(calls.lock().unwrap().len(), 1);
		let again = retry.take().unwrap();
		let response =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					refreshed
						.infer_attempt(outside, again, &progress, &mut retry)
						.await
				},
			))
			.await
			.unwrap();
		assert!(retry.take().is_none());
		response
	} else {
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| refreshed.infer(outside, request(), &progress).await,
		))
		.await
		.unwrap()
	};
	assert_eq!(result.text, "ok");
	assert_eq!(
		calls.lock().unwrap().as_slice(),
		["Bearer access-0", "Bearer access-1"]
	);
	assert_eq!(
		access.reports.lock().unwrap().as_slice(),
		[Disposition::RefreshThenReconnect]
	);
	// A refresh that cannot help leaves the Run asking for reconnection.
	let (rejecting, _server) = provider_with_rejecting_server(false).await;
	assert!(matches!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| rejecting
				.0
				.infer(outside, request(), &Recorder::default())
				.await
		))
		.await,
		Err(Error::Plan(Failure::NeedsReconnection))
	));
	// A refreshed token that is rejected again is neither a terminal refresh
	// error nor a confirmed revocation: it is retried as unavailability.
	let (refreshed, _server) = provider_with_rejecting_server(true).await;
	assert!(matches!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| refreshed
				.0
				.infer(outside, request(), &Recorder::default())
				.await
		))
		.await,
		Err(Error::Upstream(_))
	));
	assert_eq!(
		refreshed.1.reports.lock().unwrap().as_slice(),
		[Disposition::RefreshThenReconnect]
	);
}
async fn provider_with_rejecting_server(
	refresh_succeeds: bool,
) -> ((ResponsesProvider, Arc<FakeAccess>), Server) {
	let app = Router::new().route(
		"/responses",
		post(|| async { (StatusCode::UNAUTHORIZED, Json(json!({"detail":"no"}))) }),
	);
	let (url, server) = serve(app).await;
	(provider(&url, refresh_succeeds), server)
}

/// An invalid user reported after the stream opened still reaches the access
/// layer, which refreshes or ends the connection; the stream is not replayed.
#[rstest::rstest]
#[case::refreshed(true)]
#[case::terminal(false)]
#[tokio::test]
async fn streamed_invalid_users_report_a_refresh(#[case] refresh_succeeds: bool) {
	let calls = Arc::new(Mutex::new(0));
	let counted = calls.clone();
	let app = Router::new().route(
		"/responses",
		post(move || {
			*counted.lock().unwrap() += 1;
			async {
				stream_response(&[json!({"type":"response.failed","response":{"status":"failed","error":{"code":"subscription_sharing_invalid_user","message":"canary"}}})])
			}
		}),
	);
	let (url, _server) = serve(app).await;
	let (plan, access) = provider(&url, refresh_succeeds);
	let error =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| plan.infer(outside, request(), &Recorder::default()).await,
		))
		.await
		.unwrap_err();
	assert_eq!(
		access.reports.lock().unwrap().as_slice(),
		[Disposition::RefreshThenReconnect]
	);
	assert_eq!(*calls.lock().unwrap(), 1);
	if refresh_succeeds {
		assert!(matches!(error, Error::Upstream(_)), "{error:?}");
	} else {
		assert!(
			matches!(error, Error::Plan(Failure::NeedsReconnection)),
			"{error:?}"
		);
	}
}

#[tokio::test]
async fn usage_limits_fail_without_a_retry_and_ineligible_plans_are_reported() {
	let app = Router::new().route(
		"/responses",
		post(|Json(body): Json<Value>| async move {
			let code = if body["model"] == "gpt-6.3-astra" {
				"subscription_sharing_usage_limit_exceeded"
			} else {
				unreachable!()
			};
			(
				StatusCode::TOO_MANY_REQUESTS,
				Json(json!({"error":{"code":code,"message":"canary"}})),
			)
		}),
	);
	let (url, _server) = serve(app).await;
	let (limited, access) = provider(&url, true);
	let error =
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				limited
					.infer(outside, request(), &Recorder::default())
					.await
			},
		))
		.await
		.unwrap_err();
	assert!(matches!(error, Error::Plan(Failure::UsageLimit)));
	assert!(access.reports.lock().unwrap().is_empty());

	let app = Router::new().route(
		"/responses",
		post(|| async {
			(
				StatusCode::FORBIDDEN,
				Json(json!({"error":{"code":"subscription_sharing_user_not_eligible"}})),
			)
		}),
	);
	let (url, _server) = serve(app).await;
	let (ineligible, access) = provider(&url, true);
	assert!(matches!(
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| ineligible
				.infer(outside, request(), &Recorder::default())
				.await
		))
		.await,
		Err(Error::Plan(Failure::Ineligible))
	));
	assert_eq!(
		access.reports.lock().unwrap().as_slice(),
		[Disposition::MarkIneligible]
	);
}

mod openrouter {
	use super::*;
	use aidash_application::provider_access::ProviderAccess;
	use aidash_domain::model::{ProviderRouteEvidence, WireApi};
	use axum::routing::get;
	use std::sync::atomic::{AtomicUsize, Ordering};

	mod transport;

	/// The Workspace's Provider Credential is the only accepted source.
	struct WorkspaceAccess {
		endpoint: String,
		model: String,
		calls: Arc<AtomicUsize>,
		/// What each inference call asked the issuer to sign.
		breakpoints: Arc<Mutex<Vec<bool>>>,
	}
	#[async_trait]
	impl ProviderAccess for WorkspaceAccess {
		async fn resolve(
			&self,
			_: &mut OutsideTx,
			context: &Context,
			endpoint: &str,
			source: &Source,
		) -> Result<Access> {
			assert_eq!(endpoint, "https://openrouter.ai/api/v1");
			assert!(matches!(source, Source::Tenant { provider } if provider == "openrouter"));
			let inference = context.inference.as_ref().unwrap();
			assert_eq!(inference.model, self.model);
			if inference.operations == [aidash_application::provider_access::Operation::Chat] {
				self.breakpoints
					.lock()
					.unwrap()
					.push(inference.cache_breakpoints);
			}
			self.calls.fetch_add(1, Ordering::SeqCst);
			Ok(Access::direct(
				self.endpoint.clone(),
				"workspace-openrouter-key".into(),
			))
		}
		async fn check(&self, _: &mut OutsideTx, _: &Context, _: &str, _: &Source) -> Result<()> {
			unreachable!("inference never preflights a credential")
		}
	}

	fn config(_endpoint: &str, streaming: bool) -> ModelConfig {
		serde_json::from_value(json!({
			"provider":"openrouter","model_id":"vendor/model",
			"endpoint":"https://openrouter.ai/api/v1",
			"provider_credential":"openrouter","wire_api":"responses",
			"context_window":100_000,"provider_max_output_tokens":512,
			"modalities":["text","image"],"cost":{},
			"streaming":streaming,"reasoning_effort":"high"
		}))
		.unwrap()
	}

	fn request() -> ModelRequest {
		let mut request = super::request();
		request.context = json!({"task":"summarize"}).into();
		request.max_output_tokens = Some(512);
		request
	}

	async fn openrouter_provider(
		app: Router,
		config: ModelConfig,
		calls: Arc<AtomicUsize>,
	) -> (Arc<dyn ModelProvider>, Server) {
		openrouter_provider_at(app, config, calls, None).await
	}

	async fn openrouter_provider_at(
		app: Router,
		config: ModelConfig,
		calls: Arc<AtomicUsize>,
		level: Option<aidash_domain::data_protection::Level>,
	) -> (Arc<dyn ModelProvider>, Server) {
		openrouter_provider_recording(
			app,
			config,
			calls,
			level,
			Default::default(),
			uuid::Uuid::from_u128(7),
		)
		.await
	}

	async fn openrouter_provider_recording(
		app: Router,
		config: ModelConfig,
		calls: Arc<AtomicUsize>,
		level: Option<aidash_domain::data_protection::Level>,
		breakpoints: Arc<Mutex<Vec<bool>>>,
		run: uuid::Uuid,
	) -> (Arc<dyn ModelProvider>, Server) {
		let model = config.model_id.clone();
		let listed = model.clone();
		// Workspace calls with retention constraints read the ZDR list before sending content.
		let app = app.fallback(move |uri: axum::http::Uri| async move {
			if uri.path() == "/v1/endpoints/zdr" {
				Json(
					json!({"data":[{"model_id":listed,"tag":"vendor/route","safety_retention":false}]}),
				)
				.into_response()
			} else {
				axum::http::StatusCode::NOT_FOUND.into_response()
			}
		});
		let (url, server) = serve(app).await;
		let access = Arc::new(WorkspaceAccess {
			endpoint: format!("{url}/v1"),
			model,
			calls,
			breakpoints,
		});
		let mut context =
			crate::inference::tests::run_context(uuid::Uuid::from_u128(1).into(), &config.model_id);
		context.run.as_mut().unwrap().run_id = run.into();
		context.provider_credential_id = Some(uuid::Uuid::new_v4());
		if let Some(level) = level {
			context.data_protection.level = level;
		}
		let provider = crate::inference::salted_provider(
			crate::keyless::Clients::new(
				reqwest::Client::new(),
				std::time::Duration::from_secs(30),
				std::time::Duration::from_secs(5),
			)
			.unwrap(),
			config,
			access,
			context,
			Some(
				CacheSaltKeys::new(
					&[crate::inference::CacheSaltKey {
						version: 1,
						secret: "fixture-key".into(),
					}],
					1,
				)
				.unwrap(),
			),
		)
		.unwrap();
		(provider, server)
	}

	fn responses_body(output: Value) -> Value {
		json!({
			"id":"resp-1","object":"response","status":"completed","model":"vendor/model",
			"provider":"Actual Provider","output":output,
			"usage":{"input_tokens":1200,"input_tokens_details":{"cached_tokens":800,"cache_write_tokens":10},"output_tokens":90,"output_tokens_details":{"reasoning_tokens":40},"cost":0.0001234,"cost_details":{"upstream_inference_cost":0.0001}}
		})
	}

	#[tokio::test]
	async fn streams_from_the_responses_endpoint_with_workspace_access_and_cost() {
		let seen = Arc::new(Mutex::new(Vec::<(String, Value)>::new()));
		let history = seen.clone();
		let app = Router::new().route(
			"/v1/responses",
			post(move |headers: HeaderMap, Json(body): Json<Value>| {
				let history = history.clone();
				async move {
					let bearer = headers[header::AUTHORIZATION].to_str().unwrap().to_owned();
					history.lock().unwrap().push((bearer, body));
					let mut event = completed_event(json!([
						{"type":"message","content":[{"type":"output_text","text":"done"}]},
						{"type":"function_call","call_id":"call-1","name":"search","arguments":"{\"q\":\"x\"}"}
					]));
					event["response"]["usage"]["input_tokens_details"]["cache_write_tokens"] =
						json!(10);
					event["response"]["usage"]["cost"] = json!(0.0001234);
					event["response"]["usage"]["cost_details"] =
						json!({"upstream_inference_cost":0.0001});
					stream_response(&[event])
				}
			}),
		);
		let calls = Arc::new(AtomicUsize::new(0));
		let (provider, _server) =
			openrouter_provider(app, config("http://unused", true), calls.clone()).await;
		let mut request = request();
		request.content_parts = vec![ContentPart::Image {
			media_type: "image/png".into(),
			bytes: b"\x89PNG\r\n\x1a\n".to_vec(),
		}];
		// Media routes are absent, so the route check refuses before traffic.
		assert!(matches!(
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| provider
					.infer(outside, request.clone(), &Recorder::default())
					.await
			))
			.await,
			Err(Error::Invalid(_))
		));
		assert_eq!(calls.load(Ordering::SeqCst), 0);
		request.content_parts.clear();
		let result =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| provider.infer(outside, request, &Recorder::default()).await,
			))
			.await
			.unwrap();
		assert_eq!(result.text, "done");
		assert_eq!(result.tool_calls[0].name, "search");
		assert_eq!(result.reported.cache_read_tokens, Some(800));
		assert_eq!(result.reported.cache_write_tokens, Some(10));
		assert_eq!(result.reported.reasoning_tokens, Some(40));
		assert_eq!(
			result.reported.cost,
			Some(ProviderCost {
				nanocredits: 123_400,
				upstream_nanocredits: Some(100_000)
			})
		);
		// One access for the call and one for this credential's ZDR list.
		assert_eq!(calls.load(Ordering::SeqCst), 2);
		let seen = seen.lock().unwrap();
		assert_eq!(seen[0].0, "Bearer workspace-openrouter-key");
		let body = &seen[0].1;
		assert_eq!(body["model"], "vendor/model");
		assert_eq!(body["stream"], true);
		assert_eq!(body["max_output_tokens"], 512);
		assert_eq!(body["reasoning"], json!({"effort":"high"}));
		assert_eq!(
			body["provider"],
			json!({"zdr":true,"require_parameters":true,"only":["vendor/route"],"allow_fallbacks":true})
		);
		assert_eq!(body["instructions"], "");
		assert_eq!(
			body["input"][0],
			json!({"role":"developer","content":[{"type":"input_text","text":"Be precise."}]}),
		);
		assert_eq!(body["input"][1]["role"], "user");
		assert!(body.get("store").is_none());
		assert!(body.get("previous_response_id").is_none());
		// OpenRouter takes flat function tools and carries no namespace.
		assert_eq!(body["tools"][0]["type"], "function");
		assert_eq!(body["tools"][0]["name"], "search");
		assert!(body["tools"][0].get("tools").is_none());
		assert!(
			body["input"]
				.as_array()
				.unwrap()
				.iter()
				.all(|item| item.get("namespace").is_none())
		);
	}

	#[tokio::test]
	async fn non_streaming_parses_a_whole_response_with_cost() {
		let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
		let history = seen.clone();
		let app = Router::new().route(
			"/v1/responses",
			post(move |Json(body): Json<Value>| {
				let history = history.clone();
				async move {
					history.lock().unwrap().push(body);
					Json(responses_body(json!([
						{"type":"message","content":[{"type":"output_text","text":"whole"}]}
					])))
				}
			}),
		);
		let calls = Arc::new(AtomicUsize::new(0));
		let (provider, _server) =
			openrouter_provider(app, config("http://unused", false), calls).await;
		let result =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					provider
						.infer(outside, request(), &Recorder::default())
						.await
				},
			))
			.await
			.unwrap();
		assert_eq!(result.text, "whole");
		assert_eq!((result.input_tokens, result.output_tokens), (1200, 90));
		assert_eq!(
			result.reported.cost,
			Some(ProviderCost {
				nanocredits: 123_400,
				upstream_nanocredits: Some(100_000)
			})
		);
		let seen = seen.lock().unwrap();
		assert!(seen[0].get("stream").is_none());
		assert_eq!(seen[0]["max_output_tokens"], 512);
	}

	#[tokio::test]
	async fn non_streaming_incomplete_keeps_billing_and_discards_partial_tools() {
		for (reason, expected, text) in [
			(
				"max_output_tokens",
				ContextFailure::OutputTruncated,
				"partial",
			),
			(
				"model_context_window_exceeded",
				ContextFailure::ModelContextWindowExceeded,
				"partial",
			),
			("content_filter", ContextFailure::Refused, ""),
		] {
			let app = Router::new().route(
				"/v1/responses",
				post(move || async move {
					let mut body = responses_body(json!([
						{"type":"message","content":[{"type":"output_text","text":"partial"}]},
						{"type":"function_call","call_id":"unfinished","name":"search","arguments":"{"}
					]));
					body["status"] = json!("incomplete");
					body["incomplete_details"] = json!({"reason":reason});
					Json(body)
				}),
			);
			let (provider, _server) = openrouter_provider(
				app,
				config("http://unused", false),
				Arc::new(AtomicUsize::new(0)),
			)
			.await;
			let error = aidash_application::OutsideTx::with_owner(
				aidash_application::OutsideTx::with_root(
					|_| {},
					async |outside| {
						provider
							.infer(outside, request(), &Recorder::default())
							.await
					},
				),
			)
			.await
			.unwrap_err();
			let Error::TerminalResponse(failure, usage) = error else {
				panic!("{error:?}")
			};
			assert_eq!(failure, expected);
			assert_eq!(usage.text, text);
			assert!(usage.tool_calls.is_empty());
			assert_eq!(usage.output_tokens, 90);
			assert_eq!(usage.reported.cost.unwrap().nanocredits, 123_400);
		}
	}

	#[tokio::test]
	async fn stream_rejections_preserve_explicit_status_and_known_rate_limits() {
		for error in [
			json!({"type":"error","error":{"code":429,"message":"rate limited"}}),
			json!({"type":"error","code":429,"message":"rate limited; maximum context length is unrelated"}),
			json!({"type":"error","error":{"code":"rate_limit_exceeded","message":"rate limited"}}),
		] {
			let app = Router::new().route(
				"/v1/responses",
				post(move || {
					let error = error.clone();
					async move { stream_response(&[error]) }
				}),
			);
			let (provider, _server) = openrouter_provider(
				app,
				config("http://unused", true),
				Arc::new(AtomicUsize::new(0)),
			)
			.await;
			let result = aidash_application::OutsideTx::with_owner(
				aidash_application::OutsideTx::with_root(
					|_| {},
					async |outside| {
						provider
							.infer(outside, request(), &Recorder::default())
							.await
					},
				),
			)
			.await;
			assert!(
				matches!(&result, Err(error) if error.provider_throttle().is_some_and(|throttle| throttle.status == 429)),
				"{result:?}"
			);
		}
	}

	#[tokio::test]
	async fn native_image_requests_keep_salt_and_verified_pinned_routing() {
		let seen = Arc::new(Mutex::new(Vec::new()));
		let history = seen.clone();
		let app = Router::new()
			.route("/v1/models/vendor/model/endpoints", get(|| async { Json(json!({"data":{"architecture":{"input_modalities":["text","image"]},"endpoints":[{"tag":"vendor/route","context_length":100000}]}})) }))
			.route("/v1/endpoints/zdr", get(|| async { Json(json!({"data":[{"model_id":"vendor/model","tag":"vendor/route","safety_retention":false}]})) }))
			.route("/v1/responses", post(move |Json(body): Json<Value>| {
				let history = history.clone();
				async move {
					history.lock().unwrap().push(body);
					// Some providers answer stream requests with a whole JSON response.
					Json(responses_body(json!([{"type":"message","content":[{"type":"output_text","text":"done"}]}])))
				}
			}));
		let mut config = config("http://unused", true);
		let now = chrono::Utc::now();

		config.provider_route = Some(ProviderRouteEvidence {
			tag: "vendor/route".into(),
			source: "approval".into(),
			verified_at: now - chrono::Duration::minutes(1),
			expires_at: now + chrono::Duration::hours(1),
		});
		config.media_routes = vec![aidash_domain::model::MediaRouteEvidence {
			compression_opt_out: None,
			tag: "vendor/route".into(),
			formats: vec!["image/png".into()],
			source: "approval".into(),
			verified_at: now - chrono::Duration::minutes(1),
			expires_at: now + chrono::Duration::hours(1),
		}];
		let calls = Arc::new(AtomicUsize::new(0));
		let (provider, _server) = openrouter_provider(app, config, calls.clone()).await;
		let mut request = super::native_request();
		request.input_format = aidash_domain::provider::InputFormat::Responses;
		request.max_output_tokens = Some(512);
		request.cache_scope = Some(aidash_domain::projection::CacheScope {
			workspace_id: uuid::Uuid::from_u128(1).into(),
			key_version: 1,
		});
		request.content_parts = vec![ContentPart::Image {
			media_type: "image/png".into(),
			bytes: b"\x89PNG\r\n\x1a\n".to_vec(),
		}];
		assert_eq!(
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| provider
					.infer(outside, request.clone(), &Recorder::default())
					.await
			))
			.await
			.unwrap()
			.text,
			"done"
		);
		// Media discovery, ZDR discovery and the call each resolve access.
		assert_eq!(calls.load(Ordering::SeqCst), 3);
		{
			let seen = seen.lock().unwrap();
			assert_eq!(
				seen[0]["provider"],
				json!({"zdr":true,"require_parameters":true,"only":["vendor/route"],"allow_fallbacks":false})
			);
			assert_eq!(seen[0]["instructions"], "");
			let first_item = &seen[0]["input"][0];
			assert_eq!(first_item["role"], "developer");
			let content = &first_item["content"][0];
			assert_eq!(content["type"], "input_text");
			let instructions = content["text"].as_str().unwrap();
			assert!(instructions.starts_with("aidash-cache-scope:v1:"));
			assert!(instructions.ends_with(&format!("\n{}", request.instructions)));
			assert_eq!(seen[0]["truncation"], "disabled");
			assert!(
				seen[0]["input"]
					.as_array()
					.unwrap()
					.iter()
					.flat_map(|item| item["content"].as_array().into_iter().flatten())
					.any(|part| part["type"] == "input_image")
			);
		}
		request.cache_scope.as_mut().unwrap().key_version = 2;
		assert!(matches!(
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| provider.infer(outside, request, &Recorder::default()).await
			))
			.await,
			Err(Error::Invalid(_))
		));
		assert_eq!(
			calls.load(Ordering::SeqCst),
			3,
			"missing salt key sends no discovery or inference"
		);
	}

	/// Serves one whole Responses reply per call and returns every body it saw.
	async fn recording_provider(
		seen: Arc<Mutex<Vec<Value>>>,
		run: uuid::Uuid,
	) -> (Arc<dyn ModelProvider>, Server) {
		let app = Router::new().route(
			"/v1/responses",
			post(move |Json(body): Json<Value>| {
				let seen = seen.clone();
				async move {
					seen.lock().unwrap().push(body);
					Json(responses_body(json!([
						{"type":"message","content":[{"type":"output_text","text":"done"}]}
					])))
				}
			}),
		);
		let config = config("http://unused", false);

		openrouter_provider_recording(
			app,
			config,
			Arc::new(AtomicUsize::new(0)),
			None,
			Default::default(),
			run,
		)
		.await
	}

	fn run_request(run: Option<uuid::Uuid>) -> ModelRequest {
		let mut request = super::native_request();
		request.input_format = aidash_domain::provider::InputFormat::Responses;
		request.max_output_tokens = Some(512);
		request.cache_scope = Some(aidash_domain::projection::CacheScope {
			workspace_id: uuid::Uuid::from_u128(1).into(),
			key_version: 1,
		});
		request.routing_run = run;
		request
	}

	/// A provider for `model` that records its bodies and signed breakpoints.
	/// Its credential is unique so no other test's ZDR list answers for it.
	async fn cached_provider(
		model: &str,
		cache_mode: Option<&str>,
	) -> (
		Arc<dyn ModelProvider>,
		Server,
		Arc<Mutex<Vec<Value>>>,
		Arc<Mutex<Vec<bool>>>,
	) {
		let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
		let history = seen.clone();
		let app = Router::new().route(
			"/v1/responses",
			post(move |Json(body): Json<Value>| {
				let history = history.clone();
				async move {
					history.lock().unwrap().push(body);
					Json(responses_body(json!([
						{"type":"message","content":[{"type":"output_text","text":"done"}]}
					])))
				}
			}),
		);
		let mut config = config("http://unused", false);
		config.model_id = model.into();
		config.cache_mode = cache_mode.map(|mode| serde_json::from_value(json!(mode)).unwrap());
		let signed = Arc::new(Mutex::new(Vec::new()));
		let (provider, server) = openrouter_provider_recording(
			app,
			config,
			Arc::new(AtomicUsize::new(0)),
			Some(aidash_domain::data_protection::Level::SafetyRetention),
			signed.clone(),
			uuid::Uuid::from_u128(7),
		)
		.await;
		(provider, server, seen, signed)
	}

	/// A native request that ends on the result of one tool call.
	fn tool_step(breakpoints: bool) -> ModelRequest {
		let mut request = run_request(Some(uuid::Uuid::from_u128(7)));
		let ModelContext::Native(native) = &mut request.context else {
			unreachable!()
		};
		native.history = vec![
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
		request.cache_breakpoints = breakpoints;
		request
	}

	/// ADR 0251: Responses marks what Chat marks. Explicit-only routes also
	/// mark where the previous step ended (ADR 0115).
	#[rstest::rstest]
	#[case::gpt("openai/gpt-6.1-terra", true, 3)]
	#[case::gpt_opted_out("openai/gpt-6.1-terra", false, 0)]
	#[case::claude("anthropic/claude-fixture", true, 2)]
	#[case::claude_opted_out("anthropic/claude-fixture", false, 0)]
	#[tokio::test]
	async fn marked_requests_carry_responses_breakpoints_and_ask_the_issuer_for_them(
		#[case] model: &str,
		#[case] breakpoints: bool,
		#[case] markers: usize,
	) {
		// Arrange
		let (provider, _server, seen, signed) = cached_provider(model, Some("explicit")).await;
		// Act
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| {
				provider
					.infer(outside, tool_step(breakpoints), &Recorder::default())
					.await
			},
		))
		.await
		.unwrap();
		// Assert
		assert_eq!(*signed.lock().unwrap(), [breakpoints]);
		let seen = seen.lock().unwrap();
		let body = &seen[0];
		let text = body.to_string();
		assert_eq!(text.matches("prompt_cache_breakpoint").count(), markers);
		assert!(
			!text.contains("cache_control"),
			"Responses input does not read it"
		);
		assert_eq!(
			body.get("prompt_cache_options"),
			model
				.starts_with("openai/")
				.then(|| json!({"mode":"explicit"}))
				.as_ref()
		);
		let input = body["input"].as_array().unwrap();
		let output = &input
			.iter()
			.find(|item| item["type"] == "function_call_output")
			.unwrap()["output"];
		if breakpoints {
			let marker = json!({"mode":"explicit"});
			// The Workspace Cache Salt still starts the marked head.
			let head = &input[0]["content"][0];
			assert_eq!(head["prompt_cache_breakpoint"], marker);
			assert!(
				head["text"]
					.as_str()
					.unwrap()
					.starts_with("aidash-cache-scope:v1:")
			);
			assert_eq!(output[0]["prompt_cache_breakpoint"], marker);
		} else {
			assert!(output.is_string(), "{output}");
		}
	}

	#[rstest::rstest]
	#[case::undeclared("anthropic/claude-fixture", None)]
	#[case::automatic("anthropic/claude-fixture", Some("automatic"))]
	#[case::outside_the_allowlist("vendor/model", Some("explicit"))]
	#[tokio::test]
	async fn undeclared_routes_never_receive_responses_breakpoints(
		#[case] model: &str,
		#[case] cache_mode: Option<&str>,
	) {
		let (provider, _server, seen, signed) = cached_provider(model, cache_mode).await;
		let error =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					provider
						.infer(outside, tool_step(true), &Recorder::default())
						.await
				},
			))
			.await
			.unwrap_err();
		assert!(
			matches!(&error, Error::Invalid(message) if message.contains("does not accept cache breakpoints")),
			"{error:?}"
		);
		assert!(seen.lock().unwrap().is_empty());
		assert!(signed.lock().unwrap().is_empty());
	}

	/// ADR 0251: a verified audio route takes the same nested part as Chat.
	#[rstest::rstest]
	#[case::declared(true)]
	#[case::undeclared(false)]
	#[tokio::test]
	async fn audio_needs_a_declared_modality_and_a_verified_route(#[case] declared: bool) {
		// Arrange
		let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
		let history = seen.clone();
		let app = Router::new()
			.route(
				"/v1/models/vendor/model/endpoints",
				get(|| async {
					Json(json!({"data":{"architecture":{"input_modalities":["text","audio"]},"endpoints":[{"tag":"vendor/route","context_length":100000}]}}))
				}),
			)
			.route(
				"/v1/responses",
				post(move |Json(body): Json<Value>| {
					let history = history.clone();
					async move {
						history.lock().unwrap().push(body);
						Json(responses_body(json!([
							{"type":"message","content":[{"type":"output_text","text":"heard"}]}
						])))
					}
				}),
			);
		let now = chrono::Utc::now();
		let mut config = config("http://unused", false);
		if declared {
			config.modalities = vec!["text".into(), "audio".into()];
		}
		config.media_routes = vec![aidash_domain::model::MediaRouteEvidence {
			compression_opt_out: None,
			tag: "vendor/route".into(),
			formats: vec!["wav".into()],
			source: "approval".into(),
			verified_at: now - chrono::Duration::minutes(1),
			expires_at: now + chrono::Duration::hours(1),
		}];
		let (provider, _server) = openrouter_provider_at(
			app,
			config,
			Arc::new(AtomicUsize::new(0)),
			Some(aidash_domain::data_protection::Level::SafetyRetention),
		)
		.await;
		let mut request = run_request(None);
		request.content_parts = vec![ContentPart::Audio {
			format: "wav".into(),
			bytes: b"RIFF0000WAVE".to_vec(),
		}];
		// Act
		let result =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| provider.infer(outside, request, &Recorder::default()).await,
			))
			.await;
		// Assert
		let seen = seen.lock().unwrap();
		if !declared {
			assert!(matches!(result, Err(Error::Invalid(_))), "{result:?}");
			assert!(seen.is_empty());
			return;
		}
		assert_eq!(result.unwrap().text, "heard");
		let audio: Vec<&Value> = seen[0]["input"]
			.as_array()
			.unwrap()
			.iter()
			.flat_map(|item| item["content"].as_array().into_iter().flatten())
			.filter(|part| part["type"] == "input_audio")
			.collect();
		assert_eq!(
			audio,
			[
				&json!({"type":"input_audio","input_audio":{"data":"UklGRjAwMDBXQVZF","format":"wav"}})
			]
		);
	}

	/// Decision 3 of #776: every Run step sends the
	/// sticky-routing id, on the Responses transport as on Chat (ADR 0115).
	#[tokio::test]
	async fn every_step_of_a_run_sends_one_opaque_session_id() {
		// Arrange
		let seen = Arc::new(Mutex::new(Vec::new()));
		let run = uuid::Uuid::from_u128(7);
		let keys = CacheSaltKeys::new(
			&[crate::inference::CacheSaltKey {
				version: 1,
				secret: "fixture-key".into(),
			}],
			1,
		)
		.unwrap();
		let scope = aidash_domain::projection::CacheScope {
			workspace_id: uuid::Uuid::from_u128(1).into(),
			key_version: 1,
		};
		// Act
		for run in [run, run, uuid::Uuid::from_u128(8)] {
			let (provider, _server) = recording_provider(seen.clone(), run).await;
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					provider
						.infer(outside, run_request(Some(run)), &Recorder::default())
						.await
				},
			))
			.await
			.unwrap();
		}
		// Assert
		let seen = seen.lock().unwrap();
		let ids: Vec<&str> = seen
			.iter()
			.map(|body| body["session_id"].as_str().unwrap())
			.collect();
		assert_eq!(ids[0], keys.session_id(&scope, run).unwrap());
		assert_eq!(ids[0], ids[1], "the same Run stays on one key");
		assert_ne!(ids[0], ids[2], "another Run has its own key");
		assert!(ids[0].starts_with(aidash_domain::projection::SESSION_ID_PREFIX));
		assert!(
			!ids[0].contains(&uuid::Uuid::from_u128(1).simple().to_string())
				&& !ids[0].contains(&run.simple().to_string())
		);
	}

	#[rstest::rstest]
	#[case::outside_a_run(true, None)]
	#[case::without_a_cache_scope(false, Some(uuid::Uuid::from_u128(7)))]
	#[tokio::test]
	async fn requests_without_a_scope_or_a_run_send_no_session_id(
		#[case] scoped: bool,
		#[case] run: Option<uuid::Uuid>,
	) {
		// Arrange
		let seen = Arc::new(Mutex::new(Vec::new()));
		let (provider, _server) =
			recording_provider(seen.clone(), run.unwrap_or_else(uuid::Uuid::new_v4)).await;
		let mut request = run_request(run);
		if !scoped {
			request.cache_scope = None;
		}
		// Act
		aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
			|_| {},
			async |outside| provider.infer(outside, request, &Recorder::default()).await,
		))
		.await
		.unwrap();
		// Assert
		assert!(seen.lock().unwrap()[0].get("session_id").is_none());
	}

	#[tokio::test]
	async fn keepalive_comments_do_not_keep_a_stalled_stream_alive() {
		let app = Router::new().route(
			"/v1/responses",
			post(|| async {
				let stream = async_stream::stream! {
					yield Ok::<_, std::io::Error>("data: {\"type\":\"response.output_text.delta\",\"delta\":\"Hi\"}\n\n");
					loop {
						yield Ok::<_, std::io::Error>(": keepalive\n\n");
						tokio::time::sleep(std::time::Duration::from_millis(10)).await;
					}
				};
				(
					[(header::CONTENT_TYPE, "text/event-stream")],
					axum::body::Body::from_stream(stream),
				)
			}),
		);
		let mut config = config("http://unused", true);
		config.stream_stall_timeout_secs = Some(1);
		let (provider, _server) =
			openrouter_provider(app, config, Arc::new(AtomicUsize::new(0))).await;
		let result = tokio::time::timeout(
			std::time::Duration::from_secs(3),
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					provider
						.infer(outside, request(), &Recorder::default())
						.await
				},
			)),
		)
		.await
		.unwrap();
		assert!(matches!(result, Err(Error::InferenceStalled)), "{result:?}");
	}

	#[tokio::test]
	async fn a_pinned_route_is_checked_against_zdr_before_any_response_call() {
		let responses = Arc::new(AtomicUsize::new(0));
		let counter = responses.clone();
		let app = Router::new()
			.route(
				"/v1/models/vendor/model/endpoints",
				get(|| async {
					Json(json!({"data":{"architecture":{"input_modalities":["text"]},"endpoints":[{"tag":"vendor/route","context_length":100000}]}}))
				}),
			)
			.route(
				"/v1/endpoints/zdr",
				get(|| async { Json(json!({"data":[]})) }),
			)
			.route(
				"/v1/responses",
				post(move || {
					responses.fetch_add(1, Ordering::SeqCst);
					async { Json(responses_body(json!([]))) }
				}),
			);
		let mut config = config("http://unused", true);
		let now = chrono::Utc::now();
		config.provider_route = Some(ProviderRouteEvidence {
			tag: "vendor/route".into(),
			source: "administrator approval".into(),
			verified_at: now - chrono::Duration::minutes(1),
			expires_at: now + chrono::Duration::hours(1),
		});
		let calls = Arc::new(AtomicUsize::new(0));
		let (provider, _server) = openrouter_provider(app, config, calls).await;
		let result =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					provider
						.infer(outside, request(), &Recorder::default())
						.await
				},
			))
			.await;
		assert!(matches!(
			result,
			Err(Error::ProviderRouteUnavailable { model, refusal })
				if model == "vendor/model"
					&& refusal.tag == "vendor/route"
					&& refusal.reasons == vec![aidash_application::route_refusal::RouteReason::NotZeroDataRetention]
		));
		assert_eq!(counter.load(Ordering::SeqCst), 0);
	}

	#[tokio::test]
	async fn a_pinned_safety_retention_route_is_refused_at_zero_data_retention() {
		let responses = Arc::new(AtomicUsize::new(0));
		let counter = responses.clone();
		let app = Router::new()
			.route(
				"/v1/models/vendor/model/endpoints",
				get(|| async {
					Json(json!({"data":{"architecture":{"input_modalities":["text"]},"endpoints":[{"tag":"vendor/route","context_length":100000}]}}))
				}),
			)
			.route(
				"/v1/endpoints/zdr",
				get(|| async {
					Json(json!({"data":[{"model_id":"vendor/model","tag":"vendor/route","safety_retention":true}]}))
				}),
			)
			.route(
				"/v1/responses",
				post(move || {
					responses.fetch_add(1, Ordering::SeqCst);
					async { Json(responses_body(json!([]))) }
				}),
			);
		let mut config = config("http://unused", true);
		let now = chrono::Utc::now();
		config.provider_route = Some(ProviderRouteEvidence {
			tag: "vendor/route".into(),
			source: "administrator approval".into(),
			verified_at: now - chrono::Duration::minutes(1),
			expires_at: now + chrono::Duration::hours(1),
		});
		let (provider, _server) = openrouter_provider_at(
			app,
			config,
			Arc::new(AtomicUsize::new(0)),
			Some(aidash_domain::data_protection::Level::ZeroDataRetention),
		)
		.await;
		let result =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					provider
						.infer(outside, request(), &Recorder::default())
						.await
				},
			))
			.await;
		assert!(
			matches!(
				&result,
				Err(Error::ProviderRouteUnavailable { model, refusal })
					if model == "vendor/model"
						&& refusal.tag == "vendor/route"
						&& refusal.reasons == vec![aidash_application::route_refusal::RouteReason::SafetyRetentionOnly]
			),
			"{result:?}"
		);
		assert_eq!(counter.load(Ordering::SeqCst), 0);
	}

	#[tokio::test]
	async fn an_unavailable_zdr_list_refuses_a_safety_retention_call() {
		let responses = Arc::new(AtomicUsize::new(0));
		let counter = responses.clone();
		let app = Router::new()
			.route(
				"/v1/endpoints/zdr",
				get(|| async { StatusCode::SERVICE_UNAVAILABLE }),
			)
			.route(
				"/v1/responses",
				post(move || {
					responses.fetch_add(1, Ordering::SeqCst);
					async { Json(responses_body(json!([]))) }
				}),
			);
		// A fresh credential prevents reuse of another test's cached list.
		let (provider, _server) = openrouter_provider_at(
			app,
			config("http://unused", true),
			Arc::new(AtomicUsize::new(0)),
			Some(aidash_domain::data_protection::Level::SafetyRetention),
		)
		.await;
		let result =
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| {
					provider
						.infer(outside, request(), &Recorder::default())
						.await
				},
			))
			.await;
		assert!(result.is_err(), "{result:?}");
		assert_eq!(counter.load(Ordering::SeqCst), 0, "nothing is sent");
	}

	#[tokio::test]
	async fn context_overflow_and_provider_rejections_are_mapped_like_chat() {
		let app = Router::new().route(
			"/v1/responses",
			post(|| async {
				(
					StatusCode::BAD_REQUEST,
					Json(json!({"error":{"code":400,"message":"This endpoint's maximum context length is 8192 tokens"}})),
				)
			}),
		);
		let calls = Arc::new(AtomicUsize::new(0));
		let (provider, _server) =
			openrouter_provider(app, config("http://unused", true), calls).await;
		assert!(matches!(
			aidash_application::OutsideTx::with_owner(aidash_application::OutsideTx::with_root(
				|_| {},
				async |outside| provider
					.infer(outside, request(), &Recorder::default())
					.await
			))
			.await,
			Err(Error::ContextOverflow)
		));
	}

	#[tokio::test]
	async fn omitted_or_chat_wire_api_keeps_the_chat_completions_path() {
		for wire_api in [None, Some(WireApi::Chat)] {
			let seen = Arc::new(Mutex::new(Vec::<String>::new()));
			let history = seen.clone();
			let app = Router::new().route(
				"/v1/chat/completions",
				post(move |body: axum::body::Bytes| {
					let history = history.clone();
					async move {
						history
							.lock()
							.unwrap()
							.push(String::from_utf8(body.to_vec()).unwrap());
						Json(json!({
							"choices":[{"finish_reason":"stop","message":{"content":"chat"}}],
							"usage":{"prompt_tokens":1,"completion_tokens":1}
						}))
					}
				}),
			);
			let mut config = config("http://unused", false);
			config.wire_api = wire_api;
			let calls = Arc::new(AtomicUsize::new(0));
			let (provider, _server) = openrouter_provider(app, config, calls).await;
			let result = aidash_application::OutsideTx::with_owner(
				aidash_application::OutsideTx::with_root(
					|_| {},
					async |outside| {
						provider
							.infer(outside, request(), &Recorder::default())
							.await
					},
				),
			)
			.await
			.unwrap();
			assert_eq!(result.text, "chat");
			assert_eq!(
				seen.lock().unwrap().as_slice(),
				[
					r#"{"max_tokens":512,"messages":[{"content":"Be precise.","role":"system"},{"content":"{\"task\":\"summarize\"}","role":"user"}],"model":"vendor/model","plugins":[{"enabled":false,"id":"context-compression"}],"provider":{"allow_fallbacks":true,"only":["vendor/route"],"require_parameters":true,"zdr":true},"reasoning":{"effort":"high"},"tools":[{"function":{"description":"Search the thread","name":"search","parameters":{"properties":{"q":{"type":"string"}},"type":"object"}},"type":"function"}],"transforms":[]}"#
				]
			);
		}
	}

	#[tokio::test]
	async fn openrouter_responses_requires_a_provider_credential() {
		let mut config = config("http://unused", true);
		config.provider_credential = None;
		assert!(config.validate_wire_api().is_err());
		let result = crate::inference::salted_provider(
			crate::keyless::Clients::new(
				reqwest::Client::new(),
				std::time::Duration::from_secs(5),
				std::time::Duration::from_secs(5),
			)
			.unwrap(),
			config,
			Arc::new(WorkspaceAccess {
				endpoint: "http://127.0.0.1:9".into(),
				model: "vendor/model".into(),
				calls: Arc::new(AtomicUsize::new(0)),
				breakpoints: Default::default(),
			}),
			Context::default(),
			None,
		);
		assert!(result.is_err(), "{:?}", result.err());
	}
}

#[test]
fn provider_tools_responses_activity_is_distinct_from_client_calls_and_reasoning() {
	let value = json!({"status":"completed","output":[
        {"type":"web_search_call","id":"search","status":"completed","action":{"query":"test"}},
        {"type":"fusion_call","id":"panel","result":{"analysis":{"consensus":["Agreed"]},"responses":[{"model":"openai/gpt-4.1","content":"Panel answer","reasoning":"private"}]}},
        {"type":"message","content":[{"type":"output_text","text":"Answer","annotations":[{"type":"url_citation","url":"https://example.com"}]}]},
        {"type":"function_call","name":"openrouter:datetime","call_id":"clock","arguments":"{}"},
        {"type":"function_call_output","call_id":"clock","output":r#"{"datetime":"2026-10-27","reasoning":"private","encrypted_content":"private"}"#},
        {"type":"reasoning","summary":["private"]}
    ],"usage":{"input_tokens":10,"output_tokens":20,"server_tool_use":{"web_search_requests":1}}});
	let response = completed_with_cost(&value, None, true).unwrap();
	assert!(response.tool_calls.is_empty());
	assert_eq!(response.provider_activity.len(), 5);
	assert_eq!(response.provider_activity[0]["action"]["query"], "test");
	assert!(
		response.provider_activity[1]["result"]["responses"][0]
			.get("reasoning")
			.is_none()
	);
	assert_eq!(response.reported.server_tool_use["web_search_requests"], 1);
	let output = &response.provider_activity[4]["output"];
	assert_eq!(output["datetime"], "2026-10-27");
	assert!(output.get("reasoning").is_none());
	assert!(output.get("encrypted_content").is_none());
}

#[test]
fn warning_activity_retains_observable_results_and_replays_advisor_identity() {
	let items = vec![
		json!({"type":"openrouter:advisor","id":"a1","instance_name":"advisor_0","model":"vendor/advisor","status":"ok","prompt":"review","advice":"bounded advice"}),
		json!({"type":"openrouter:subagent","id":"s1","model":"vendor/worker","task_name":"summarize","task_description":"public input","outcome":"bounded outcome","reasoning_details":["private"]}),
		json!({"type":"shell_call","id":"cmd1","call_id":"c1","action":{"commands":["printf hello"],"timeout_ms":100,"max_output_length":32}}),
		json!({"type":"shell_call_output","call_id":"c1","container_id":"aidash_run","output":[{"stdout":"hello","stderr":"","outcome":{"type":"exit","exit_code":0}}],"files":[{"type":"container_file_citation","file_id":"cfile_report","filename":"report.txt"}]}),
		json!({"type":"openrouter:experimental__search_models","models":[{"id":"vendor/model"}],"total_results":1,"showing":1}),
		json!({"type":"tool_search_output","id":"t1","tools":[{"type":"function","name":"approved_function"}]}),
	];
	let mut output = items.clone();
	output.push(json!({"type":"message","content":[{"type":"output_text","text":"done"}]}));
	let response = completed_with_cost(&json!({"status":"completed","output":output,"usage":{"server_tool_use":{"shell_requests":1},"input_tokens":10,"output_tokens":20}}),None,true).unwrap();
	assert!(response.tool_calls.is_empty());
	assert_eq!(response.provider_activity.len(), 6);
	assert_eq!(response.provider_activity[0], items[0]);
	assert_eq!(response.provider_activity[3], items[3]);
	assert!(
		!serde_json::to_string(&response.provider_activity)
			.unwrap()
			.contains("private")
	);
	let mut context = aidash_domain::context::Context::default();
	context.push(aidash_domain::context::ContextEvent::Assistant {
		epoch: 1,
		text: response.text,
		calls: vec![],
		provider_activity: response.provider_activity.clone(),
		reasoning: None,
	});
	let request = ModelRequest {
		context: aidash_domain::provider::ModelContext::Native(
			aidash_domain::projection::native::native_context(&context, &Value::Null),
		),
		..Default::default()
	};
	let body = input::encoded_openrouter_input_body(&request).unwrap();
	let replayed: Vec<_> = body["input"]
		.as_array()
		.unwrap()
		.iter()
		.filter(|item| {
			item["type"]
				.as_str()
				.is_some_and(aidash_domain::tool::provider_tools::replayable)
		})
		.cloned()
		.collect();
	assert_eq!(replayed, response.provider_activity);
	assert!(
		!request
			.input_body()
			.to_string()
			.contains("_provider_activity")
	);
}

fn in_history_request() -> ModelRequest {
	use aidash_domain::exposure::ExposureEntry;
	let mut request = request();
	request.in_history_exposure = true;
	request.context = ModelContext::Native(NativeContext {
		standalone: false,
		attachments: vec![],
		history: vec![
			NativeMessage::Assistant {
				text: Some("Loading".into()),
				tool_calls: vec![],
				reasoning: None,
			},
			NativeMessage::Exposure {
				entry: ExposureEntry {
					generation: 0,
					tools: vec![aidash_domain::provider::ToolSpec {
						name: "file_search".into(),
						description: "Search files".into(),
						parameters: json!({"type":"object"}),
					}],
					skills: vec![],
				},
			},
		],
		volatile: "{}".into(),
		harness: None,
		revision: Default::default(),
		run_message_summary: None,
	});
	request
}

#[test]
fn plan_in_history_bodies_lead_with_instructions_then_the_head_tools() {
	let body = request_body(&config(), &in_history_request(), Some("salt\n"), None).unwrap();
	assert!(body.get("tools").is_none());
	let input = body["input"].as_array().unwrap();
	assert_eq!(input[0]["role"], "developer");
	assert!(
		input[0]["content"][0]["text"]
			.as_str()
			.unwrap()
			.starts_with("salt\n")
	);
	assert_eq!(input[1]["type"], "additional_tools");
	assert_eq!(input[1]["tools"][0]["tools"][0]["name"], "search");
	assert_eq!(input[2]["role"], "assistant");
	assert_eq!(input[3]["type"], "additional_tools");
	assert_eq!(input[3]["tools"][0]["tools"][0]["name"], "file_search");
	// The head bytes do not move when a later Entry is appended.
	let mut earlier = in_history_request();
	if let ModelContext::Native(native) = &mut earlier.context {
		native.history.truncate(1);
	}
	let before = request_body(&config(), &earlier, Some("salt\n"), None).unwrap();
	assert_eq!(
		before["input"].as_array().unwrap()[..3],
		body["input"].as_array().unwrap()[..3]
	);
}

#[test]
fn openrouter_in_history_bodies_use_flat_tools_and_tool_choice_none() {
	let mut request = in_history_request();
	request.tool_choice_none = true;
	let body = openrouter_request_body(&config(), &request, None, None, vec![], Default::default())
		.unwrap();
	assert!(body.get("tools").is_none());
	assert_eq!(body["tool_choice"], "none");
	let input = body["input"].as_array().unwrap();
	assert_eq!(input[1]["type"], "additional_tools");
	assert_eq!(input[1]["tools"][0]["name"], "search");
	assert_eq!(input[3]["tools"][0]["name"], "file_search");
}

#[test]
fn a_400_naming_additional_tools_is_an_exposure_rejection() {
	let body = json!({"error":{"message":"Unknown input item type: additional_tools"}});
	let in_history = in_history_request();
	let error = super::super::exposure_rejection(400, Some(&body), &in_history).unwrap();
	assert!(matches!(
		error,
		Error::ProviderRejected { status: 400, reason }
			if reason.starts_with(aidash_domain::exposure::EXPOSURE_ENTRIES_REJECTED)
	));
	// Neither a head-rebuild request nor an unrelated 400 or 500 qualifies.
	assert!(super::super::exposure_rejection(400, Some(&body), &request()).is_none());
	let other = json!({"error":{"message":"bad temperature"}});
	assert!(super::super::exposure_rejection(400, Some(&other), &in_history).is_none());
	assert!(super::super::exposure_rejection(500, Some(&body), &in_history).is_none());
	let chat = json!({"error":{"message":"tool capability_call has an invalid schema"}});
	assert!(super::super::exposure_rejection(400, Some(&chat), &in_history).is_some());
}

#[test]
fn plan_and_router_omit_ordinary_output_caps() {
	let mut req = request();
	req.max_output_tokens = None;
	let plan = request_body(&config(), &req, None, None).unwrap();
	let router =
		openrouter_request_body(&config(), &req, None, None, vec![], Default::default()).unwrap();
	for body in [&plan, &router] {
		assert!(body.get("max_tokens").is_none() && body.get("max_output_tokens").is_none());
	}
	assert_eq!(
		router["plugins"],
		json!([{"id":"context-compression","enabled":false}])
	);
	assert_eq!(router["truncation"], "disabled");
	assert!(plan.get("plugins").is_none());
}
