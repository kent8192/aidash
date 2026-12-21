use super::*;
use aidash_domain::provider::usage::ProviderCost;
use std::sync::mpsc;

struct Recorder(mpsc::Sender<InferenceProgress>);

impl InferenceProgressSink for Recorder {
	fn offer(&self, progress: InferenceProgress) {
		self.0.send(progress).unwrap();
	}
}

fn recorder() -> (Recorder, mpsc::Receiver<InferenceProgress>) {
	let (sender, received) = mpsc::channel();
	(Recorder(sender), received)
}

fn sse(chunks: &[Value], done: bool) -> Vec<u8> {
	let mut body = String::from(": OPENROUTER PROCESSING\n\n");
	for chunk in chunks {
		body.push_str(&format!("data: {chunk}\r\n\r\n"));
	}
	if done {
		body.push_str("data: [DONE]\n\n");
	}
	body.into_bytes()
}

fn delta(delta: Value) -> Value {
	json!({"choices":[{"index":0,"delta":delta,"finish_reason":null}]})
}

fn finish(reason: &str) -> Value {
	json!({"choices":[{"index":0,"delta":{},"finish_reason":reason}]})
}

fn usage() -> Value {
	json!({"choices":[],"usage":{"prompt_tokens":12,"completion_tokens":7}})
}

/// OpenRouter's usage chunk: an empty delta that repeats the terminal reason
/// and carries the accounting, followed by `[DONE]`.
fn accounting(reason: &str) -> Value {
	json!({"choices":[{"index":0,"delta":{"role":"assistant","content":""},
		"finish_reason":reason,"native_finish_reason":reason}],
		"usage":{"prompt_tokens":12,"completion_tokens":7}})
}

fn assemble(
	bytes: &[u8],
	split: usize,
	limit: usize,
) -> (Result<ModelResponse>, Vec<InferenceProgress>) {
	let (recorder, received) = recorder();
	let mut assembler = StreamAssembler::new(&recorder, limit);
	let mut result = Ok(());
	for chunk in bytes.chunks(split) {
		if let Err(error) = assembler.push(chunk) {
			result = Err(error);
			break;
		}
	}
	let response = result.and_then(|()| assembler.finish());
	(response, received.try_iter().collect())
}

fn same_outcome(streamed: Result<ModelResponse>, whole: Value) {
	match (streamed, parse_openai(whole.to_string().as_bytes())) {
		(Ok(streamed), Ok(whole)) => assert_eq!(
			serde_json::to_value(streamed).unwrap(),
			serde_json::to_value(whole).unwrap()
		),
		(Err(streamed), Err(whole)) => assert_eq!(streamed.to_string(), whole.to_string()),
		(streamed, whole) => panic!("streamed {streamed:?} but non-streamed {whole:?}"),
	}
}

#[rstest::rstest]
fn streamed_text_matches_the_non_streamed_completion(#[values(1, 7, 4096)] split: usize) {
	// Arrange
	let body = sse(
		&[
			delta(json!({"role":"assistant","content":""})),
			delta(json!({"reasoning":"private chain of thought"})),
			delta(json!({"content":"Hello, "})),
			delta(json!({"content":"世界"})),
			finish("stop"),
			usage(),
		],
		true,
	);

	// Act
	let (response, progress) = assemble(&body, split, 1_048_576);

	// Assert
	same_outcome(
		response,
		json!({"choices":[{"finish_reason":"stop","message":{"content":"Hello, 世界","reasoning":"private chain of thought"}}],
			"usage":{"prompt_tokens":12,"completion_tokens":7}}),
	);
	assert_eq!(
		progress,
		[
			InferenceProgress::Text {
				text: "Hello, ".into()
			},
			InferenceProgress::Text {
				text: "世界".into()
			},
		]
	);
}

