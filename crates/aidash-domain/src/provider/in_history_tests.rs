//! Wire encodings of an in-history Run (ADR 0188): the Request Head stays
//! fixed and Exposure Entries ride in the conversation.
use super::*;
use crate::exposure::{CAPABILITY_CALL, EntrySkill, ExposureEntry};
use crate::projection::CacheScope;
use crate::projection::native::{NativeContext, NativeMessage};

fn spec(name: &str) -> ToolSpec {
	ToolSpec {
		name: name.into(),
		description: format!("{name} tool"),
		parameters: json!({"type":"object","properties":{"q":{"type":"string"}}}),
	}
}

fn entry() -> ExposureEntry {
	ExposureEntry {
		generation: 0,
		tools: vec![spec("file_search")],
		skills: vec![EntrySkill {
			alias: "review".into(),
			text: "<skill>Review carefully</skill>".into(),
		}],
		withdrawn: vec!["old_tool".into()],
		available_again: vec![],
	}
}

fn request(in_history: bool) -> ModelRequest {
	ModelRequest {
		instructions: "Answer".into(),
		tools: vec![spec("head_tool")],
		context: ModelContext::Native(NativeContext {
			revision: Default::default(),
			run_message_summary: None,
			standalone: false,
			attachments: vec![],
			history: vec![
				NativeMessage::Assistant {
					text: Some("Loading".into()),
					tool_calls: vec![],
					reasoning: None,
				},
				NativeMessage::Exposure { entry: entry() },
			],
			volatile: "{}".into(),
			harness: None,
		}),
		in_history_exposure: in_history,
		cache_scope: Some(CacheScope {
			tenant: "tenant-a".into(),
			key_version: 1,
		}),
		..Default::default()
	}
}

#[test]
fn a_responses_request_omits_top_level_tools_and_sends_them_as_items() {
	let body = responses::openrouter_input_body(&request(true), std::iter::empty()).unwrap();
	assert!(
		body.get("tools").is_none(),
		"the head tools travel in the input"
	);
	let input = body["input"].as_array().unwrap();
	// The adapter inserts the instructions item before everything else.
	assert_eq!(input[0]["type"], "additional_tools");
	assert_eq!(input[0]["tools"][0]["name"], "head_tool");
	assert_eq!(input[1]["role"], "assistant");
	assert_eq!(input[2]["type"], "additional_tools");
	assert_eq!(input[2]["tools"][0]["name"], "file_search");
	assert_eq!(input[3]["role"], "developer");
	let text = input[3]["content"][0]["text"].as_str().unwrap();
	assert!(text.contains("Review carefully") && text.contains("old_tool"));
	assert!(
		!text.contains("file_search"),
		"definitions are items, not text"
	);
	assert_eq!(input.len(), 4);
}

#[test]
fn the_plan_route_keeps_the_aidash_namespace_in_additional_tools() {
	let body = responses::input_body(&request(true), std::iter::empty()).unwrap();
	assert_eq!(body["input"][0]["tools"][0]["type"], "namespace");
	assert_eq!(
		body["input"][0]["tools"][0]["name"],
		responses::TOOL_NAMESPACE
	);
	assert_eq!(
		body["input"][0]["tools"][0]["tools"][0]["name"],
		"head_tool"
	);
}

#[test]
fn a_head_rebuild_request_keeps_its_bytes() {
	let plain = request(false);
	let body = responses::openrouter_input_body(&plain, std::iter::empty()).unwrap();
	assert_eq!(body["tools"][0]["name"], "head_tool");
	assert!(
		body["input"]
			.as_array()
			.unwrap()
			.iter()
			.all(|item| item["type"] != "additional_tools")
	);
	let serialized = serde_json::to_value(&plain).unwrap();
	assert!(serialized.get("in_history_exposure").is_none());
	assert!(serialized.get("tool_choice_none").is_none());
	assert_ne!(
		plain.cache_identity(),
		request(true).cache_identity(),
		"the two head layouts are different prefixes"
	);
}

#[test]
fn a_chat_request_adds_the_dispatcher_and_renders_entries_as_user_text() {
	let body = request(true).input_body();
	let tools = body["tools"].as_array().unwrap();
	assert_eq!(tools[0]["function"]["name"], "head_tool");
	assert_eq!(tools[1]["function"]["name"], CAPABILITY_CALL);
	let entry = &body["messages"][2];
	assert_eq!(entry["role"], "user");
	assert!(entry.get("_exposure").is_none());
	let text = entry["content"].as_str().unwrap();
	assert!(text.contains("file_search") && text.contains("Review carefully"));
	// Without in-history delivery the tools are exactly the head's.
	let plain = request(false).input_body();
	assert_eq!(plain["tools"].as_array().unwrap().len(), 1);
}

#[test]
fn an_in_history_chat_request_without_head_tools_still_sends_the_dispatcher() {
	let mut bare = request(true);
	bare.tools.clear();
	let body = bare.input_body();
	assert_eq!(body["tools"].as_array().unwrap().len(), 1);
	assert_eq!(body["tools"][0]["function"]["name"], CAPABILITY_CALL);
}

#[test]
fn tool_choice_none_keeps_the_tools_and_forbids_calls_on_every_wire() {
	let mut media = request(true);
	media.tool_choice_none = true;
	assert_eq!(media.input_body()["tool_choice"], "none");
	assert_eq!(media.input_body()["tools"].as_array().unwrap().len(), 2);
	let flat = responses::openrouter_input_body(&media, std::iter::empty()).unwrap();
	assert_eq!(flat["tool_choice"], "none");
	let plan = responses::input_body(&media, std::iter::empty()).unwrap();
	assert_eq!(plan["tool_choice"], "none");
	assert!(request(true).input_body().get("tool_choice").is_none());
	let plain = responses::input_body(&request(true), std::iter::empty()).unwrap();
	assert!(plain.get("tool_choice").is_none());
}

#[test]
fn anthropic_breakpoints_close_the_head_and_the_latest_message() {
	let mut marked = request(true);
	marked.cache_breakpoints = true;
	let body = marked.input_body();
	let messages = body["messages"].as_array().unwrap();
	assert_eq!(
		messages[0]["content"][0]["cache_control"]["type"],
		"ephemeral"
	);
	let last = messages.last().unwrap();
	assert_eq!(last["role"], "user");
	assert_eq!(last["content"][0]["cache_control"]["type"], "ephemeral");
	assert!(
		last["content"][0]["text"]
			.as_str()
			.unwrap()
			.contains("file_search")
	);
}

#[test]
fn the_exposure_marker_never_inflates_an_estimate() {
	let with_entry = request(true).projection_frame(&[]).unwrap();
	assert!(!with_entry.to_string().contains("_exposure"));
}
