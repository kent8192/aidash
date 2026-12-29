use super::*;
use crate::tool::{ToolEffect, builtin_contract};
use rstest::rstest;
use serde_json::json;

#[test]
fn every_builtin_is_parsed_by_its_name_and_has_a_contract() {
	for name in ALL_BUILTINS.iter().copied().chain(["web_request"]) {
		let tool = BuiltinTool::parse(name).expect(name);

		assert_eq!(tool.name(), name);

		assert_eq!(
			builtin_contract(name).expect(name).behavior.effect,
			tool.effect(),
			"{name}"
		);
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

#[rstest]
#[case::error(json!({"error": "stale"}))]
#[case::refused(json!({"status": "refused"}))]
#[case::error_flag(json!({"is_error": true, "content": []}))]
#[should_panic(expected = "reports an error that names no case")]
fn a_receipt_with_an_error_that_names_no_case_stops_a_debug_build(
	#[values("message_search", "candidate_submit")] tool: &str,
	#[case] receipt: Value,
) {
	builtin_result(tool, receipt, true);
}

#[test]
fn a_receipt_without_an_error_is_done() {
	let receipt = json!({"items": [], "error": null});

	assert_eq!(
		builtin_result("message_search", receipt.clone(), false),
		AgentResult::Done { data: receipt }
	);
}

#[test]
fn external_changes_need_a_receipt_even_when_the_browser_can_show_a_snapshot() {
	for tool in BuiltinTool::ALL {
		let contract = builtin_contract(tool.name()).unwrap();
		if contract.external && !contract.replay_safe() {
			assert_eq!(
				contract.behavior.effect.settles(),
				Some(Settles::Receipt),
				"{tool}"
			);
		}
	}
}