#[rstest::rstest]
fn streamed_tool_calls_match_and_never_disclose_arguments(#[values(1, 13, 4096)] split: usize) {
	// Arrange
	let body = sse(
		&[
			delta(
				json!({"tool_calls":[{"index":0,"id":"call-1","type":"function",
				"function":{"name":"read","arguments":""}}]}),
			),
			delta(json!({"tool_calls":[{"index":0,"function":{"arguments":"{\"path\":"}}]})),
			delta(
				json!({"tool_calls":[{"index":1,"id":"call-2","type":"function",
				"function":{"name":"write","arguments":"{\"secret\":"}}]}),
			),
			delta(json!({"tool_calls":[{"index":0,"function":{"arguments":"\"notes\"}"}}]})),
			delta(json!({"tool_calls":[{"index":1,"function":{"arguments":"\"hidden\"}"}}]})),
			finish("tool_calls"),
			usage(),
		],
		true,
	);

	// Act
	let (response, progress) = assemble(&body, split, 1_048_576);

	// Assert
	same_outcome(
		response,
		json!({"choices":[{"finish_reason":"tool_calls","message":{"content":null,"tool_calls":[
			{"id":"call-1","type":"function","function":{"name":"read","arguments":"{\"path\":\"notes\"}"}},
			{"id":"call-2","type":"function","function":{"name":"write","arguments":"{\"secret\":\"hidden\"}"}}
		]}}],"usage":{"prompt_tokens":12,"completion_tokens":7}}),
	);
	let disclosed = serde_json::to_string(&progress).unwrap();
	for argument in ["path", "notes", "secret", "hidden"] {
		assert!(!disclosed.contains(argument), "disclosed {argument}");
	}
	assert_eq!(
		progress.last().unwrap(),
		&InferenceProgress::ToolCall {
			index: 1,
			id: Some("call-2".into()),
			name: Some("write".into()),
			argument_bytes: "{\"secret\":\"hidden\"}".len() as u64,
		}
	);
	assert!(progress.contains(&InferenceProgress::ToolCall {
		index: 0,
		id: Some("call-1".into()),
		name: Some("read".into()),
		argument_bytes: "{\"path\":".len() as u64,
	}));
}

#[rstest::rstest]
#[case::missing_done(vec![
	delta(json!({"tool_calls":[{"index":0,"id":"call-1","function":{"name":"run","arguments":"{}"}}]})),
	finish("tool_calls"),
], false)]
#[case::missing_finish_reason(vec![
	delta(json!({"tool_calls":[{"index":0,"id":"call-1","function":{"name":"run","arguments":"{}"}}]})),
], true)]
fn incomplete_streams_produce_no_response(#[case] chunks: Vec<Value>, #[case] done: bool) {
	// Act
	let (response, _) = assemble(&sse(&chunks, done), 4096, 1_048_576);

	// Assert
	assert!(matches!(response, Err(Error::Upstream(_))));
}

#[rstest::rstest]
#[case::length(
	vec![delta(json!({"content":"partial"})), finish("length")],
	json!({"finish_reason":"length","message":{"content":"partial"}})
)]
#[case::refusal(
	vec![delta(json!({"refusal":"I cannot"})), finish("stop")],
	json!({"finish_reason":"stop","message":{"content":"","refusal":"I cannot"}})
)]
#[case::duplicate_ids(
	vec![
		delta(json!({"tool_calls":[{"index":0,"id":"same","function":{"name":"a","arguments":"{}"}}]})),
		delta(json!({"tool_calls":[{"index":1,"id":"same","function":{"name":"b","arguments":"{}"}}]})),
		finish("tool_calls"),
	],
	json!({"finish_reason":"tool_calls","message":{"tool_calls":[
		{"id":"same","function":{"name":"a","arguments":"{}"}},
		{"id":"same","function":{"name":"b","arguments":"{}"}}
	]}})
)]
#[case::empty_id(
	vec![
		delta(json!({"tool_calls":[{"index":0,"id":"","function":{"name":"a","arguments":"{}"}}]})),
		finish("tool_calls"),
	],
	json!({"finish_reason":"tool_calls","message":{"tool_calls":[
		{"function":{"name":"a","arguments":"{}"}}
	]}})
)]
#[case::finish_reason_disagrees_with_calls(
	vec![
		delta(json!({"tool_calls":[{"index":0,"id":"one","function":{"name":"a","arguments":"{}"}}]})),
		finish("stop"),
	],
	json!({"finish_reason":"stop","message":{"tool_calls":[
		{"id":"one","function":{"name":"a","arguments":"{}"}}
	]}})
)]
fn invalid_streams_fail_like_non_streamed_responses(
	#[case] chunks: Vec<Value>,
	#[case] choice: Value,
) {
	// Act
	let (response, _) = assemble(&sse(&chunks, true), 4096, 1_048_576);

	// Assert
	assert!(response.is_err());
	same_outcome(response, json!({"choices":[choice]}));
}

/// Broken argument text in a complete response is a Rejected Call, not a
/// failed model call, and streaming does not change that (#1193).
#[rstest::rstest]
#[case::arguments_are_not_an_object("[1]", "invalid arguments: expected a JSON object, got array")]
#[case::arguments_are_not_json("{\"a\":", "invalid arguments: not valid JSON (")]
fn broken_arguments_stream_like_non_streamed_responses(
	#[case] arguments: &str,
	#[case] error: &str,
) {
	// Arrange
	let chunks = [
		delta(
			json!({"tool_calls":[{"index":0,"id":"one","function":{"name":"a","arguments":arguments}}]}),
		),
		finish("tool_calls"),
	];

	// Act
	let (response, _) = assemble(&sse(&chunks, true), 4096, 1_048_576);

	// Assert
	let call = &response.as_ref().unwrap().tool_calls[0];
	assert!(call.unparsed_arguments().unwrap().starts_with(error));
	same_outcome(
		response,
		json!({"choices":[{"finish_reason":"tool_calls","message":{"tool_calls":[
			{"id":"one","function":{"name":"a","arguments":arguments}}
		]}}]}),
	);
}

