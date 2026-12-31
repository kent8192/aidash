//! The bodies sent for the history a Run keeps: a goal, an answer from a
//! person, a tool step with its reasoning, and a required answer format.
use super::*;
use crate::{
	model::ReasoningEffort,
	projection::native::Trust,
	provider::{
		ToolCall, ToolSpec,
		reasoning::{ChatTextField, Reasoning},
	},
};
use rstest::rstest;

fn envelope(source: Source, content: Value) -> Envelope {
	Envelope {
		source,
		provenance: json!("aidash"),
		revision: None,
		trust: Trust::Data,
		content,
	}
}

fn goal() -> Envelope {
	envelope(Source::Task, json!({"goal": "Read a.txt"}))
}

fn question() -> Envelope {
	envelope(Source::HumanRequest, json!("May I read it?"))
}

fn result() -> Envelope {
	envelope(Source::Tool, json!({"text": "hello"}))
}

/// What a person answered, next to the enveloped question it answers.
fn answered() -> String {
	format!(
		r#"{{"in_reply_to":{},"response":{{"text":"yes"}}}}"#,
		question().text()
	)
}

fn request(reasoning: Reasoning) -> ModelRequest {
	ModelRequest {
		instructions: "Work.".into(),
		context: ModelContext::Native(NativeContext {
			revision: Default::default(),
			run_message_summary: None,
			standalone: false,
			attachments: vec![goal()],
			history: vec![
				NativeMessage::Human {
					request: question(),
					response: json!({"text": "yes"}),
				},
				NativeMessage::ProviderActivity {
					items: vec![
						json!({"type": "tool_search_call", "id": "s1"}),
						json!({"type": "web_search_call", "id": "w1"}),
					],
				},
				NativeMessage::Assistant {
					text: None,
					tool_calls: vec![ToolCall {
						id: "c1".into(),
						name: "read".into(),
						arguments: json!({"path": "a.txt"}),
					}],
					reasoning: Some(reasoning),
				},
				NativeMessage::Tool {
					tool_call_id: "c1".into(),
					envelope: result(),
					media: vec![],
				},
			],
			volatile: "{}".into(),
			harness: None,
		}),
		tools: vec![ToolSpec {
			name: "read".into(),
			description: "Read a file".into(),
			parameters: json!({"type": "object"}),
		}],
		response_format: Some(json!({"type": "json_schema", "json_schema": {
			"name": "answer", "strict": true, "schema": {"type": "object"},
		}})),
		max_output_tokens: Some(500),
		..Default::default()
	}
}

fn parsed(body: WireBody) -> Value {
	assert!(body.is_text_only());
	let [WireSegment::Bytes(bytes)] = body.segments.as_slice() else {
		panic!("a body without media is one segment: {body:?}");
	};
	assert_eq!(body.content_length(&[]).unwrap(), bytes.len() as u64);
	serde_json::from_slice(bytes).unwrap()
}

fn chat(request: &ModelRequest, is_openrouter: bool, effort: ReasoningEffort) -> Value {
	parsed(
		build_chat_wire_body(
			request,
			&ChatWireControls {
				model: "example/chat",
				salt: None,
				is_openrouter,
				reasoning_effort: Some(effort),
				provider_preferences: None,
				session_id: None,
				explicit_cache_only: false,
				streaming: false,
			},
		)
		.unwrap(),
	)
}

fn responses(request: &ModelRequest, route: ResponsesRoute, effort: ReasoningEffort) -> Value {
	parsed(
		build_responses_wire_body(
			request,
			&ResponsesWireControls {
				model: "example/responses",
				salt: None,
				route,
				provider_tools: &[],
				reasoning_passback: route != ResponsesRoute::OpenRouter,
				reasoning_effort: Some(effort),
				provider_preferences: None,
				session_id: None,
				explicit_cache_only: false,
				streaming: false,
			},
		)
		.unwrap(),
	)
}

