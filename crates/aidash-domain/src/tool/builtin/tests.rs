use super::*;
use crate::agent_result::Explanation;
use crate::tool::{ToolEffect, builtin_contract, builtin_reach, thread_tools};
use rstest::rstest;
use serde_json::json;

#[test]
fn every_builtin_is_parsed_by_its_name_and_has_a_contract() {
	for name in ALL_BUILTINS.iter().copied().chain(["web_request"]) {
		let tool = BuiltinTool::parse(name).expect(name);

		assert_eq!(tool.name(), name);
		assert!(builtin_reach(name).is_some(), "{name}");
		assert_eq!(
			builtin_contract(name).expect(name).behavior.effect,
			tool.effect(),
			"{name}"
		);
	}
	for former in thread_tools::WORKSPACE_TOOLS {
		assert!(builtin_contract(former).is_some(), "{former}");
	}
}

#[test]
fn a_reading_tool_only_reads() {
	for name in ALL_BUILTINS {
		let effect = BuiltinTool::parse(name).expect(name).effect();

		let Some(reading) = effect.reading() else {
			continue;
		};
		// A poll also carries an operation's outcome back, so it is not read-only.
		if !matches!(
			reading,
			BuiltinTool::ShellPoll | BuiltinTool::PythonPoll | BuiltinTool::DocumentPoll
		) {
			assert_eq!(reading.effect(), ToolEffect::ReadOnly, "{name}");
		}
	}
}

#[test]
fn only_a_task_can_hold_blocked_as_its_data() {
	let receipt = json!({"status": "blocked"});

	assert_eq!(
		coordination::unnamed("task_create", receipt.clone(), true),
		AgentResult::Done {
			data: receipt.clone()
		}
	);
	assert_eq!(
		coordination::unnamed("drive_search", receipt, true)
			.explanation()
			.map(Explanation::code),
		Some(coordination::UNNAMED)
	);
}