#[rstest::rstest]
#[case::context_length(400, "maximum context length exceeded", true)]
#[case::context_code(400, "context_length_exceeded", true)]
#[case::context_payload(413, "prompt is too long", true)]
#[case::media_payload(413, "Audio exceeds the duration limit", false)]
#[case::unproven(400, "invalid request", false)]
fn streamed_rejections_require_context_evidence_for_recovery(
	#[case] status: u16,
	#[case] message: &str,
	#[case] overflow: bool,
) {
	// Arrange: a valid stream can still end in a provider rejection.
	let error = json!({"error": {"code": status, "message": message}});
	// Act: classify the provider's terminal error without leaking its body.
	let (result, _) = assemble(&sse(&[error], true), 4096, 1_048_576);
	// Assert: transport size alone never proves context exhaustion.
	if overflow {
		assert!(matches!(result, Err(Error::ContextOverflow)));
	} else if status == 413 {
		assert!(matches!(
			result,
			Err(Error::ProviderInputTooLarge { status: 413, .. })
		));
	} else {
		assert!(
			matches!(result, Err(Error::ProviderRejected { status: actual, .. }) if actual == status)
		);
	}
}

/// OpenRouter's canonical `error_type` alone separates an input context
/// refusal and a payload refusal from other failures, whatever the message.
#[rstest::rstest]
#[case::context(400, "context_length_exceeded", Some(true))]
#[case::payload(400, "payload_too_large", Some(false))]
#[case::other(400, "invalid_request", None)]
fn streamed_typed_rejections_need_no_provider_prose(
	#[case] status: u16,
	#[case] kind: &str,
	#[case] overflow: Option<bool>,
) {
	let error = json!({"error": {"code": status, "message": "Provider returned error",
		"metadata": {"error_type": kind}}});
	let (result, _) = assemble(&sse(&[error], true), 4096, 1_048_576);
	match overflow {
		Some(true) => assert!(matches!(result, Err(Error::ContextOverflow)), "{result:?}"),
		Some(false) => assert!(
			matches!(result, Err(Error::ProviderInputTooLarge { .. })),
			"{result:?}"
		),
		None => assert!(
			matches!(result, Err(Error::ProviderRejected { .. })),
			"{result:?}"
		),
	}
}

#[rstest::rstest]
fn mid_stream_errors_are_sanitized_provider_rejections() {
	// Arrange
	let error = json!({"error":{"code":503,"message":"token=private upstream failure"},
		"choices":[{"index":0,"delta":{"content":""},"finish_reason":"error"}]});
	let unexplained = finish("error");
	let audio = json!({"error":{"code":"invalid","message":"Audio exceeds the duration limit"}});

	// Act
	let results = [error, unexplained, audio].map(|chunk| {
		assemble(
			&sse(&[delta(json!({"content":"Hi"})), chunk], true),
			4096,
			1_048_576,
		)
		.0
	});

	// Assert
	assert!(
		matches!(&results[0], Err(Error::ProviderRejected { status: 503, reason })
		if reason == "upstream rejected the request")
	);
	assert!(
		matches!(&results[1], Err(Error::ProviderRejected { status: 502, reason })
		if reason == "upstream rejected the request")
	);
	assert!(
		matches!(&results[2], Err(Error::ProviderRejected { status: 502, reason })
		if reason == "Audio exceeds the provider limit")
	);
}

#[rstest::rstest]
fn oversized_streams_fail_like_oversized_bodies() {
	// Arrange
	let chunks: Vec<Value> = (0..8)
		.map(|_| delta(json!({"content":"0123456789"})))
		.chain([finish("stop")])
		.collect();
	let unterminated = vec![b'x'; 128];

	// Act
	let (assembled, _) = assemble(&sse(&chunks, true), 4096, 64);
	let (line, _) = assemble(&unterminated, 16, 64);

	// Assert
	for result in [assembled, line] {
		assert!(
			matches!(result, Err(Error::Upstream(message)) if message.to_string() == "response exceeds 64 bytes")
		);
	}
}

#[rstest::rstest]
#[case::empty_reasoning(json!({"choices":[{"delta":{"reasoning":""}}]}))]
#[case::unknown_field(json!({"padding":"0123456789012345678901234567"}))]
fn events_without_assembled_text_count_toward_the_stream_cap(#[case] event: Value) {
	// Arrange: each event fits the 64-byte line bound and adds nothing assembled.
	let events = vec![event; 8192 / 40 + 1];
	let body = sse(&events, true);

	// Act
	let (result, _) = assemble(&body, 4096, 64);

	// Assert
	assert!(
		matches!(result, Err(Error::Upstream(message)) if message.to_string() == "response stream exceeds 8192 bytes")
	);
}

