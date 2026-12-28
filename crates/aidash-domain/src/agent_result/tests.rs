use super::*;
use crate::tool::outside::{Ended, OutsideRefusal};
use crate::{agent_code, field_name, statement};
use rstest::rstest;
use serde_json::json;
use std::collections::BTreeMap;
use uuid::Uuid;

fn explanation() -> Explanation {
	Explanation::new(
		agent_code!("FILE_MISSING"),
		statement!("The file is not there."),
		SameCall::FailsAgain,
	)
}

fn error_wire(status: &str, may_have_run: bool) -> Value {
	json!({
		"status": status,
		"error": {
			"code": "FILE_MISSING",
			"message": "The file is not there.",
			"may_have_run": may_have_run,
			"same_call": "fails_again"
		}
	})
}

#[rstest]
#[case::done(
	AgentResult::Done { data: json!({"status": "returned"}) },
	json!({"status": "done", "data": {"status": "returned"}})
)]
#[case::waiting(
	AgentResult::Waiting { data: json!({"team_wait": true, "wait_seconds": 3600}) },
	json!({"status": "waiting", "data": {"team_wait": true, "wait_seconds": 3600}})
)]
#[case::rejected(AgentResult::rejected(&explanation()), error_wire("rejected", false))]
#[case::failed_before_any_effect(
	AgentResult::failed(&explanation(), false),
	error_wire("failed", false)
)]
#[case::failed_after_an_effect(
	AgentResult::failed(&explanation(), true),
	error_wire("failed", true)
)]
#[case::uncertain(AgentResult::uncertain(&explanation()), error_wire("uncertain", true))]
fn each_status_has_one_wire_shape(#[case] result: AgentResult, #[case] wire: Value) {
	assert_eq!(serde_json::to_value(&result).unwrap(), wire);
}

#[rstest]
#[case::a_refusal(AgentResult::rejected(&explanation()), error_wire("uncertain", true))]
#[case::a_failure_before_any_effect(
	AgentResult::failed(&explanation(), false),
	error_wire("uncertain", true)
)]
#[case::a_failure_after_an_effect(
	AgentResult::failed(&explanation(), true),
	error_wire("failed", true)
)]
#[case::a_success(
	AgentResult::Done { data: json!({}) },
	json!({"status": "done", "data": {}})
)]
fn an_earlier_attempt_takes_back_that_nothing_ran(
	#[case] result: AgentResult,
	#[case] wire: Value,
) {
	assert_eq!(
		serde_json::to_value(result.after_earlier_attempt()).unwrap(),
		wire
	);
}

#[rstest]
fn a_statement_fills_each_placeholder_once() {
	let id = Uuid::from_u128(7);
	let message = statement!(
		"Item {index} of {task} has no {field}. {tool} read {path}; index {index}.",
		index = 2_usize,
		task = id,
		field = field_name!("description"),
		tool = ToolName::parse("file_read").unwrap(),
		// A value that looks like a placeholder is not filled again.
		path = PathDetail::parse("{index}/レポート.md").unwrap(),
	);
	assert_eq!(
		message.as_str(),
		"Item 2 of 00000000-0000-0000-0000-000000000007 has no description. \
		 file_read read {index}/レポート.md; index 2."
	);
}

#[rstest]
fn a_typed_rejection_counts_by_its_code_and_nothing_else_does() {
	assert_eq!(
		AgentResult::rejected(&explanation()).repeat_code(),
		Some(agent_code!("FILE_MISSING"))
	);
	assert_eq!(
		AgentResult::failed(&explanation(), false).repeat_code(),
		None
	);
	assert_eq!(AgentResult::uncertain(&explanation()).repeat_code(), None);
}

#[rstest]
#[case::blocked(json!({"status": "blocked"}))]
#[case::error(json!({"error": "no"}))]
#[case::refused(json!({"status": "refused"}))]
#[case::outbound_look_alike(json!({"error": {"kind": "outbound_policy"}}))]
#[case::wrapper_look_alike(json!({"aidash_outside_body": 1}))]
fn an_outside_body_is_done_whatever_it_says(#[case] body: Value) {
	assert_eq!(
		AgentResult::from_transport(outside_body(body.clone())),
		AgentResult::Done { data: body }
	);
}

