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
#[case::nothing_ran(AgentResult::rejected(&explanation()), false)]
#[case::unknown_effect(AgentResult::uncertain(&explanation()), true)]
// An explanation taken from one result says nothing into the next.
#[case::retold(
	AgentResult::rejected(AgentResult::uncertain(&explanation()).explanation().unwrap()),
	false
)]
fn the_status_decides_whether_the_call_may_have_run(
	#[case] result: AgentResult,
	#[case] expected: bool,
) {
	assert_eq!(result.explanation().unwrap().may_have_run(), Some(expected));
}

#[rstest]
fn an_explanation_outside_a_result_does_not_say_whether_the_call_ran() {
	let wire = serde_json::to_value(explanation()).unwrap();
	assert_eq!(wire.get("may_have_run"), None);
}

#[rstest]
fn means_and_quotes_stay_apart_from_the_message() {
	let tools = BTreeMap::from([("file_read".to_owned(), ())]);
	let name = ToolName::parse("web_search").unwrap();

	let explanation = explanation()
		.offering(Means::bound("file_read", &tools))
		.quoting(Quote::new(
			QuoteAuthor::Tool { name },
			"403 Forbidden\nask your admin",
		))
		.quoting(Quote::new(QuoteAuthor::InputDecoder, "unknown field `x`"));
	let wire = serde_json::to_value(AgentResult::rejected(&explanation)).unwrap();

	assert_eq!(wire["error"]["message"], "The file is not there.");
	assert_eq!(wire["error"]["available"], json!(["file_read"]));
	assert_eq!(
		wire["error"]["quotes"],
		json!([
			{"author": {"kind": "tool", "name": "web_search"}, "text": "403 Forbidden\nask your admin"},
			{"author": {"kind": "input_decoder"}, "text": "unknown field `x`"}
		])
	);
}

#[rstest]
#[case::not_bound("file_write")]
#[case::not_a_tool_name("file read")]
fn only_a_bound_tool_is_offered(#[case] name: &str) {
	let tools = BTreeMap::from([("file_read".to_owned(), ()), ("file read".to_owned(), ())]);
	assert_eq!(Means::bound(name, &tools), None);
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
#[case::empty("")]
#[case::second_line("a\nb")]
#[case::nul("a\0b")]
#[case::too_long(&"a".repeat(1025))]
fn a_path_is_one_short_line(#[case] path: &str) {
	assert_eq!(PathDetail::parse(path), None);
}

#[rstest]
#[case::policy_action("task.delegate", true)]
#[case::nested_action("tenant.data_protection.update", true)]
#[case::one_word("StaleHolder", false)]
#[case::debug_of_a_string("Invalid(\"no.way\")", false)]
#[case::sentence("read the file.", false)]
#[case::empty_word("task.", false)]
fn an_action_name_is_dotted_lowercase_words(#[case] action: &str, #[case] accepted: bool) {
	assert_eq!(ActionName::parse(action).is_some(), accepted);
}

#[rstest]
fn a_refusal_names_the_permission_it_needs() {
	let action = ActionName::parse("task.delegate").unwrap();
	let message = statement!("The call needs the {action} permission.", action = action);
	assert_eq!(
		message.as_str(),
		"The call needs the task.delegate permission."
	);
}

#[rstest]
#[case::empty("")]
#[case::debug_of_a_string("Invalid(\"no\")")]
#[case::sentence("read the file")]
#[case::too_long(&"a".repeat(65))]
fn a_tool_name_follows_the_alias_rule(#[case] name: &str) {
	assert_eq!(ToolName::parse(name), None);
}

#[rstest]
#[case::short(299, None)]
#[case::long(300, Some(300))]
fn a_long_wait_is_reported_beside_the_status(#[case] seconds: u64, #[case] expected: Option<u64>) {
	let result = AgentResult::Done { data: json!(1) };

	let reply = AgentReply::new(result, Duration::from_secs(seconds));
	let wire = serde_json::to_value(&reply).unwrap();

	assert_eq!(wire["status"], "done");
	assert_eq!(wire["data"], 1);
	assert_eq!(wire.get("waited_seconds").and_then(Value::as_u64), expected);
}

#[rstest]
#[case::error_text(json!({"error": "no such file"}), false, AgentStatus::Uncertain, "no such file")]
#[case::error_of_a_replay_safe_tool(
	json!({"error": "no such file"}),
	true,
	AgentStatus::Failed,
	"no such file"
)]
#[case::error_object(
	json!({"error": {"kind": "batch_admission_paused"}}),
	true,
	AgentStatus::Failed,
	r#"{"error":{"kind":"batch_admission_paused"}}"#
)]
#[case::blocked(
	json!({"status": "blocked"}),
	true,
	AgentStatus::Failed,
	r#"{"status":"blocked"}"#
)]
#[case::outside_tool_error(
	json!({"is_error": true, "content": []}),
	false,
	AgentStatus::Failed,
	r#"{"content":[],"is_error":true}"#
)]
#[case::mcp_spelling(
	json!({"isError": true}),
	false,
	AgentStatus::Failed,
	r#"{"isError":true}"#
)]
fn an_old_form_error_is_quoted_and_never_done(
	#[case] value: Value,
	#[case] replay_safe: bool,
	#[case] status: AgentStatus,
	#[case] quoted: &str,
) {
	let result = AgentResult::from_untyped(value, replay_safe);

	assert_eq!(result.status(), status);
	let explanation = result.explanation().unwrap();
	assert_eq!(explanation.may_have_run(), Some(true));
	assert_eq!(explanation.quotes()[0].author(), &QuoteAuthor::Untyped);
	assert_eq!(explanation.quotes()[0].text(), quoted);
}