#[rstest::rstest]
#[case::both_unindexed(
	json!([{"delta":{"content":"one"}},{"delta":{"content":"two"}}]),
	"provider stream returned ambiguous unindexed choices"
)]
#[case::one_unindexed(
	json!([{"index":0,"delta":{"content":"one"}},{"delta":{"content":"two"}}]),
	"provider stream returned ambiguous unindexed choices"
)]
#[case::duplicate_zero(
	json!([{"index":0,"delta":{"content":"one"}},{"index":0,"delta":{"content":"two"}}]),
	"provider stream returned duplicate choice 0"
)]
fn ambiguous_choice_zero_is_rejected(#[case] choices: Value, #[case] expected: &str) {
	// Arrange
	let body = sse(&[json!({"choices":choices}), finish("stop")], true);

	// Act
	let (result, _) = assemble(&body, 4096, 1_048_576);

	// Assert
	assert!(matches!(result, Err(Error::Upstream(message)) if message.to_string() == expected));
}

#[rstest::rstest]
fn bare_cr_line_endings_match_lf(#[values(1, 7, 4096)] split: usize) {
	// Arrange
	let chunks = [delta(json!({"content":"Done"})), finish("stop"), usage()];
	let lf = sse(&chunks, true);
	let cr: Vec<u8> = String::from_utf8(lf.clone())
		.unwrap()
		.replace("\r\n", "\n")
		.replace('\n', "\r")
		.into_bytes();

	// Act
	let (from_cr, _) = assemble(&cr, split, 1_048_576);
	let (from_lf, _) = assemble(&lf, split, 1_048_576);

	// Assert
	assert_eq!(
		serde_json::to_value(from_cr.unwrap()).unwrap(),
		serde_json::to_value(from_lf.unwrap()).unwrap()
	);
}

#[rstest::rstest]
fn a_leading_bom_is_ignored_only_at_the_stream_start(#[values(1, 2, 7, 4096)] split: usize) {
	// Arrange
	let chunks = [delta(json!({"content":"Done"})), finish("stop"), usage()];
	let plain = sse(&chunks, true);
	// The BOM must directly precede the first `data:` field, not a comment.
	let first = plain.strip_prefix(b": OPENROUTER PROCESSING\n\n").unwrap();
	let mut with_bom = b"\xEF\xBB\xBF".to_vec();
	with_bom.extend_from_slice(first);
	let mut later = sse(&chunks[..1], false);
	later.extend_from_slice(b"\xEF\xBB\xBFdata: ");
	later.extend_from_slice(delta(json!({"content":"!"})).to_string().as_bytes());
	later.extend_from_slice(b"\n\n");
	later.extend_from_slice(&sse(&chunks[1..], true));

	// Act
	let (from_bom, _) = assemble(&with_bom, split, 1_048_576);
	let (from_plain, _) = assemble(&plain, split, 1_048_576);
	let (from_later, _) = assemble(&later, split, 1_048_576);

	// Assert: the first event's content survives, and a later BOM is no BOM.
	assert_eq!(
		serde_json::to_value(from_bom.unwrap()).unwrap(),
		serde_json::to_value(from_plain.unwrap()).unwrap()
	);
	assert_eq!(from_later.unwrap().text, "Done");
}

#[rstest::rstest]
#[case::text(
	vec![delta(json!({"content":"Done"})), finish("stop")],
	json!({"finish_reason":"stop","message":{"content":"Done"}})
)]
#[case::tool_calls(
	vec![
		delta(json!({"tool_calls":[{"index":0,"id":"call-1","function":{"name":"run","arguments":"{}"}}]})),
		finish("tool_calls"),
	],
	json!({"finish_reason":"tool_calls","message":{"tool_calls":[
		{"id":"call-1","function":{"name":"run","arguments":"{}"}}
	]}})
)]
fn an_openrouter_usage_chunk_repeating_the_finish_reason_is_accounting(
	#[case] mut chunks: Vec<Value>,
	#[case] choice: Value,
	#[values(1, 13, 4096)] split: usize,
) {
	// Arrange: the terminal reason appears on the finishing chunk and again on
	// the usage chunk, which the provider documents as accounting.
	let reason = choice["finish_reason"].as_str().unwrap();
	chunks.push(accounting(reason));
	let body = sse(&chunks, true);

	// Act
	let (response, _) = assemble(&body, split, 1_048_576);

	// Assert: it assembles, and the usage on the repeated chunk is recorded.
	let response = response.unwrap();
	assert_eq!((response.input_tokens, response.output_tokens), (12, 7));
	assert!(response.usage_complete);
	same_outcome(
		Ok(response),
		json!({"choices":[choice], "usage":{"prompt_tokens":12,"completion_tokens":7}}),
	);
}