#[rstest]
#[case::mcp_tool_error(json!({"is_error": true, "content": []}), AgentStatus::Failed, "tool_reported_error")]
#[case::policy(
	OutsideRefusal::OutboundPolicy.receipt(Ended::Refused),
	AgentStatus::Rejected,
	"outbound_policy"
)]
#[case::no_connection(
	OutsideRefusal::ConnectionRequired { resource: None }
		.mark(Ended::Refused, json!({"error": "connection_required"})),
	AgentStatus::Rejected,
	"connection_required"
)]
#[case::client_error(
	status_refusal(400, false).mark(Ended::Failed, json!({"error": {"kind": "http_status"}})),
	AgentStatus::Failed,
	"tool_http_status"
)]
#[case::change_may_have_started(
	status_refusal(500, true).receipt(Ended::sent(false)),
	AgentStatus::Uncertain,
	"tool_http_status"
)]
#[case::an_error_no_refusal_names(json!({"error": "no"}), AgentStatus::Failed, "tool_service_error")]
#[case::the_words_alone_type_nothing(
	json!({"error": {"kind": "outbound_policy", "message": CHANGE_MAY_HAVE_STARTED}}),
	AgentStatus::Failed,
	"tool_service_error"
)]
fn a_transport_types_its_own_failures(
	#[case] receipt: Value,
	#[case] status: AgentStatus,
	#[case] code: &str,
) {
	let result = AgentResult::from_transport(receipt);

	assert_eq!(result.status(), status);
	assert_eq!(result.explanation().unwrap().code().as_str(), code);
}

fn status_refusal(status: u16, change_may_have_started: bool) -> OutsideRefusal {
	OutsideRefusal::ServiceStatus {
		status,
		body: None,
		change_may_have_started,
	}
}

#[rstest]
#[case::done(AgentResult::Done { data: json!({"a": 1}) })]
#[case::waiting(AgentResult::Waiting { data: Value::Null })]
#[case::rejected(AgentResult::rejected(&explanation()))]
#[case::failed(AgentResult::failed(&explanation(), false))]
#[case::uncertain(AgentResult::uncertain(&explanation()))]
fn a_stored_result_reads_back(#[case] result: AgentResult) {
	let wire = serde_json::to_value(&result).unwrap();

	let recorded = Recorded::read(&wire).unwrap();

	assert_eq!(recorded.status(), result.status());
	assert_eq!(recorded.data(), wire.get("data"));
	assert_eq!(
		recorded.code(),
		result.explanation().map(|error| error.code().as_str())
	);
}

#[rstest]
#[case::still_waiting("done", true, 0, json!({"status": "waiting", "data": 1}))]
#[case::no_longer_waiting("waiting", false, 299, json!({"status": "done", "data": 1}))]
#[case::waited_long("waiting", false, 300, json!({"status": "done", "data": 1, "waited_seconds": 300}))]
fn a_stored_success_says_how_it_stands_now(
	#[case] status: &str,
	#[case] waiting: bool,
	#[case] seconds: u64,
	#[case] expected: serde_json::Value,
) {
	let mut stored = json!({"status": status, "data": 1});

	restate(
		&mut stored,
		waiting,
		std::time::Duration::from_secs(seconds),
	);

	assert_eq!(stored, expected);
}

fn quoting(words: &str) -> Value {
	json!({
		"status": "uncertain",
		"error": {
			"code": "FILE_MISSING",
			"message": "The file is not there.",
			"may_have_run": true,
			"same_call": "unknown",
			"available": ["file_read"],
			"quotes": [
				{"author": {"kind": "tool", "name": "web_search"}, "text": words},
				{"author": {"kind": "input_decoder"}, "text": "unknown field `x`"}
			]
		}
	})
}

#[rstest]
fn a_large_error_cuts_only_its_long_quoted_words() {
	// Arrange
	let mut stored = quoting(&"語".repeat(5_000));
	let original = stored.clone();

	// Act
	let replaced = replace_content(&mut stored, 7, |_| unreachable!("an error has no data"));

	// Assert: a preview of the words and the Journal reference stand where the long
	// quote was; everything else is as it was.
	assert!(replaced);
	let mut expected = original;
	expected["error"]["quotes"][0]["text"] = json!("語".repeat(300));
	expected["error"]["quotes"][0]["offloaded"] = crate::context::offload::headless_marker(7);
	assert_eq!(stored, expected);
	assert!(has_offloaded_quote(&stored));
	assert!(crate::context::offload::is_offloaded_result(&stored));
	let cut = stored.clone();
	assert!(!replace_content(&mut stored, 7, |_| unreachable!(
		"an error has no data"
	)));
	assert_eq!(stored, cut);
}