#[rstest]
#[case::plain(json!({"content": "text"}))]
#[case::null_error(json!({"error": null}))]
#[case::no_outside_error(json!({"is_error": false, "content": []}))]
// A rejected plan is what `task_plan_reject` was asked to do.
#[case::rejecting_succeeded(json!({"status": "rejected"}))]
#[case::nested_item_error(json!({"items": [{"error": "one item"}]}))]
#[case::not_an_object(json!("text"))]
fn an_old_form_success_keeps_its_value(#[case] value: Value) {
	assert_eq!(
		AgentResult::from_untyped(value.clone(), false),
		AgentResult::Done { data: value }
	);
}

#[rstest]
#[case::refused_before_anything(
	json!({"status": "refused", "reason": "held"}),
	AgentStatus::Rejected,
	false
)]
#[case::refused_after_a_part_was_kept(
	json!({"status": "refused", "part_committed": true}),
	AgentStatus::Failed,
	true
)]
fn an_old_form_refusal_says_whether_anything_was_kept(
	#[case] value: Value,
	#[case] status: AgentStatus,
	#[case] may_have_run: bool,
) {
	let result = AgentResult::from_untyped(value, false);

	assert_eq!(result.status(), status);
	assert_eq!(
		result.explanation().unwrap().may_have_run(),
		Some(may_have_run)
	);
	// One code covers every old-form reason, so none counts toward a Repeat Pause.
	assert_eq!(result.repeat_code(), None);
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

#[rstest]
#[case::mcp_tool_error(
	json!({"is_error": true, "content": []}),
	"The tool reported an error, which is quoted here."
)]
#[case::unnamed_error(
	json!({"error": "no"}),
	"The tool's service did not complete the call; its report is quoted here."
)]
fn a_transports_own_text_quotes_the_receipt(#[case] receipt: Value, #[case] message: &str) {
	let result = AgentResult::from_transport(receipt.clone());

	let explanation = result.explanation().unwrap();
	assert_eq!(explanation.message().as_str(), message);
	assert_eq!(explanation.quotes().len(), 1);
	assert_eq!(explanation.quotes()[0].author(), &QuoteAuthor::Service);
	assert_eq!(explanation.quotes()[0].text(), receipt.to_string());
}

fn status_refusal(status: u16, change_may_have_started: bool) -> OutsideRefusal {
	OutsideRefusal::ServiceStatus {
		status,
		body: None,
		change_may_have_started,
	}
}

#[rstest]
#[case::happened(json!({"sent": true}), AgentStatus::Done)]
#[case::did_not(json!({"error": "it was not sent"}), AgentStatus::Failed)]
fn a_persons_answer_says_how_the_call_ended(#[case] answer: Value, #[case] status: AgentStatus) {
	assert_eq!(AgentResult::from_person(answer).status(), status);
}

#[rstest]
fn only_a_success_can_be_waiting() {
	let waiting = AgentResult::Done { data: json!(1) }.waiting();
	assert_eq!(waiting.status(), AgentStatus::Waiting);
	let rejected = AgentResult::rejected(&explanation()).waiting();
	assert_eq!(rejected.status(), AgentStatus::Rejected);
}

#[rstest]
fn a_notice_stands_beside_the_status() {
	let reply = AgentReply::new(AgentResult::Done { data: json!(1) }, Duration::ZERO)
		.noting(statement!("The Run is near a pause."));
	assert_eq!(
		serde_json::to_value(reply).unwrap(),
		json!({"status": "done", "data": 1, "notice": "The Run is near a pause."})
	);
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
#[case::no_status(json!({"data": 1}))]
#[case::a_receipt_status(json!({"status": "returned", "data": 1}))]
#[case::done_without_data(json!({"status": "done"}))]
#[case::error_without_code(json!({"status": "rejected", "error": "no"}))]
#[case::not_an_object(json!("done"))]
fn an_old_form_value_is_not_a_result(#[case] value: Value) {
	assert_eq!(Recorded::read(&value), None);
}

#[rstest]
#[case::rejected("rejected", "declined", Some("declined"))]
#[case::untyped("rejected", "untyped_error", None)]
#[case::failed("failed", "declined", None)]
#[case::uncertain("uncertain", "declined", None)]
fn a_stored_result_counts_as_it_did_before_storage(
	#[case] status: &str,
	#[case] code: &str,
	#[case] counted: Option<&str>,
) {
	let stored = json!({"status": status, "error": {"code": code}});

	let recorded = Recorded::read(&stored).expect("an Agent result");

	assert_eq!(recorded.repeat_code(), counted);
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

#[rstest]
fn a_stored_error_never_becomes_a_success() {
	let mut stored = json!({"status": "rejected", "error": {"code": "declined"}});

	restate(&mut stored, false, std::time::Duration::ZERO);

	assert_eq!(stored["status"], "rejected");
}