#[rstest::rstest]
#[case::text(delta(json!({"content":"late"})))]
#[case::tool_call(delta(json!({"tool_calls":[{"index":0,"id":"call-1","function":{"name":"run","arguments":"{}"}}]})))]
#[case::second_reason(finish("length"))]
#[case::same_reason_text(json!({"choices":[{"index":0,"delta":{"content":"late"},"finish_reason":"stop"}]}))]
#[case::same_reason_tool_call(json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call-1","function":{"name":"run","arguments":"{}"}}]},"finish_reason":"stop"}]}))]
fn choice_output_after_the_finish_reason_is_rejected(#[case] late: Value) {
	// Arrange
	let body = sse(
		&[
			delta(json!({"content":"Done"})),
			finish("stop"),
			late,
			usage(),
		],
		true,
	);

	// Act
	let (result, _) = assemble(&body, 4096, 1_048_576);

	// Assert
	assert!(
		matches!(result, Err(Error::Upstream(message)) if message.to_string() == "provider stream continued after its finish reason")
	);
}

#[rstest::rstest]
fn usage_and_empty_deltas_after_the_finish_reason_are_accepted() {
	// Arrange
	let body = sse(
		&[
			delta(json!({"content":"Done"})),
			finish("stop"),
			delta(json!({"content":""})),
			usage(),
		],
		true,
	);

	// Act
	let (result, _) = assemble(&body, 4096, 1_048_576);

	// Assert
	assert_eq!(result.unwrap().text, "Done");
}

/// A parsed `Value` would round the cost to the nearest `f64` before the
/// nanocredit conversion, unlike the raw decimal of a non-streamed body.
#[rstest::rstest]
fn streamed_cost_keeps_the_raw_decimal(#[values(1, 7, 4096)] split: usize) {
	// Arrange
	let usage = r#"{"prompt_tokens":1,"completion_tokens":1,"cost":0.1234567890000000000000000001,"cost_details":{"upstream_inference_cost":1.0000000000000000000000000001e-9}}"#;
	let mut body = sse(&[delta(json!({"content":"done"})), finish("stop")], false);
	body.extend_from_slice(
		format!("data: {{\"choices\":[],\"usage\":{usage}}}\n\ndata: [DONE]\n\n").as_bytes(),
	);
	let whole = format!(
		r#"{{"choices":[{{"finish_reason":"stop","message":{{"content":"done"}}}}],"usage":{usage}}}"#
	);

	// Act
	let (result, _) = assemble(&body, split, 1_048_576);

	// Assert
	let reported = result.unwrap().reported;
	assert_eq!(
		reported.cost,
		Some(ProviderCost {
			nanocredits: 123_456_790,
			upstream_nanocredits: Some(2)
		})
	);
	assert_eq!(reported, parse_openai(whole.as_bytes()).unwrap().reported);
}

#[rstest::rstest]
#[case::consistent(false)]
#[case::conflicting_route(true)]
fn streamed_identity_merges_explicit_fields_and_keeps_conflicts_unknown(
	#[case] conflicting: bool,
	#[values(1, 13, 4096)] split: usize,
) {
	let mut first = delta(json!({"content":"done"}));
	first["model"] = json!("actual/model");
	first["provider"] = json!("Actual Provider");
	first["id"] = json!("generation-1");
	first["provider_route"] = json!("actual/region");
	let second = json!({"choices":[], "provider_route": if conflicting { "other/region" } else { "actual/region" }, "metadata":{"prompt":"must not persist"}});
	let last = json!({"choices":[], "provider_route":"actual/region", "usage":{"prompt_tokens":12,"completion_tokens":7}});
	let body = sse(&[first, second, finish("stop"), last], true);
	let (result, _) = assemble(&body, split, 1_048_576);
	let identity = result.unwrap().reported.provider_identity.unwrap();
	assert_eq!(identity.reported_model.as_deref(), Some("actual/model"));
	assert_eq!(
		identity.reported_provider.as_deref(),
		Some("Actual Provider")
	);
	assert_eq!(
		identity.provider_request_id.as_deref(),
		Some("generation-1")
	);
	assert_eq!(
		identity.reported_route.as_deref(),
		(!conflicting).then_some("actual/region")
	);
}

