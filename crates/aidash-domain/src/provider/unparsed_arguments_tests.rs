//! Argument text a provider returned that is not a JSON object becomes a
//! Rejected Call, never a failed model call (#1193).
use super::*;
use rstest::rstest;
use serde_json::json;

fn call(text: &str) -> ToolCall {
	ToolCall::from_provider_text("call-1".into(), "shell".into(), text)
}

#[test]
fn an_object_is_kept_as_received() {
	let call = call(r#"{"command":"ls"}"#);
	assert_eq!(call.arguments, json!({"command": "ls"}));
	assert_eq!(call.unparsed_arguments(), None);
	assert_eq!(*call.model_arguments(), json!({"command": "ls"}));
}

#[rstest]
#[case("")]
#[case("  \n")]
fn blank_text_is_a_call_without_arguments(#[case] text: &str) {
	let call = call(text);
	assert_eq!(call.arguments, json!({}));
	assert_eq!(call.unparsed_arguments(), None);
}

#[test]
fn broken_json_names_where_it_breaks_and_keeps_the_text_for_people() {
	let text = r#"{"command":"echo "hi""}"#;
	let call = call(text);
	let message = call.unparsed_arguments().unwrap();
	assert!(
		message.starts_with("invalid arguments: not valid JSON (")
			&& message.contains("line 1 column")
			&& message.ends_with("); send the whole arguments object again"),
		"{message}"
	);
	assert!(!message.contains("echo"), "{message}");
	assert_eq!(call.arguments[UNPARSED_ARGUMENTS_MARKER]["text"], text);
	assert_eq!(*call.model_arguments(), json!({}));
}

#[rstest]
#[case("[1]", "array")]
#[case(r#""ls""#, "string")]
#[case("null", "null")]
#[case("42", "number")]
#[case("true", "boolean")]
fn a_value_that_is_not_an_object_names_its_kind(#[case] text: &str, #[case] kind: &str) {
	let call = call(text);
	assert_eq!(
		call.unparsed_arguments(),
		Some(format!("invalid arguments: expected a JSON object, got {kind}").as_str())
	);
	assert_eq!(*call.model_arguments(), json!({}));
}

#[test]
fn nul_in_broken_text_is_storable_and_stays_an_unparsed_call() {
	let mut response = ModelResponse {
		tool_calls: vec![call("{\"path\":\"a\0b\"")],
		..Default::default()
	};
	assert_eq!(response.sanitize_for_storage(), 0);
	let call = &response.tool_calls[0];
	assert!(
		call.unparsed_arguments()
			.unwrap()
			.contains("not valid JSON")
	);
	assert!(call.arguments.get(NUL_ARGUMENTS_MARKER).is_none());
	assert_eq!(
		call.arguments[UNPARSED_ARGUMENTS_MARKER]["text"],
		"{\"path\":\"a\u{FFFD}b\""
	);
}