#[rstest]
#[case::plain_text(
	Reasoning::ChatText { field: ChatTextField::ReasoningContent, text: "think".into() },
	"reasoning_content",
	json!("think")
)]
#[case::details(
	Reasoning::ChatDetails { details: vec![json!({"type": "reasoning.encrypted", "data": "x"})] },
	"reasoning_details",
	json!([{"type": "reasoning.encrypted", "data": "x"}])
)]
fn a_chat_route_gets_the_turn_back_with_its_reasoning(
	#[case] reasoning: Reasoning,
	#[case] key: &str,
	#[case] expected: Value,
) {
	let mut turn = json!({
		"role": "assistant",
		"content": null,
		"tool_calls": [{"id": "c1", "type": "function", "function": {
			"name": "read", "arguments": r#"{"path":"a.txt"}"#,
		}}],
	});
	turn[key] = expected;

	let request = request(reasoning);
	assert_eq!(
		chat(&request, false, ReasoningEffort::High),
		json!({
			"model": "example/chat",
			"max_tokens": 500,
			"reasoning_effort": "high",
			"response_format": request.response_format,
			"tools": [{"type": "function", "function": {
				"name": "read",
				"description": "Read a file",
				"parameters": {"type": "object"},
			}}],
			"messages": [
				{"role": "system", "content": "Work."},
				{"role": "user", "content": [{"type": "text", "text": goal().text()}]},
				{"role": "user", "content": answered()},
				turn,
				{"role": "tool", "tool_call_id": "c1", "content": result().text()},
			],
		})
	);
}

#[rstest]
#[case(ResponsesRoute::Plan)]
#[case(ResponsesRoute::Openai)]
#[case(ResponsesRoute::OpenRouter)]
fn a_responses_route_gets_only_the_items_it_can_read(#[case] route: ResponsesRoute) {
	let sealed = json!({"type": "reasoning", "id": "r1", "encrypted_content": "opaque"});
	let open = json!({"type": "reasoning", "id": "r2", "encrypted_content": null});
	let request = request(Reasoning::Responses {
		items: vec![sealed.clone(), open.clone()],
	});
	let text = |role: &str, text: String| json!({"role": role, "content": [{"type": "input_text", "text": text}]});
	let mut call = json!({
		"type": "function_call",
		"call_id": "c1",
		"name": "read",
		"arguments": r#"{"path":"a.txt"}"#,
	});
	if route == ResponsesRoute::Plan {
		call["namespace"] = json!("aidash");
	}
	let mut input = vec![
		text("developer", "Work.".into()),
		text("user", goal().text()),
		text("user", answered()),
	];
	if route == ResponsesRoute::OpenRouter {
		// Its own tool items mean nothing elsewhere, and the others cannot
		// resolve a reasoning item that lacks its encrypted content.
		input.push(json!({"type": "tool_search_call", "id": "s1"}));
		input.extend([sealed, open]);
	} else {
		input.push(sealed);
	}
	input.push(call);
	input.push(json!({
		"type": "function_call_output", "call_id": "c1", "output": result().text(),
	}));

	let body = responses(&request, route, ReasoningEffort::Low);

	assert_eq!(body["input"], Value::Array(input));
	assert_eq!(
		body["text"],
		json!({"format": {
			"type": "json_schema", "name": "answer", "strict": true, "schema": {"type": "object"},
		}})
	);
	assert_eq!(body["max_output_tokens"], 500);
	assert_eq!(body["reasoning"], json!({"effort": "low"}));
}

#[test]
fn openrouter_turns_reasoning_off_where_others_name_the_level() {
	let request = request(Reasoning::Responses { items: vec![] });
	let off = ReasoningEffort::None;

	let openrouter = chat(&request, true, off);
	assert_eq!(openrouter["reasoning"], json!({"enabled": false}));
	assert_eq!(openrouter.get("reasoning_effort"), None);
	assert_eq!(chat(&request, false, off)["reasoning_effort"], "none");

	assert_eq!(
		responses(&request, ResponsesRoute::OpenRouter, off)["reasoning"],
		json!({"enabled": false})
	);
	assert_eq!(
		responses(&request, ResponsesRoute::Openai, off)["reasoning"],
		json!({"effort": "none"})
	);
}

#[test]
fn an_answer_format_the_responses_api_lacks_is_refused() {
	let mut request = request(Reasoning::Responses { items: vec![] });
	request.response_format = Some(json!({"type": "grammar"}));

	let refused = build_responses_wire_body(
		&request,
		&ResponsesWireControls {
			model: "example/responses",
			salt: None,
			route: ResponsesRoute::Openai,
			provider_tools: &[],
			reasoning_passback: false,
			reasoning_effort: None,
			provider_preferences: None,
			session_id: None,
			explicit_cache_only: false,
			streaming: true,
		},
	);

	assert_eq!(
		refused,
		Err(Error::Invalid("unsupported response format".into()))
	);
}

/// The Credential Broker accepts exactly this marker on a client's input.
#[test]
fn a_marked_text_carries_the_five_minute_breakpoint() {
	assert_eq!(
		responses::input_text(json!("a"), true),
		json!({
			"type": "input_text",
			"text": "a",
			"prompt_cache_breakpoint": responses::cache_breakpoint(),
		})
	);
	assert_eq!(responses::cache_breakpoint(), json!({"mode": "explicit"}));
}