#[rstest::rstest]
fn a_sole_unindexed_choice_is_choice_zero() {
	// Arrange
	let body = sse(
		&[
			json!({"choices":[{"delta":{"content":"only"}}]}),
			json!({"choices":[{"index":1,"delta":{"content":"other"}}]}),
			finish("stop"),
		],
		true,
	);

	// Act
	let (result, _) = assemble(&body, 4096, 1_048_576);

	// Assert
	assert_eq!(result.unwrap().text, "only");
}

#[rstest::rstest]
fn comments_count_as_liveness_only_before_output() {
	// Arrange
	let (recorder, received) = recorder();
	let mut assembler = StreamAssembler::new(&recorder, 1_048_576);

	// Act
	let comment = assembler.push(b": OPENROUTER PROCESSING\n\n").unwrap();
	let blank = assembler.push(b"\n").unwrap();
	let empty = assembler.push(b"data:\n\ndata\n\n").unwrap();
	let event = format!("data: {}\n\n", delta(json!({"reasoning":"thinking"})));
	let (head, tail) = event.split_at(event.len() - 1);
	let partial = assembler.push(head.as_bytes()).unwrap();
	let reasoning = assembler.push(tail.as_bytes()).unwrap();
	let after_output = assembler.push(b": keepalive\n\n").unwrap();

	// Assert
	assert!(comment && reasoning);
	assert!(!blank && !empty && !partial && !after_output);
	assert!(received.try_recv().is_err());
}

#[rstest::rstest]
fn large_text_deltas_are_offered_within_the_item_bound() {
	// Arrange
	let text = "é".repeat(MAX_PROGRESS_ITEM_BYTES);
	let body = sse(&[delta(json!({"content":text})), finish("stop")], true);

	// Act
	let (response, progress) = assemble(&body, 4096, 1_048_576);

	// Assert
	assert_eq!(response.unwrap().text, text);
	assert!(
		progress
			.iter()
			.all(|item| item.weight() <= MAX_PROGRESS_ITEM_BYTES / 2)
	);
	let offered: String = progress
		.into_iter()
		.map(|item| match item {
			InferenceProgress::Text { text } => text,
			other => panic!("unexpected progress {other:?}"),
		})
		.collect();
	assert_eq!(offered, text);
}

#[rstest::rstest]
#[case::explicit(json!([
	{"index":0,"id":"call-1","function":{"name":"run","arguments":"{\"a\":"}},
	{"index":0,"function":{"arguments":"1}"}}
]))]
#[case::explicit_one(json!([
	{"index":1,"id":"call-2","function":{"name":"run","arguments":"{}"}},
	{"index":1,"function":{"arguments":""}}
]))]
fn repeated_tool_call_indices_in_one_delta_are_rejected(#[case] calls: Value) {
	// Arrange
	let body = sse(
		&[delta(json!({"tool_calls":calls})), finish("tool_calls")],
		true,
	);

	// Act
	let (result, _) = assemble(&body, 4096, 1_048_576);

	// Assert
	assert!(
		matches!(result, Err(Error::Upstream(message)) if message.to_string() == "provider stream repeated a tool call index in one delta")
	);
}

#[rstest::rstest]
#[case::several_in_one_delta(vec![delta(json!({"tool_calls":[
	{"id":"call-1","function":{"name":"read","arguments":"{}"}},
	{"id":"call-2","function":{"name":"write","arguments":"{}"}}
]}))])]
#[case::after_another_call(vec![
	delta(json!({"tool_calls":[
		{"index":0,"id":"call-1","function":{"name":"read","arguments":""}},
		{"index":1,"id":"call-2","function":{"name":"write","arguments":""}}
	]})),
	delta(json!({"tool_calls":[{"function":{"arguments":"{}"}}]})),
])]
#[case::before_another_call(vec![
	delta(json!({"tool_calls":[{"id":"call-1","function":{"name":"read","arguments":"{}"}}]})),
	delta(json!({"tool_calls":[{"index":1,"id":"call-2","function":{"name":"write","arguments":"{}"}}]})),
])]
fn unindexed_fragments_are_rejected_once_several_calls_exist(#[case] mut chunks: Vec<Value>) {
	// Arrange
	chunks.push(finish("tool_calls"));
	let body = sse(&chunks, true);

	// Act
	let (result, _) = assemble(&body, 4096, 1_048_576);

	// Assert
	assert!(
		matches!(result, Err(Error::Upstream(message)) if message.to_string() == "provider stream returned ambiguous unindexed tool calls")
	);
}

#[rstest::rstest]
fn a_sole_unindexed_tool_call_assembles_across_deltas() {
	// Arrange
	let body = sse(
		&[
			delta(
				json!({"tool_calls":[{"id":"call-1","function":{"name":"read","arguments":"{\"path\":"}}]}),
			),
			delta(json!({"tool_calls":[{"function":{"arguments":"\"notes\"}"}}]})),
			finish("tool_calls"),
		],
		true,
	);

	// Act
	let (response, _) = assemble(&body, 4096, 1_048_576);

	// Assert
	same_outcome(
		response,
		json!({"choices":[{"finish_reason":"tool_calls","message":{"content":null,"tool_calls":[
			{"id":"call-1","type":"function","function":{"name":"read","arguments":"{\"path\":\"notes\"}"}}
		]}}]}),
	);
}

