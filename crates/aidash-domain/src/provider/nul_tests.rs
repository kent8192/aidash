//! NUL cannot enter PostgreSQL `jsonb`; a model response must be storable
//! before persistence and a NUL Tool Call must become a Rejected Call (#1373).
use super::*;
use serde_json::json;

fn call(name: &str, arguments: Value) -> ToolCall {
	ToolCall {
		id: format!("call-{name}"),
		name: name.into(),
		arguments,
	}
}

#[test]
fn a_shell_command_a_file_path_and_a_message_body_are_quarantined() {
	let mut response = ModelResponse {
		text: "scanning\0processes".into(),
		provider_activity: vec![json!({"detail": "a\0b"})],
		tool_calls: vec![
			call(
				"shell",
				json!({"command": "for p in /proc/[0-9]*; do tr '\u{0}' ' ' < \"$p/cmdline\"; done"}),
			),
			call(
				"file_save",
				json!({"path": "/scratch/\u{0}report.txt", "content": "ok"}),
			),
			call(
				"message_post",
				json!({"body": "build finished\u{0}\nnext step"}),
			),
			call("custom", json!({"bo\0dy": "ok"})),
		],
		..Default::default()
	};
	assert_eq!(response.sanitize_for_storage(), 4);
	assert!(!response.text.contains('\0'));
	assert!(
		!serde_json::to_string(&response)
			.unwrap()
			.contains(r"\u0000")
	);
	for (call, field) in response
		.tool_calls
		.iter()
		.zip(["command", "path", "body", "bo\u{fffd}dy"])
	{
		assert_eq!(
			call.arguments[NUL_ARGUMENTS_MARKER],
			json!([field]),
			"the error names the offending field"
		);
	}
}

#[test]
fn a_call_without_nul_is_unchanged() {
	let arguments = json!({"command": "printf '\\0'", "nested": [{"path": "a"}]});
	let mut response = ModelResponse {
		tool_calls: vec![call("shell", arguments.clone())],
		..Default::default()
	};
	assert_eq!(response.sanitize_for_storage(), 0);
	assert_eq!(response.tool_calls[0].arguments, arguments);
	assert!(
		response.tool_calls[0]
			.arguments
			.get(NUL_ARGUMENTS_MARKER)
			.is_none()
	);
}

#[test]
fn nested_array_paths_are_named() {
	let mut response = ModelResponse {
		tool_calls: vec![call(
			"batch",
			json!({"files": [{"path": "ok"}, {"path": "/a\0b"}]}),
		)],
		..Default::default()
	};
	assert_eq!(response.sanitize_for_storage(), 1);
	assert_eq!(
		response.tool_calls[0].arguments[NUL_ARGUMENTS_MARKER],
		json!(["files[1].path"])
	);
}