#[rstest::rstest]
fn each_new_tool_call_is_charged_its_structure() {
	// Arrange: empty fragments under distinct indices assemble no strings.
	let limit = 4 * TOOL_CALL_STRUCTURE_BYTES;
	let chunks: Vec<Value> = (0..5)
		.map(|index| delta(json!({"tool_calls":[{"index":index}]})))
		.collect();
	let repeated: Vec<Value> = (0..5)
		.map(|_| delta(json!({"tool_calls":[{"index":0,"function":{"arguments":""}}]})))
		.collect();

	// Act
	let (distinct, progress) = assemble(&sse(&chunks, false), 4096, limit);
	let (same, _) = assemble(&sse(&repeated, false), 4096, limit);

	// Assert: the fifth call exceeds the cap; fragments of one call do not.
	assert!(
		matches!(distinct, Err(Error::Upstream(message)) if message.to_string() == format!("response exceeds {limit} bytes"))
	);
	assert_eq!(progress.len(), 4);
	assert!(
		!matches!(same, Err(Error::Upstream(message)) if message.to_string().starts_with("response exceeds"))
	);
}

#[test]
fn provider_tools_streamed_annotations_are_retained_with_reported_usage() {
	let bytes = sse(
		&[
			delta(
				json!({"content":"Reported source","annotations":[{"type":"url_citation","url_citation":{"url":"https://example.com"}}]}),
			),
			finish("stop"),
			json!({"choices":[{"index":0,"delta":{"annotations":[{"type":"url_citation","url_citation":{"url":"https://example.com"}}]},"finish_reason":"stop"}],"usage":{"prompt_tokens":12,"completion_tokens":7,"server_tool_use":{"web_search_requests":1},"cost":0.007}}),
		],
		true,
	);
	let (response, _) = assemble(&bytes, 13, 4096);
	let response = response.unwrap();
	assert_eq!(
		response.provider_activity[0]["url_citation"]["url"],
		"https://example.com"
	);
	assert_eq!(response.reported.server_tool_use["web_search_requests"], 1);
	assert_eq!(response.reported.cost.unwrap().nanocredits, 7_000_000);
}

/// Streamed `reasoning_details` fragments assemble into the entries a
/// non-streamed message carries (#942): fragments of one `index` concatenate
/// their text, a signature arriving last joins its entry, and Gemini-style
/// signature and encrypted entries stay whole and in order. Reasoning is
/// captured, never offered as progress.
#[rstest::rstest]
fn streamed_reasoning_details_match_the_non_streamed_message(#[values(1, 11, 4096)] split: usize) {
	// Arrange
	let text = |text: &str, signature: Value| json!({"type":"reasoning.text","text":text,"signature":signature,"format":"google-gemini-v1","index":0});
	let body = sse(
		&[
			delta(
				json!({"role":"assistant","content":"","reasoning":"Let me ","reasoning_details":[text("Let me ", Value::Null)]}),
			),
			delta(json!({"reasoning":"check.","reasoning_details":[text("check.", Value::Null)]})),
			delta(json!({"reasoning_details":[text("", json!("sig-text"))]})),
			delta(json!({"reasoning_details":[
				{"type":"reasoning.encrypted","data":"gemini-thought-signature","id":"call_1","format":"google-gemini-v1","index":1},
				{"type":"reasoning.encrypted","data":"opaque","id":null,"format":"openai-responses-v1","index":2}
			]})),
			delta(
				json!({"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"search","arguments":"{}"}}]}),
			),
			finish("tool_calls"),
			usage(),
		],
		true,
	);
	let details = json!([
		{"type":"reasoning.text","text":"Let me check.","signature":"sig-text","format":"google-gemini-v1","index":0},
		{"type":"reasoning.encrypted","data":"gemini-thought-signature","id":"call_1","format":"google-gemini-v1","index":1},
		{"type":"reasoning.encrypted","data":"opaque","id":null,"format":"openai-responses-v1","index":2}
	]);

	// Act
	let (response, progress) = assemble(&body, split, 1_048_576);

	// Assert
	let response = response.unwrap();
	assert_eq!(
		response.reasoning,
		Some(aidash_domain::provider::reasoning::Reasoning::ChatDetails {
			details: details.as_array().unwrap().clone(),
		})
	);
	same_outcome(
		Ok(response),
		json!({"choices":[{"finish_reason":"tool_calls","message":{"content":"","reasoning":"Let me check.","reasoning_details":details,
			"tool_calls":[{"id":"call_1","type":"function","function":{"name":"search","arguments":"{}"}}]}}],
			"usage":{"prompt_tokens":12,"completion_tokens":7}}),
	);
	assert!(!format!("{progress:?}").contains("check"));
	assert!(!format!("{progress:?}").contains("signature"));
}

/// A route that streams only plain reasoning text keeps it under the key it
/// used, so it goes back the way it came.
#[test]
fn streamed_plain_reasoning_content_is_kept_under_its_key() {
	let body = sse(
		&[
			delta(json!({"reasoning_content":"first "})),
			delta(json!({"reasoning_content":"second"})),
			delta(json!({"content":"Done."})),
			finish("stop"),
			usage(),
		],
		true,
	);
	let (response, _) = assemble(&body, 4096, 1_048_576);
	assert_eq!(
		response.unwrap().reasoning,
		Some(aidash_domain::provider::reasoning::Reasoning::ChatText {
			field: aidash_domain::provider::reasoning::ChatTextField::ReasoningContent,
			text: "first second".into(),
		})
	);
}

/// Assembled reasoning counts toward the response limit like text does.
#[test]
fn streamed_reasoning_counts_toward_the_assembled_limit() {
	let body = sse(
		&[
			delta(
				json!({"reasoning_details":[{"type":"reasoning.text","text":"x".repeat(200),"index":0}]}),
			),
			delta(
				json!({"reasoning_details":[{"type":"reasoning.text","text":"x".repeat(200),"index":0}]}),
			),
			delta(json!({"content":"Done."})),
			finish("stop"),
		],
		true,
	);
	// Each line fits; only the assembled entry, 200 + 200 bytes of text plus
	// its fields, passes the limit.
	let (result, _) = assemble(&body, 4096, 400);
	assert!(
		matches!(result, Err(Error::Upstream(message)) if message.to_string() == "response exceeds 400 bytes")
	);
}

/// A reused `index` with another type starts a new entry instead of
/// overwriting the signed one before it.
#[test]
fn a_reused_reasoning_index_with_another_type_is_a_new_entry() {
	let body = sse(
		&[
			delta(
				json!({"reasoning_details":[{"type":"reasoning.text","text":"a","signature":"sig","index":0}]}),
			),
			delta(
				json!({"reasoning_details":[{"type":"reasoning.encrypted","data":"enc","index":0}]}),
			),
			delta(
				json!({"reasoning_details":[{"type":"reasoning.encrypted","data":"-more","index":0}]}),
			),
			delta(json!({"content":"Done."})),
			finish("stop"),
		],
		true,
	);
	let (response, _) = assemble(&body, 4096, 1_048_576);
	assert_eq!(
		response.unwrap().reasoning,
		Some(aidash_domain::provider::reasoning::Reasoning::ChatDetails {
			details: vec![
				json!({"type":"reasoning.text","text":"a","signature":"sig","index":0}),
				json!({"type":"reasoning.encrypted","data":"enc-more","index":0}),
			],
		})
	);
}
#[test]
fn a_size_refusal_inside_a_stream_is_kept_for_the_provider_to_name() {
	let error = rejected(&json!({"message":"Image file size exceeds the maximum allowed size"}));
	assert!(
		matches!(&error, Error::ProviderInputTooLarge { reason, .. } if reason=="Image file size exceeds the maximum allowed size"),
		"{error:?}"
	);
}

#[rstest::rstest]
#[case::terminal_only(true, false)]
#[case::accounting_only(false, true)]
fn native_window_exhaustion_bills_a_partial_stream_without_accepting_calls(
	#[case] on_terminal: bool,
	#[case] on_accounting: bool,
) {
	let mut end = finish("length");
	let mut totals = accounting("length");
	if on_terminal {
		end["choices"][0]["native_finish_reason"] = json!("model_context_window_exceeded");
	}
	if on_accounting {
		totals["choices"][0]["native_finish_reason"] = json!("model_context_window_exceeded");
	}
	let chunks = [
		delta(json!({"content":"partial"})),
		delta(
			json!({"tool_calls":[{"index":0,"id":"cut","function":{"name":"write","arguments":"{"}}]}),
		),
		end,
		totals,
	];
	let error = assemble(&sse(&chunks, true), 7, 1_048_576).0.unwrap_err();
	let response = error.terminal_usage().unwrap();
	assert_eq!(response.text, "partial");
	assert_eq!(response.reported.input_tokens, Some(12));
	assert_eq!(response.reported.output_tokens, Some(7));
	assert!(response.tool_calls.is_empty());
	assert!(matches!(
		error.settled(),
		Error::Context(aidash_domain::context::recovery::Failure::ModelContextWindowExceeded)
	));
}
